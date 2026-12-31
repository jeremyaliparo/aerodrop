use crate::identity::Identity;
use crate::io::{BlockSink, BlockSource, FileSink, NullSink};
use crate::paths::{sanitize_rel_path, unique_path};
use crate::protocol::{
    read_message, write_data_block, write_message, BlockLayout, Entry, Message, PROTOCOL_VERSION,
    TAG_DATA,
};
use anyhow::{bail, Result};
use ring::rand::SecureRandom as _;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio::task::JoinSet;

pub const BLOCK_SIZE: usize = 1024 * 1024;
pub const DEFAULT_BLOCK_SIZE: u32 = 1024 * 1024;
pub const DEFAULT_STREAMS: usize = 4;
pub type ProgressFn = Arc<dyn Fn(u64) + Send + Sync>;

#[derive(Debug)]
pub enum SendOutcome {
    Sent { bytes: u64 },
    Rejected,
}

#[derive(Debug)]
pub enum ReceiveOutcome {
    Received { bytes: u64 },
    Rejected,
}

#[derive(Clone, Default)]
pub struct ReceiveOpts {
    pub auto_accept: bool,
    pub discard: bool,
    pub progress: Option<ProgressFn>,
    /// Invoked once per transfer right after a successful Accept is sent.
    pub on_accepted: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl ReceiveOpts {
    pub fn new(auto_accept: bool, discard: bool) -> Self {
        Self { auto_accept, discard, progress: None, on_accepted: None }
    }
}

// ---------------- sender ----------------

async fn tls_client(addr: SocketAddr, pinned_fp: [u8; 32]) -> Result<tokio_rustls::client::TlsStream<TcpStream>> {
    let tcp = TcpStream::connect(addr).await?;
    let cfg = crate::tls::client_config(pinned_fp)?;
    let connector = tokio_rustls::TlsConnector::from(cfg);
    let server_name = rustls::pki_types::ServerName::try_from("aerodrop".to_string())?;
    Ok(connector.connect(server_name, tcp).await?)
}

fn read_fully(src: Arc<dyn BlockSource>, offset: u64, len: u32) -> std::io::Result<Vec<u8>> {
    let mut buf = vec![0u8; len as usize];
    let mut done = 0usize;
    while done < buf.len() {
        let n = src.read_at(offset + done as u64, &mut buf[done..])?;
        if n == 0 {
            return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "short read"));
        }
        done += n;
    }
    Ok(buf)
}

pub async fn connect_and_send(
    addr: SocketAddr,
    pinned_fp: [u8; 32],
    sender_name: &str,
    entries: Vec<Entry>,
    sources: Vec<Option<Arc<dyn BlockSource>>>,
    progress: Option<ProgressFn>,
    streams: usize,
    block_size: u32,
) -> Result<SendOutcome> {
    let streams = streams.max(1);
    let mut control = tls_client(addr, pinned_fp).await?;
    write_message(
        &mut control,
        &Message::Hello { version: PROTOCOL_VERSION, name: sender_name.to_string() },
    )
    .await?;
    write_message(&mut control, &Message::Offer { entries: entries.clone(), block_size }).await?;

    let token = match read_message(&mut control).await? {
        Message::Accept { accept: true, token } => token,
        Message::Accept { accept: false, .. } => return Ok(SendOutcome::Rejected),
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
                let payload = tokio::task::spawn_blocking(move || read_fully(src, offset, len)).await??;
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

// ---------------- receiver ----------------

fn rel_pathbuf(rel: &str) -> PathBuf {
    let mut p = PathBuf::new();
    for c in rel.split('/').filter(|c| !c.is_empty()) {
        p.push(c);
    }
    p
}

fn part_path(final_path: &Path) -> PathBuf {
    let mut s = final_path.as_os_str().to_os_string();
    s.push(".aerodrop-part");
    PathBuf::from(s)
}

fn cleanup_parts(parts: &[PathBuf]) {
    for p in parts {
        let _ = std::fs::remove_file(p);
    }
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
        // One-byte read so a clean EOF at a frame boundary ends the task.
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

pub async fn serve_transfer(
    listener: &TcpListener,
    identity: &Identity,
    dest_root: &Path,
    opts: ReceiveOpts,
) -> Result<ReceiveOutcome> {
    let (tcp, _) = listener.accept().await?;
    let cfg = crate::tls::server_config(identity)?;
    let acceptor = tokio_rustls::TlsAcceptor::from(cfg);
    let control_tls = acceptor.accept(tcp).await?;
    receive_on_control(control_tls, listener, identity, dest_root, opts).await
}

async fn receive_on_control<S>(
    mut control: S,
    listener: &TcpListener,
    identity: &Identity,
    dest_root: &Path,
    opts: ReceiveOpts,
) -> Result<ReceiveOutcome>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    match read_message(&mut control).await? {
        Message::Hello { .. } => {}
        other => bail!("expected Hello, got {other:?}"),
    }
    let (entries, block_size) = match read_message(&mut control).await? {
        Message::Offer { entries, block_size } => (entries, block_size),
        other => bail!("expected Offer, got {other:?}"),
    };

    if !opts.auto_accept {
        write_message(&mut control, &Message::Accept { accept: false, token: [0; 16] }).await?;
        return Ok(ReceiveOutcome::Rejected);
    }

    // Sanitize every entry up front; nothing written on failure, no extra Done.
    let mut sanitized = Vec::with_capacity(entries.len());
    for e in &entries {
        match sanitize_rel_path(&e.rel_path) {
            Ok(s) => sanitized.push(s),
            Err(_) => {
                write_message(&mut control, &Message::Accept { accept: false, token: [0; 16] }).await?;
                return Ok(ReceiveOutcome::Rejected);
            }
        }
    }

    let layout = Arc::new(BlockLayout::new(entries.clone(), block_size)?);
    let total_blocks = layout.total_blocks();

    let mut token = [0u8; 16];
    ring::rand::SystemRandom::new()
        .fill(&mut token)
        .map_err(|_| anyhow::anyhow!("rng failure"))?;

    write_message(&mut control, &Message::Accept { accept: true, token }).await?;
    if let Some(cb) = &opts.on_accepted {
        cb();
    }

    // Prepare files.
    let discard = opts.discard;
    let mut final_paths: Vec<Option<PathBuf>> = Vec::with_capacity(entries.len());
    let mut part_paths: Vec<PathBuf> = Vec::new();
    let mut sinks: Vec<Option<Arc<dyn BlockSink>>> = Vec::with_capacity(entries.len());
    let prepare = (|| -> Result<()> {
        if !discard {
            std::fs::create_dir_all(dest_root)?;
        }
        for (e, rel) in entries.iter().zip(&sanitized) {
            if e.is_dir {
                if !discard {
                    std::fs::create_dir_all(dest_root.join(rel_pathbuf(rel)))?;
                }
                final_paths.push(None);
                sinks.push(None);
            } else if discard {
                final_paths.push(None);
                sinks.push(Some(Arc::new(NullSink)));
            } else {
                let fin = unique_path(dest_root, rel);
                if let Some(parent) = fin.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                let part = part_path(&fin);
                sinks.push(Some(Arc::new(FileSink::create(&part, e.size)?)));
                part_paths.push(part);
                final_paths.push(Some(fin));
            }
        }
        Ok(())
    })();
    if let Err(e) = prepare {
        cleanup_parts(&part_paths);
        let _ = write_message(
            &mut control,
            &Message::Done { ok: false, message: Some(format!("prepare failed: {e:#}")) },
        )
        .await;
        return Err(e);
    }

    // Control reader task (owns read half via split) so select! never drops a partial read.
    let acceptor = tokio_rustls::TlsAcceptor::from(crate::tls::server_config(identity)?);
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
            accepted = listener.accept() => {
                match accepted {
                    Ok((tcp, _)) => {
                        if let Ok(mut stream) = acceptor.accept(tcp).await {
                            match read_message(&mut stream).await {
                                Ok(Message::Attach { token: t }) if t == token => {
                                    tasks.spawn(data_reader_task(
                                        stream,
                                        layout.clone(),
                                        sinks.clone(),
                                        hashes.clone(),
                                        received.clone(),
                                        opts.progress.clone(),
                                    ));
                                }
                                _ => { /* wrong token / not Attach: close */ }
                            }
                        }
                    }
                    Err(e) => {
                        loop_err = Some(format!("accept failed: {e}"));
                        break;
                    }
                }
            }
        }
    }

    // Drain data tasks (they end at EOF once the sender drops its streams).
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
        cleanup_parts(&part_paths);
        let _ = write_message(&mut wr, &Message::Done { ok: false, message: Some(msg.clone()) }).await;
        bail!("{msg}");
    }

    let block_hashes = complete_hashes.unwrap_or_default();
    let valid = {
        let guard = hashes.lock().unwrap();
        block_hashes.len() == total_blocks as usize
            && guard.iter().zip(&block_hashes).all(|(h, want)| *h == Some(*want))
    };
    if !valid {
        let msg = format!(
            "hash/coverage mismatch: complete={} blocks, total={total_blocks}",
            block_hashes.len()
        );
        cleanup_parts(&part_paths);
        let _ = write_message(&mut wr, &Message::Done { ok: false, message: Some(msg.clone()) }).await;
        bail!("{msg}");
    }

    if !discard {
        for (part, fin) in part_paths.iter().zip(final_paths.iter().flatten()) {
            if let Err(e) = std::fs::rename(part, fin) {
                let msg = format!("rename {part:?} -> {fin:?} failed: {e}");
                cleanup_parts(&part_paths);
                let _ = write_message(&mut wr, &Message::Done { ok: false, message: Some(msg.clone()) }).await;
                bail!("{msg}");
            }
        }
    }
    let bytes = received.load(Ordering::SeqCst);
    write_message(&mut wr, &Message::Done { ok: true, message: None }).await?;
    Ok(ReceiveOutcome::Received { bytes })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::io::{FileSource, MemorySource};
    use std::fs;

    async fn run_transfer(
        dest: &Path,
        discard: bool,
        entries: Vec<Entry>,
        sources: Vec<Option<Arc<dyn BlockSource>>>,
    ) -> (SendOutcome, ReceiveOutcome) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let iddir = tempfile::tempdir().unwrap();
        let id = Identity::load_or_create(iddir.path()).unwrap();
        let fp = id.fingerprint();
        let dest = dest.to_path_buf();
        let recv = tokio::spawn(async move {
            serve_transfer(&listener, &id, &dest, ReceiveOpts::new(true, discard))
                .await
                .unwrap()
        });
        let sent = connect_and_send(addr, fp, "tester", entries, sources, None, 4, DEFAULT_BLOCK_SIZE)
            .await
            .unwrap();
        let received = recv.await.unwrap();
        (sent, received)
    }

    fn walk_parts(root: &Path) -> Vec<PathBuf> {
        let mut out = Vec::new();
        if let Ok(rd) = fs::read_dir(root) {
            for e in rd.flatten() {
                let p = e.path();
                if p.is_dir() {
                    out.extend(walk_parts(&p));
                } else if p.to_string_lossy().ends_with(".aerodrop-part") {
                    out.push(p);
                }
            }
        }
        out
    }

    fn patterned(n: usize, seed: u8) -> Vec<u8> {
        (0..n).map(|i| ((i * 31 + seed as usize) % 251) as u8).collect()
    }

    #[tokio::test]
    async fn striped_mixed_sizes_nested() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        let mib = 1024 * 1024usize;
        let files: Vec<(&str, Vec<u8>)> = vec![
            ("dir/empty", vec![]),
            ("dir/one", vec![42]),
            ("dir/sub/almost.bin", patterned(mib - 1, 3)),
            ("dir/sub/mid.bin", patterned(mib * 7 / 2, 5)),
            ("big.bin", patterned(10 * mib, 9)),
        ];
        for (rel, data) in &files {
            let p = src.path().join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(&p, data).unwrap();
        }
        let mut entries = vec![Entry { rel_path: "dir".into(), is_dir: true, size: 0 }];
        for (rel, data) in &files {
            entries.push(Entry { rel_path: rel.to_string(), is_dir: false, size: data.len() as u64 });
        }
        let mut sources: Vec<Option<Arc<dyn BlockSource>>> = vec![None];
        for (rel, _) in &files {
            sources.push(Some(Arc::new(FileSource::open(&src.path().join(rel)).unwrap())));
        }
        let total: u64 = files.iter().map(|(_, d)| d.len() as u64).sum();
        let (sent, received) = run_transfer(dst.path(), false, entries, sources).await;
        assert!(matches!(sent, SendOutcome::Sent { bytes } if bytes == total), "{sent:?}");
        assert!(matches!(received, ReceiveOutcome::Received { bytes } if bytes == total));
        for (rel, data) in &files {
            assert_eq!(&fs::read(dst.path().join(rel)).unwrap(), data, "{rel}");
        }
        assert!(walk_parts(dst.path()).is_empty(), "no .part left");
    }

    #[tokio::test]
    async fn existing_file_preserved_incoming_unique() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        fs::write(dst.path().join("a.txt"), b"old").unwrap();
        fs::write(src.path().join("a.txt"), b"new-content").unwrap();
        let entries = vec![Entry { rel_path: "a.txt".into(), is_dir: false, size: 11 }];
        let sources: Vec<Option<Arc<dyn BlockSource>>> =
            vec![Some(Arc::new(FileSource::open(&src.path().join("a.txt")).unwrap()))];
        run_transfer(dst.path(), false, entries, sources).await;
        assert_eq!(fs::read(dst.path().join("a.txt")).unwrap(), b"old");
        assert_eq!(fs::read(dst.path().join("a (1).txt")).unwrap(), b"new-content");
        assert!(walk_parts(dst.path()).is_empty());
    }

    #[tokio::test]
    async fn memory_to_null() {
        let dst = tempfile::tempdir().unwrap();
        let n = 3 * 1024 * 1024 + 123;
        let entries = vec![Entry { rel_path: "blob.bin".into(), is_dir: false, size: n }];
        let sources: Vec<Option<Arc<dyn BlockSource>>> = vec![Some(Arc::new(MemorySource::new(n)))];
        let (sent, received) = run_transfer(dst.path(), true, entries, sources).await;
        assert!(matches!(sent, SendOutcome::Sent { bytes } if bytes == n));
        assert!(matches!(received, ReceiveOutcome::Received { bytes } if bytes == n));
        assert_eq!(fs::read_dir(dst.path()).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn evil_offer_rejected_nothing_written() {
        let dst = tempfile::tempdir().unwrap();
        let entries = vec![Entry { rel_path: "../evil".into(), is_dir: false, size: 4 }];
        let sources: Vec<Option<Arc<dyn BlockSource>>> = vec![Some(Arc::new(MemorySource::new(4)))];
        let (sent, received) = run_transfer(dst.path(), false, entries, sources).await;
        assert!(matches!(sent, SendOutcome::Rejected));
        assert!(matches!(received, ReceiveOutcome::Rejected));
        assert!(!dst.path().parent().unwrap().join("evil").exists());
        assert_eq!(fs::read_dir(dst.path()).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn tls_wrong_fingerprint_fails() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let iddir = tempfile::tempdir().unwrap();
        let id = Identity::load_or_create(iddir.path()).unwrap();
        let server = tokio::spawn(async move {
            let _ = serve_transfer(&listener, &id, Path::new("."), ReceiveOpts::new(true, true)).await;
        });
        let r = connect_and_send(addr, [0u8; 32], "x", vec![], vec![], None, 1, DEFAULT_BLOCK_SIZE).await;
        assert!(r.is_err());
        let _ = server.await;
    }

    #[tokio::test]
    async fn tls_right_fingerprint_succeeds_empty() {
        let dst = tempfile::tempdir().unwrap();
        let (sent, received) = run_transfer(dst.path(), false, vec![], vec![]).await;
        assert!(matches!(sent, SendOutcome::Sent { bytes: 0 }));
        assert!(matches!(received, ReceiveOutcome::Received { bytes: 0 }));
    }

    // ---- raw protocol helpers ----
    async fn raw_setup() -> (SocketAddr, [u8; 32], tempfile::TempDir, tempfile::TempDir) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let iddir = tempfile::tempdir().unwrap();
        let id = Identity::load_or_create(iddir.path()).unwrap();
        let fp = id.fingerprint();
        let dst = tempfile::tempdir().unwrap();
        let dest = dst.path().to_path_buf();
        tokio::spawn(async move {
            let _ = serve_transfer(&listener, &id, &dest, ReceiveOpts::new(true, false)).await;
        });
        (addr, fp, iddir, dst)
    }

    #[tokio::test]
    async fn raw_wrong_hash_rejected_and_cleaned() {
        let (addr, fp, _iddir, dst) = raw_setup().await;
        let mut control = tls_client(addr, fp).await.unwrap();
        write_message(&mut control, &Message::Hello { version: 2, name: "raw".into() }).await.unwrap();
        let entries = vec![Entry { rel_path: "f.bin".into(), is_dir: false, size: 8 }];
        write_message(&mut control, &Message::Offer { entries, block_size: 4 }).await.unwrap();
        let token = match read_message(&mut control).await.unwrap() {
            Message::Accept { accept: true, token } => token,
            other => panic!("expected accept, got {other:?}"),
        };
        let h0 = *blake3::hash(b"AAAA").as_bytes();
        let h1 = *blake3::hash(b"BBBB").as_bytes();
        let mut data = tls_client(addr, fp).await.unwrap();
        write_message(&mut data, &Message::Attach { token }).await.unwrap();
        write_data_block(&mut data, 0, b"AAAA").await.unwrap();
        write_data_block(&mut data, 1, b"BBBB").await.unwrap();
        let _ = data.shutdown().await;
        drop(data);
        let mut bad = h1;
        bad[0] ^= 0xff;
        write_message(&mut control, &Message::Complete { block_hashes: vec![h0, bad] }).await.unwrap();
        match read_message(&mut control).await.unwrap() {
            Message::Done { ok: false, .. } => {}
            other => panic!("expected Done false, got {other:?}"),
        }
        assert!(!dst.path().join("f.bin").exists(), "no final file");
        assert!(walk_parts(dst.path()).is_empty(), "no .part left");
    }

    #[tokio::test]
    async fn raw_missing_block_rejected_and_cleaned() {
        let (addr, fp, _iddir, dst) = raw_setup().await;
        let mut control = tls_client(addr, fp).await.unwrap();
        write_message(&mut control, &Message::Hello { version: 2, name: "raw".into() }).await.unwrap();
        let entries = vec![Entry { rel_path: "f.bin".into(), is_dir: false, size: 8 }];
        write_message(&mut control, &Message::Offer { entries, block_size: 4 }).await.unwrap();
        let token = match read_message(&mut control).await.unwrap() {
            Message::Accept { accept: true, token } => token,
            other => panic!("expected accept, got {other:?}"),
        };
        let h0 = *blake3::hash(b"AAAA").as_bytes();
        let h1 = *blake3::hash(b"BBBB").as_bytes();
        let mut data = tls_client(addr, fp).await.unwrap();
        write_message(&mut data, &Message::Attach { token }).await.unwrap();
        write_data_block(&mut data, 0, b"AAAA").await.unwrap(); // block 1 never sent
        let _ = data.shutdown().await;
        drop(data);
        write_message(&mut control, &Message::Complete { block_hashes: vec![h0, h1] }).await.unwrap();
        match read_message(&mut control).await.unwrap() {
            Message::Done { ok: false, .. } => {}
            other => panic!("expected Done false, got {other:?}"),
        }
        assert!(!dst.path().join("f.bin").exists(), "no final file");
        assert!(walk_parts(dst.path()).is_empty(), "no .part left");
    }
}
