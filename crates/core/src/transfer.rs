use crate::identity::Identity;
use crate::io::{BlockSink, BlockSource, FileSink, NullSink};
use crate::paths::{sanitize_rel_path, unique_path};
use crate::protocol::{read_message, write_data, write_message, Entry, Message};
use anyhow::{bail, Result};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite};
use tokio::net::{TcpListener, TcpStream};

pub const BLOCK_SIZE: usize = 1024 * 1024;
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

pub async fn send_stream<S>(
    stream: &mut S,
    sender_name: &str,
    entries: Vec<Entry>,
    sources: Vec<Option<Arc<dyn BlockSource>>>,
    progress: Option<ProgressFn>,
) -> Result<SendOutcome>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    write_message(
        stream,
        &Message::Hello {
            version: 1,
            name: sender_name.to_string(),
        },
    )
    .await?;
    write_message(stream, &Message::Offer { entries: entries.clone() }).await?;

    match read_message(stream).await? {
        Message::Accept { accept: true } => {}
        Message::Accept { accept: false } => return Ok(SendOutcome::Rejected),
        other => bail!("expected Accept, got {other:?}"),
    }

    let mut total: u64 = 0;
    for (idx, entry) in entries.iter().enumerate() {
        if entry.is_dir {
            continue;
        }
        let src = sources
            .get(idx)
            .cloned()
            .flatten()
            .ok_or_else(|| anyhow::anyhow!("missing source for {idx}"))?;
        let size = src.len();
        let mut offset: u64 = 0;
        while offset < size {
            let want = BLOCK_SIZE.min((size - offset) as usize);
            let src2 = src.clone();
            let mut block = vec![0u8; want];
            let (n, block) = tokio::task::spawn_blocking(move || {
                let n = src2.read_at(offset, &mut block)?;
                Ok::<(usize, Vec<u8>), std::io::Error>((n, block))
            })
            .await??;
            if n == 0 {
                bail!("short read at {offset}");
            }
            write_data(stream, idx as u16, offset, &block[..n]).await?;
            offset += n as u64;
            total += n as u64;
            if let Some(p) = &progress {
                p(total);
            }
        }
    }

    write_message(stream, &Message::Complete).await?;
    match read_message(stream).await? {
        Message::Done { ok: true, .. } => Ok(SendOutcome::Sent { bytes: total }),
        Message::Done { ok: false, message } => {
            bail!("receiver rejected: {}", message.unwrap_or_default())
        }
        other => bail!("expected Done, got {other:?}"),
    }
}

pub async fn receive_stream<S>(
    stream: &mut S,
    dest_root: &Path,
    auto_accept: bool,
    discard: bool,
    progress: Option<ProgressFn>,
) -> Result<ReceiveOutcome>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    match read_message(stream).await? {
        Message::Hello { .. } => {}
        other => bail!("expected Hello, got {other:?}"),
    }
    let entries = match read_message(stream).await? {
        Message::Offer { entries } => entries,
        other => bail!("expected Offer, got {other:?}"),
    };

    if !auto_accept {
        write_message(stream, &Message::Accept { accept: false }).await?;
        return Ok(ReceiveOutcome::Rejected);
    }

    // Sanitize every entry up front; nothing written on failure.
    let mut sanitized: Vec<String> = Vec::with_capacity(entries.len());
    for e in &entries {
        match sanitize_rel_path(&e.rel_path) {
            Ok(s) => sanitized.push(s),
            Err(err) => {
                write_message(stream, &Message::Accept { accept: false }).await?;
                let _ = write_message(
                    stream,
                    &Message::Done {
                        ok: false,
                        message: Some(err.to_string()),
                    },
                )
                .await;
                return Ok(ReceiveOutcome::Rejected);
            }
        }
    }

    std::fs::create_dir_all(dest_root)?;
    let mut total_expected: u64 = 0;
    let mut sinks: Vec<Option<Arc<dyn BlockSink>>> = Vec::with_capacity(entries.len());
    for (e, rel) in entries.iter().zip(&sanitized) {
        if e.is_dir {
            std::fs::create_dir_all(dest_root.join(rel_pathbuf(rel)))?;
            sinks.push(None);
        } else {
            total_expected += e.size;
            if discard {
                sinks.push(Some(Arc::new(NullSink)));
            } else {
                let dest = unique_path(dest_root, rel);
                if let Some(parent) = dest.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                sinks.push(Some(Arc::new(FileSink::create(&dest, e.size)?)));
            }
        }
    }

    write_message(stream, &Message::Accept { accept: true }).await?;

    let mut received: u64 = 0;
    loop {
        // Peek tag: control (Complete) vs data.
        // We read one byte using a framing approach: read_data_header handles data;
        // for control we need to distinguish. Read tag byte first via a 1-byte read,
        // then dispatch — so use a small buffered peek by reading tag here.
        let mut tag = [0u8; 1];
        stream.read_exact(&mut tag).await?;
        if tag[0] == crate::protocol::TAG_CONTROL {
            // Reconstruct: read len + payload like read_message but tag consumed.
            let mut lenb = [0u8; 4];
            stream.read_exact(&mut lenb).await?;
            let len = u32::from_be_bytes(lenb);
            if len > crate::protocol::MAX_CONTROL {
                bail!("control frame too large");
            }
            let mut buf = vec![0u8; len as usize];
            stream.read_exact(&mut buf).await?;
            let msg: Message = postcard::from_bytes(&buf)?;
            match msg {
                Message::Complete => break,
                other => bail!("expected Complete/data, got {other:?}"),
            }
        } else if tag[0] == crate::protocol::TAG_DATA {
            let mut hdr = [0u8; 14];
            stream.read_exact(&mut hdr).await?;
            let file_index = u16::from_be_bytes(hdr[0..2].try_into().unwrap());
            let offset = u64::from_be_bytes(hdr[2..10].try_into().unwrap());
            let len = u32::from_be_bytes(hdr[10..14].try_into().unwrap());
            if len > crate::protocol::MAX_BLOCK {
                bail!("data block too large: {len}");
            }
            let idx = file_index as usize;
            let sink = sinks
                .get(idx)
                .cloned()
                .flatten()
                .ok_or_else(|| anyhow::anyhow!("bad file_index {file_index}"))?;
            let size = entries[idx].size;
            if offset.checked_add(len as u64).map_or(true, |end| end > size) {
                bail!("data out of bounds idx={idx} off={offset} len={len} size={size}");
            }
            let mut payload = vec![0u8; len as usize];
            stream.read_exact(&mut payload).await?;
            tokio::task::spawn_blocking(move || sink.write_at(offset, &payload)).await??;
            received += len as u64;
            if let Some(p) = &progress {
                p(received);
            }
        } else {
            bail!("unknown tag {:#x}", tag[0]);
        }
    }

    if received != total_expected {
        let _ = write_message(
            stream,
            &Message::Done {
                ok: false,
                message: Some(format!(
                    "byte count mismatch: got {received}, expected {total_expected}"
                )),
            },
        )
        .await;
        bail!("byte count mismatch: got {received}, expected {total_expected}");
    }
    write_message(
        stream,
        &Message::Done {
            ok: true,
            message: None,
        },
    )
    .await?;
    Ok(ReceiveOutcome::Received { bytes: received })
}

fn rel_pathbuf(rel: &str) -> PathBuf {
    let mut p = PathBuf::new();
    for c in rel.split('/').filter(|c| !c.is_empty()) {
        p.push(c);
    }
    p
}

pub async fn serve_one(
    listener: &TcpListener,
    identity: &Identity,
    dest_root: &Path,
    auto_accept: bool,
    discard: bool,
) -> Result<ReceiveOutcome> {
    let (tcp, _) = listener.accept().await?;
    let cfg = crate::tls::server_config(identity)?;
    let acceptor = tokio_rustls::TlsAcceptor::from(cfg);
    let mut stream = acceptor.accept(tcp).await?;
    receive_stream(&mut stream, dest_root, auto_accept, discard, None).await
}

pub async fn connect_and_send(
    addr: SocketAddr,
    pinned_fp: [u8; 32],
    sender_name: &str,
    entries: Vec<Entry>,
    sources: Vec<Option<Arc<dyn BlockSource>>>,
    progress: Option<ProgressFn>,
) -> Result<SendOutcome> {
    let tcp = TcpStream::connect(addr).await?;
    let cfg = crate::tls::client_config(pinned_fp)?;
    let connector = tokio_rustls::TlsConnector::from(cfg);
    let server_name = rustls::pki_types::ServerName::try_from("aerodrop".to_string())?;
    let mut stream = connector.connect(server_name, tcp).await?;
    send_stream(&mut stream, sender_name, entries, sources, progress).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::io::{FileSource, MemorySource};
    use std::fs;

    fn identity(dir: &Path) -> Identity {
        Identity::load_or_create(dir).unwrap()
    }

    async fn run_transfer(
        dest: &Path,
        entries: Vec<Entry>,
        sources: Vec<Option<Arc<dyn BlockSource>>>,
    ) -> (SendOutcome, ReceiveOutcome) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let iddir = tempfile::tempdir().unwrap();
        let id = identity(iddir.path());
        let fp = id.fingerprint();
        let dest = dest.to_path_buf();
        let recv = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let cfg = crate::tls::server_config(&id).unwrap();
            let mut s = tokio_rustls::TlsAcceptor::from(cfg).accept(tcp).await.unwrap();
            receive_stream(&mut s, &dest, true, false, None).await.unwrap()
        });
        let sent = connect_and_send(addr, fp, "tester", entries, sources, None)
            .await
            .unwrap();
        let received = recv.await.unwrap();
        (sent, received)
    }

    #[tokio::test]
    async fn nested_files_empty_and_pattern() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        // tree: dir/sub/empty, dir/big (2.5 MiB pattern)
        fs::create_dir_all(src.path().join("dir/sub")).unwrap();
        fs::write(src.path().join("dir/sub/empty"), b"").unwrap();
        let mut data = vec![0u8; (5 * 1024 * 1024 + 512) / 2];
        for (i, b) in data.iter_mut().enumerate() {
            *b = ((i * 31 + 7) % 251) as u8;
        }
        fs::write(src.path().join("dir/big.bin"), &data).unwrap();

        let entries = vec![
            Entry { rel_path: "dir".into(), is_dir: true, size: 0 },
            Entry { rel_path: "dir/sub".into(), is_dir: true, size: 0 },
            Entry { rel_path: "dir/sub/empty".into(), is_dir: false, size: 0 },
            Entry {
                rel_path: "dir/big.bin".into(),
                is_dir: false,
                size: data.len() as u64,
            },
        ];
        let sources: Vec<Option<Arc<dyn BlockSource>>> = vec![
            None,
            None,
            Some(Arc::new(FileSource::open(&src.path().join("dir/sub/empty")).unwrap())),
            Some(Arc::new(FileSource::open(&src.path().join("dir/big.bin")).unwrap())),
        ];
        let (sent, received) = run_transfer(dst.path(), entries, sources).await;
        assert!(matches!(sent, SendOutcome::Sent { .. }));
        assert!(matches!(received, ReceiveOutcome::Received { .. }));
        assert_eq!(fs::read(dst.path().join("dir/big.bin")).unwrap(), data);
        assert_eq!(fs::read(dst.path().join("dir/sub/empty")).unwrap(), Vec::<u8>::new());
        assert!(dst.path().join("dir/sub").is_dir());
    }

    #[tokio::test]
    async fn existing_file_preserved_incoming_unique() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        fs::write(dst.path().join("a.txt"), b"old").unwrap();
        fs::write(src.path().join("a.txt"), b"new-content").unwrap();
        let entries = vec![Entry {
            rel_path: "a.txt".into(),
            is_dir: false,
            size: 11,
        }];
        let sources: Vec<Option<Arc<dyn BlockSource>>> = vec![Some(Arc::new(
            FileSource::open(&src.path().join("a.txt")).unwrap(),
        ))];
        run_transfer(dst.path(), entries, sources).await;
        assert_eq!(fs::read(dst.path().join("a.txt")).unwrap(), b"old");
        assert_eq!(fs::read(dst.path().join("a (1).txt")).unwrap(), b"new-content");
    }

    #[tokio::test]
    async fn evil_offer_rejected_nothing_written_outside() {
        let dst = tempfile::tempdir().unwrap();
        let entries = vec![Entry {
            rel_path: "../evil".into(),
            is_dir: false,
            size: 4,
        }];
        let sources: Vec<Option<Arc<dyn BlockSource>>> =
            vec![Some(Arc::new(MemorySource::new(4)))];
        // send_stream will see Accept(false) -> Rejected, then not send Done read; receiver
        // sends Accept(false)+Done. Sender returns on Accept(false).
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let iddir = tempfile::tempdir().unwrap();
        let id = identity(iddir.path());
        let fp = id.fingerprint();
        let dest = dst.path().to_path_buf();
        let recv = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let cfg = crate::tls::server_config(&id).unwrap();
            let mut s = tokio_rustls::TlsAcceptor::from(cfg).accept(tcp).await.unwrap();
            receive_stream(&mut s, &dest, true, false, None).await.unwrap()
        });
        let sent = connect_and_send(addr, fp, "evil", entries, sources, None)
            .await
            .unwrap();
        let received = recv.await.unwrap();
        assert!(matches!(sent, SendOutcome::Rejected));
        assert!(matches!(received, ReceiveOutcome::Rejected));
        assert!(!dst.path().parent().unwrap().join("evil").exists());
        // nothing inside dest either
        assert_eq!(fs::read_dir(dst.path()).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn memory_to_null() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let iddir = tempfile::tempdir().unwrap();
        let id = identity(iddir.path());
        let fp = id.fingerprint();
        let dest = tempfile::tempdir().unwrap();
        let destp = dest.path().to_path_buf();
        let recv = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let cfg = crate::tls::server_config(&id).unwrap();
            let mut s = tokio_rustls::TlsAcceptor::from(cfg).accept(tcp).await.unwrap();
            receive_stream(&mut s, &destp, true, true, None).await.unwrap()
        });
        let n = 3 * 1024 * 1024 + 123;
        let entries = vec![Entry {
            rel_path: "blob.bin".into(),
            is_dir: false,
            size: n,
        }];
        let sources: Vec<Option<Arc<dyn BlockSource>>> =
            vec![Some(Arc::new(MemorySource::new(n)))];
        let sent = connect_and_send(addr, fp, "bench", entries, sources, None)
            .await
            .unwrap();
        let received = recv.await.unwrap();
        assert!(matches!(sent, SendOutcome::Sent { bytes } if bytes == n));
        assert!(matches!(received, ReceiveOutcome::Received { bytes } if bytes == n));
    }

    #[tokio::test]
    async fn tls_wrong_fingerprint_fails() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let iddir = tempfile::tempdir().unwrap();
        let id = identity(iddir.path());
        let wrong = [0u8; 32];
        let server = tokio::spawn(async move {
            if let Ok((tcp, _)) = listener.accept().await {
                let cfg = crate::tls::server_config(&id).unwrap();
                let _ = tokio_rustls::TlsAcceptor::from(cfg).accept(tcp).await;
            }
        });
        let entries = vec![];
        let r = connect_and_send(addr, wrong, "x", entries, vec![], None).await;
        assert!(r.is_err());
        let _ = server.await;
    }

    #[tokio::test]
    async fn tls_right_fingerprint_succeeds() {
        // Covered by nested test, but explicit empty transfer:
        let dst = tempfile::tempdir().unwrap();
        let (sent, _) = run_transfer(dst.path(), vec![], vec![]).await;
        assert!(matches!(sent, SendOutcome::Sent { bytes: 0 }));
    }
}
