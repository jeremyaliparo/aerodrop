use crate::identity::Identity;
use crate::io::{BlockSource, FileSource};
use crate::pairing::PairingQr;
use crate::paths::sanitize_rel_path;
use crate::protocol::{read_message, write_message, Entry, Message, PROTOCOL_VERSION};
use crate::transfer::{
    connect_and_send, pair as pair_client, rand_bytes, receive_data_phase, HelloParams, ProgressFn,
    SendOutcome, ServerStream, DEFAULT_BLOCK_SIZE,
};
use crate::trust::{TrustStore, TrustedDevice};
use anyhow::{Context, Result};
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot};
use tokio::task::AbortHandle;

const MDNS_TYPE: &str = "_aerodrop._tcp.local.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Incoming,
    Outgoing,
}

#[derive(Debug, Clone)]
pub struct TrustedInfo {
    pub device_id: String,
    pub name: String,
    pub server_fp: [u8; 32],
    pub last_addr: Option<SocketAddr>,
    pub added_at_secs: u64,
    pub auto_accept: bool,
}

impl From<&TrustedDevice> for TrustedInfo {
    fn from(d: &TrustedDevice) -> Self {
        Self {
            device_id: d.device_id.clone(),
            name: d.name.clone(),
            server_fp: d.server_fp,
            last_addr: d.last_addr,
            added_at_secs: d.added_at_secs,
            auto_accept: d.auto_accept,
        }
    }
}

#[derive(Debug, Clone)]
pub struct PeerInfo {
    pub device_id: String,
    pub name: String,
    pub addr: SocketAddr,
    pub server_fp: Option<[u8; 32]>,
    pub trusted: bool,
}

#[derive(Debug, Clone)]
pub struct PairingQrInfo {
    pub uri: String,
    pub addr: SocketAddr,
    pub fp: [u8; 32],
    pub token: [u8; 32],
    pub device_id: String,
    pub name: String,
}

#[derive(Debug, Clone)]
pub enum Event {
    Peers(Vec<PeerInfo>),
    Trusted(Vec<TrustedInfo>),
    PairingQr(PairingQrInfo),
    Offer {
        transfer_id: u64,
        from_device_id: String,
        from_name: String,
        entries: Vec<Entry>,
        total_bytes: u64,
    },
    Progress {
        transfer_id: u64,
        direction: Direction,
        target: String,
        bytes: u64,
        total: u64,
    },
    Finished {
        transfer_id: u64,
        direction: Direction,
        target: String,
        ok: bool,
        message: String,
    },
    Paired(TrustedInfo),
    Error(String),
}

pub struct ServiceConfig {
    pub name: String,
    pub config_dir: PathBuf,
    pub bind: IpAddr,
    pub port: u16,
    pub advertise_ip: Option<IpAddr>,
    pub enable_mdns: bool,
    pub streams: usize,
    pub discard: bool,
    pub downloads_dir: Option<PathBuf>,
    pub on_accepted: Option<Arc<dyn Fn() + Send + Sync>>,
    pub receive_target: Option<Arc<dyn crate::target::ReceiveTarget>>,
}

/// One file to send, with an explicit relative path (validated before sending).
#[derive(Clone)]
pub struct SendItem {
    pub rel_path: String,
    pub size: u64,
    pub source: Arc<dyn BlockSource>,
}

impl ServiceConfig {
    pub fn new(name: &str, config_dir: PathBuf) -> Self {
        Self {
            name: name.to_string(),
            config_dir,
            bind: IpAddr::from([0, 0, 0, 0]),
            port: 0,
            advertise_ip: None,
            enable_mdns: true,
            streams: crate::transfer::DEFAULT_STREAMS,
            discard: false,
            downloads_dir: None,
            on_accepted: None,
            receive_target: None,
        }
    }
}

enum Command {
    Send {
        target: String,
        paths: Vec<PathBuf>,
    },
    SendItems {
        target: String,
        items: Vec<SendItem>,
    },
}

struct Shared {
    config: ServiceConfig,
    identity: Identity,
    device_id: String,
    store: Arc<TrustStore>,
    pair_token: Mutex<[u8; 32]>,
    addr: SocketAddr,
    events: mpsc::UnboundedSender<Event>,
    attach_map: Arc<Mutex<HashMap<[u8; 16], mpsc::UnboundedSender<ServerStream>>>>,
    offers: Mutex<HashMap<u64, oneshot::Sender<bool>>>,
    active: Mutex<Option<String>>,
    next_transfer: AtomicU64,
    peers: Mutex<Vec<PeerInfo>>,
    shutdown: AtomicBool,
    abort_handles: Mutex<Vec<AbortHandle>>,
    mdns: Mutex<Option<mdns_sd::ServiceDaemon>>,
}

impl Shared {
    fn emit(&self, ev: Event) {
        let _ = self.events.send(ev);
    }
    fn emit_trusted(&self) {
        let list: Vec<TrustedInfo> = self.store.list().iter().map(TrustedInfo::from).collect();
        self.emit(Event::Trusted(list));
    }
    fn downloads_dir(&self) -> PathBuf {
        self.config
            .downloads_dir
            .clone()
            .unwrap_or_else(|| self.config.config_dir.join("downloads"))
    }
    fn qr_info(&self) -> PairingQrInfo {
        let token = *self.pair_token.lock().unwrap();
        let ip = self.config.advertise_ip.unwrap_or_else(|| {
            if self.addr.ip().is_unspecified() {
                IpAddr::from([127, 0, 0, 1])
            } else {
                self.addr.ip()
            }
        });
        let qr = PairingQr {
            ip,
            port: self.addr.port(),
            fp: self.identity.fingerprint(),
            token,
            id: self.device_id.clone(),
            name: self.config.name.clone(),
        };
        PairingQrInfo {
            uri: qr.uri(),
            addr: SocketAddr::new(ip, self.addr.port()),
            fp: qr.fp,
            token,
            device_id: self.device_id.clone(),
            name: self.config.name.clone(),
        }
    }
    fn rotate_pair_token(&self) {
        let mut guard = self.pair_token.lock().unwrap();
        let mut next: [u8; 32] = rand_bytes();
        if next == *guard {
            next = rand_bytes();
        }
        *guard = next;
    }
}

#[derive(Clone)]
pub struct ServiceHandle {
    shared: Arc<Shared>,
    cmd_tx: mpsc::UnboundedSender<Command>,
}

impl ServiceHandle {
    pub fn local_addr(&self) -> SocketAddr {
        self.shared.addr
    }
    pub fn device_id(&self) -> String {
        self.shared.device_id.clone()
    }
    pub fn fingerprint(&self) -> [u8; 32] {
        self.shared.identity.fingerprint()
    }
    pub fn pairing_qr(&self) -> PairingQrInfo {
        self.shared.qr_info()
    }
    pub fn refresh_pair_token(&self) -> PairingQrInfo {
        self.shared.rotate_pair_token();
        let info = self.shared.qr_info();
        self.shared.emit(Event::PairingQr(info.clone()));
        info
    }
    pub fn respond_offer(&self, transfer_id: u64, accept: bool) {
        if let Some(tx) = self.shared.offers.lock().unwrap().remove(&transfer_id) {
            let _ = tx.send(accept);
        }
    }
    pub fn send_items(&self, target_device_id: String, items: Vec<SendItem>) {
        for item in &items {
            if let Err(e) = sanitize_rel_path(&item.rel_path) {
                let transfer_id = self.shared.next_transfer.fetch_add(1, Ordering::SeqCst);
                let msg = format!("invalid path {:?}: {e:#}", item.rel_path);
                self.shared.emit(Event::Error(msg.clone()));
                self.shared.emit(Event::Finished {
                    transfer_id,
                    direction: Direction::Outgoing,
                    target: target_device_id.clone(),
                    ok: false,
                    message: msg,
                });
                return;
            }
        }
        let _ = self.cmd_tx.send(Command::SendItems {
            target: target_device_id,
            items,
        });
    }
    pub fn send_files(&self, target_device_id: String, paths: Vec<PathBuf>) {
        let _ = self.cmd_tx.send(Command::Send {
            target: target_device_id,
            paths,
        });
    }
    pub fn set_auto_accept(&self, device_id: &str, auto_accept: bool) -> Result<()> {
        if self.shared.store.set_auto_accept(device_id, auto_accept)? {
            self.shared.emit_trusted();
            Ok(())
        } else {
            Err(anyhow::anyhow!("unknown device"))
        }
    }
    pub fn remove_trusted(&self, device_id: &str) {
        match self.shared.store.remove(device_id) {
            Ok(_) => self.shared.emit_trusted(),
            Err(e) => self
                .shared
                .emit(Event::Error(format!("remove trusted failed: {e:#}"))),
        }
    }
    pub fn trusted(&self) -> Vec<TrustedInfo> {
        self.shared
            .store
            .list()
            .iter()
            .map(TrustedInfo::from)
            .collect()
    }
    pub fn peers(&self) -> Vec<PeerInfo> {
        self.shared.peers.lock().unwrap().clone()
    }
    pub fn shutdown(&self) {
        self.shared.shutdown.store(true, Ordering::SeqCst);
        // Stop the mDNS daemon thread so it doesn't outlive the service.
        if let Some(daemon) = self.shared.mdns.lock().unwrap().take() {
            let _ = daemon.shutdown();
        }
        for h in self.shared.abort_handles.lock().unwrap().drain(..) {
            h.abort();
        }
    }
    /// Pair this device with a server described by its QR info; stores the result.
    pub async fn pair_with(&self, qr: &PairingQrInfo) -> Result<TrustedInfo> {
        let hello = HelloParams {
            name: self.shared.config.name.clone(),
            device_id: self.shared.device_id.clone(),
            auth: None,
            server_fp: Some(self.fingerprint()),
            listen_port: self.shared.addr.port(),
        };
        let paired = pair_client(qr.addr, qr.fp, qr.token, &hello).await?;
        let device = TrustedDevice::new(
            paired.device_id.clone(),
            paired.name.clone(),
            qr.fp,
            paired.auth,
            Some(qr.addr),
        );
        self.shared.store.upsert(device.clone())?;
        let info = TrustedInfo::from(&device);
        self.shared.emit_trusted();
        self.shared.emit(Event::Paired(info.clone()));
        Ok(info)
    }
}

pub struct Service;

impl Service {
    pub async fn start(
        config: ServiceConfig,
        events: mpsc::UnboundedSender<Event>,
    ) -> Result<ServiceHandle> {
        std::fs::create_dir_all(&config.config_dir)?;
        let identity = Identity::load_or_create(&config.config_dir)?;
        let device_id = hex::encode(identity.fingerprint());
        let store = Arc::new(TrustStore::load_or_empty(&config.config_dir)?);
        let listener = TcpListener::bind((config.bind, config.port)).await?;
        let addr = listener.local_addr()?;
        if !config.discard {
            let dl = config
                .downloads_dir
                .clone()
                .unwrap_or_else(|| config.config_dir.join("downloads"));
            std::fs::create_dir_all(dl)?;
        }
        let shared = Arc::new(Shared {
            config,
            identity,
            device_id,
            store,
            pair_token: Mutex::new(rand_bytes()),
            addr,
            events,
            attach_map: Arc::new(Mutex::new(HashMap::new())),
            offers: Mutex::new(HashMap::new()),
            active: Mutex::new(None),
            next_transfer: AtomicU64::new(1),
            peers: Mutex::new(Vec::new()),
            shutdown: AtomicBool::new(false),
            abort_handles: Mutex::new(Vec::new()),
            mdns: Mutex::new(None),
        });
        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<Command>();
        let handle = ServiceHandle {
            shared: shared.clone(),
            cmd_tx,
        };

        let tls_cfg = crate::tls::server_config(&shared.identity)?;
        let accept_task = tokio::spawn(accept_loop(listener, shared.clone(), tls_cfg));
        shared
            .abort_handles
            .lock()
            .unwrap()
            .push(accept_task.abort_handle());

        let cmd_shared_arc = shared.clone();
        shared.abort_handles.lock().unwrap().push(
            tokio::spawn(async move {
                let shared = cmd_shared_arc;
                while let Some(cmd) = cmd_rx.recv().await {
                    match cmd {
                        Command::Send { target, paths } => {
                            let sh = shared.clone();
                            tokio::spawn(async move {
                                outbound(sh, target, paths).await;
                            });
                        }
                        Command::SendItems { target, items } => {
                            let sh = shared.clone();
                            tokio::spawn(async move {
                                outbound_items(sh, target, items).await;
                            });
                        }
                    }
                }
            })
            .abort_handle(),
        );

        if shared.config.enable_mdns {
            match mdns_task(shared.clone()) {
                Ok((task, daemon)) => {
                    *shared.mdns.lock().unwrap() = Some(daemon);
                    shared
                        .abort_handles
                        .lock()
                        .unwrap()
                        .push(task.abort_handle());
                }
                Err(e) => shared.emit(Event::Error(format!("mdns unavailable: {e:#}"))),
            }
        }
        Ok(handle)
    }
}

async fn accept_loop(listener: TcpListener, shared: Arc<Shared>, cfg: Arc<rustls::ServerConfig>) {
    let acceptor = tokio_rustls::TlsAcceptor::from(cfg);
    while !shared.shutdown.load(Ordering::SeqCst) {
        match listener.accept().await {
            Ok((tcp, _)) => {
                crate::transfer::tune_tcp(&tcp);
                let sh = shared.clone();
                let acc = acceptor.clone();
                tokio::spawn(async move {
                    handle_conn(tcp, acc, sh).await;
                });
            }
            Err(_) => {
                if shared.shutdown.load(Ordering::SeqCst) {
                    break;
                }
            }
        }
    }
}

async fn handle_conn(tcp: TcpStream, acceptor: tokio_rustls::TlsAcceptor, shared: Arc<Shared>) {
    let peer = tcp.peer_addr().ok();
    let mut stream = match tokio::time::timeout(Duration::from_secs(5), acceptor.accept(tcp)).await
    {
        Ok(Ok(s)) => s,
        _ => return,
    };
    let first = match tokio::time::timeout(Duration::from_secs(5), read_message(&mut stream)).await
    {
        Ok(Ok(m)) => m,
        _ => return,
    };
    match first {
        Message::Attach { token } => {
            let tx = shared.attach_map.lock().unwrap().get(&token).cloned();
            if let Some(tx) = tx {
                let _ = tx.send(stream);
            }
            // unknown token: drop stream (close)
        }
        Message::Hello {
            version,
            name,
            device_id,
            auth,
            server_fp,
            listen_port,
        } => {
            handle_hello(
                stream,
                shared,
                peer,
                version,
                name,
                device_id,
                auth,
                server_fp,
                listen_port,
            )
            .await;
        }
        _ => {}
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_hello<S>(
    mut stream: S,
    shared: Arc<Shared>,
    peer: Option<SocketAddr>,
    version: u16,
    name: String,
    device_id: String,
    auth: Option<[u8; 32]>,
    server_fp: Option<[u8; 32]>,
    listen_port: u16,
) where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    if version != PROTOCOL_VERSION {
        let _ = write_message(
            &mut stream,
            &Message::Done {
                ok: false,
                message: Some("version".into()),
            },
        )
        .await;
        return;
    }
    let peer_ip = peer.map(|a| a.ip());
    // Pairing path.
    let is_pair_token = matches!(auth, Some(a) if a == *shared.pair_token.lock().unwrap());
    if is_pair_token {
        let (Some(server_fp), true) = (server_fp, listen_port > 0) else {
            let _ = write_message(
                &mut stream,
                &Message::Done {
                    ok: false,
                    message: Some("unauthorized".into()),
                },
            )
            .await;
            return;
        };
        // Check + rotate under one lock so a second concurrent Hello with the
        // same token cannot also pair.
        let new_auth = {
            let mut guard = shared.pair_token.lock().unwrap();
            if auth != Some(*guard) {
                None
            } else {
                let cur = *guard;
                let mut auth_new: [u8; 32] = rand_bytes();
                while auth_new == cur {
                    auth_new = rand_bytes();
                }
                let mut rotated: [u8; 32] = rand_bytes();
                while rotated == cur || rotated == auth_new {
                    rotated = rand_bytes();
                }
                *guard = rotated;
                Some(auth_new)
            }
        };
        let Some(new_auth) = new_auth else {
            let _ = write_message(
                &mut stream,
                &Message::Done {
                    ok: false,
                    message: Some("unauthorized".into()),
                },
            )
            .await;
            return;
        };
        let last = peer_ip.map(|ip| SocketAddr::new(ip, listen_port));
        let device = TrustedDevice::new(device_id.clone(), name.clone(), server_fp, new_auth, last);
        if let Err(e) = shared.store.upsert(device.clone()) {
            shared.emit(Event::Error(format!("pairing store failed: {e:#}")));
            let _ = write_message(
                &mut stream,
                &Message::Done {
                    ok: false,
                    message: Some("internal".into()),
                },
            )
            .await;
            return;
        }
        let info = TrustedInfo::from(&device);
        let _ = write_message(
            &mut stream,
            &Message::Paired {
                device_id: shared.device_id.clone(),
                name: shared.config.name.clone(),
                auth: new_auth,
            },
        )
        .await;
        shared.emit_trusted();
        shared.emit(Event::PairingQr(shared.qr_info()));
        shared.emit(Event::Paired(info));
        return;
    }
    // Established path.
    let trusted = match auth {
        Some(a) => shared.store.find_by_auth(&a),
        None => None,
    };
    let Some(mut dev) = trusted else {
        let _ = write_message(
            &mut stream,
            &Message::Done {
                ok: false,
                message: Some("unauthorized".into()),
            },
        )
        .await;
        return;
    };
    if listen_port > 0 {
        if let Some(ip) = peer_ip {
            dev.last_addr = Some(SocketAddr::new(ip, listen_port));
            if let Err(e) = shared.store.upsert(dev.clone()) {
                shared.emit(Event::Error(format!("trusted store failed: {e:#}")));
            }
            shared.emit_trusted();
        }
    }
    // Busy gate.
    let is_busy = {
        let mut active = shared.active.lock().unwrap();
        if active.is_some() {
            true
        } else {
            *active = Some(device_id.clone());
            false
        }
    };
    if is_busy {
        let _ = write_message(
            &mut stream,
            &Message::Done {
                ok: false,
                message: Some("busy".into()),
            },
        )
        .await;
        return;
    }
    session(
        stream,
        shared.clone(),
        name,
        dev.device_id.clone(),
        dev.auto_accept,
    )
    .await;
    let mut active = shared.active.lock().unwrap();
    if active.as_deref() == Some(dev.device_id.as_str()) {
        *active = None;
    }
}

async fn session<S>(
    mut stream: S,
    shared: Arc<Shared>,
    from_name: String,
    from_id: String,
    auto_accept: bool,
) where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let offer = match tokio::time::timeout(Duration::from_secs(30), read_message(&mut stream)).await
    {
        Ok(Ok(Message::Offer {
            entries,
            block_size,
        })) => (entries, block_size),
        _ => return,
    };
    let (entries, block_size) = offer;
    let mut sanitized = Vec::with_capacity(entries.len());
    for e in &entries {
        match sanitize_rel_path(&e.rel_path) {
            Ok(s) => sanitized.push(s),
            Err(_) => {
                let _ = write_message(
                    &mut stream,
                    &Message::Accept {
                        accept: false,
                        token: [0; 16],
                    },
                )
                .await;
                return;
            }
        }
    }
    let transfer_id = shared.next_transfer.fetch_add(1, Ordering::SeqCst);
    let total_bytes: u64 = entries.iter().filter(|e| !e.is_dir).map(|e| e.size).sum();
    let accept = if auto_accept {
        true
    } else {
        let (tx, rx) = oneshot::channel::<bool>();
        shared.offers.lock().unwrap().insert(transfer_id, tx);
        shared.emit(Event::Offer {
            transfer_id,
            from_device_id: from_id.clone(),
            from_name: from_name.clone(),
            entries: entries.clone(),
            total_bytes,
        });
        let accept = tokio::time::timeout(Duration::from_secs(60), rx)
            .await
            .ok()
            .and_then(|r| r.ok())
            .unwrap_or(false);
        // Drop the pending entry on timeout (respond_offer removes it on response).
        shared.offers.lock().unwrap().remove(&transfer_id);
        accept
    };
    if !accept {
        let _ = write_message(
            &mut stream,
            &Message::Accept {
                accept: false,
                token: [0; 16],
            },
        )
        .await;
        return;
    }
    let token: [u8; 16] = rand_bytes();
    let (attach_tx, attach_rx) = mpsc::unbounded_channel::<ServerStream>();
    shared.attach_map.lock().unwrap().insert(token, attach_tx);
    let progress: ProgressFn = {
        let sh = shared.clone();
        let target = from_name.clone();
        Arc::new(move |bytes: u64| {
            sh.emit(Event::Progress {
                transfer_id,
                direction: Direction::Incoming,
                target: target.clone(),
                bytes,
                total: total_bytes,
            });
        })
    };
    let result = receive_data_phase(
        stream,
        &entries,
        &sanitized,
        block_size,
        token,
        attach_rx,
        crate::transfer::DataPhaseOpts {
            dest_root: shared.downloads_dir(),
            discard: shared.config.discard,
            progress: Some(progress),
            on_accepted: shared.config.on_accepted.clone(),
            target: shared.config.receive_target.clone(),
        },
    )
    .await;
    shared.attach_map.lock().unwrap().remove(&token);
    match result {
        Ok(_) => shared.emit(Event::Finished {
            transfer_id,
            direction: Direction::Incoming,
            target: from_name,
            ok: true,
            message: String::new(),
        }),
        Err(e) => shared.emit(Event::Finished {
            transfer_id,
            direction: Direction::Incoming,
            target: from_name,
            ok: false,
            message: format!("{e:#}"),
        }),
    }
}

// ---------------- outbound ----------------

type Expanded = (Vec<Entry>, Vec<Option<Arc<dyn BlockSource>>>);

fn expand_paths(paths: &[PathBuf]) -> Result<Expanded> {
    let mut entries = Vec::new();
    let mut sources: Vec<Option<Arc<dyn BlockSource>>> = Vec::new();
    fn walk(
        root: &Path,
        rel: String,
        entries: &mut Vec<Entry>,
        sources: &mut Vec<Option<Arc<dyn BlockSource>>>,
    ) -> Result<()> {
        let ft = std::fs::symlink_metadata(root)?.file_type();
        if ft.is_symlink() {
            return Ok(());
        }
        if ft.is_file() {
            let src = FileSource::open(root)?;
            entries.push(Entry {
                rel_path: rel,
                is_dir: false,
                size: src.len(),
            });
            sources.push(Some(Arc::new(src)));
            return Ok(());
        }
        if ft.is_dir() {
            entries.push(Entry {
                rel_path: rel.clone(),
                is_dir: true,
                size: 0,
            });
            sources.push(None);
            let mut children: Vec<PathBuf> = Vec::new();
            for entry in std::fs::read_dir(root)? {
                children.push(entry?.path());
            }
            children.sort();
            for child in children {
                let name = child
                    .file_name()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default();
                walk(&child, format!("{rel}/{name}"), entries, sources)?;
            }
        }
        Ok(())
    }
    for p in paths {
        let ft = std::fs::symlink_metadata(p)?.file_type();
        if ft.is_symlink() {
            continue;
        }
        let base = p
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "file".into());
        walk(p, base, &mut entries, &mut sources)?;
    }
    Ok((entries, sources))
}

async fn outbound_items(shared: Arc<Shared>, target_id: String, items: Vec<SendItem>) {
    let mut entries = Vec::with_capacity(items.len());
    let mut sources: Vec<Option<Arc<dyn BlockSource>>> = Vec::with_capacity(items.len());
    for item in items {
        entries.push(Entry {
            rel_path: item.rel_path,
            is_dir: false,
            size: item.size,
        });
        sources.push(Some(item.source));
    }
    outbound_entries(shared, target_id, entries, sources).await;
}

async fn outbound(shared: Arc<Shared>, target_id: String, paths: Vec<PathBuf>) {
    match expand_paths(&paths) {
        Ok((entries, sources)) => outbound_entries(shared, target_id, entries, sources).await,
        Err(e) => {
            let transfer_id = shared.next_transfer.fetch_add(1, Ordering::SeqCst);
            shared.emit(Event::Finished {
                transfer_id,
                direction: Direction::Outgoing,
                target: target_id,
                ok: false,
                message: format!("expand failed: {e:#}"),
            });
        }
    }
}

async fn outbound_entries(
    shared: Arc<Shared>,
    target_id: String,
    entries: Vec<Entry>,
    sources: Vec<Option<Arc<dyn BlockSource>>>,
) {
    let transfer_id = shared.next_transfer.fetch_add(1, Ordering::SeqCst);
    let finish = |ok: bool, message: String| Event::Finished {
        transfer_id,
        direction: Direction::Outgoing,
        target: target_id.clone(),
        ok,
        message,
    };
    let trusted = shared.store.find_by_id(&target_id);
    let Some(trusted) = trusted else {
        shared.emit(finish(false, "unknown target".into()));
        return;
    };
    let addr = trusted.last_addr.or_else(|| {
        shared
            .peers
            .lock()
            .unwrap()
            .iter()
            .find(|p| p.device_id == target_id)
            .map(|p| p.addr)
    });
    let Some(addr) = addr else {
        shared.emit(finish(false, "target address unknown".into()));
        return;
    };
    let total: u64 = entries.iter().filter(|e| !e.is_dir).map(|e| e.size).sum();
    let hello = HelloParams {
        name: shared.config.name.clone(),
        device_id: shared.device_id.clone(),
        auth: Some(trusted.auth),
        server_fp: Some(shared.identity.fingerprint()),
        listen_port: shared.addr.port(),
    };
    let progress: ProgressFn = {
        let sh = shared.clone();
        let target = target_id.clone();
        Arc::new(move |bytes: u64| {
            sh.emit(Event::Progress {
                transfer_id,
                direction: Direction::Outgoing,
                target: target.clone(),
                bytes,
                total,
            });
        })
    };
    let result = connect_and_send(
        addr,
        trusted.server_fp,
        &hello,
        entries,
        sources,
        crate::transfer::SendOpts {
            progress: Some(progress),
            streams: shared.config.streams.max(1),
            block_size: DEFAULT_BLOCK_SIZE,
        },
    )
    .await;
    match result {
        Ok(SendOutcome::Sent { .. }) => shared.emit(finish(true, String::new())),
        Ok(SendOutcome::Rejected) => shared.emit(finish(false, "declined".into())),
        Err(e) => shared.emit(finish(false, format!("{e:#}"))),
    }
}

// ---------------- mDNS (thin) ----------------

fn mdns_task(shared: Arc<Shared>) -> Result<(tokio::task::JoinHandle<()>, mdns_sd::ServiceDaemon)> {
    use mdns_sd::{ServiceDaemon, ServiceEvent, ServiceInfo};
    let daemon = ServiceDaemon::new().context("mdns daemon")?;
    let advertise = shared
        .config
        .advertise_ip
        .filter(|_| !shared.addr.ip().is_unspecified())
        .unwrap_or_else(|| {
            if shared.addr.ip().is_unspecified() {
                IpAddr::from([127, 0, 0, 1])
            } else {
                shared.addr.ip()
            }
        });
    let instance = shared.device_id[..8.min(shared.device_id.len())].to_string();
    // Hostname labels must stay <64 chars; the full 64-char hex device_id would panic mdns-sd.
    let hostname = format!("{instance}.local.");
    let props: [(&str, &str); 4] = [
        ("id", &shared.device_id),
        ("n", &shared.config.name),
        ("fp", &hex::encode(shared.identity.fingerprint())),
        ("ver", "3"),
    ];
    let info = ServiceInfo::new(
        "_aerodrop._tcp.local.",
        &instance,
        &hostname,
        advertise,
        shared.addr.port(),
        &props[..],
    )
    .context("mdns service info")?
    .enable_addr_auto();
    daemon.register(info).context("mdns register")?;
    let receiver = daemon.browse(MDNS_TYPE).context("mdns browse")?;
    let daemon2 = daemon.clone();
    let task = tokio::spawn(async move {
        let _guard = daemon2;
        while let Ok(ev) = receiver.recv_async().await {
            if let ServiceEvent::ServiceRemoved(_, fullname) = &ev {
                // fullname starts with the instance name (first 8 hex chars of device_id).
                let instance = fullname.split('.').next().unwrap_or("");
                let mut peers = shared.peers.lock().unwrap();
                let before = peers.len();
                peers.retain(|p| !p.device_id.starts_with(instance) || instance.is_empty());
                if peers.len() != before {
                    drop(peers);
                    shared.emit(Event::Peers(shared.peers.lock().unwrap().clone()));
                }
                continue;
            }
            if let ServiceEvent::ServiceResolved(info) = ev {
                let id = info.get_property_val_str("id").unwrap_or("").to_string();
                if id.is_empty() || id == shared.device_id {
                    continue;
                }
                let name = info.get_property_val_str("n").unwrap_or("").to_string();
                let fp = info
                    .get_property_val_str("fp")
                    .and_then(|h| hex::decode(h).ok())
                    .and_then(|v| v.try_into().ok());
                let ip = info
                    .get_addresses()
                    .iter()
                    .find(|a| a.is_ipv4())
                    .or_else(|| info.get_addresses().iter().next())
                    .copied();
                let Some(ip) = ip else { continue };
                let is_trusted = shared.store.find_by_id(&id).is_some();
                let peer = PeerInfo {
                    device_id: id,
                    name,
                    addr: SocketAddr::new(ip, info.get_port()),
                    server_fp: fp,
                    trusted: is_trusted,
                };
                {
                    let mut peers = shared.peers.lock().unwrap();
                    peers.retain(|p| p.device_id != peer.device_id);
                    peers.push(peer);
                }
                shared.emit(Event::Peers(shared.peers.lock().unwrap().clone()));
            }
        }
    });
    Ok((task, daemon))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::Identity;
    use crate::io::{BlockSource, FileSource, MemorySource};
    use crate::protocol::Entry;
    use crate::transfer::{pair, tls_client, HelloParams};
    use std::fs;
    use tokio::io::AsyncWriteExt as _;

    struct Node {
        handle: ServiceHandle,
        rx: mpsc::UnboundedReceiver<Event>,
        dir: tempfile::TempDir,
        accept: Arc<std::sync::atomic::AtomicU8>, // 1=accept, 0=decline, 2=hold
    }
    impl Node {
        fn downloads(&self) -> PathBuf {
            self.dir.path().join("downloads")
        }
    }

    async fn start_node(name: &str, discard: bool) -> Node {
        start_node_inner(name, discard, None).await
    }

    async fn start_node_recording(name: &str, calls: Arc<Mutex<Vec<String>>>) -> Node {
        start_node_inner(name, false, Some(calls)).await
    }

    async fn start_node_inner(
        name: &str,
        discard: bool,
        recording: Option<Arc<Mutex<Vec<String>>>>,
    ) -> Node {
        let dir = tempfile::tempdir().unwrap();
        let (etx, mut erx) = mpsc::unbounded_channel::<Event>();
        let (ftx, frx) = mpsc::unbounded_channel::<Event>();
        let mut cfg = ServiceConfig::new(name, dir.path().to_path_buf());
        cfg.bind = IpAddr::from([127, 0, 0, 1]);
        cfg.port = 0;
        cfg.advertise_ip = Some(IpAddr::from([127, 0, 0, 1]));
        cfg.enable_mdns = false;
        cfg.discard = discard;
        if let Some(calls) = recording {
            cfg.receive_target = Some(Arc::new(RecordingTarget {
                inner: crate::target::DirTarget::new(dir.path().join("downloads")),
                calls,
            }));
        }
        let handle = Service::start(cfg, etx).await.unwrap();
        let accept = Arc::new(std::sync::atomic::AtomicU8::new(1));
        {
            let h = handle.clone();
            let flag = accept.clone();
            tokio::spawn(async move {
                while let Some(ev) = erx.recv().await {
                    if let Event::Offer { transfer_id, .. } = &ev {
                        match flag.load(Ordering::SeqCst) {
                            1 => h.respond_offer(*transfer_id, true),
                            0 => h.respond_offer(*transfer_id, false),
                            _ => {} // hold: test responds manually
                        }
                    }
                    let _ = ftx.send(ev);
                }
            });
        }
        Node {
            handle,
            rx: frx,
            dir,
            accept,
        }
    }

    async fn wait_finished(
        rx: &mut mpsc::UnboundedReceiver<Event>,
        dir: Direction,
    ) -> (bool, String) {
        while let Some(ev) = rx.recv().await {
            if let Event::Finished {
                ok,
                message,
                direction,
                ..
            } = ev
            {
                if direction == dir {
                    return (ok, message);
                }
            }
        }
        panic!("event channel closed before Finished");
    }

    async fn wait_offer(rx: &mut mpsc::UnboundedReceiver<Event>) -> (u64, String, String) {
        while let Some(ev) = rx.recv().await {
            if let Event::Offer {
                transfer_id,
                from_device_id,
                from_name,
                ..
            } = ev
            {
                return (transfer_id, from_device_id, from_name);
            }
        }
        panic!("event channel closed before Offer");
    }

    async fn assert_no_offer(rx: &mut mpsc::UnboundedReceiver<Event>, dur: Duration) {
        let deadline = tokio::time::Instant::now() + dur;
        loop {
            let remain = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remain.is_zero() {
                return;
            }
            match tokio::time::timeout(remain, rx.recv()).await {
                Ok(Some(Event::Offer { .. })) => panic!("unexpected Offer event"),
                Ok(Some(_)) => continue,
                Ok(None) => return,
                Err(_) => return,
            }
        }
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

    fn patterned(n: usize, seed: usize) -> Vec<u8> {
        (0..n).map(|i| ((i * 31 + seed) % 251) as u8).collect()
    }

    async fn ephemeral_hello(name: &str) -> (tempfile::TempDir, HelloParams) {
        let td = tempfile::tempdir().unwrap();
        let id = Identity::load_or_create(td.path()).unwrap();
        let hello = HelloParams {
            name: name.into(),
            device_id: hex::encode(id.fingerprint()),
            auth: None,
            server_fp: Some(id.fingerprint()),
            listen_port: 47820,
        };
        (td, hello)
    }

    async fn paired_client(node: &Node, name: &str) -> (tempfile::TempDir, HelloParams, [u8; 32]) {
        let (td, mut hello) = ephemeral_hello(name).await;
        let qr = node.handle.pairing_qr();
        let paired = pair(qr.addr, qr.fp, qr.token, &hello).await.unwrap();
        hello.auth = Some(paired.auth);
        (td, hello, paired.auth)
    }

    #[tokio::test]
    async fn pairing_stores_and_bidirectional_send() {
        tokio::time::timeout(Duration::from_secs(15), async {
            let mut a = start_node("Alice", false).await;
            let mut b = start_node("Bob", false).await;
            let qr_old = a.handle.pairing_qr();
            let info = b.handle.pair_with(&qr_old).await.unwrap();
            assert_eq!(info.server_fp, a.handle.fingerprint());
            // A learned B (fp + last_addr with B's listen port)
            let b_in_a = a
                .handle
                .trusted()
                .into_iter()
                .find(|t| t.device_id == b.handle.device_id())
                .unwrap();
            assert_eq!(b_in_a.server_fp, b.handle.fingerprint());
            assert_eq!(
                b_in_a.last_addr.unwrap().port(),
                b.handle.local_addr().port()
            );
            assert_eq!(b_in_a.last_addr.unwrap().ip(), IpAddr::from([127, 0, 0, 1]));
            // B learned A
            let a_in_b = b
                .handle
                .trusted()
                .into_iter()
                .find(|t| t.device_id == a.handle.device_id())
                .unwrap();
            assert_eq!(a_in_b.server_fp, a.handle.fingerprint());
            // token rotated
            assert_ne!(a.handle.pairing_qr().token, qr_old.token);
            // stale token rejected
            let c = start_node("Carol", false).await;
            let err = c.handle.pair_with(&qr_old).await.unwrap_err();
            assert!(format!("{err:#}").contains("unauthorized"), "{err:#}");

            // B -> A
            let src = b.dir.path().join("hello.txt");
            fs::write(&src, b"hello from bob").unwrap();
            b.handle.send_files(a.handle.device_id(), vec![src]);
            let (ok, msg) = wait_finished(&mut b.rx, Direction::Outgoing).await;
            assert!(ok, "B->A finished: {msg}");
            assert_eq!(
                fs::read(a.downloads().join("hello.txt")).unwrap(),
                b"hello from bob"
            );

            // A -> B via last_addr (mDNS off)
            let src2 = a.dir.path().join("reply.txt");
            fs::write(&src2, b"reply from alice").unwrap();
            a.handle.send_files(b.handle.device_id(), vec![src2]);
            let (ok, msg) = wait_finished(&mut a.rx, Direction::Outgoing).await;
            assert!(ok, "A->B finished: {msg}");
            assert_eq!(
                fs::read(b.downloads().join("reply.txt")).unwrap(),
                b"reply from alice"
            );
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn wrong_auth_unauthorized_no_offer() {
        tokio::time::timeout(Duration::from_secs(15), async {
            let mut a = start_node("Alice", false).await;
            let (_td, mut hello) = ephemeral_hello("mallory").await;
            hello.auth = Some([9u8; 32]);
            let mut s = tls_client(a.handle.local_addr(), a.handle.fingerprint())
                .await
                .unwrap();
            write_message(&mut s, &hello.message(hello.auth))
                .await
                .unwrap();
            match read_message(&mut s).await.unwrap() {
                Message::Done { ok: false, message } => {
                    assert_eq!(message.as_deref(), Some("unauthorized"));
                }
                other => panic!("expected unauthorized Done, got {other:?}"),
            }
            assert_no_offer(&mut a.rx, Duration::from_millis(300)).await;
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn decline_offer_nothing_written() {
        tokio::time::timeout(Duration::from_secs(15), async {
            let a = start_node("Alice", false).await;
            let mut b = start_node("Bob", false).await;
            b.handle.pair_with(&a.handle.pairing_qr()).await.unwrap();
            a.accept.store(0, Ordering::SeqCst);
            let src = b.dir.path().join("nope.txt");
            fs::write(&src, b"secret").unwrap();
            b.handle.send_files(a.handle.device_id(), vec![src]);
            let (ok, msg) = wait_finished(&mut b.rx, Direction::Outgoing).await;
            assert!(!ok);
            assert_eq!(msg, "declined");
            assert!(!a.downloads().join("nope.txt").exists());
            assert!(walk_parts(&a.downloads()).is_empty());
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn unknown_target_send_fails_locally_no_offer() {
        tokio::time::timeout(Duration::from_secs(15), async {
            let mut a = start_node("Alice", false).await;
            let mut c = start_node("Carol", false).await;
            let src = c.dir.path().join("x.txt");
            fs::write(&src, b"x").unwrap();
            c.handle.send_files(a.handle.device_id(), vec![src]);
            let (ok, _msg) = wait_finished(&mut c.rx, Direction::Outgoing).await;
            assert!(!ok);
            assert_no_offer(&mut a.rx, Duration::from_millis(300)).await;
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn silent_and_wrong_attach_do_not_block() {
        tokio::time::timeout(Duration::from_secs(15), async {
            let a = start_node("Alice", false).await;
            let mut b = start_node("Bob", false).await;
            b.handle.pair_with(&a.handle.pairing_qr()).await.unwrap();
            // silent TCP connection held open
            let _silent = TcpStream::connect(a.handle.local_addr()).await.unwrap();
            // wrong-token Attach
            let mut bad = tls_client(a.handle.local_addr(), a.handle.fingerprint())
                .await
                .unwrap();
            write_message(&mut bad, &Message::Attach { token: [7u8; 16] })
                .await
                .unwrap();
            drop(bad);
            let src = b.dir.path().join("real.txt");
            fs::write(&src, patterned(2 * 1024 * 1024 + 5, 3)).unwrap();
            b.handle.send_files(a.handle.device_id(), vec![src.clone()]);
            let (ok, msg) = wait_finished(&mut b.rx, Direction::Outgoing).await;
            assert!(ok, "{msg}");
            assert_eq!(
                fs::read(a.downloads().join("real.txt")).unwrap(),
                patterned(2 * 1024 * 1024 + 5, 3)
            );
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn busy_second_sender_rejected() {
        tokio::time::timeout(Duration::from_secs(15), async {
            let mut a = start_node("Alice", false).await;
            let mut b = start_node("Bob", false).await;
            let c = start_node("Carol", false).await;
            b.handle.pair_with(&a.handle.pairing_qr()).await.unwrap();
            c.handle.pair_with(&a.handle.pairing_qr()).await.unwrap();
            a.accept.store(2, Ordering::SeqCst); // hold B's offer
            let src = b.dir.path().join("held.txt");
            fs::write(&src, b"held").unwrap();
            b.handle.send_files(a.handle.device_id(), vec![src]);
            let (tid, _from, _name) = wait_offer(&mut a.rx).await;
            // Carol (trusted) tries now -> busy
            // auth is internal-only now; read it from Carol's on-disk store.
            let auth = crate::trust::TrustStore::load_or_empty(c.dir.path())
                .unwrap()
                .find_by_id(&a.handle.device_id())
                .unwrap()
                .auth;
            let hello = HelloParams {
                name: "Carol".into(),
                device_id: c.handle.device_id(),
                auth: Some(auth),
                server_fp: Some(c.handle.fingerprint()),
                listen_port: c.handle.local_addr().port(),
            };
            let err = connect_and_send(
                a.handle.local_addr(),
                a.handle.fingerprint(),
                &hello,
                vec![],
                vec![],
                crate::transfer::SendOpts {
                    progress: None,
                    streams: 1,
                    block_size: crate::transfer::DEFAULT_BLOCK_SIZE,
                },
            )
            .await
            .unwrap_err();
            assert!(format!("{err:#}").contains("busy"), "{err:#}");
            // Accept Bob manually; transfer completes.
            a.handle.respond_offer(tid, true);
            let (ok, msg) = wait_finished(&mut b.rx, Direction::Outgoing).await;
            assert!(ok, "{msg}");
            assert_eq!(fs::read(a.downloads().join("held.txt")).unwrap(), b"held");
        })
        .await
        .unwrap();
    }

    async fn raw_corrupt_or_missing(a: &Node, corrupt: bool, send_both: bool) {
        let (_td, hello, _auth) = paired_client(a, "raw").await;
        let mut control = tls_client(a.handle.local_addr(), a.handle.fingerprint())
            .await
            .unwrap();
        write_message(&mut control, &hello.message(hello.auth))
            .await
            .unwrap();
        let entries = vec![Entry {
            rel_path: "f.bin".into(),
            is_dir: false,
            size: 8,
        }];
        write_message(
            &mut control,
            &Message::Offer {
                entries,
                block_size: 4,
            },
        )
        .await
        .unwrap();
        let token = match read_message(&mut control).await.unwrap() {
            Message::Accept {
                accept: true,
                token,
            } => token,
            other => panic!("expected accept, got {other:?}"),
        };
        let mut h1 = *blake3::hash(b"BBBB").as_bytes();
        if corrupt {
            h1[0] ^= 0xff;
        }
        let mut data = tls_client(a.handle.local_addr(), a.handle.fingerprint())
            .await
            .unwrap();
        write_message(&mut data, &Message::Attach { token })
            .await
            .unwrap();
        crate::protocol::write_data_block(&mut data, 0, b"AAAA")
            .await
            .unwrap();
        if send_both {
            crate::protocol::write_data_block(&mut data, 1, b"BBBB")
                .await
                .unwrap();
        }
        let _ = data.shutdown().await;
        drop(data);
        let h0 = *blake3::hash(b"AAAA").as_bytes();
        write_message(
            &mut control,
            &Message::Complete {
                block_hashes: vec![h0, h1],
            },
        )
        .await
        .unwrap();
        match read_message(&mut control).await.unwrap() {
            Message::Done { ok: false, .. } => {}
            other => panic!("expected Done false, got {other:?}"),
        }
        assert!(!a.downloads().join("f.bin").exists());
        assert!(walk_parts(&a.downloads()).is_empty(), "parts cleaned");
    }

    #[tokio::test]
    async fn raw_wrong_hash_rejected_and_cleaned() {
        tokio::time::timeout(Duration::from_secs(15), async {
            let a = start_node("Alice", false).await;
            raw_corrupt_or_missing(&a, true, true).await;
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn raw_missing_block_rejected_and_cleaned() {
        tokio::time::timeout(Duration::from_secs(15), async {
            let a = start_node("Alice", false).await;
            raw_corrupt_or_missing(&a, false, false).await;
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn striped_mixed_sizes_via_service() {
        tokio::time::timeout(Duration::from_secs(15), async {
            let a = start_node("Alice", false).await;
            let (_td, hello, _auth) = paired_client(&a, "sender").await;
            let src = tempfile::tempdir().unwrap();
            let mib = 1024 * 1024usize;
            let files: Vec<(&str, Vec<u8>)> = vec![
                ("dir/empty", vec![]),
                ("dir/one", vec![42]),
                ("dir/sub/almost.bin", patterned(mib - 1, 3)),
                ("dir/sub/mid.bin", patterned(mib * 7 / 2, 5)),
                ("a.txt", patterned(12345, 9)),
            ];
            for (rel, data) in &files {
                let p = src.path().join(rel);
                fs::create_dir_all(p.parent().unwrap()).unwrap();
                fs::write(&p, data).unwrap();
            }
            fs::write(a.downloads().join("a.txt"), b"old").unwrap();
            let mut entries = vec![Entry {
                rel_path: "dir".into(),
                is_dir: true,
                size: 0,
            }];
            for (rel, data) in &files {
                entries.push(Entry {
                    rel_path: rel.to_string(),
                    is_dir: false,
                    size: data.len() as u64,
                });
            }
            let mut sources: Vec<Option<Arc<dyn BlockSource>>> = vec![None];
            for (rel, _) in &files {
                sources.push(Some(Arc::new(
                    FileSource::open(&src.path().join(rel)).unwrap(),
                )));
            }
            let total: u64 = files.iter().map(|(_, d)| d.len() as u64).sum();
            let out = connect_and_send(
                a.handle.local_addr(),
                a.handle.fingerprint(),
                &hello,
                entries,
                sources,
                crate::transfer::SendOpts {
                    progress: None,
                    streams: 4,
                    block_size: crate::transfer::DEFAULT_BLOCK_SIZE,
                },
            )
            .await
            .unwrap();
            assert!(
                matches!(out, SendOutcome::Sent { bytes } if bytes == total),
                "{out:?}"
            );
            for (rel, data) in &files {
                if *rel == "a.txt" {
                    assert_eq!(fs::read(a.downloads().join("a.txt")).unwrap(), b"old");
                    assert_eq!(&fs::read(a.downloads().join("a (1).txt")).unwrap(), data);
                } else {
                    assert_eq!(&fs::read(a.downloads().join(rel)).unwrap(), data, "{rel}");
                }
            }
            assert!(walk_parts(&a.downloads()).is_empty());
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn memory_to_null_and_evil_and_wrong_fp() {
        tokio::time::timeout(Duration::from_secs(15), async {
            let a = start_node("Alice", true).await;
            let (_td, hello, _auth) = paired_client(&a, "sender").await;
            let n = 3 * 1024 * 1024 + 123u64;
            let out = connect_and_send(
                a.handle.local_addr(),
                a.handle.fingerprint(),
                &hello,
                vec![Entry {
                    rel_path: "blob.bin".into(),
                    is_dir: false,
                    size: n,
                }],
                vec![Some(Arc::new(MemorySource::new(n)))],
                crate::transfer::SendOpts {
                    progress: None,
                    streams: 4,
                    block_size: crate::transfer::DEFAULT_BLOCK_SIZE,
                },
            )
            .await
            .unwrap();
            assert!(matches!(out, SendOutcome::Sent { bytes } if bytes == n));

            // evil offer rejected, nothing written (fresh non-discard receiver)
            let a2 = start_node("Alice2", false).await;
            let (_td2, hello2, _a2) = paired_client(&a2, "evil").await;
            let out = connect_and_send(
                a2.handle.local_addr(),
                a2.handle.fingerprint(),
                &hello2,
                vec![Entry {
                    rel_path: "../evil".into(),
                    is_dir: false,
                    size: 4,
                }],
                vec![Some(Arc::new(MemorySource::new(4)))],
                crate::transfer::SendOpts {
                    progress: None,
                    streams: 1,
                    block_size: crate::transfer::DEFAULT_BLOCK_SIZE,
                },
            )
            .await
            .unwrap();
            assert!(matches!(out, SendOutcome::Rejected));
            assert!(!a2.dir.path().join("evil").exists());
            assert_eq!(fs::read_dir(a2.downloads()).unwrap().count(), 0);

            // wrong fingerprint fails handshake
            let err = connect_and_send(
                a2.handle.local_addr(),
                [0u8; 32],
                &hello2,
                vec![],
                vec![],
                crate::transfer::SendOpts {
                    progress: None,
                    streams: 1,
                    block_size: crate::transfer::DEFAULT_BLOCK_SIZE,
                },
            )
            .await;
            assert!(err.is_err());
        })
        .await
        .unwrap();
    }

    struct RecordingTarget {
        inner: crate::target::DirTarget,
        calls: Arc<Mutex<Vec<String>>>,
    }

    impl crate::target::ReceiveTarget for RecordingTarget {
        fn open(
            &self,
            file_id: u64,
            rel_path: &str,
            size: u64,
        ) -> std::result::Result<Arc<dyn crate::io::BlockSink>, String> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("open:{file_id}:{rel_path}:{size}"));
            self.inner.open(file_id, rel_path, size)
        }
        fn commit(&self, file_id: u64) -> std::result::Result<(), String> {
            self.calls.lock().unwrap().push(format!("commit:{file_id}"));
            self.inner.commit(file_id)
        }
        fn abort(&self, file_id: u64) {
            self.calls.lock().unwrap().push(format!("abort:{file_id}"));
            self.inner.abort(file_id);
        }
    }

    #[tokio::test]
    async fn receive_target_success_records_open_commit() {
        tokio::time::timeout(Duration::from_secs(15), async {
            let calls = Arc::new(Mutex::new(Vec::new()));
            let a = start_node_recording("Alice", calls.clone()).await;
            let mut b = start_node("Bob", false).await;
            b.handle.pair_with(&a.handle.pairing_qr()).await.unwrap();
            let src = b.dir.path().join("hello.txt");
            fs::write(&src, b"hello target").unwrap();
            b.handle.send_files(a.handle.device_id(), vec![src]);
            let (ok, msg) = wait_finished(&mut b.rx, Direction::Outgoing).await;
            assert!(ok, "{msg}");
            assert_eq!(
                fs::read(a.downloads().join("hello.txt")).unwrap(),
                b"hello target"
            );
            assert_eq!(
                *calls.lock().unwrap(),
                vec!["open:0:hello.txt:12".to_string(), "commit:0".to_string()]
            );
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn receive_target_failure_records_abort() {
        tokio::time::timeout(Duration::from_secs(15), async {
            let calls = Arc::new(Mutex::new(Vec::new()));
            let a = start_node_recording("Alice", calls.clone()).await;
            // Missing second block -> Done{false}; target must abort, never commit.
            raw_corrupt_or_missing(&a, false, false).await;
            let calls = calls.lock().unwrap().clone();
            assert!(calls.contains(&"open:0:f.bin:8".to_string()), "{calls:?}");
            assert!(calls.contains(&"abort:0".to_string()), "{calls:?}");
            assert!(!calls.iter().any(|c| c.starts_with("commit:")), "{calls:?}");
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn send_items_arbitrary_name_and_invalid_path() {
        tokio::time::timeout(Duration::from_secs(15), async {
            let mut a = start_node("Alice", false).await;
            let mut b = start_node("Bob", false).await;
            b.handle.pair_with(&a.handle.pairing_qr()).await.unwrap();
            let src = b.dir.path().join("original.bin");
            let data = patterned(100_000, 4);
            fs::write(&src, &data).unwrap();
            let source: Arc<dyn BlockSource> = Arc::new(FileSource::open(&src).unwrap());
            b.handle.send_items(
                a.handle.device_id(),
                vec![SendItem {
                    rel_path: "renamed.txt".into(),
                    size: data.len() as u64,
                    source,
                }],
            );
            let (ok, msg) = wait_finished(&mut b.rx, Direction::Outgoing).await;
            assert!(ok, "{msg}");
            assert_eq!(fs::read(a.downloads().join("renamed.txt")).unwrap(), data);
            // Drain the successful transfer's Offer from A's queue.
            let _ = wait_offer(&mut a.rx).await;

            // Invalid rel_path rejected early: Finished{ok:false} + no Offer on A.
            let bad_source: Arc<dyn BlockSource> = Arc::new(MemorySource::new(4));
            b.handle.send_items(
                a.handle.device_id(),
                vec![SendItem {
                    rel_path: "../evil".into(),
                    size: 4,
                    source: bad_source,
                }],
            );
            let (ok, msg) = wait_finished(&mut b.rx, Direction::Outgoing).await;
            assert!(!ok);
            assert!(msg.contains("invalid path"), "{msg}");
            assert!(!a.dir.path().join("evil").exists());
            assert_no_offer(&mut a.rx, Duration::from_millis(300)).await;
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn duplicate_rel_paths_land_as_unique_names() {
        tokio::time::timeout(Duration::from_secs(15), async {
            let a = start_node("Alice", false).await;
            let (_td, hello, _auth) = paired_client(&a, "sender").await;
            let entries = vec![
                Entry {
                    rel_path: "dup.txt".into(),
                    is_dir: false,
                    size: 5,
                },
                Entry {
                    rel_path: "dup.txt".into(),
                    is_dir: false,
                    size: 7,
                },
            ];
            let sources: Vec<Option<Arc<dyn BlockSource>>> = vec![
                Some(Arc::new(MemorySource::with_pattern(5))),
                Some(Arc::new(
                    FileSource::open(&{
                        let p = _td.path().join("second.bin");
                        fs::write(&p, b"second!").unwrap();
                        p
                    })
                    .unwrap(),
                )),
            ];
            let out = connect_and_send(
                a.handle.local_addr(),
                a.handle.fingerprint(),
                &hello,
                entries,
                sources,
                crate::transfer::SendOpts {
                    progress: None,
                    streams: 2,
                    block_size: crate::transfer::DEFAULT_BLOCK_SIZE,
                },
            )
            .await
            .unwrap();
            assert!(matches!(out, SendOutcome::Sent { .. }), "{out:?}");
            let first = fs::read(a.downloads().join("dup.txt")).unwrap();
            let mut expect_first = vec![0u8; 5];
            MemorySource::with_pattern(5)
                .read_at(0, &mut expect_first)
                .unwrap();
            assert_eq!(first, expect_first);
            assert_eq!(
                fs::read(a.downloads().join("dup (1).txt")).unwrap(),
                b"second!"
            );
            assert!(walk_parts(&a.downloads()).is_empty());
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn rename_failure_cleans_up_parts() {
        tokio::time::timeout(Duration::from_secs(15), async {
            let a = start_node("Alice", false).await;
            // A non-empty directory blocks the final name b.txt: commit rename
            // must fail and leave no .part behind.
            fs::create_dir_all(a.downloads().join("b.txt")).unwrap();
            fs::write(a.downloads().join("b.txt").join("child.txt"), b"x").unwrap();
            let (_td, hello, _auth) = paired_client(&a, "sender").await;
            let entries = vec![Entry {
                rel_path: "b.txt".into(),
                is_dir: false,
                size: 4,
            }];
            let sources: Vec<Option<Arc<dyn BlockSource>>> =
                vec![Some(Arc::new(MemorySource::new(4)))];
            let err = connect_and_send(
                a.handle.local_addr(),
                a.handle.fingerprint(),
                &hello,
                entries,
                sources,
                crate::transfer::SendOpts {
                    progress: None,
                    streams: 1,
                    block_size: crate::transfer::DEFAULT_BLOCK_SIZE,
                },
            )
            .await
            .unwrap_err();
            assert!(format!("{err:#}").contains("receiver rejected"), "{err:#}");
            assert!(walk_parts(a.dir.path()).is_empty(), "no .part leftovers");
            assert!(a.downloads().join("b.txt").is_dir());
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn auto_accept_skips_offer_and_receives() {
        tokio::time::timeout(Duration::from_secs(15), async {
            let mut a = start_node("Alice", false).await;
            let mut b = start_node("Bob", false).await;
            b.handle.pair_with(&a.handle.pairing_qr()).await.unwrap();
            // hold mode proves no Offer is needed: the harness would wait forever
            a.accept.store(2, Ordering::SeqCst);
            a.handle
                .set_auto_accept(&b.handle.device_id(), true)
                .unwrap();
            assert!(
                a.handle
                    .trusted()
                    .iter()
                    .find(|t| t.device_id == b.handle.device_id())
                    .unwrap()
                    .auto_accept
            );
            // unknown id errors
            assert!(a.handle.set_auto_accept("nope", true).is_err());
            let payload = patterned(1024 * 1024 + 7, 5);
            let src = b.dir.path().join("auto.bin");
            fs::write(&src, &payload).unwrap();
            b.handle.send_files(a.handle.device_id(), vec![src]);
            // scan receiver events until Finished: no Offer may appear
            let mut saw_offer = false;
            let mut finished_ok = false;
            while let Some(ev) = a.rx.recv().await {
                match ev {
                    Event::Offer { .. } => saw_offer = true,
                    Event::Finished {
                        direction: Direction::Incoming,
                        ok,
                        ..
                    } => {
                        finished_ok = ok;
                        break;
                    }
                    _ => {}
                }
            }
            assert!(!saw_offer, "auto-accept must not emit Offer");
            assert!(finished_ok);
            let (ok, msg) = wait_finished(&mut b.rx, Direction::Outgoing).await;
            assert!(ok, "sender finished: {msg}");
            assert_eq!(fs::read(a.downloads().join("auto.bin")).unwrap(), payload);
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn default_no_auto_accept_still_offers_and_waits() {
        tokio::time::timeout(Duration::from_secs(15), async {
            let mut a = start_node("Alice", false).await;
            let mut b = start_node("Bob", false).await;
            b.handle.pair_with(&a.handle.pairing_qr()).await.unwrap();
            assert!(
                !a.handle
                    .trusted()
                    .iter()
                    .find(|t| t.device_id == b.handle.device_id())
                    .unwrap()
                    .auto_accept
            );
            a.accept.store(2, Ordering::SeqCst); // hold the offer
            let src = b.dir.path().join("held.bin");
            fs::write(&src, b"wait for it").unwrap();
            b.handle.send_files(a.handle.device_id(), vec![src]);
            let (tid, from_id, _name) = wait_offer(&mut a.rx).await;
            assert_eq!(from_id, b.handle.device_id());
            // while held, no file lands and sender cannot finish
            assert!(!a.downloads().join("held.bin").exists());
            a.handle.respond_offer(tid, true);
            let (ok, msg) = wait_finished(&mut b.rx, Direction::Outgoing).await;
            assert!(ok, "{msg}");
            assert_eq!(
                fs::read(a.downloads().join("held.bin")).unwrap(),
                b"wait for it"
            );
        })
        .await
        .unwrap();
    }
}
