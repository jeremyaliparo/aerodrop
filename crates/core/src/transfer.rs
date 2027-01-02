use crate::io::{BlockSink, BlockSource, NullSink};
use crate::lz4;
use crate::protocol::{
    bitset_has, read_message_limited, write_data_header_with_tag, write_message, BlockLayout,
    Entry, Message, DATA_HEADER_LEN, INLINE_MAX_BYTES, MAX_BLOCK, MAX_CONTROL, MAX_SMALL_CONTROL,
    PROTOCOL_V3, PROTOCOL_VERSION, TAG_CONTROL, TAG_DATA, TAG_DATA_LZ4,
};
use anyhow::{bail, Result};
use ring::rand::SecureRandom as _;
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot, Notify};
use tokio::task::JoinSet;
use tokio::time::MissedTickBehavior;

pub const BLOCK_SIZE: usize = 1024 * 1024;
pub const DEFAULT_BLOCK_SIZE: u32 = 1024 * 1024;
/// Default parallel data streams. On shared 5 GHz Wi-Fi each stream caps at
/// ~5-9 MB/s, so aggregate scales with K: measured PC->phone K=4 23 MB/s ->
/// K=24 60-65 MB/s, phone->PC K=4 32 MB/s -> K=24 58 MB/s.
pub const DEFAULT_STREAMS: usize = 24;
/// Above this file count, receiver opens files lazily and closes each sink fd
/// as soon as its last block finishes writing (keeps open fds far below OS limits).
pub const LAZY_OPEN_THRESHOLD: usize = 64;
pub(crate) const MAX_ATTACH_STREAMS: usize = 64;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const IO_IDLE_TIMEOUT: Duration = Duration::from_secs(45);
const OFFER_ACCEPT_TIMEOUT: Duration = Duration::from_secs(75);
const DONE_TIMEOUT: Duration = Duration::from_secs(60);
const DRAIN_TIMEOUT: Duration = Duration::from_secs(5);
const POST_COMPLETE_DRAIN: Duration = Duration::from_secs(10);
const OPEN_STRIPES: usize = 64;

pub type ProgressFn = Arc<dyn Fn(u64) + Send + Sync>;
pub type ServerStream = tokio_rustls::server::TlsStream<TcpStream>;

/// Immediate cancellation handle for an active transfer.
#[derive(Default)]
pub struct TransferControl {
    cancelled: AtomicBool,
    notify: Notify,
}

impl TransferControl {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        self.notify.notify_waiters();
    }

    #[inline]
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    /// Resolves as soon as `cancel()` is called.
    pub async fn wait_cancelled(&self) {
        loop {
            let notified = self.notify.notified();
            if self.is_cancelled() {
                return;
            }
            notified.await;
        }
    }
}

fn check_cancelled(ctrl: &Option<Arc<TransferControl>>) -> Result<()> {
    if ctrl.as_ref().is_some_and(|c| c.is_cancelled()) {
        bail!("cancelled");
    }
    Ok(())
}

async fn wait_ctrl_cancel(ctrl: &Option<Arc<TransferControl>>) {
    match ctrl {
        Some(c) => c.wait_cancelled().await,
        None => std::future::pending::<()>().await,
    }
}

#[derive(Debug)]
pub enum SendOutcome {
    Sent { bytes: u64 },
    Rejected,
}

#[derive(Debug, Clone)]
pub struct HelloParams {
    pub name: String,
    pub device_id: String,
    pub auth: Option<[u8; 32]>,
    pub server_fp: Option<[u8; 32]>,
    pub listen_port: u16,
}

impl HelloParams {
    pub fn new(name: &str, device_id: &str) -> Self {
        Self {
            name: name.to_string(),
            device_id: device_id.to_string(),
            auth: None,
            server_fp: None,
            listen_port: 0,
        }
    }
    pub(crate) fn message(&self, auth: Option<[u8; 32]>) -> Message {
        self.message_with_version(auth, PROTOCOL_VERSION)
    }
    pub(crate) fn message_with_version(&self, auth: Option<[u8; 32]>, version: u16) -> Message {
        Message::Hello {
            version,
            name: self.name.clone(),
            device_id: self.device_id.clone(),
            auth,
            server_fp: self.server_fp,
            listen_port: self.listen_port,
        }
    }
}

#[derive(Debug, Clone)]
pub struct PairedInfo {
    pub device_id: String,
    pub name: String,
    pub auth: [u8; 32],
}

pub(crate) fn rand_bytes<const N: usize>() -> [u8; N] {
    let mut out = [0u8; N];
    ring::rand::SystemRandom::new()
        .fill(&mut out)
        .expect("CSPRNG failure");
    out
}

// ---------------- TCP / TLS helpers ----------------

pub(crate) const SOCKET_BUFFER_BYTES: usize = 4 << 20;

/// Best-effort TCP tuning: TCP_NODELAY + 4 MiB send/recv buffers.
pub(crate) fn tune_tcp(tcp: &tokio::net::TcpStream) {
    let _ = tcp.set_nodelay(true);
    let s = socket2::SockRef::from(tcp);
    let _ = s.set_send_buffer_size(SOCKET_BUFFER_BYTES);
    let _ = s.set_recv_buffer_size(SOCKET_BUFFER_BYTES);
}

/// Adaptive parallel stream count scaled to payload size so tiny transfers
/// don't waste hundreds of milliseconds opening 24 TLS sockets while large
/// transfers (>64 MiB) still saturate 5 GHz Wi-Fi with the full requested `K`.
pub fn effective_streams(requested: usize, total_bytes: u64, total_blocks: u32) -> usize {
    if total_blocks == 0 {
        return 0;
    }
    let req = requested.max(1);
    let cap = if total_bytes <= 2 * 1024 * 1024 {
        1
    } else if total_bytes <= 16 * 1024 * 1024 {
        4
    } else if total_bytes <= 64 * 1024 * 1024 {
        12
    } else {
        req
    };
    req.min(cap).min(total_blocks as usize).max(1)
}

/// Bounded slab pool eliminating per-block 1 MiB heap allocation & zero-fill.
struct SlabPool {
    bufs: Mutex<Vec<Vec<u8>>>,
    slab_len: usize,
    cap: usize,
}

impl SlabPool {
    fn new(slab_len: usize, cap: usize) -> Arc<Self> {
        Arc::new(Self {
            bufs: Mutex::new(Vec::with_capacity(cap)),
            slab_len,
            cap,
        })
    }
    #[inline]
    fn take(&self, needed: usize) -> Vec<u8> {
        if let Some(mut v) = self.bufs.lock().unwrap().pop() {
            if v.capacity() >= needed {
                if v.len() < needed {
                    v.resize(needed, 0);
                }
                return v;
            }
        }
        vec![0u8; needed.max(self.slab_len)]
    }
    #[inline]
    fn put(&self, v: Vec<u8>) {
        if v.capacity() < self.slab_len {
            return;
        }
        let mut g = self.bufs.lock().unwrap();
        if g.len() < self.cap {
            g.push(v);
        }
    }
}

const HASH_SHARDS: usize = 16;

struct HashTable {
    shards: [Mutex<Vec<(u32, [u8; 32])>>; HASH_SHARDS],
}

impl HashTable {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            shards: std::array::from_fn(|_| Mutex::new(Vec::new())),
        })
    }
    #[inline]
    fn insert(&self, idx: u32, hash: [u8; 32]) {
        self.shards[(idx as usize) & (HASH_SHARDS - 1)]
            .lock()
            .unwrap()
            .push((idx, hash));
    }
    fn into_dense(self: &Arc<Self>, total_blocks: usize) -> Result<Vec<[u8; 32]>> {
        let mut out = vec![None; total_blocks];
        for shard in &self.shards {
            for &(idx, h) in shard.lock().unwrap().iter() {
                if let Some(slot) = out.get_mut(idx as usize) {
                    *slot = Some(h);
                }
            }
        }
        let mut dense = Vec::with_capacity(total_blocks);
        for (i, h) in out.into_iter().enumerate() {
            match h {
                Some(h) => dense.push(h),
                None => bail!("missing hash for block {i}"),
            }
        }
        Ok(dense)
    }
    fn snapshot(&self) -> Vec<(u32, [u8; 32])> {
        let mut out = Vec::new();
        for shard in &self.shards {
            for &pair in shard.lock().unwrap().iter() {
                out.push(pair);
            }
        }
        out.sort_unstable_by_key(|(idx, _)| *idx);
        out
    }
    fn verify_against(&self, total_blocks: usize, expected: &[[u8; 32]]) -> bool {
        if expected.len() != total_blocks {
            return false;
        }
        let mut seen = 0usize;
        for shard in &self.shards {
            let g = shard.lock().unwrap();
            for &(idx, h) in g.iter() {
                let Some(want) = expected.get(idx as usize) else {
                    return false;
                };
                if h != *want {
                    return false;
                }
                seen += 1;
            }
        }
        seen == total_blocks
    }
}

pub(crate) async fn tls_client_with_cfg(
    addr: SocketAddr,
    cfg: Arc<rustls::ClientConfig>,
) -> Result<tokio_rustls::client::TlsStream<TcpStream>> {
    let tcp = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(addr))
        .await
        .map_err(|_| anyhow::anyhow!("connect timed out"))??;
    tune_tcp(&tcp);
    let connector = tokio_rustls::TlsConnector::from(cfg);
    let server_name = rustls::pki_types::ServerName::try_from("aerodrop".to_string())?;
    let tls = tokio::time::timeout(CONNECT_TIMEOUT, connector.connect(server_name, tcp))
        .await
        .map_err(|_| anyhow::anyhow!("tls handshake timed out"))??;
    Ok(tls)
}

pub(crate) async fn tls_client(
    addr: SocketAddr,
    pinned_fp: [u8; 32],
) -> Result<tokio_rustls::client::TlsStream<TcpStream>> {
    let cfg = crate::tls::client_config(pinned_fp)?;
    tls_client_with_cfg(addr, cfg).await
}

/// Pair with a server using its current pair token.
pub async fn pair(
    addr: SocketAddr,
    pinned_fp: [u8; 32],
    pair_token: [u8; 32],
    hello: &HelloParams,
) -> Result<PairedInfo> {
    let mut control = tls_client(addr, pinned_fp).await?;
    tokio::time::timeout(
        IO_IDLE_TIMEOUT,
        write_message(&mut control, &hello.message(Some(pair_token))),
    )
    .await
    .map_err(|_| anyhow::anyhow!("pair send timed out"))??;
    let msg = tokio::time::timeout(
        IO_IDLE_TIMEOUT,
        read_message_limited(&mut control, MAX_SMALL_CONTROL),
    )
    .await
    .map_err(|_| anyhow::anyhow!("pair read timed out"))??;
    match msg {
        Message::Paired {
            device_id,
            name,
            auth,
        } => Ok(PairedInfo {
            device_id,
            name,
            auth,
        }),
        Message::Done { ok: false, message } => {
            bail!("{}", message.unwrap_or_else(|| "pairing rejected".into()))
        }
        other => bail!("expected Paired, got {other:?}"),
    }
}

fn read_fully_into(src: &dyn BlockSource, offset: u64, buf: &mut [u8]) -> std::io::Result<()> {
    let mut done = 0usize;
    while done < buf.len() {
        let n = src.read_at(offset + done as u64, &mut buf[done..])?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "short read",
            ));
        }
        done += n;
    }
    Ok(())
}

// ---------------- sender ----------------

#[derive(Default)]
pub struct SendOpts {
    pub progress: Option<ProgressFn>,
    pub streams: usize,
    pub block_size: u32,
    /// Disable entropy-probed LZ4 block compression (useful for raw benchmarks).
    pub disable_compression: bool,
    /// Force Protocol v3 handshake (for backward-compatibility testing).
    pub force_v3: bool,
    /// Optional cancellation handle.
    pub control: Option<Arc<TransferControl>>,
    /// Optional callback invoked when an unpaired receiver upgrades the session
    /// to permanent pairing (`Message::Paired` sent right before `Accept`/`AcceptV4`).
    pub on_paired: Option<Arc<dyn Fn(PairedInfo) + Send + Sync>>,
}

fn prepare_block_frame(
    src: &dyn BlockSource,
    rel_path: &str,
    idx: u32,
    offset: u64,
    len: u32,
    use_lz4: bool,
    pool: &SlabPool,
    lz4_scratch: &mut Vec<u8>,
) -> Result<(Vec<u8>, usize, [u8; 32])> {
    let raw_end = DATA_HEADER_LEN + len as usize;
    let mut slab = pool.take(raw_end);
    read_fully_into(src, offset, &mut slab[DATA_HEADER_LEN..raw_end])?;
    let hash: [u8; 32] = *blake3::hash(&slab[DATA_HEADER_LEN..raw_end]).as_bytes();
    if use_lz4 && lz4::try_compress_block(rel_path, &slab[DATA_HEADER_LEN..raw_end], lz4_scratch) {
        let comp_len = lz4_scratch.len();
        let frame_len = DATA_HEADER_LEN + comp_len;
        write_data_header_with_tag(&mut slab[..DATA_HEADER_LEN], TAG_DATA_LZ4, idx, comp_len as u32);
        slab[DATA_HEADER_LEN..frame_len].copy_from_slice(lz4_scratch);
        Ok((slab, frame_len, hash))
    } else {
        write_data_header_with_tag(&mut slab[..DATA_HEADER_LEN], TAG_DATA, idx, len);
        Ok((slab, raw_end, hash))
    }
}

pub async fn connect_and_send(
    addr: SocketAddr,
    pinned_fp: [u8; 32],
    hello: &HelloParams,
    entries: Vec<Entry>,
    sources: Vec<Option<Arc<dyn BlockSource>>>,
    opts: SendOpts,
) -> Result<SendOutcome> {
    let block_size = opts.block_size;
    let progress = opts.progress;
    let requested_ver = if opts.force_v3 {
        PROTOCOL_V3
    } else {
        PROTOCOL_VERSION
    };
    let client_cfg = crate::tls::client_config(pinned_fp)?;
    let mut control = tls_client_with_cfg(addr, client_cfg.clone()).await?;
    tokio::time::timeout(
        IO_IDLE_TIMEOUT,
        write_message(
            &mut control,
            &hello.message_with_version(hello.auth, requested_ver),
        ),
    )
    .await
    .map_err(|_| anyhow::anyhow!("hello send timed out"))??;
    tokio::time::timeout(
        IO_IDLE_TIMEOUT,
        write_message(
            &mut control,
            &Message::Offer {
                entries: entries.clone(),
                block_size,
            },
        ),
    )
    .await
    .map_err(|_| anyhow::anyhow!("offer send timed out"))??;

    let offer_deadline = tokio::time::Instant::now() + OFFER_ACCEPT_TIMEOUT;
    let mut paired_received = false;
    let (token, have_blocks, use_v4) = loop {
        tokio::select! {
            biased;
            _ = wait_ctrl_cancel(&opts.control) => bail!("cancelled"),
            res = tokio::time::timeout_at(
                offer_deadline,
                read_message_limited(&mut control, MAX_SMALL_CONTROL),
            ) => {
                let msg = res.map_err(|_| anyhow::anyhow!("offer response timed out"))??;
                match msg {
                    Message::Paired {
                        device_id,
                        name,
                        auth,
                    } => {
                        if hello.auth.is_some() || paired_received {
                            bail!("unexpected Paired message");
                        }
                        if device_id != hex::encode(pinned_fp) {
                            bail!("paired device id mismatch");
                        }
                        paired_received = true;
                        if let Some(cb) = &opts.on_paired {
                            cb(PairedInfo {
                                device_id,
                                name,
                                auth,
                            });
                        }
                        continue;
                    }
                    Message::Accept {
                        accept: true,
                        token,
                    } => break (token, Vec::new(), false),
                    Message::AcceptV4 {
                        accept: true,
                        token,
                        have_blocks,
                    } => break (token, have_blocks, !opts.force_v3),
                    Message::Accept { accept: false, .. } | Message::AcceptV4 { accept: false, .. } => {
                        return Ok(SendOutcome::Rejected)
                    }
                    Message::Done { ok: false, message } => {
                        bail!("{}", message.unwrap_or_else(|| "rejected".into()))
                    }
                    other => bail!("expected Accept, got {other:?}"),
                }
            }
        }
    };

    let layout = Arc::new(BlockLayout::new(entries.clone(), block_size)?);
    let total_blocks = layout.total_blocks();
    let hashes = HashTable::new();
    let sent_bytes = Arc::new(AtomicU64::new(0));
    let sources = Arc::new(sources);
    let use_lz4 = use_v4 && !opts.disable_compression;

    // Partition blocks into already-verified (resume skip) vs needing transmission.
    let mut needed: Vec<u32> = Vec::with_capacity(total_blocks as usize);
    let mut remaining_bytes: u64 = 0;
    let mut already_verified_bytes: u64 = 0;
    for idx in 0..total_blocks {
        let Some((_, _, len)) = layout.block_location(idx) else {
            continue;
        };
        if use_v4 && bitset_has(&have_blocks, idx) {
            // Re-hash locally off-executor so Complete carries 100% verified hashes.
            let (file_index, offset, len_u32) = layout.block_location(idx).unwrap();
            let src = sources
                .get(file_index)
                .cloned()
                .flatten()
                .ok_or_else(|| anyhow::anyhow!("missing source for file {file_index}"))?;
            let hash = tokio::task::spawn_blocking(move || -> std::io::Result<[u8; 32]> {
                let mut buf = vec![0u8; len_u32 as usize];
                read_fully_into(src.as_ref(), offset, &mut buf)?;
                Ok(*blake3::hash(&buf).as_bytes())
            })
            .await??;
            hashes.insert(idx, hash);
            already_verified_bytes += len as u64;
        } else {
            needed.push(idx);
            remaining_bytes += len as u64;
        }
    }
    if already_verified_bytes > 0 {
        sent_bytes.fetch_add(already_verified_bytes, Ordering::Relaxed);
        if let Some(p) = &progress {
            p(already_verified_bytes);
        }
    }

    let pool = SlabPool::new(
        DATA_HEADER_LEN + block_size as usize,
        if use_v4 && remaining_bytes <= INLINE_MAX_BYTES {
            2
        } else {
            (opts.streams.max(1) * 2).clamp(4, 48)
        },
    );

    if use_v4 && remaining_bytes <= INLINE_MAX_BYTES && !needed.is_empty() {
        // Hyper-Drop v4 inline fast-path: zero extra TCP/TLS sockets!
        let mut lz4_scratch = Vec::new();
        for idx in needed {
            check_cancelled(&opts.control)?;
            let (file_index, offset, len) = layout
                .block_location(idx)
                .ok_or_else(|| anyhow::anyhow!("bad block {idx}"))?;
            let rel_path = layout.entries()[file_index].rel_path.clone();
            let src = sources
                .get(file_index)
                .cloned()
                .flatten()
                .ok_or_else(|| anyhow::anyhow!("missing source for file {file_index}"))?;
            let pool_c = pool.clone();
            let mut scratch = std::mem::take(&mut lz4_scratch);
            let (slab, frame_len, hash, scratch_back) =
                tokio::task::spawn_blocking(move || -> Result<_> {
                    let (slab, frame_len, hash) = prepare_block_frame(
                        src.as_ref(),
                        &rel_path,
                        idx,
                        offset,
                        len,
                        use_lz4,
                        &pool_c,
                        &mut scratch,
                    )?;
                    Ok((slab, frame_len, hash, scratch))
                })
                .await??;
            lz4_scratch = scratch_back;
            let wr = tokio::select! {
                biased;
                _ = wait_ctrl_cancel(&opts.control) => Err(anyhow::anyhow!("cancelled")),
                res = tokio::time::timeout(
                    IO_IDLE_TIMEOUT,
                    control.write_all(&slab[..frame_len]),
                ) => match res {
                    Ok(r) => r.map_err(Into::into),
                    Err(_) => Err(anyhow::anyhow!("inline write timed out")),
                },
            };
            pool.put(slab);
            wr?;
            hashes.insert(idx, hash);
            let total = sent_bytes.fetch_add(len as u64, Ordering::Relaxed) + len as u64;
            if let Some(p) = &progress {
                p(total);
            }
        }
        tokio::select! {
            biased;
            _ = wait_ctrl_cancel(&opts.control) => bail!("cancelled"),
            res = tokio::time::timeout(IO_IDLE_TIMEOUT, control.flush()) => {
                res.map_err(|_| anyhow::anyhow!("inline flush timed out"))??;
            }
        }
    } else if !needed.is_empty() {
        let streams = effective_streams(opts.streams, remaining_bytes, needed.len() as u32);
        let needed = Arc::new(needed);
        let next = Arc::new(AtomicU32::new(0));
        let total_needed = needed.len() as u32;
        let mut workers: JoinSet<Result<()>> = JoinSet::new();
        for _ in 0..streams {
            let (needed, next, sent_bytes, hashes, layout, sources, progress, pool, cfg, ctrl) = (
                needed.clone(),
                next.clone(),
                sent_bytes.clone(),
                hashes.clone(),
                layout.clone(),
                sources.clone(),
                progress.clone(),
                pool.clone(),
                client_cfg.clone(),
                opts.control.clone(),
            );
            workers.spawn(async move {
                let mut stream = tokio::select! {
                    biased;
                    _ = wait_ctrl_cancel(&ctrl) => bail!("cancelled"),
                    res = tls_client_with_cfg(addr, cfg) => res?,
                };
                let attach_msg = Message::Attach { token };
                tokio::select! {
                    biased;
                    _ = wait_ctrl_cancel(&ctrl) => bail!("cancelled"),
                    res = tokio::time::timeout(
                        IO_IDLE_TIMEOUT,
                        write_message(&mut stream, &attach_msg),
                    ) => {
                        res.map_err(|_| anyhow::anyhow!("attach send timed out"))??;
                    }
                }
                let mut lz4_scratch = Vec::new();
                loop {
                    check_cancelled(&ctrl)?;
                    let pos = next.fetch_add(1, Ordering::Relaxed);
                    if pos >= total_needed {
                        break;
                    }
                    let idx = needed[pos as usize];
                    let (file_index, offset, len) = layout
                        .block_location(idx)
                        .ok_or_else(|| anyhow::anyhow!("bad block {idx}"))?;
                    let rel_path = layout.entries()[file_index].rel_path.clone();
                    let src = sources
                        .get(file_index)
                        .cloned()
                        .flatten()
                        .ok_or_else(|| anyhow::anyhow!("missing source for file {file_index}"))?;
                    let pool_c = pool.clone();
                    let mut scratch = std::mem::take(&mut lz4_scratch);
                    let (slab, frame_len, hash, scratch_back) =
                        tokio::task::spawn_blocking(move || -> Result<_> {
                            let (slab, frame_len, hash) = prepare_block_frame(
                                src.as_ref(),
                                &rel_path,
                                idx,
                                offset,
                                len,
                                use_lz4,
                                &pool_c,
                                &mut scratch,
                            )?;
                            Ok((slab, frame_len, hash, scratch))
                        })
                        .await??;
                    lz4_scratch = scratch_back;
                    let write_res = tokio::select! {
                        biased;
                        _ = wait_ctrl_cancel(&ctrl) => Err(anyhow::anyhow!("cancelled")),
                        res = tokio::time::timeout(
                            IO_IDLE_TIMEOUT,
                            stream.write_all(&slab[..frame_len]),
                        ) => match res {
                            Ok(r) => r.map_err(Into::into),
                            Err(_) => Err(anyhow::anyhow!("data write timed out")),
                        },
                    };
                    pool.put(slab);
                    write_res?;
                    hashes.insert(idx, hash);
                    let total = sent_bytes.fetch_add(len as u64, Ordering::Relaxed) + len as u64;
                    if let Some(p) = &progress {
                        p(total);
                    }
                }
                let drain = async {
                    let _ = stream.flush().await;
                    let _ = stream.shutdown().await;
                    // Drain until peer closes so dropping the socket can't RST unread tickets.
                    let mut sink_buf = [0u8; 1024];
                    loop {
                        match stream.read(&mut sink_buf).await {
                            Ok(0) | Err(_) => break,
                            Ok(_) => continue,
                        }
                    }
                };
                tokio::select! {
                    biased;
                    _ = wait_ctrl_cancel(&ctrl) => {}
                    _ = tokio::time::timeout(DRAIN_TIMEOUT, drain) => {}
                }
                Ok::<(), anyhow::Error>(())
            });
        }
        let mut worker_err: Option<anyhow::Error> = None;
        while let Some(res) = workers.join_next().await {
            match res {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    worker_err = Some(e);
                    workers.abort_all();
                    break;
                }
                Err(e) => {
                    worker_err = Some(e.into());
                    workers.abort_all();
                    break;
                }
            }
        }
        if let Some(e) = worker_err {
            return Err(e);
        }
    }

    let block_hashes = hashes.into_dense(total_blocks as usize)?;

    tokio::time::timeout(
        IO_IDLE_TIMEOUT,
        write_message(&mut control, &Message::Complete { block_hashes }),
    )
    .await
    .map_err(|_| anyhow::anyhow!("complete send timed out"))??;
    let done_msg = tokio::select! {
        biased;
        _ = wait_ctrl_cancel(&opts.control) => bail!("cancelled"),
        res = tokio::time::timeout(
            DONE_TIMEOUT,
            read_message_limited(&mut control, MAX_SMALL_CONTROL),
        ) => res.map_err(|_| anyhow::anyhow!("done read timed out"))??,
    };
    match done_msg {
        Message::Done { ok: true, .. } => Ok(SendOutcome::Sent {
            bytes: sent_bytes.load(Ordering::SeqCst),
        }),
        Message::Done { ok: false, message } => {
            bail!("receiver rejected: {}", message.unwrap_or_default())
        }
        other => bail!("expected Done, got {other:?}"),
    }
}

// ---------------- receiver (data phase, after Hello auth + Offer approval) ----------------

fn rel_pathbuf(rel: &str) -> PathBuf {
    let mut p = PathBuf::new();
    for c in rel.split('/').filter(|c| !c.is_empty()) {
        p.push(c);
    }
    p
}

struct PendingWrite {
    idx: u32,
    file_index: usize,
    sink: Arc<dyn BlockSink>,
    offset: u64,
    len: usize,
    buf: Vec<u8>,
}

const BLOCK_EMPTY: u8 = 0;
const BLOCK_CLAIMED: u8 = 1;
const BLOCK_DONE: u8 = 2;

/// Manages eager sinks (<= 64 files) or lazy rolling-window sinks (> 64 files)
/// that close each file descriptor immediately after its final block lands.
struct SinkManager {
    lazy: bool,
    discard: bool,
    file_id_base: u64,
    target: Option<Arc<dyn crate::target::ReceiveTarget>>,
    entries: Vec<Entry>,
    sanitized: Vec<String>,
    slots: Mutex<Vec<Option<Arc<dyn BlockSink>>>>,
    open_stripes: [tokio::sync::Mutex<()>; OPEN_STRIPES],
    opened_flags: Vec<AtomicBool>,
    remaining_blocks: Vec<AtomicU32>,
    opened: Mutex<Vec<u64>>,
}

impl SinkManager {
    async fn get_or_open(&self, file_index: usize) -> Result<Arc<dyn BlockSink>> {
        {
            let guard = self.slots.lock().unwrap();
            if let Some(Some(s)) = guard.get(file_index) {
                return Ok(s.clone());
            }
        }
        if !self.lazy {
            bail!("no sink for file {file_index}");
        }
        if self.discard {
            return Ok(Arc::new(NullSink));
        }
        let _stripe = self.open_stripes[file_index & (OPEN_STRIPES - 1)]
            .lock()
            .await;
        {
            let guard = self.slots.lock().unwrap();
            if let Some(Some(s)) = guard.get(file_index) {
                return Ok(s.clone());
            }
        }
        if self
            .opened_flags
            .get(file_index)
            .is_some_and(|f| f.load(Ordering::Acquire))
        {
            bail!("sink for file {file_index} already closed");
        }
        let t = self
            .target
            .clone()
            .ok_or_else(|| anyhow::anyhow!("missing receive target"))?;
        let size = self.entries[file_index].size;
        let rel = self.sanitized[file_index].clone();
        let file_id = self.file_id_base | (file_index as u64);
        let sink = tokio::task::spawn_blocking(move || -> Result<Arc<dyn BlockSink>> {
            let sink = t
                .open(file_id, &rel, size)
                .map_err(|err| anyhow::anyhow!("open {rel}: {err}"))?;
            if let Err(e) = sink.set_len(size) {
                drop(sink);
                t.abort(file_id);
                return Err(e.into());
            }
            Ok(sink)
        })
        .await??;
        self.opened_flags[file_index].store(true, Ordering::Release);
        self.opened.lock().unwrap().push(file_id);
        let mut guard = self.slots.lock().unwrap();
        guard[file_index] = Some(sink.clone());
        Ok(sink)
    }

    /// Release the cached `Arc<dyn BlockSink>` once all blocks for `file_index`
    /// have been written, immediately closing its OS file descriptor.
    fn finish_block(&self, file_index: usize) {
        if !self.lazy {
            return;
        }
        if let Some(rem) = self.remaining_blocks.get(file_index) {
            if rem.fetch_sub(1, Ordering::AcqRel) == 1 {
                self.slots.lock().unwrap()[file_index] = None;
            }
        }
    }

    fn take_opened(&self) -> Vec<u64> {
        self.opened.lock().unwrap().clone()
    }
}

struct IngestCtx {
    layout: Arc<BlockLayout>,
    sinks: Arc<SinkManager>,
    block_state: Arc<Vec<AtomicU8>>,
    filled_blocks: Arc<AtomicU32>,
    total_blocks: u32,
    hashes: Arc<HashTable>,
    pool: Arc<SlabPool>,
    received: Arc<AtomicU64>,
    progress: Option<ProgressFn>,
    reorder_tx: Option<mpsc::Sender<PendingWrite>>,
    control: Option<Arc<TransferControl>>,
    started_at: Instant,
    last_activity_ms: Arc<AtomicU64>,
}

impl IngestCtx {
    #[inline]
    fn touch_activity(&self) {
        self.last_activity_ms
            .store(self.started_at.elapsed().as_millis() as u64, Ordering::Relaxed);
    }
}

async fn ingest_data_frame<S>(
    tag: u8,
    stream: &mut S,
    ctx: &IngestCtx,
) -> Result<()>
where
    S: AsyncRead + Unpin,
{
    let compressed = match tag {
        TAG_DATA => false,
        TAG_DATA_LZ4 => true,
        other => bail!("expected data tag, got {other:#x}"),
    };
    let mut hdr = [0u8; 8];
    tokio::select! {
        biased;
        _ = wait_ctrl_cancel(&ctx.control) => bail!("cancelled"),
        res = tokio::time::timeout(IO_IDLE_TIMEOUT, stream.read_exact(&mut hdr)) => {
            res.map_err(|_| anyhow::anyhow!("data header read timed out"))??;
        }
    }
    ctx.touch_activity();
    let block_idx = u32::from_be_bytes(hdr[0..4].try_into().unwrap());
    let wire_len = u32::from_be_bytes(hdr[4..8].try_into().unwrap());
    if wire_len > MAX_BLOCK {
        bail!("data block too large: {wire_len}");
    }
    let (file_index, offset, expected_len) = ctx
        .layout
        .block_location(block_idx)
        .ok_or_else(|| anyhow::anyhow!("block_idx {block_idx} out of range"))?;
    if !compressed && wire_len != expected_len {
        bail!("block {block_idx} len {wire_len} != expected {expected_len}");
    }
    if ctx.block_state[block_idx as usize]
        .compare_exchange(BLOCK_EMPTY, BLOCK_CLAIMED, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        bail!("duplicate block {block_idx}");
    }

    let mut payload = ctx.pool.take(wire_len as usize);
    let read_res = tokio::select! {
        biased;
        _ = wait_ctrl_cancel(&ctx.control) => Err(anyhow::anyhow!("cancelled")),
        res = tokio::time::timeout(
            IO_IDLE_TIMEOUT,
            stream.read_exact(&mut payload[..wire_len as usize]),
        ) => match res {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(e)) => Err(e.into()),
            Err(_) => Err(anyhow::anyhow!("data payload read timed out")),
        },
    };
    if let Err(e) = read_res {
        ctx.pool.put(payload);
        return Err(e);
    }
    ctx.touch_activity();

    let sink = ctx.sinks.get_or_open(file_index).await?;
    let expected_usize = expected_len as usize;
    let wire_usize = wire_len as usize;

    if let Some(tx) = &ctx.reorder_tx {
        let pool_c = ctx.pool.clone();
        let (raw_buf, hash) = tokio::task::spawn_blocking(move || -> Result<(Vec<u8>, [u8; 32])> {
            let buf = if compressed {
                let mut raw = pool_c.take(expected_usize);
                let dec = lz4::decompress_block_into(
                    &payload[..wire_usize],
                    expected_usize,
                    &mut raw[..expected_usize],
                );
                pool_c.put(payload);
                if let Err(e) = dec {
                    pool_c.put(raw);
                    return Err(e);
                }
                raw
            } else {
                payload
            };
            let h: [u8; 32] = *blake3::hash(&buf[..expected_usize]).as_bytes();
            Ok((buf, h))
        })
        .await??;
        tx.send(PendingWrite {
            idx: block_idx,
            file_index,
            sink,
            offset,
            len: expected_usize,
            buf: raw_buf,
        })
        .await
        .map_err(|_| anyhow::anyhow!("reorder writer exited early"))?;
        ctx.hashes.insert(block_idx, hash);
    } else {
        let pool_c = ctx.pool.clone();
        let sinks_c = ctx.sinks.clone();
        let hash = tokio::task::spawn_blocking(move || -> Result<[u8; 32]> {
            let buf = if compressed {
                let mut raw = pool_c.take(expected_usize);
                let dec = lz4::decompress_block_into(
                    &payload[..wire_usize],
                    expected_usize,
                    &mut raw[..expected_usize],
                );
                pool_c.put(payload);
                if let Err(e) = dec {
                    pool_c.put(raw);
                    return Err(e);
                }
                raw
            } else {
                payload
            };
            let h: [u8; 32] = *blake3::hash(&buf[..expected_usize]).as_bytes();
            let res = sink.write_at(offset, &buf[..expected_usize]);
            pool_c.put(buf);
            sinks_c.finish_block(file_index);
            res?;
            Ok(h)
        })
        .await??;
        ctx.hashes.insert(block_idx, hash);
    }

    ctx.block_state[block_idx as usize].store(BLOCK_DONE, Ordering::Release);
    ctx.filled_blocks.fetch_add(1, Ordering::Release);
    let total = ctx.received.fetch_add(expected_len as u64, Ordering::Relaxed) + expected_len as u64;
    if let Some(p) = &ctx.progress {
        p(total);
    }
    Ok(())
}

async fn data_reader_task<S>(mut stream: S, ctx: Arc<IngestCtx>) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    loop {
        check_cancelled(&ctx.control)?;
        let mut tag = [0u8; 1];
        let n = tokio::select! {
            biased;
            _ = wait_ctrl_cancel(&ctx.control) => bail!("cancelled"),
            res = tokio::time::timeout(IO_IDLE_TIMEOUT, stream.read(&mut tag)) => match res {
                Ok(Ok(n)) => n,
                Ok(Err(_)) | Err(_) if ctx.filled_blocks.load(Ordering::Acquire) == ctx.total_blocks => {
                    return Ok(())
                }
                Ok(Err(e)) => return Err(e.into()),
                Err(_) => bail!("data stream timed out"),
            },
        };
        if n == 0 {
            return Ok(());
        }
        ctx.touch_activity();
        ingest_data_frame(tag[0], &mut stream, &ctx).await?;
    }
}

/// Runs the data phase of an approved transfer (supports both v3 and v4).
pub struct DataPhaseOpts {
    pub dest_root: PathBuf,
    pub discard: bool,
    pub progress: Option<ProgressFn>,
    pub on_accepted: Option<Arc<dyn Fn() + Send + Sync>>,
    pub target: Option<Arc<dyn crate::target::ReceiveTarget>>,
    pub protocol_version: u16,
    pub control: Option<Arc<TransferControl>>,
    pub resume_key: Option<String>,
    pub resume_min_bytes: u64,
    pub file_id_base: u64,
}

fn abort_opened(target: &Option<Arc<dyn crate::target::ReceiveTarget>>, opened: &[u64]) {
    if let Some(t) = target {
        for file_id in opened {
            t.abort(*file_id);
        }
    }
}

pub async fn receive_data_phase<S>(
    control: S,
    entries: &[Entry],
    sanitized: &[String],
    block_size: u32,
    token: [u8; 16],
    mut attach_rx: mpsc::Receiver<ServerStream>,
    opts: DataPhaseOpts,
) -> Result<u64>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let dest_root = &opts.dest_root;
    let discard = opts.discard;
    let proto_ver = if opts.protocol_version == 0 {
        PROTOCOL_VERSION
    } else {
        opts.protocol_version
    };
    let use_v4 = proto_ver >= PROTOCOL_VERSION;
    let layout = Arc::new(BlockLayout::new(entries.to_vec(), block_size)?);
    let total_blocks = layout.total_blocks();
    let lazy = entries.len() > LAZY_OPEN_THRESHOLD;

    let mut control = control;
    let using_dir_target = opts.target.is_none();
    let total_bytes: u64 = entries
        .iter()
        .filter(|e| !e.is_dir)
        .map(|e| e.size)
        .sum();
    let resume_session: Option<Arc<crate::resume::ResumeSession>> =
        if !discard && using_dir_target && use_v4 && total_bytes >= opts.resume_min_bytes {
            opts.resume_key.as_ref().map(|key| {
                Arc::new(crate::resume::ResumeSession::new(
                    dest_root.clone(),
                    key,
                    entries.to_vec(),
                    block_size,
                    total_blocks,
                ))
            })
        } else {
            None
        };
    let effective_file_id_base = if resume_session.is_some() {
        0
    } else {
        opts.file_id_base
    };
    let target: Option<Arc<dyn crate::target::ReceiveTarget>> = if discard {
        None
    } else if let Some(rs) = &resume_session {
        Some(rs.clone())
    } else {
        Some(
            opts.target
                .clone()
                .unwrap_or_else(|| Arc::new(crate::target::DirTarget::new(dest_root.clone()))),
        )
    };

    let block_state: Arc<Vec<AtomicU8>> = Arc::new(
        (0..total_blocks as usize)
            .map(|_| AtomicU8::new(BLOCK_EMPTY))
            .collect(),
    );
    let filled_blocks = Arc::new(AtomicU32::new(0));
    let hashes = HashTable::new();
    let received = Arc::new(AtomicU64::new(0));
    let mut eager_opened: Vec<u64> = Vec::new();
    let mut eager_sinks: Vec<Option<Arc<dyn BlockSink>>> = Vec::with_capacity(entries.len());

    let mut remaining_blocks = Vec::with_capacity(entries.len());
    for e in entries {
        let count = if e.is_dir {
            0
        } else {
            e.size.div_ceil(block_size as u64) as u32
        };
        remaining_blocks.push(AtomicU32::new(count));
    }

    let (have_blocks, verified_bytes) = if let Some(rs) = &resume_session {
        let (mask, verified_hashes, vbytes) = rs.prepare(&layout);
        if !verified_hashes.is_empty() {
            let mut verified_files = vec![false; entries.len()];
            for (idx, h) in verified_hashes {
                block_state[idx as usize].store(BLOCK_DONE, Ordering::Release);
                filled_blocks.fetch_add(1, Ordering::Release);
                hashes.insert(idx, h);
                if let Some((fi, _, _)) = layout.block_location(idx) {
                    verified_files[fi] = true;
                    let cur = remaining_blocks[fi].load(Ordering::Relaxed);
                    if cur > 0 {
                        remaining_blocks[fi].store(cur - 1, Ordering::Relaxed);
                    }
                }
            }
            received.store(vbytes, Ordering::SeqCst);
            for (fi, has_any) in verified_files.into_iter().enumerate() {
                if has_any {
                    rs.register_existing(fi as u64, &sanitized[fi]);
                    eager_opened.push(fi as u64);
                }
            }
        }
        (mask, vbytes)
    } else {
        (Vec::new(), 0)
    };

    let prepare = (|| -> Result<()> {
        if !discard && using_dir_target {
            std::fs::create_dir_all(dest_root)?;
        }
        for (idx, (e, rel)) in entries.iter().zip(sanitized).enumerate() {
            if e.is_dir {
                if !discard && using_dir_target {
                    std::fs::create_dir_all(dest_root.join(rel_pathbuf(rel)))?;
                }
                eager_sinks.push(None);
            } else if discard {
                eager_sinks.push(Some(Arc::new(NullSink)));
            } else if lazy && e.size > 0 {
                // Opened lazily on first arriving block (rolling fd window).
                eager_sinks.push(None);
            } else if resume_session.is_some() && remaining_blocks[idx].load(Ordering::Relaxed) == 0 && e.size > 0 {
                // All blocks already verified from disk during resume prepare.
                eager_sinks.push(None);
            } else {
                let t = target.as_ref().expect("target present when not discarding");
                let file_id = effective_file_id_base | (idx as u64);
                let sink = t
                    .open(file_id, rel, e.size)
                    .map_err(|err| anyhow::anyhow!("open {rel}: {err}"))?;
                if !eager_opened.contains(&file_id) {
                    eager_opened.push(file_id);
                }
                sink.set_len(e.size)?;
                // For empty files in a lazy batch, release the fd immediately.
                if lazy {
                    eager_sinks.push(None);
                } else {
                    eager_sinks.push(Some(sink));
                }
            }
        }
        Ok(())
    })();

    if let Err(e) = prepare {
        drop(eager_sinks);
        if let Some(rs) = &resume_session {
            if verified_bytes == 0 {
                rs.wipe();
            }
        } else {
            abort_opened(&target, &eager_opened);
        }
        let _ = write_message(
            &mut control,
            &Message::Done {
                ok: false,
                message: Some(format!("prepare failed: {e:#}")),
            },
        )
        .await;
        return Err(e);
    }

    let accept_msg = if use_v4 {
        Message::AcceptV4 {
            accept: true,
            token,
            have_blocks,
        }
    } else {
        Message::Accept {
            accept: true,
            token,
        }
    };
    if let Err(e) = write_message(&mut control, &accept_msg).await {
        drop(eager_sinks);
        if let Some(rs) = &resume_session {
            if verified_bytes == 0 {
                rs.wipe();
            }
        } else {
            abort_opened(&target, &eager_opened);
        }
        return Err(e);
    }
    if let Some(cb) = &opts.on_accepted {
        cb();
    }
    if verified_bytes > 0 {
        if let Some(p) = &opts.progress {
            p(verified_bytes);
        }
    }

    let opened_flags: Vec<AtomicBool> = (0..entries.len())
        .map(|i| AtomicBool::new(eager_opened.contains(&(effective_file_id_base | (i as u64)))))
        .collect();
    let sink_mgr = Arc::new(SinkManager {
        lazy,
        discard,
        file_id_base: effective_file_id_base,
        target: target.clone(),
        entries: entries.to_vec(),
        sanitized: sanitized.to_vec(),
        slots: Mutex::new(eager_sinks),
        open_stripes: std::array::from_fn(|_| tokio::sync::Mutex::new(())),
        opened_flags,
        remaining_blocks,
        opened: Mutex::new(eager_opened),
    });

    let pool = SlabPool::new(block_size as usize, 48);

    // On Unix/Android real-file receives, serialize writes in ascending block order
    // through a bounded reorder window to avoid 24-thread MediaStore FUSE contention.
    let (reorder_tx, reorder_handle): (
        Option<mpsc::Sender<PendingWrite>>,
        Option<tokio::task::JoinHandle<Result<()>>>,
    ) = if cfg!(unix) && !discard && total_blocks > 0 {
        let (tx, mut rx) = mpsc::channel::<PendingWrite>(24);
        let pool_w = pool.clone();
        let sinks_w = sink_mgr.clone();
        let handle = tokio::task::spawn_blocking(move || -> Result<()> {
            let mut next_idx: u32 = 0;
            let mut pending: BTreeMap<u32, PendingWrite> = BTreeMap::new();
            while let Some(item) = rx.blocking_recv() {
                pending.insert(item.idx, item);
                while let Some(pw) = pending.remove(&next_idx) {
                    let res = pw.sink.write_at(pw.offset, &pw.buf[..pw.len]);
                    pool_w.put(pw.buf);
                    sinks_w.finish_block(pw.file_index);
                    res?;
                    next_idx += 1;
                }
                while pending.len() > 16 {
                    if let Some((_, pw)) = pending.pop_first() {
                        let res = pw.sink.write_at(pw.offset, &pw.buf[..pw.len]);
                        pool_w.put(pw.buf);
                        sinks_w.finish_block(pw.file_index);
                        res?;
                    }
                }
            }
            for (_, pw) in pending {
                let res = pw.sink.write_at(pw.offset, &pw.buf[..pw.len]);
                pool_w.put(pw.buf);
                sinks_w.finish_block(pw.file_index);
                res?;
            }
            Ok(())
        });
        (Some(tx), Some(handle))
    } else {
        (None, None)
    };

    let started_at = Instant::now();
    let last_activity_ms = Arc::new(AtomicU64::new(0));
    let ingest_ctx = Arc::new(IngestCtx {
        layout: layout.clone(),
        sinks: sink_mgr.clone(),
        block_state,
        filled_blocks: filled_blocks.clone(),
        total_blocks,
        hashes: hashes.clone(),
        pool,
        received: received.clone(),
        progress: opts.progress.clone(),
        reorder_tx: reorder_tx.clone(),
        control: opts.control.clone(),
        started_at,
        last_activity_ms: last_activity_ms.clone(),
    });

    let (mut rd, mut wr) = tokio::io::split(control);
    let (tx, mut rx) = oneshot::channel::<Result<Message>>();
    let ctrl_ctx = ingest_ctx.clone();
    let max_complete_len = ((total_blocks as u64)
        .saturating_mul(32)
        .saturating_add(4096))
    .min(MAX_CONTROL as u64) as u32;
    let ctrl_handle = tokio::spawn(async move {
        let res = async {
            loop {
                check_cancelled(&ctrl_ctx.control)?;
                let mut tag = [0u8; 1];
                tokio::select! {
                    biased;
                    _ = wait_ctrl_cancel(&ctrl_ctx.control) => bail!("cancelled"),
                    r = rd.read_exact(&mut tag) => { r?; }
                }
                match tag[0] {
                    TAG_CONTROL => {
                        let mut lenb = [0u8; 4];
                        tokio::time::timeout(IO_IDLE_TIMEOUT, rd.read_exact(&mut lenb))
                            .await
                            .map_err(|_| anyhow::anyhow!("control length read timed out"))??;
                        let len = u32::from_be_bytes(lenb);
                        if len > max_complete_len {
                            bail!("control frame too large: {len} > {max_complete_len}");
                        }
                        let mut buf = Vec::with_capacity((len as usize).min(64 * 1024));
                        let n = tokio::time::timeout(
                            IO_IDLE_TIMEOUT,
                            (&mut rd).take(len as u64).read_to_end(&mut buf),
                        )
                        .await
                        .map_err(|_| anyhow::anyhow!("control payload read timed out"))??;
                        if n != len as usize {
                            bail!("truncated control frame: {n} < {len}");
                        }
                        ctrl_ctx.touch_activity();
                        let msg: Message = postcard::from_bytes(&buf)?;
                        return Ok(msg);
                    }
                    t @ (TAG_DATA | TAG_DATA_LZ4) if use_v4 => {
                        ctrl_ctx.touch_activity();
                        ingest_data_frame(t, &mut rd, &ctrl_ctx).await?;
                    }
                    other => bail!("unexpected frame tag on control stream: {other:#x}"),
                }
            }
        }
        .await;
        let _ = tx.send(res);
    });

    let mut tasks: JoinSet<Result<()>> = JoinSet::new();
    let mut complete_hashes: Option<Vec<[u8; 32]>> = None;
    let mut loop_err: Option<String> = None;
    let mut attached_count: usize = 0;
    let mut idle_tick = tokio::time::interval(Duration::from_secs(5));
    idle_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            biased;
            _ = wait_ctrl_cancel(&opts.control) => {
                loop_err = Some("cancelled".into());
                tasks.abort_all();
                break;
            }
            msg = &mut rx => {
                match msg {
                    Ok(Ok(Message::Complete { block_hashes })) => {
                        complete_hashes = Some(block_hashes);
                    }
                    Ok(Ok(other)) => {
                        loop_err = Some(format!("expected Complete, got {other:?}"));
                        tasks.abort_all();
                    }
                    Ok(Err(e)) => {
                        loop_err = Some(format!("{e:#}"));
                        tasks.abort_all();
                    }
                    Err(_) => {
                        loop_err = Some("control connection closed".into());
                        tasks.abort_all();
                    }
                }
                break;
            }
            attached = attach_rx.recv() => {
                match attached {
                    Some(stream) => {
                        if attached_count < MAX_ATTACH_STREAMS {
                            attached_count += 1;
                            ingest_ctx.touch_activity();
                            tasks.spawn(data_reader_task(stream, ingest_ctx.clone()));
                        } else {
                            drop(stream);
                        }
                    }
                    None => {
                        loop_err = Some("data channel closed".into());
                        tasks.abort_all();
                        break;
                    }
                }
            }
            Some(res) = tasks.join_next(), if !tasks.is_empty() => {
                match res {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => {
                        loop_err = Some(format!("data stream failed: {e:#}"));
                        tasks.abort_all();
                        break;
                    }
                    Err(e) => {
                        loop_err = Some(format!("data task failed: {e}"));
                        tasks.abort_all();
                        break;
                    }
                }
            }
            _ = idle_tick.tick() => {
                let elapsed_ms = started_at.elapsed().as_millis() as u64;
                let last_ms = last_activity_ms.load(Ordering::Relaxed);
                if elapsed_ms.saturating_sub(last_ms) > IO_IDLE_TIMEOUT.as_millis() as u64 {
                    loop_err = Some("transfer timed out".into());
                    tasks.abort_all();
                    break;
                }
            }
        }
    }

    ctrl_handle.abort();
    let _ = ctrl_handle.await;

    if loop_err.is_some() {
        tasks.abort_all();
    }
    let drain_res = tokio::time::timeout(POST_COMPLETE_DRAIN, async {
        while let Some(res) = tasks.join_next().await {
            if loop_err.is_none() {
                match res {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => loop_err = Some(format!("data stream failed: {e:#}")),
                    Err(e) => loop_err = Some(format!("data task failed: {e}")),
                }
            }
        }
    })
    .await;
    if drain_res.is_err() {
        tasks.abort_all();
        while tasks.join_next().await.is_some() {}
        if loop_err.is_none() {
            loop_err = Some("data streams did not close after Complete".into());
        }
    }
    drop(reorder_tx);
    drop(ingest_ctx);
    let mut disk_write_err = false;
    if let Some(h) = reorder_handle {
        match h.await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                disk_write_err = true;
                if loop_err.is_none() {
                    loop_err = Some(format!("disk write failed: {e:#}"));
                }
            }
            Err(e) => {
                disk_write_err = true;
                if loop_err.is_none() {
                    loop_err = Some(format!("writer task failed: {e}"));
                }
            }
        }
    }

    let opened = sink_mgr.take_opened();
    // Release all sink file handles before aborting or committing (critical on Windows
    // so remove_file/rename cannot fail with ERROR_SHARING_VIOLATION).
    drop(sink_mgr);

    if let Some(msg) = loop_err {
        if let Some(rs) = &resume_session {
            let is_cancel = msg == "cancelled"
                || opts.control.as_ref().is_some_and(|c| c.is_cancelled());
            let filled = filled_blocks.load(Ordering::Acquire);
            if !is_cancel && !disk_write_err && filled >= 1 {
                let snap = hashes.snapshot();
                let mut mask = Vec::new();
                for (idx, _) in &snap {
                    crate::protocol::bitset_set(&mut mask, *idx);
                }
                let _ = rs.save_progress(&mask, &snap);
            } else {
                rs.wipe();
            }
        } else {
            // Always delete partial files on cancel or disconnect so disk space is never leaked.
            abort_opened(&target, &opened);
        }
        let _ = write_message(
            &mut wr,
            &Message::Done {
                ok: false,
                message: Some(msg.clone()),
            },
        )
        .await;
        bail!("{msg}");
    }

    let block_hashes = complete_hashes.unwrap_or_default();
    let valid = hashes.verify_against(total_blocks as usize, &block_hashes);
    if !valid {
        let msg = format!(
            "hash/coverage mismatch: complete={} blocks, total={total_blocks}",
            block_hashes.len()
        );
        // Hash/coverage mismatch ALWAYS aborts and wipes partials.
        if let Some(rs) = &resume_session {
            rs.wipe();
        } else {
            abort_opened(&target, &opened);
        }
        let _ = write_message(
            &mut wr,
            &Message::Done {
                ok: false,
                message: Some(msg.clone()),
            },
        )
        .await;
        bail!("{msg}");
    }

    if !discard {
        let t = target.as_ref().expect("target present when not discarding");
        for (i, file_id) in opened.iter().enumerate() {
            if let Err(e) = t.commit(*file_id) {
                let msg = format!("commit {file_id} failed: {e}");
                if let Some(rs) = &resume_session {
                    rs.wipe();
                } else {
                    abort_opened(&target, &opened[i..]);
                }
                let _ = write_message(
                    &mut wr,
                    &Message::Done {
                        ok: false,
                        message: Some(msg.clone()),
                    },
                )
                .await;
                bail!("{msg}");
            }
        }
        if let Some(rs) = &resume_session {
            rs.cleanup_dir();
        }
    }
    let bytes = received.load(Ordering::SeqCst);
    write_message(
        &mut wr,
        &Message::Done {
            ok: true,
            message: None,
        },
    )
    .await?;
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn tune_tcp_sets_nodelay_and_large_buffers() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let client = TcpStream::connect(addr).await.unwrap();
        let (accepted, _) = listener.accept().await.unwrap();
        tune_tcp(&client);
        tune_tcp(&accepted);
        for stream in [&client, &accepted] {
            assert!(stream.nodelay().unwrap(), "TCP_NODELAY off");
            let sock = socket2::SockRef::from(stream);
            let send = sock.send_buffer_size().unwrap();
            let recv = sock.recv_buffer_size().unwrap();
            println!(
                "getsockopt send_buffer={send} recv_buffer={recv} (requested {})",
                SOCKET_BUFFER_BYTES
            );
            assert!(send >= 1 << 20, "send buffer {send} < 1 MiB");
            assert!(recv >= 1 << 20, "recv buffer {recv} < 1 MiB");
        }
    }

    #[test]
    fn effective_streams_scales_with_payload() {
        assert_eq!(effective_streams(24, 0, 0), 0);
        assert_eq!(effective_streams(24, 512 * 1024, 1), 1);
        assert_eq!(effective_streams(24, 2 * 1024 * 1024, 2), 1);
        assert_eq!(effective_streams(24, 10 * 1024 * 1024, 10), 4);
        assert_eq!(effective_streams(24, 32 * 1024 * 1024, 32), 12);
        assert_eq!(effective_streams(24, 128 * 1024 * 1024, 128), 24);
        assert_eq!(effective_streams(4, 128 * 1024 * 1024, 128), 4);
    }
}
