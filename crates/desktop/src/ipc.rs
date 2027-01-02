use anyhow::{Context, Result};
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;

const ENDPOINT_FILE: &str = "ipc.json";
const MAX_LINE_BYTES: u64 = 64 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_millis(300);
const IO_TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum IpcCommand {
    Show,
    SendPaths(Vec<PathBuf>),
}

#[derive(Debug, Serialize, Deserialize)]
struct IpcRequest {
    token: String,
    cmd: IpcCommand,
}

#[derive(Debug, Serialize, Deserialize)]
struct IpcEndpoint {
    port: u16,
    token: String,
    pid: u32,
}

fn endpoint_path(config_dir: &Path) -> PathBuf {
    config_dir.join(ENDPOINT_FILE)
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    std::hint::black_box(diff) == 0
}

fn generate_token() -> Result<String> {
    let rng = SystemRandom::new();
    let mut buf = [0u8; 32];
    rng.fill(&mut buf)
        .map_err(|_| anyhow::anyhow!("CSPRNG failed generating IPC token"))?;
    Ok(hex::encode(buf))
}

fn write_endpoint_atomic(path: &Path, ep: &IpcEndpoint) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    let json = serde_json::to_vec(ep)?;
    let mut opts = OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(&tmp)?;
    f.write_all(&json)?;
    f.sync_all()?;
    drop(f);
    fs::rename(&tmp, path).inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })?;
    Ok(())
}

/// Attempts to forward `cmd` to an already-running instance registered in `config_dir`.
/// Returns `true` only when the existing instance authenticates and replies `ok`.
pub fn try_forward_to_existing(config_dir: &Path, cmd: &IpcCommand) -> bool {
    let Ok(raw) = fs::read_to_string(endpoint_path(config_dir)) else {
        return false;
    };
    let Ok(ep) = serde_json::from_str::<IpcEndpoint>(&raw) else {
        return false;
    };
    let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), ep.port);
    let Ok(mut stream) = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
    let req = IpcRequest {
        token: ep.token,
        cmd: cmd.clone(),
    };
    let Ok(mut line) = serde_json::to_vec(&req) else {
        return false;
    };
    line.push(b'\n');
    if line.len() as u64 > MAX_LINE_BYTES {
        return false;
    }
    if stream.write_all(&line).is_err() || stream.flush().is_err() {
        return false;
    }
    let mut reader = BufReader::new(stream.take(64));
    let mut resp = String::new();
    if reader.read_line(&mut resp).is_err() {
        return false;
    }
    resp.trim() == "ok"
}

pub struct IpcServer {
    shutdown: Arc<AtomicBool>,
    endpoint_path: PathBuf,
    pid: u32,
    port: u16,
}

impl IpcServer {
    pub fn stop(&self) {
        if self.shutdown.swap(true, Ordering::AcqRel) {
            return;
        }
        // Wake the blocking accept() loop cleanly.
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), self.port);
        let _ = TcpStream::connect_timeout(&addr, Duration::from_millis(100));
        // Only remove the endpoint file if it still belongs to this process.
        if let Ok(raw) = fs::read_to_string(&self.endpoint_path) {
            if let Ok(ep) = serde_json::from_str::<IpcEndpoint>(&raw) {
                if ep.pid == self.pid {
                    let _ = fs::remove_file(&self.endpoint_path);
                }
            }
        }
    }
}

impl Drop for IpcServer {
    fn drop(&mut self) {
        self.stop();
    }
}

pub fn start_server(
    config_dir: &Path,
) -> Result<(IpcServer, mpsc::UnboundedReceiver<IpcCommand>)> {
    let token = generate_token()?;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .context("failed to bind single-instance IPC listener")?;
    let port = listener.local_addr()?.port();
    let pid = std::process::id();
    let ep_path = endpoint_path(config_dir);

    write_endpoint_atomic(
        &ep_path,
        &IpcEndpoint {
            port,
            token: token.clone(),
            pid,
        },
    )?;

    let (tx, rx) = mpsc::unbounded_channel();
    let shutdown = Arc::new(AtomicBool::new(false));
    let shutdown_thread = shutdown.clone();
    let expected_token = token.into_bytes();

    std::thread::Builder::new()
        .name("aerodrop-ipc".into())
        .spawn(move || {
            for conn in listener.incoming() {
                if shutdown_thread.load(Ordering::Acquire) {
                    break;
                }
                let Ok(mut stream) = conn else {
                    continue;
                };
                let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
                let _ = stream.set_write_timeout(Some(IO_TIMEOUT));

                let mut line = String::new();
                let mut reader = BufReader::new((&stream).take(MAX_LINE_BYTES + 1));
                if reader.read_line(&mut line).is_err() {
                    continue;
                }
                if line.len() as u64 > MAX_LINE_BYTES {
                    continue;
                }
                let Ok(req) = serde_json::from_str::<IpcRequest>(line.trim_end()) else {
                    continue;
                };
                if !ct_eq(req.token.as_bytes(), &expected_token) {
                    continue;
                }
                if tx.send(req.cmd).is_ok() {
                    let _ = stream.write_all(b"ok\n");
                    let _ = stream.flush();
                }
            }
        })
        .context("failed to spawn IPC thread")?;

    Ok((
        IpcServer {
            shutdown,
            endpoint_path: ep_path,
            pid,
            port,
        },
        rx,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ipc_roundtrip_show_and_send_paths() {
        let td = tempfile::tempdir().unwrap();
        let (server, mut rx) = start_server(td.path()).unwrap();
        assert!(endpoint_path(td.path()).exists());

        assert!(try_forward_to_existing(td.path(), &IpcCommand::Show));
        assert_eq!(rx.blocking_recv(), Some(IpcCommand::Show));

        let paths = vec![PathBuf::from("a.txt"), PathBuf::from("folder/b.png")];
        assert!(try_forward_to_existing(
            td.path(),
            &IpcCommand::SendPaths(paths.clone())
        ));
        assert_eq!(rx.blocking_recv(), Some(IpcCommand::SendPaths(paths)));

        server.stop();
        assert!(!endpoint_path(td.path()).exists());
        assert!(!try_forward_to_existing(td.path(), &IpcCommand::Show));
    }

    #[test]
    fn ipc_rejects_wrong_token() {
        let td = tempfile::tempdir().unwrap();
        let (server, mut rx) = start_server(td.path()).unwrap();
        let raw = fs::read_to_string(endpoint_path(td.path())).unwrap();
        let ep: IpcEndpoint = serde_json::from_str(&raw).unwrap();

        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), ep.port);
        let mut stream = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT).unwrap();
        let req = IpcRequest {
            token: "00".repeat(32),
            cmd: IpcCommand::Show,
        };
        let mut line = serde_json::to_vec(&req).unwrap();
        line.push(b'\n');
        stream.write_all(&line).unwrap();
        stream.flush().unwrap();

        let mut buf = String::new();
        let _ = BufReader::new(stream.take(32)).read_line(&mut buf);
        assert_ne!(buf.trim(), "ok");
        assert!(rx.try_recv().is_err());

        server.stop();
    }
}
