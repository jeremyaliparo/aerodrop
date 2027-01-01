use crate::io::{BlockSink, BlockSource, NullSink};
use crate::protocol::{
    read_message, write_data_block, write_message, BlockLayout, Entry, Message, PROTOCOL_VERSION,
    TAG_DATA,
};
use anyhow::{bail, Result};
use ring::rand::SecureRandom as _;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinSet;

pub const BLOCK_SIZE: usize = 1024 * 1024;
pub const DEFAULT_BLOCK_SIZE: u32 = 1024 * 1024;
/// Default parallel data streams. On shared 5 GHz Wi-Fi each stream caps at
/// ~5–9 MB/s, so aggregate scales with K: measured PC→phone K=4 23 MB/s →
/// K=24 60–65 MB/s, phone→PC K=4 32 MB/s → K=24 58 MB/s (plateau 16–24,
/// K=32 no further gain).
pub const DEFAULT_STREAMS: usize = 24;
pub type ProgressFn = Arc<dyn Fn(u64) + Send + Sync>;
pub type ServerStream = tokio_rustls::server::TlsStream<TcpStream>;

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
        Message::Hello {
            version: PROTOCOL_VERSION,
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

// ---------------- sender ----------------

pub(crate) const SOCKET_BUFFER_BYTES: usize = 4 << 20;

/// Best-effort TCP tuning: TCP_NODELAY + 4 MiB send/recv buffers.
/// Default OS buffers (~64 KB) cap throughput at roughly
/// `buffers / RTT` per stream (the 32–36 MB/s complaint on a 2402 Mbps link).
pub(crate) fn tune_tcp(tcp: &tokio::net::TcpStream) {
    let _ = tcp.set_nodelay(true);
    let s = socket2::SockRef::from(tcp);
    let _ = s.set_send_buffer_size(SOCKET_BUFFER_BYTES);
    let _ = s.set_recv_buffer_size(SOCKET_BUFFER_BYTES);
}

pub(crate) async fn tls_client(
    addr: SocketAddr,
    pinned_fp: [u8; 32],
) -> Result<tokio_rustls::client::TlsStream<TcpStream>> {
    let tcp = TcpStream::connect(addr).await?;
    tune_tcp(&tcp);
    let cfg = crate::tls::client_config(pinned_fp)?;
    let connector = tokio_rustls::TlsConnector::from(cfg);
    let server_name = rustls::pki_types::ServerName::try_from("aerodrop".to_string())?;
    Ok(connector.connect(server_name, tcp).await?)
}

/// Pair with a server using its current pair token.
pub async fn pair(
    addr: SocketAddr,
    pinned_fp: [u8; 32],
    pair_token: [u8; 32],
    hello: &HelloParams,
) -> Result<PairedInfo> {
    let mut control = tls_client(addr, pinned_fp).await?;
    write_message(&mut control, &hello.message(Some(pair_token))).await?;
    match read_message(&mut control).await? {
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

fn read_fully(src: Arc<dyn BlockSource>, offset: u64, len: u32) -> std::io::Result<Vec<u8>> {
    let mut buf = vec![0u8; len as usize];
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
    Ok(buf)
}

#[derive(Default)]
pub struct SendOpts {
    pub progress: Option<ProgressFn>,
    pub streams: usize,
    pub block_size: u32,
}

pub async fn connect_and_send(
    addr: SocketAddr,
    pinned_fp: [u8; 32],
    hello: &HelloParams,
    entries: Vec<Entry>,
    sources: Vec<Option<Arc<dyn BlockSource>>>,
    opts: SendOpts,
) -> Result<SendOutcome> {
    let streams = opts.streams.max(1);
    let block_size = opts.block_size;
    let progress = opts.progress;
    let mut control = tls_client(addr, pinned_fp).await?;
    write_message(&mut control, &hello.message(hello.auth)).await?;
    write_message(
        &mut control,
        &Message::Offer {
            entries: entries.clone(),
            block_size,
        },
    )
    .await?;

    let token = match read_message(&mut control).await? {
        Message::Accept {
            accept: true,
            token,
        } => token,
        Message::Accept { accept: false, .. } => return Ok(SendOutcome::Rejected),
        Message::Done { ok: false, message } => {
            bail!("{}", message.unwrap_or_else(|| "rejected".into()))
        }
        other => bail!("expected Accept, got {other:?}"),
    };

    let layout = Arc::new(BlockLayout::new(entries.clone(), block_size)?);
    let total_blocks = layout.total_blocks();
    let next = Arc::new(AtomicU32::new(0));
    let sent_bytes = Arc::new(AtomicU64::new(0));
    let hashes: Arc<Mutex<Vec<Option<[u8; 32]>>>> =
        Arc::new(Mutex::new(vec![None; total_blocks as usize]));
    let sources = Arc::new(sources);

    let mut workers = Vec::new();
    for _ in 0..streams {
        let (next, sent_bytes, hashes, layout, sources, progress) = (
            next.clone(),
            sent_bytes.clone(),
            hashes.clone(),
            layout.clone(),
            sources.clone(),
            progress.clone(),
        );
        workers.push(tokio::spawn(async move {
            let mut stream = tls_client(addr, pinned_fp).await?;
            write_message(&mut stream, &Message::Attach { token }).await?;
            loop {
                let idx = next.fetch_add(1, Ordering::SeqCst);
                if idx >= total_blocks {
                    break;
                }
                let (file_index, offset, len) = layout
                    .block_location(idx)
                    .ok_or_else(|| anyhow::anyhow!("bad block {idx}"))?;
                let src = sources
                    .get(file_index)
                    .cloned()
                    .flatten()
                    .ok_or_else(|| anyhow::anyhow!("missing source for file {file_index}"))?;
                let payload =
                    tokio::task::spawn_blocking(move || read_fully(src, offset, len)).await??;
                let hash: [u8; 32] = *blake3::hash(&payload).as_bytes();
                write_data_block(&mut stream, idx, &payload).await?;
                let total = sent_bytes.fetch_add(len as u64, Ordering::SeqCst) + len as u64;
                if let Some(p) = &progress {
                    p(total);
                }
                hashes.lock().unwrap()[idx as usize] = Some(hash);
            }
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
            Ok::<(), anyhow::Error>(())
        }));
    }
    let mut worker_err: Option<anyhow::Error> = None;
    for w in workers {
        match w.await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                if worker_err.is_none() {
                    worker_err = Some(e);
                }
            }
            Err(e) => {
                if worker_err.is_none() {
                    worker_err = Some(e.into());
                }
            }
        }
    }
    if let Some(e) = worker_err {
        return Err(e);
    }

    let block_hashes: Vec<[u8; 32]> = {
        let guard = hashes.lock().unwrap();
        let mut v = Vec::with_capacity(total_blocks as usize);
        for (i, h) in guard.iter().enumerate() {
            match h {
                Some(h) => v.push(*h),
                None => bail!("missing hash for block {i}"),
            }
        }
        v
    };

    write_message(&mut control, &Message::Complete { block_hashes }).await?;
    match read_message(&mut control).await? {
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

async fn data_reader_task<S>(
    mut stream: S,
    layout: Arc<BlockLayout>,
    sinks: Arc<Vec<Option<Arc<dyn BlockSink>>>>,
    hashes: Arc<Mutex<Vec<Option<[u8; 32]>>>>,
    received: Arc<AtomicU64>,
    progress: Option<ProgressFn>,
) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    loop {
        let mut tag = [0u8; 1];
        let n = match stream.read(&mut tag).await {
            Ok(n) => n,
            // Peer dropped with unread TLS tickets can RST after the last block;
            // if every slot is already filled, that is a clean end for this stream.
            Err(_) if hashes.lock().unwrap().iter().all(|h| h.is_some()) => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        if n == 0 {
            return Ok(());
        }
        if tag[0] != TAG_DATA {
            bail!("expected data tag, got {:#x}", tag[0]);
        }
        let mut hdr = [0u8; 8];
        stream.read_exact(&mut hdr).await?;
        let block_idx = u32::from_be_bytes(hdr[0..4].try_into().unwrap());
        let len = u32::from_be_bytes(hdr[4..8].try_into().unwrap());
        if len > crate::protocol::MAX_BLOCK {
            bail!("data block too large: {len}");
        }
        let (file_index, offset, expected_len) = layout
            .block_location(block_idx)
            .ok_or_else(|| anyhow::anyhow!("block_idx {block_idx} out of range"))?;
        if len != expected_len {
            bail!("block {block_idx} len {len} != expected {expected_len}");
        }
        {
            let guard = hashes.lock().unwrap();
            if guard[block_idx as usize].is_some() {
                bail!("duplicate block {block_idx}");
            }
        }
        let mut payload = vec![0u8; len as usize];
        stream.read_exact(&mut payload).await?;
        let hash: [u8; 32] = *blake3::hash(&payload).as_bytes();
        let sink = sinks
            .get(file_index)
            .cloned()
            .flatten()
            .ok_or_else(|| anyhow::anyhow!("no sink for file {file_index}"))?;
        tokio::task::spawn_blocking(move || sink.write_at(offset, &payload)).await??;
        {
            let mut guard = hashes.lock().unwrap();
            if guard[block_idx as usize].is_some() {
                bail!("duplicate block {block_idx}");
            }
            guard[block_idx as usize] = Some(hash);
        }
        let total = received.fetch_add(len as u64, Ordering::SeqCst) + len as u64;
        if let Some(p) = &progress {
            p(total);
        }
    }
}

/// Runs the data phase of an approved transfer: prepares `.part` files, sends
/// `Accept{true, token}`, collects attached data streams from `attach_rx`,
/// verifies BLAKE3 coverage on `Complete`, renames parts, sends `Done`.
pub struct DataPhaseOpts {
    pub dest_root: PathBuf,
    pub discard: bool,
    pub progress: Option<ProgressFn>,
    pub on_accepted: Option<Arc<dyn Fn() + Send + Sync>>,
    pub target: Option<Arc<dyn crate::target::ReceiveTarget>>,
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
    mut attach_rx: mpsc::UnboundedReceiver<ServerStream>,
    opts: DataPhaseOpts,
) -> Result<u64>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let dest_root = &opts.dest_root;
    let discard = opts.discard;
    let layout = Arc::new(BlockLayout::new(entries.to_vec(), block_size)?);
    let total_blocks = layout.total_blocks();

    // Prepare files (before Accept so a prepare failure can still report Done).
    let mut control = control;
    let target: Option<Arc<dyn crate::target::ReceiveTarget>> = if discard {
        None
    } else {
        Some(
            opts.target
                .clone()
                .unwrap_or_else(|| Arc::new(crate::target::DirTarget::new(dest_root.clone()))),
        )
    };
    let using_dir_target = opts.target.is_none();
    let mut opened: Vec<u64> = Vec::new();
    let mut sinks: Vec<Option<Arc<dyn BlockSink>>> = Vec::with_capacity(entries.len());
    let prepare = (|| -> Result<()> {
        if !discard && using_dir_target {
            std::fs::create_dir_all(dest_root)?;
        }
        for (idx, (e, rel)) in entries.iter().zip(sanitized).enumerate() {
            if e.is_dir {
                if !discard && using_dir_target {
                    std::fs::create_dir_all(dest_root.join(rel_pathbuf(rel)))?;
                }
                sinks.push(None);
            } else if discard {
                sinks.push(Some(Arc::new(NullSink)));
            } else {
                let t = target.as_ref().expect("target present when not discarding");
                let file_id = idx as u64;
                let sink = t
                    .open(file_id, rel, e.size)
                    .map_err(|err| anyhow::anyhow!("open {rel}: {err}"))?;
                opened.push(file_id);
                sink.set_len(e.size)?;
                sinks.push(Some(sink));
            }
        }
        Ok(())
    })();
    if let Err(e) = prepare {
        abort_opened(&target, &opened);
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

    write_message(
        &mut control,
        &Message::Accept {
            accept: true,
            token,
        },
    )
    .await?;
    if let Some(cb) = &opts.on_accepted {
        cb();
    }

    let (mut rd, mut wr) = tokio::io::split(control);
    let (tx, mut rx) = oneshot::channel::<Result<Message>>();
    tokio::spawn(async move {
        let m = read_message(&mut rd).await;
        let _ = tx.send(m);
    });

    let hashes: Arc<Mutex<Vec<Option<[u8; 32]>>>> =
        Arc::new(Mutex::new(vec![None; total_blocks as usize]));
    let received = Arc::new(AtomicU64::new(0));
    let sinks = Arc::new(sinks);
    let mut tasks: JoinSet<Result<()>> = JoinSet::new();
    let mut complete_hashes: Option<Vec<[u8; 32]>> = None;
    let mut loop_err: Option<String> = None;

    loop {
        tokio::select! {
            msg = &mut rx => {
                match msg {
                    Ok(Ok(Message::Complete { block_hashes })) => {
                        complete_hashes = Some(block_hashes);
                    }
                    Ok(Ok(other)) => loop_err = Some(format!("expected Complete, got {other:?}")),
                    Ok(Err(e)) => loop_err = Some(format!("control read failed: {e:#}")),
                    Err(_) => loop_err = Some("control connection closed".into()),
                }
                break;
            }
            attached = attach_rx.recv() => {
                match attached {
                    Some(stream) => {
                        tasks.spawn(data_reader_task(
                            stream,
                            layout.clone(),
                            sinks.clone(),
                            hashes.clone(),
                            received.clone(),
                            opts.progress.clone(),
                        ));
                    }
                    None => {
                        loop_err = Some("data channel closed".into());
                        break;
                    }
                }
            }
        }
    }

    while let Some(res) = tasks.join_next().await {
        if loop_err.is_none() {
            match res {
                Ok(Ok(())) => {}
                Ok(Err(e)) => loop_err = Some(format!("data stream failed: {e:#}")),
                Err(e) => loop_err = Some(format!("data task failed: {e}")),
            }
        }
    }

    if let Some(msg) = loop_err {
        abort_opened(&target, &opened);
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
    let valid = {
        let guard = hashes.lock().unwrap();
        block_hashes.len() == total_blocks as usize
            && guard
                .iter()
                .zip(&block_hashes)
                .all(|(h, want)| *h == Some(*want))
    };
    if !valid {
        let msg = format!(
            "hash/coverage mismatch: complete={} blocks, total={total_blocks}",
            block_hashes.len()
        );
        abort_opened(&target, &opened);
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
                abort_opened(&target, &opened[i..]);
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
}
