use aerodrop_core::identity::Identity;
use aerodrop_core::io::{BlockSource, FileSource, MemorySource};
use aerodrop_core::protocol::Entry;
use aerodrop_core::{connect_and_send, serve_one, ReceiveOutcome, SendOutcome};
use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;
use tokio::net::TcpListener;

#[derive(Parser)]
#[command(name = "aero-bench", about = "AeroDrop LAN transfer benchmark")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// In-process loopback self-test (MemorySource -> NullSink).
    Selftest {
        #[arg(long, default_value_t = 536_870_912)]
        bytes: u64,
    },
    /// Accept one transfer and exit.
    Serve {
        #[arg(long)]
        identity_dir: PathBuf,
        #[arg(long)]
        dest: PathBuf,
        #[arg(long, default_value = "0.0.0.0")]
        bind: String,
        #[arg(long, default_value_t = 47820)]
        port: u16,
        #[arg(long)]
        discard: bool,
    },
    /// Send bytes or a file to a serve instance.
    Send {
        #[arg(long)]
        addr: String,
        #[arg(long)]
        fp: String,
        #[arg(long)]
        name: Option<String>,
        #[arg(long, conflicts_with = "file")]
        bytes: Option<u64>,
        #[arg(long)]
        file: Option<PathBuf>,
    },
}

fn rate(bytes: u64, secs: f64) -> (f64, f64) {
    (bytes as f64 / 1e6 / secs, bytes as f64 / 1048576.0 / secs)
}

fn parse_fp(s: &str) -> Result<[u8; 32]> {
    let v = hex::decode(s.trim()).context("invalid fingerprint hex")?;
    let arr: [u8; 32] = v.try_into().map_err(|_| anyhow::anyhow!("fingerprint must be 32 bytes"))?;
    Ok(arr)
}

fn primary_ip() -> Option<IpAddr> {
    let sock = UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect("8.8.8.8:80").ok()?;
    Some(sock.local_addr().ok()?.ip())
}

async fn selftest(bytes: u64) -> Result<()> {
    let dir = std::env::temp_dir().join(format!(
        "aerodrop-selftest-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos()
    ));
    let identity = Identity::load_or_create(&dir)?;
    let fp = identity.fingerprint();
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let dest = dir.join("dest");
    let recv = tokio::spawn(async move {
        serve_one(&listener, &identity, &dest, true, true).await
    });
    let entries = vec![Entry {
        rel_path: "bench.bin".into(),
        is_dir: false,
        size: bytes,
    }];
    let sources: Vec<Option<Arc<dyn BlockSource>>> =
        vec![Some(Arc::new(MemorySource::new(bytes)))];
    let t0 = Instant::now();
    let sent = connect_and_send(addr, fp, "aero-bench", entries, sources, None).await?;
    let secs = t0.elapsed().as_secs_f64();
    let received = recv.await??;
    match (sent, received) {
        (SendOutcome::Sent { bytes: n }, ReceiveOutcome::Received { bytes: m }) if n == bytes && m == bytes => {
            let (mb, mib) = rate(n, secs);
            println!("selftest ok: {n} bytes in {secs:.3}s = {mb:.2} MB/s ({mib:.2} MiB/s)");
            Ok(())
        }
        _ => bail!("selftest transfer did not complete fully"),
    }
}

async fn serve(identity_dir: PathBuf, dest: PathBuf, bind: String, port: u16, discard: bool) -> Result<()> {
    let identity = Identity::load_or_create(&identity_dir)?;
    let fp = identity.fingerprint();
    let bind_ip: IpAddr = bind.parse().context("invalid --bind address")?;
    let listener = TcpListener::bind((bind_ip, port)).await?;
    let local = listener.local_addr()?;
    println!("fingerprint={}", hex::encode(fp));
    let mut ips: Vec<IpAddr> = Vec::new();
    if local.ip().is_unspecified() {
        if let Some(ip) = primary_ip() {
            if !ips.contains(&ip) {
                ips.push(ip);
            }
        }
    } else if !ips.contains(&local.ip()) {
        ips.push(local.ip());
    }
    if !ips.contains(&IpAddr::from([127, 0, 0, 1])) {
        ips.push(IpAddr::from([127, 0, 0, 1]));
    }
    for ip in &ips {
        println!("addr={ip}:{}", local.port());
    }
    use std::io::Write as _;
    let _ = std::io::stdout().flush();
    let t0 = Instant::now();
    let outcome = serve_one(&listener, &identity, &dest, true, discard).await?;
    let secs = t0.elapsed().as_secs_f64();
    match outcome {
        ReceiveOutcome::Received { bytes } => {
            let (mb, _) = rate(bytes, secs);
            println!("received {bytes} bytes in {secs:.3}s = {mb:.2} MB/s");
            Ok(())
        }
        ReceiveOutcome::Rejected => bail!("transfer rejected"),
    }
}

async fn send(addr_s: String, fp_s: String, name: Option<String>, bytes: Option<u64>, file: Option<PathBuf>) -> Result<()> {
    let addr: SocketAddr = addr_s.parse().context("invalid --addr (expected ip:port)")?;
    let fp = parse_fp(&fp_s)?;
    let (entry_name, size, source): (String, u64, Arc<dyn BlockSource>) = if let Some(path) = &file {
        let fname = path
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "file".into());
        let src = FileSource::open(path).with_context(|| format!("open {path:?}"))?;
        let size = src.len();
        (name.clone().unwrap_or(fname), size, Arc::new(src))
    } else {
        let n = bytes.unwrap_or(536_870_912);
        (name.clone().unwrap_or_else(|| "bench.bin".into()), n, Arc::new(MemorySource::new(n)))
    };
    let entries = vec![Entry {
        rel_path: entry_name.clone(),
        is_dir: false,
        size,
    }];
    let sources: Vec<Option<Arc<dyn BlockSource>>> = vec![Some(source)];
    let t0 = Instant::now();
    let outcome = connect_and_send(addr, fp, &entry_name, entries, sources, None).await?;
    let secs = t0.elapsed().as_secs_f64();
    match outcome {
        SendOutcome::Sent { bytes: n } => {
            let (mb, _) = rate(n, secs);
            println!("sent {n} bytes in {secs:.3}s = {mb:.2} MB/s");
            Ok(())
        }
        SendOutcome::Rejected => bail!("transfer rejected by receiver"),
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    match Cli::parse().cmd {
        Cmd::Selftest { bytes } => selftest(bytes).await,
        Cmd::Serve { identity_dir, dest, bind, port, discard } => {
            serve(identity_dir, dest, bind, port, discard).await
        }
        Cmd::Send { addr, fp, name, bytes, file } => send(addr, fp, name, bytes, file).await,
    }
}
