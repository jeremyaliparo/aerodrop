// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Jeremy Aliparo

use aerodrop_core::identity::Identity;
use aerodrop_core::io::{BlockSource, FileSource, MemorySource};
use aerodrop_core::pairing::PairingQr;
use aerodrop_core::protocol::Entry;
use aerodrop_core::service::{Direction, Event, Service, ServiceConfig};
use aerodrop_core::transfer::SendOpts;
use aerodrop_core::transfer::DEFAULT_STREAMS;
use aerodrop_core::trust::{TrustStore, TrustedDevice};
use aerodrop_core::update::{
    apply_staged_binary, check_for_update, cleanup_old_binary, download_and_verify_update,
    UpdateCheck, UpdateKind,
};
use aerodrop_core::{connect_and_send, pair, HelloParams};
use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::sync::mpsc;

#[derive(Parser)]
#[command(
    name = "aero-bench",
    version,
    about = "aerodrop LAN transfer benchmark"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Pair with a server using its QR pairing URI, then exit.
    Pair {
        #[arg(long)]
        uri: String,
        #[arg(long)]
        identity_dir: Option<PathBuf>,
        #[arg(long)]
        name: Option<String>,
    },
    /// In-process loopback self-test (MemorySource -> NullSink) via pairing.
    Selftest {
        #[arg(long)]
        bytes: Option<u64>,
        #[arg(long, default_value_t = DEFAULT_STREAMS as u64)]
        streams: u64,
        #[arg(long, default_value_t = 1024)]
        block_kib: u32,
        #[arg(long)]
        sweep: bool,
        /// Use high-entropy pseudo-random payload (measures raw transport without LZ4 gain).
        #[arg(long)]
        incompressible: bool,
        /// Disable LZ4 block compression.
        #[arg(long)]
        no_compress: bool,
    },
    /// Accept one transfer and exit (pair token printed for send --token).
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
    /// Pair (with --token) then send bytes or a file; or send as an
    /// already-paired identity with --as <identity-dir>.
    Send {
        #[arg(long)]
        addr: Option<String>,
        #[arg(long)]
        fp: Option<String>,
        #[arg(long)]
        token: Option<String>,
        #[arg(long = "as", conflicts_with = "token")]
        as_dir: Option<PathBuf>,
        #[arg(long)]
        target: Option<String>,
        #[arg(long)]
        identity_dir: Option<PathBuf>,
        #[arg(long)]
        name: Option<String>,
        #[arg(long, conflicts_with = "file")]
        bytes: Option<u64>,
        #[arg(long)]
        file: Option<PathBuf>,
        #[arg(long, default_value_t = DEFAULT_STREAMS as u64)]
        streams: u64,
        #[arg(long, default_value_t = 1024)]
        block_kib: u32,
    },
    /// Check for or install an update from GitHub Releases.
    Update {
        /// Only check if a newer release is available without downloading it.
        #[arg(long)]
        check: bool,
    },
    /// Print copyright, GPL-3.0-or-later license, and third-party notices.
    License,
}

fn rate(bytes: u64, secs: f64) -> (f64, f64) {
    (bytes as f64 / 1e6 / secs, bytes as f64 / 1048576.0 / secs)
}

fn parse_fp(s: &str) -> Result<[u8; 32]> {
    let v = hex::decode(s.trim()).context("invalid fingerprint hex")?;
    v.try_into()
        .map_err(|_| anyhow::anyhow!("fingerprint must be 32 bytes"))
}

fn parse_token(s: &str) -> Result<[u8; 32]> {
    parse_fp(s)
}

fn primary_ip() -> Option<IpAddr> {
    let sock = UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect("8.8.8.8:80").ok()?;
    Some(sock.local_addr().ok()?.ip())
}

fn block_bytes(block_kib: u32) -> Result<u32> {
    let b = block_kib.checked_mul(1024).context("block size overflow")?;
    if b == 0 || b > aerodrop_core::protocol::MAX_BLOCK {
        bail!("--block-kib out of range (1..=16384)");
    }
    Ok(b)
}

fn ephemeral_identity(tag: &str) -> Result<(PathBuf, Identity)> {
    let dir = std::env::temp_dir().join(format!(
        "aerodrop-bench-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos()
    ));
    let id = Identity::load_or_create(&dir)?;
    Ok((dir, id))
}

async fn selftest_once(
    bytes: u64,
    streams: usize,
    block_size: u32,
    incompressible: bool,
    no_compress: bool,
) -> Result<(u64, f64)> {
    let (_rdir, _rid) = ephemeral_identity("recv")?;
    let dir = _rdir.clone();
    let (etx, mut erx) = mpsc::unbounded_channel::<Event>();
    let mut cfg = ServiceConfig::new("aero-bench-selftest", dir);
    cfg.bind = IpAddr::from([127, 0, 0, 1]);
    cfg.port = 0;
    cfg.advertise_ip = Some(IpAddr::from([127, 0, 0, 1]));
    cfg.enable_mdns = false;
    cfg.discard = true;
    cfg.streams = streams;
    let handle = Service::start(cfg, etx).await?;
    // auto-accept offers
    let h2 = handle.clone();
    tokio::spawn(async move {
        while let Some(ev) = erx.recv().await {
            if let Event::Offer { transfer_id, .. } = ev {
                h2.respond_offer(transfer_id, true);
            }
        }
    });
    let qr = handle.pairing_qr();
    let (_cdir, client_id) = ephemeral_identity("client")?;
    let hello_base = HelloParams {
        name: "aero-bench".into(),
        device_id: hex::encode(client_id.fingerprint()),
        auth: None,
        server_fp: Some(client_id.fingerprint()),
        listen_port: 47820,
    };
    let paired = pair(qr.addr, qr.fp, qr.token, &hello_base).await?;
    let mut hello = hello_base.clone();
    hello.auth = Some(paired.auth);
    let entries = vec![Entry {
        rel_path: "bench.bin".into(),
        is_dir: false,
        size: bytes,
    }];
    let src: Arc<dyn BlockSource> = if incompressible {
        Arc::new(MemorySource::with_incompressible(bytes))
    } else {
        Arc::new(MemorySource::new(bytes))
    };
    let sources: Vec<Option<Arc<dyn BlockSource>>> = vec![Some(src)];
    let t0 = Instant::now();
    let sent = connect_and_send(
        qr.addr,
        qr.fp,
        &hello,
        entries,
        sources,
        SendOpts {
            progress: None,
            streams,
            block_size,
            disable_compression: no_compress,
            force_v3: false,
            control: None,
            on_paired: None,
        },
    )
    .await?;
    let secs = t0.elapsed().as_secs_f64();
    handle.shutdown();
    match sent {
        aerodrop_core::SendOutcome::Sent { bytes: n } if n == bytes => Ok((n, secs)),
        aerodrop_core::SendOutcome::Sent { bytes: n } => bail!("short send: {n}"),
        aerodrop_core::SendOutcome::Rejected => bail!("selftest transfer rejected"),
    }
}

async fn serve(
    identity_dir: PathBuf,
    dest: PathBuf,
    bind: String,
    port: u16,
    discard: bool,
) -> Result<()> {
    let bind_ip: IpAddr = bind.parse().context("invalid --bind address")?;
    let accept_at: Arc<Mutex<Option<Instant>>> = Arc::new(Mutex::new(None));
    let mut cfg = ServiceConfig::new("aero-bench", identity_dir);
    cfg.bind = bind_ip;
    cfg.port = port;
    cfg.discard = discard;
    cfg.downloads_dir = Some(dest.clone());
    cfg.enable_mdns = true;
    {
        let slot = accept_at.clone();
        cfg.on_accepted = Some(Arc::new(move || {
            *slot.lock().unwrap() = Some(Instant::now());
        }));
    }
    // downloads go to identity_dir/downloads per service; bench dest handled by caller via symlink note:
    // keep service dest semantics: use dest as config subdir parent by creating identity there is separate.
    // We set config_dir = identity_dir; transfer lands in <identity_dir>/downloads. dest is accepted
    // for compatibility but files are reported from downloads; create dest marker dir.
    std::fs::create_dir_all(&dest)?;
    let (etx, mut erx) = mpsc::unbounded_channel::<Event>();
    let handle = Service::start(cfg, etx).await?;
    let fp = handle.fingerprint();
    let qr = handle.pairing_qr();
    println!("fingerprint={}", hex::encode(fp));
    println!("token={}", hex::encode(qr.token));
    let local = handle.local_addr();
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
    let mut received_bytes: u64 = 0;
    let mut outcome: Option<(bool, String)> = None;
    while let Some(ev) = erx.recv().await {
        match ev {
            Event::Offer { transfer_id, .. } => handle.respond_offer(transfer_id, true),
            Event::Progress {
                bytes,
                direction: Direction::Incoming,
                ..
            } => {
                received_bytes = bytes;
            }
            Event::Finished { ok, message, .. } => {
                outcome = Some((ok, message));
                break;
            }
            _ => {}
        }
    }
    let secs = accept_at
        .lock()
        .unwrap()
        .map(|t| t.elapsed().as_secs_f64())
        .unwrap_or_else(|| t0.elapsed().as_secs_f64());
    handle.shutdown();
    match outcome {
        Some((true, _)) => {
            let (mb, _) = rate(received_bytes, secs);
            println!("received {received_bytes} bytes in {secs:.3}s = {mb:.2} MB/s");
            Ok(())
        }
        Some((false, msg)) => bail!("transfer failed: {msg}"),
        None => bail!("serve ended without a transfer"),
    }
}

struct SendArgs {
    addr_s: Option<String>,
    fp_s: Option<String>,
    token_s: Option<String>,
    as_dir: Option<PathBuf>,
    target: Option<String>,
    identity_dir: Option<PathBuf>,
    name: Option<String>,
    bytes: Option<u64>,
    file: Option<PathBuf>,
    streams: u64,
    block_kib: u32,
}

async fn send(args: SendArgs) -> Result<()> {
    let SendArgs {
        addr_s,
        fp_s,
        token_s,
        as_dir,
        target,
        identity_dir,
        name,
        bytes,
        file,
        streams,
        block_kib,
    } = args;
    let block_size = block_bytes(block_kib)?;
    if target.is_some() && as_dir.is_none() {
        bail!("--target requires --as <identity-dir>");
    }
    let (addr, fp, hello) = if let Some(dir) = &as_dir {
        let identity = Identity::load_or_create(dir)?;
        let store = TrustStore::load_or_empty(dir)?;
        let devices = store.list();
        let ids: Vec<String> = devices.iter().map(|d| d.device_id.clone()).collect();
        let entry = if let Some(tid) = &target {
            devices
                .into_iter()
                .find(|d| &d.device_id == tid)
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "target {tid} not in trust store (trusted: {})",
                        ids.join(", ")
                    )
                })?
        } else if devices.is_empty() {
            bail!(
                "no trusted devices in {}, run `aero-bench pair` first",
                dir.display()
            );
        } else if devices.len() == 1 {
            devices.into_iter().next().expect("len checked")
        } else {
            bail!(
                "multiple trusted devices ({}); specify --target <device_id>",
                ids.join(", ")
            );
        };
        let addr: SocketAddr = match &addr_s {
            Some(s) => s.parse().context("invalid --addr (expected ip:port)")?,
            None => entry.last_addr.ok_or_else(|| {
                anyhow::anyhow!(
                    "trusted device {} has no last_addr; pass --addr ip:port",
                    entry.device_id
                )
            })?,
        };
        let fp = match &fp_s {
            Some(s) => parse_fp(s)?,
            None => entry.server_fp,
        };
        let hello = HelloParams {
            name: name.clone().unwrap_or_else(|| "aero-bench".into()),
            device_id: hex::encode(identity.fingerprint()),
            auth: Some(entry.auth),
            server_fp: Some(identity.fingerprint()),
            listen_port: 47820,
        };
        (addr, fp, hello)
    } else {
        let addr_s = addr_s
            .ok_or_else(|| anyhow::anyhow!("--addr is required (or use --as <identity-dir>)"))?;
        let fp_s =
            fp_s.ok_or_else(|| anyhow::anyhow!("--fp is required (or use --as <identity-dir>)"))?;
        let addr: SocketAddr = addr_s
            .parse()
            .context("invalid --addr (expected ip:port)")?;
        let fp = parse_fp(&fp_s)?;
        let identity = match &identity_dir {
            Some(d) => Identity::load_or_create(d)?,
            None => ephemeral_identity("send")?.1,
        };
        let mut hello = HelloParams {
            name: name.clone().unwrap_or_else(|| "aero-bench".into()),
            device_id: hex::encode(identity.fingerprint()),
            auth: None,
            server_fp: Some(identity.fingerprint()),
            // Bench sender never receives; advertised port is a placeholder for pairing.
            listen_port: 47820,
        };
        if let Some(tok) = &token_s {
            let paired = pair(addr, fp, parse_token(tok)?, &hello).await?;
            hello.auth = Some(paired.auth);
        }
        (addr, fp, hello)
    };
    let (entry_name, size, source): (String, u64, Arc<dyn BlockSource>) = if let Some(path) = &file
    {
        let fname = path
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "file".into());
        let src = FileSource::open(path).with_context(|| format!("open {path:?}"))?;
        let size = src.len();
        (name.clone().unwrap_or(fname), size, Arc::new(src))
    } else {
        let n = bytes.unwrap_or(536_870_912);
        (
            name.clone().unwrap_or_else(|| "bench.bin".into()),
            n,
            Arc::new(MemorySource::new(n)),
        )
    };
    let entries = vec![Entry {
        rel_path: entry_name.clone(),
        is_dir: false,
        size,
    }];
    let sources: Vec<Option<Arc<dyn BlockSource>>> = vec![Some(source)];
    let t0 = Instant::now();
    let outcome = connect_and_send(
        addr,
        fp,
        &hello,
        entries,
        sources,
        SendOpts {
            progress: None,
            streams: streams as usize,
            block_size,
            ..Default::default()
        },
    )
    .await?;
    let secs = t0.elapsed().as_secs_f64();
    match outcome {
        aerodrop_core::SendOutcome::Sent { bytes: n } => {
            let (mb, _) = rate(n, secs);
            println!("sent {n} bytes in {secs:.3}s = {mb:.2} MB/s");
            Ok(())
        }
        aerodrop_core::SendOutcome::Rejected => bail!("transfer rejected by receiver"),
    }
}

async fn pair_cmd(uri: String, identity_dir: Option<PathBuf>, name: Option<String>) -> Result<()> {
    let qr = PairingQr::parse(&uri)?;
    let dir = match identity_dir {
        Some(d) => d,
        None => ephemeral_identity("pair")?.0,
    };
    let identity = Identity::load_or_create(&dir)?;
    // Ephemeral listener just to advertise a real listen port for pairing.
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    let listen_port = listener.local_addr()?.port();
    let hello = HelloParams {
        name: name.unwrap_or_else(|| "aero-bench".into()),
        device_id: hex::encode(identity.fingerprint()),
        auth: None,
        server_fp: Some(identity.fingerprint()),
        listen_port,
    };
    let addr = SocketAddr::new(qr.ip, qr.port);
    let paired = pair(addr, qr.fp, qr.token, &hello).await?;
    let store = TrustStore::load_or_empty(&dir)?;
    store.upsert(TrustedDevice::new(
        paired.device_id.clone(),
        paired.name.clone(),
        qr.fp,
        paired.auth,
        Some(addr),
    ))?;
    println!("paired={}", paired.device_id);
    Ok(())
}

async fn update_cmd(check_only: bool) -> Result<()> {
    let current = env!("CARGO_PKG_VERSION");
    let check = tokio::task::spawn_blocking(move || check_for_update(UpdateKind::Bench, current))
        .await
        .context("update check task failed")??;
    match check {
        UpdateCheck::UpToDate { current, latest } => {
            println!("aero-bench v{current} is already up to date (latest: v{latest}).");
            Ok(())
        }
        UpdateCheck::Available(info) => {
            println!(
                "Update available: v{current} -> v{} ({}, {} bytes)",
                info.version, info.asset_name, info.asset_size
            );
            if check_only {
                println!("Run 'aero-bench update' to download and install.");
                return Ok(());
            }
            let installed = tokio::task::spawn_blocking(move || {
                let mut last_pct: Option<u64> = None;
                let staged = download_and_verify_update(&info, |done, total| {
                    if total > 0 {
                        let pct = (done.saturating_mul(100) / total).min(100);
                        if last_pct != Some(pct) && (pct == 100 || pct.is_multiple_of(10)) {
                            eprintln!("Downloading... {pct}% ({done}/{total} bytes)");
                            last_pct = Some(pct);
                        }
                    }
                })?;
                apply_staged_binary(&staged)
            })
            .await
            .context("update install task failed")??;
            println!(
                "Updated aero-bench to v{} (sha256: {}) at {}",
                installed.version,
                installed.sha256_hex,
                installed.exe_path.display()
            );
            Ok(())
        }
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    cleanup_old_binary();
    match Cli::parse().cmd {
        Cmd::License => {
            println!("{}", include_str!("../../../NOTICE"));
            println!("\n{}", include_str!("../../../LICENSE"));
            println!("\n{}", include_str!("../../../THIRD_PARTY_LICENSES.txt"));
            Ok(())
        }
        Cmd::Update { check } => update_cmd(check).await,
        Cmd::Pair {
            uri,
            identity_dir,
            name,
        } => pair_cmd(uri, identity_dir, name).await,
        Cmd::Selftest {
            bytes,
            streams,
            block_kib,
            sweep,
            incompressible,
            no_compress,
        } => {
            let block_size = block_bytes(block_kib)?;
            if sweep {
                let n = bytes.unwrap_or(268_435_456);
                let mut rows: Vec<(u64, u64, f64, f64, f64)> = Vec::new();
                for k in [1u64, 2, 4, 8] {
                    let (done, secs) =
                        selftest_once(n, k as usize, block_size, incompressible, no_compress)
                            .await?;
                    let (mb, mib) = rate(done, secs);
                    rows.push((k, done, secs, mb, mib));
                }
                let best = rows
                    .iter()
                    .enumerate()
                    .max_by(|a, b| {
                        a.1 .3
                            .partial_cmp(&b.1 .3)
                            .unwrap_or(std::cmp::Ordering::Equal)
                    })
                    .map(|(i, _)| i);
                for (i, (k, n, secs, mb, mib)) in rows.iter().enumerate() {
                    let mark = if Some(i) == best { "  best" } else { "" };
                    println!(
                        "K={k}  bytes={n}  time={secs:.3}s  {mb:.2} MB/s ({mib:.2} MiB/s){mark}"
                    );
                }
                Ok(())
            } else {
                let n = bytes.unwrap_or(536_870_912);
                let (done, secs) =
                    selftest_once(n, streams as usize, block_size, incompressible, no_compress)
                        .await?;
                let (mb, mib) = rate(done, secs);
                println!("selftest ok: {done} bytes in {secs:.3}s = {mb:.2} MB/s ({mib:.2} MiB/s)");
                Ok(())
            }
        }
        Cmd::Serve {
            identity_dir,
            dest,
            bind,
            port,
            discard,
        } => serve(identity_dir, dest, bind, port, discard).await,
        Cmd::Send {
            addr,
            fp,
            token,
            as_dir,
            target,
            identity_dir,
            name,
            bytes,
            file,
            streams,
            block_kib,
        } => {
            send(SendArgs {
                addr_s: addr,
                fp_s: fp,
                token_s: token,
                as_dir,
                target,
                identity_dir,
                name,
                bytes,
                file,
                streams,
                block_kib,
            })
            .await
        }
    }
}
