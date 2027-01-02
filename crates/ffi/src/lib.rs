// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Jeremy Aliparo

use aerodrop_core::io::BlockSink;
#[cfg(unix)]
use aerodrop_core::io::{BlockSource, FdSink, FdSource};
use aerodrop_core::pairing::PairingQr;
#[cfg(unix)]
use aerodrop_core::service::SendItem;
use aerodrop_core::service::{
    list_network_interfaces, parse_manual_addr, Direction, Event, NetInterfaceInfo, PairingQrInfo,
    PeerInfo, ReceiveMode, Service, ServiceConfig, ServiceHandle, TrustedInfo,
};
use aerodrop_core::target::ReceiveTarget;
use aerodrop_core::webdrop::WebDropInfo;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

uniffi::setup_scaffolding!();

#[derive(Debug, thiserror::Error, uniffi::Error)]
pub enum FfiError {
    #[error("{msg}")]
    Msg { msg: String },
}

impl FfiError {
    pub fn message(&self) -> String {
        match self {
            Self::Msg { msg } => msg.clone(),
        }
    }
}

impl From<String> for FfiError {
    fn from(msg: String) -> Self {
        Self::Msg { msg }
    }
}

impl From<&str> for FfiError {
    fn from(msg: &str) -> Self {
        Self::Msg {
            msg: msg.to_string(),
        }
    }
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct FfiServiceConfig {
    pub name: String,
    pub config_dir: String,
    pub downloads_dir: Option<String>,
    pub port: u16,
    pub enable_mdns: bool,
    pub streams: u32,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct FfiPairingQr {
    pub uri: String,
    pub addr: String,
    pub fp: String,
    pub token: String,
    pub device_id: String,
    pub name: String,
}

impl From<PairingQrInfo> for FfiPairingQr {
    fn from(q: PairingQrInfo) -> Self {
        Self {
            uri: q.uri,
            addr: q.addr.to_string(),
            fp: hex::encode(q.fp),
            token: hex::encode(q.token),
            device_id: q.device_id,
            name: q.name,
        }
    }
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct FfiTrustedInfo {
    pub device_id: String,
    pub name: String,
    pub server_fp: String,
    pub last_addr: Option<String>,
    pub manual_addr: Option<String>,
    pub added_at_secs: u64,
    pub auto_accept: bool,
    pub receive_dir: Option<String>,
    pub auto_copy_text: bool,
}

impl From<TrustedInfo> for FfiTrustedInfo {
    fn from(t: TrustedInfo) -> Self {
        Self {
            device_id: t.device_id,
            name: t.name,
            server_fp: hex::encode(t.server_fp),
            last_addr: t.last_addr.map(|a| a.to_string()),
            manual_addr: t.manual_addr.map(|a| a.to_string()),
            added_at_secs: t.added_at_secs,
            auto_accept: t.auto_accept,
            receive_dir: t
                .receive_dir
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned()),
            auto_copy_text: t.auto_copy_text,
        }
    }
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct FfiNetInterface {
    pub name: String,
    pub ip: String,
    pub is_vpn: bool,
}

impl From<NetInterfaceInfo> for FfiNetInterface {
    fn from(n: NetInterfaceInfo) -> Self {
        Self {
            name: n.name,
            ip: n.ip.to_string(),
            is_vpn: n.is_vpn,
        }
    }
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct FfiWebDropOptions {
    pub allow_upload: bool,
    pub allow_preview: bool,
    pub one_time: bool,
    pub pin: Option<String>,
    pub idle_timeout_secs: u64,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct FfiWebDropInfo {
    pub url: String,
    pub addr: String,
    pub files_count: u32,
    pub total_bytes: u64,
    pub allow_upload: bool,
    pub allow_preview: bool,
    pub one_time: bool,
    pub pin: Option<String>,
    pub idle_timeout_secs: u64,
    pub expires_at_secs: u64,
    pub qr_width: u32,
    pub qr_modules: Vec<u8>,
}

fn build_qr_matrix(url: &str) -> (u32, Vec<u8>) {
    let Ok(code) = qrcode::QrCode::with_error_correction_level(url.as_bytes(), qrcode::EcLevel::M)
    else {
        return (0, Vec::new());
    };
    let width = code.width() as u32;
    let modules = code
        .into_colors()
        .into_iter()
        .map(|c| match c {
            qrcode::Color::Dark => 1u8,
            qrcode::Color::Light => 0u8,
        })
        .collect();
    (width, modules)
}

impl From<WebDropInfo> for FfiWebDropInfo {
    fn from(w: WebDropInfo) -> Self {
        let (qr_width, qr_modules) = build_qr_matrix(&w.url);
        Self {
            url: w.url,
            addr: w.addr.to_string(),
            files_count: w.files_count as u32,
            total_bytes: w.total_bytes,
            allow_upload: w.allow_upload,
            allow_preview: w.allow_preview,
            one_time: w.one_time,
            pin: w.pin,
            idle_timeout_secs: w.idle_timeout_secs,
            expires_at_secs: w.expires_at_secs,
            qr_width,
            qr_modules,
        }
    }
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct FfiPeerInfo {
    pub device_id: String,
    pub name: String,
    pub addr: String,
    pub server_fp: Option<String>,
    pub trusted: bool,
}

impl From<PeerInfo> for FfiPeerInfo {
    fn from(p: PeerInfo) -> Self {
        Self {
            device_id: p.device_id,
            name: p.name,
            addr: p.addr.to_string(),
            server_fp: p.server_fp.map(hex::encode),
            trusted: p.trusted,
        }
    }
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct FfiEntry {
    pub rel_path: String,
    pub is_dir: bool,
    pub size: u64,
}

#[derive(Debug, Clone, Copy, uniffi::Enum)]
pub enum FfiDirection {
    Incoming,
    Outgoing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum FfiReceiveMode {
    Everyone,
    EveryoneTenMin,
    PairedOnly,
}

impl From<ReceiveMode> for FfiReceiveMode {
    fn from(m: ReceiveMode) -> Self {
        match m {
            ReceiveMode::Everyone => Self::Everyone,
            ReceiveMode::EveryoneTenMin => Self::EveryoneTenMin,
            ReceiveMode::PairedOnly => Self::PairedOnly,
        }
    }
}

impl From<FfiReceiveMode> for ReceiveMode {
    fn from(m: FfiReceiveMode) -> Self {
        match m {
            FfiReceiveMode::Everyone => Self::Everyone,
            FfiReceiveMode::EveryoneTenMin => Self::EveryoneTenMin,
            FfiReceiveMode::PairedOnly => Self::PairedOnly,
        }
    }
}

fn map_direction(d: Direction) -> FfiDirection {
    match d {
        Direction::Incoming => FfiDirection::Incoming,
        Direction::Outgoing => FfiDirection::Outgoing,
    }
}

#[derive(Debug, Clone, uniffi::Enum)]
pub enum FfiEvent {
    Peers {
        peers: Vec<FfiPeerInfo>,
    },
    PeersRefreshed,
    Trusted {
        devices: Vec<FfiTrustedInfo>,
    },
    PairingQr {
        info: FfiPairingQr,
    },
    Offer {
        transfer_id: u64,
        from_device_id: String,
        from_name: String,
        entries: Vec<FfiEntry>,
        total_bytes: u64,
        is_paired: bool,
        verification_code: Option<String>,
    },
    TransferStarted {
        transfer_id: u64,
        direction: FfiDirection,
        target: String,
        files: Vec<String>,
        total: u64,
        verification_code: Option<String>,
    },
    Progress {
        transfer_id: u64,
        direction: FfiDirection,
        target: String,
        bytes: u64,
        total: u64,
    },
    Finished {
        transfer_id: u64,
        direction: FfiDirection,
        target: String,
        ok: bool,
        message: String,
        files: Vec<String>,
    },
    TextOffer {
        transfer_id: u64,
        from_device_id: String,
        from_name: String,
        preview: String,
        byte_len: u64,
        is_paired: bool,
        verification_code: Option<String>,
    },
    TextReceived {
        transfer_id: u64,
        from_device_id: String,
        from_name: String,
        text: String,
    },
    TextSent {
        transfer_id: u64,
        target: String,
        text: String,
        ok: bool,
        message: String,
    },
    Paired {
        device: FfiTrustedInfo,
    },
    ReceiveModeChanged {
        mode: FfiReceiveMode,
        expires_at_secs: Option<u64>,
    },
    DndChanged {
        enabled: bool,
    },
    WebDropStarted {
        info: FfiWebDropInfo,
    },
    WebDropStopped {
        reason: String,
    },
    WebDropActivity {
        direction: FfiDirection,
        name: String,
        bytes: u64,
        peer_ip: String,
    },
    Error {
        message: String,
    },
}

fn map_event(ev: Event) -> FfiEvent {
    match ev {
        Event::Peers(peers) => FfiEvent::Peers {
            peers: peers.into_iter().map(FfiPeerInfo::from).collect(),
        },
        Event::PeersRefreshed => FfiEvent::PeersRefreshed,
        Event::Trusted(devices) => FfiEvent::Trusted {
            devices: devices.into_iter().map(FfiTrustedInfo::from).collect(),
        },
        Event::PairingQr(info) => FfiEvent::PairingQr {
            info: FfiPairingQr::from(info),
        },
        Event::Offer {
            transfer_id,
            from_device_id,
            from_name,
            entries,
            total_bytes,
            is_paired,
            verification_code,
        } => FfiEvent::Offer {
            transfer_id,
            from_device_id,
            from_name,
            entries: entries
                .into_iter()
                .map(|e| FfiEntry {
                    rel_path: e.rel_path,
                    is_dir: e.is_dir,
                    size: e.size,
                })
                .collect(),
            total_bytes,
            is_paired,
            verification_code,
        },
        Event::TransferStarted {
            transfer_id,
            direction,
            target,
            files,
            total,
            verification_code,
        } => FfiEvent::TransferStarted {
            transfer_id,
            direction: map_direction(direction),
            target,
            files,
            total,
            verification_code,
        },
        Event::Progress {
            transfer_id,
            direction,
            target,
            bytes,
            total,
        } => FfiEvent::Progress {
            transfer_id,
            direction: map_direction(direction),
            target,
            bytes,
            total,
        },
        Event::Finished {
            transfer_id,
            direction,
            target,
            ok,
            message,
            files,
        } => FfiEvent::Finished {
            transfer_id,
            direction: map_direction(direction),
            target,
            ok,
            message,
            files,
        },
        Event::TextOffer {
            transfer_id,
            from_device_id,
            from_name,
            preview,
            byte_len,
            is_paired,
            verification_code,
        } => FfiEvent::TextOffer {
            transfer_id,
            from_device_id,
            from_name,
            preview,
            byte_len,
            is_paired,
            verification_code,
        },
        Event::TextReceived {
            transfer_id,
            from_device_id,
            from_name,
            text,
        } => FfiEvent::TextReceived {
            transfer_id,
            from_device_id,
            from_name,
            text,
        },
        Event::TextSent {
            transfer_id,
            target,
            text,
            ok,
            message,
        } => FfiEvent::TextSent {
            transfer_id,
            target,
            text,
            ok,
            message,
        },
        Event::Paired(info) => FfiEvent::Paired {
            device: FfiTrustedInfo::from(info),
        },
        Event::ReceiveModeChanged {
            mode,
            expires_at_secs,
        } => FfiEvent::ReceiveModeChanged {
            mode: FfiReceiveMode::from(mode),
            expires_at_secs,
        },
        Event::DndChanged(enabled) => FfiEvent::DndChanged { enabled },
        Event::WebDropStarted(info) => FfiEvent::WebDropStarted {
            info: FfiWebDropInfo::from(info),
        },
        Event::WebDropStopped { reason } => FfiEvent::WebDropStopped { reason },
        Event::WebDropActivity {
            direction,
            name,
            bytes,
            peer_ip,
        } => FfiEvent::WebDropActivity {
            direction: match direction {
                Direction::Incoming => FfiDirection::Incoming,
                Direction::Outgoing => FfiDirection::Outgoing,
            },
            name,
            bytes,
            peer_ip,
        },
        Event::Error(message) => FfiEvent::Error { message },
    }
}

#[uniffi::export(with_foreign)]
pub trait FfiEventListener: Send + Sync {
    fn on_event(&self, event: FfiEvent);
}

#[uniffi::export(with_foreign)]
pub trait FfiReceiveTarget: Send + Sync {
    fn open(&self, file_id: u64, rel_path: String, size: u64) -> Result<i32, FfiError>;
    fn commit(&self, file_id: u64) -> Result<(), FfiError>;
    fn abort(&self, file_id: u64);
}

struct TargetAdapter {
    inner: Arc<dyn FfiReceiveTarget>,
}

impl ReceiveTarget for TargetAdapter {
    fn open(
        &self,
        file_id: u64,
        rel_path: &str,
        _size: u64,
    ) -> std::result::Result<Arc<dyn BlockSink>, String> {
        let fd = self
            .inner
            .open(file_id, rel_path.to_string(), _size)
            .map_err(|e| e.message())?;
        #[cfg(unix)]
        {
            // SAFETY: fcntl(F_GETFD) validates `fd` is open before wrapping;
            // ownership of the detached fd transfers to the sink.
            let valid = unsafe { libc::fcntl(fd, libc::F_GETFD) } != -1;
            if !valid {
                return Err(format!("invalid fd {fd} from receive target"));
            }
            // SAFETY: fd validated open above; owned by us after detachFd.
            let sink = unsafe { FdSink::from_raw_fd(fd) };
            Ok(Arc::new(sink))
        }
        #[cfg(not(unix))]
        {
            let _ = fd;
            Err("fd receive target requires unix".to_string())
        }
    }
    fn commit(&self, file_id: u64) -> std::result::Result<(), String> {
        self.inner.commit(file_id).map_err(|e| e.message())
    }
    fn abort(&self, file_id: u64) {
        self.inner.abort(file_id);
    }
}

/// One file to send by fd. Ownership contract: `send_items` takes ownership
/// of every `fd` on entry (Kotlin `detachFd()` has already transferred it)
/// and closes all of them on error paths after validation begins; wrapped
/// fds are owned by the resulting sources and closed when the send finishes.
#[derive(Debug, Clone, uniffi::Record)]
pub struct FfiSendItem {
    pub name: String,
    pub size: u64,
    pub fd: i32,
}

struct Inner {
    handle: Option<ServiceHandle>,
    runtime: Option<tokio::runtime::Runtime>,
    events_tx: Option<tokio::sync::mpsc::UnboundedSender<Event>>,
    forwarder: Option<std::thread::JoinHandle<()>>,
}

#[derive(uniffi::Object)]
pub struct FfiService {
    inner: Mutex<Inner>,
}

impl Drop for FfiService {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl FfiService {
    fn handle(&self) -> Result<ServiceHandle, FfiError> {
        self.inner
            .lock()
            .map_err(|_| FfiError::from("service lock poisoned"))?
            .handle
            .clone()
            .ok_or_else(|| FfiError::from("service shut down"))
    }
}

#[uniffi::export]
impl FfiService {
    #[uniffi::constructor]
    pub fn start(
        config: FfiServiceConfig,
        listener: Arc<dyn FfiEventListener>,
        target: Option<Arc<dyn FfiReceiveTarget>>,
    ) -> Result<Arc<Self>, FfiError> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .map_err(|e| FfiError::from(e.to_string()))?;
        let (etx, mut erx) = tokio::sync::mpsc::unbounded_channel::<Event>();
        let mut cfg = ServiceConfig::new(&config.name, PathBuf::from(&config.config_dir));
        #[cfg(test)]
        {
            // Bind loopback in unit tests so `cargo test` never triggers Windows Firewall prompts.
            cfg.bind = std::net::IpAddr::from([127, 0, 0, 1]);
            cfg.advertise_ip = Some(std::net::IpAddr::from([127, 0, 0, 1]));
        }
        cfg.port = config.port;
        cfg.enable_mdns = config.enable_mdns;
        cfg.streams = if config.streams == 0 {
            aerodrop_core::transfer::DEFAULT_STREAMS
        } else {
            config.streams as usize
        };
        if let Some(dl) = &config.downloads_dir {
            cfg.downloads_dir = Some(PathBuf::from(dl));
        }
        if let Some(t) = target {
            cfg.receive_target =
                Some(Arc::new(TargetAdapter { inner: t }) as Arc<dyn ReceiveTarget>);
        }
        let handle = runtime
            .block_on(Service::start(cfg, etx.clone()))
            .map_err(|e| FfiError::from(format!("{e:#}")))?;
        let listener_fwd = listener;
        let forwarder = std::thread::spawn(move || {
            while let Some(ev) = erx.blocking_recv() {
                listener_fwd.on_event(map_event(ev));
            }
        });
        Ok(Arc::new(Self {
            inner: Mutex::new(Inner {
                handle: Some(handle),
                runtime: Some(runtime),
                events_tx: Some(etx),
                forwarder: Some(forwarder),
            }),
        }))
    }

    pub fn pairing_qr(&self) -> Result<FfiPairingQr, FfiError> {
        Ok(FfiPairingQr::from(self.handle()?.pairing_qr()))
    }

    pub fn refresh_pair_token(&self) -> Result<FfiPairingQr, FfiError> {
        Ok(FfiPairingQr::from(self.handle()?.refresh_pair_token()))
    }

    pub fn local_addr(&self) -> Result<String, FfiError> {
        Ok(self.handle()?.local_addr().to_string())
    }

    pub fn device_id(&self) -> Result<String, FfiError> {
        Ok(self.handle()?.device_id())
    }

    pub fn device_name(&self) -> Result<String, FfiError> {
        Ok(self.handle()?.device_name())
    }

    pub fn set_device_name(&self, name: String) -> Result<String, FfiError> {
        self.handle()?
            .set_device_name(name)
            .map_err(|e| FfiError::Msg {
                msg: format!("{e:#}"),
            })
    }

    pub fn cancel_transfer(&self, transfer_id: u64) -> Result<bool, FfiError> {
        Ok(self.handle()?.cancel_transfer(transfer_id))
    }

    pub fn pair_with_uri(&self, uri: String) -> Result<(), FfiError> {
        let parsed = PairingQr::parse(&uri).map_err(|e| FfiError::from(format!("{e:#}")))?;
        let addr: SocketAddr = SocketAddr::new(parsed.ip, parsed.port);
        let info = PairingQrInfo {
            uri: parsed.uri(),
            addr,
            fp: parsed.fp,
            token: parsed.token,
            device_id: parsed.id.clone(),
            name: parsed.name.clone(),
        };
        let handle = self.handle()?;
        let (runtime, events_tx) = {
            let inner = self
                .inner
                .lock()
                .map_err(|_| FfiError::from("lock poisoned"))?;
            let rt = inner
                .runtime
                .as_ref()
                .map(|r| r.handle().clone())
                .ok_or_else(|| FfiError::from("service shut down"))?;
            let tx = inner
                .events_tx
                .clone()
                .ok_or_else(|| FfiError::from("service shut down"))?;
            (rt, tx)
        };
        runtime.spawn(async move {
            if let Err(e) = handle.pair_with(&info).await {
                let _ = events_tx.send(Event::Error(format!("pairing failed: {e:#}")));
            }
        });
        Ok(())
    }

    pub fn respond_offer(&self, transfer_id: u64, accept: bool) -> Result<(), FfiError> {
        self.handle()?.respond_offer(transfer_id, accept);
        Ok(())
    }

    pub fn respond_offer_with_trust(
        &self,
        transfer_id: u64,
        accept: bool,
        trust_peer: bool,
    ) -> Result<(), FfiError> {
        self.handle()?
            .respond_offer_with_trust(transfer_id, accept, trust_peer);
        Ok(())
    }

    pub fn receive_mode(&self) -> Result<FfiReceiveMode, FfiError> {
        Ok(FfiReceiveMode::from(self.handle()?.receive_mode()))
    }

    pub fn set_receive_mode(&self, mode: FfiReceiveMode) -> Result<(), FfiError> {
        self.handle()?.set_receive_mode(ReceiveMode::from(mode));
        Ok(())
    }

    pub fn send_files(&self, target: String, paths: Vec<String>) -> Result<(), FfiError> {
        self.handle()?
            .send_files(target, paths.into_iter().map(PathBuf::from).collect());
        Ok(())
    }

    pub fn send_text(&self, target: String, text: String) -> Result<(), FfiError> {
        if text.trim().is_empty() {
            return Err(FfiError::from("text is empty"));
        }
        if text.len() > aerodrop_core::MAX_TEXT_DROP_BYTES {
            return Err(FfiError::from(format!(
                "text exceeds maximum size of {} bytes",
                aerodrop_core::MAX_TEXT_DROP_BYTES
            )));
        }
        self.handle()?.send_text(target, text);
        Ok(())
    }

    pub fn send_items(&self, target: String, items: Vec<FfiSendItem>) -> Result<(), FfiError> {
        #[cfg(unix)]
        {
            fn close_unique_fds(items: &[FfiSendItem]) {
                let mut closed = std::collections::HashSet::new();
                for it in items {
                    if it.fd >= 0 && closed.insert(it.fd) {
                        // SAFETY: caller transferred ownership of each fd to us
                        // (documented on FfiSendItem); deduplicated close prevents double-close.
                        unsafe {
                            libc::close(it.fd);
                        }
                    }
                }
            }
            // Validate ALL names, fd sign, and fd uniqueness before taking ownership
            // of any fd; on failure close each unique non-negative fd once and bail.
            let mut seen_fds = std::collections::HashSet::with_capacity(items.len());
            for item in &items {
                let single_name = !item.name.is_empty()
                    && !item.name.contains('/')
                    && !item.name.contains('\\')
                    && aerodrop_core::paths::sanitize_rel_path(&item.name).is_ok();
                if !single_name {
                    close_unique_fds(&items);
                    return Err(FfiError::from(format!(
                        "invalid file name: {:?}",
                        item.name
                    )));
                }
                if item.fd < 0 {
                    close_unique_fds(&items);
                    return Err(FfiError::from(format!("invalid fd {}", item.fd)));
                }
                if !seen_fds.insert(item.fd) {
                    close_unique_fds(&items);
                    return Err(FfiError::from(format!("duplicate fd {}", item.fd)));
                }
            }
            let mut send_items = Vec::with_capacity(items.len());
            for (i, item) in items.iter().enumerate() {
                // SAFETY: fcntl(F_GETFD) validates the fd is open before wrapping.
                let valid = unsafe { libc::fcntl(item.fd, libc::F_GETFD) } != -1;
                if !valid {
                    // Close all not-yet-wrapped unique fds; already-wrapped sources in
                    // `send_items` close their fds when dropped on return.
                    close_unique_fds(&items[i..]);
                    return Err(FfiError::from(format!("invalid fd {}", item.fd)));
                }
                // SAFETY: fd validated open and unique above; ownership transferred to us.
                let source: Arc<dyn BlockSource> =
                    Arc::new(unsafe { FdSource::from_raw_fd(item.fd, item.size) });
                send_items.push(SendItem {
                    rel_path: item.name.clone(),
                    size: item.size,
                    source,
                });
            }
            self.handle()?.send_items(target, send_items);
            Ok(())
        }
        #[cfg(not(unix))]
        {
            let _ = (target, items);
            Err(FfiError::from("send_items requires unix file descriptors"))
        }
    }

    pub fn trusted(&self) -> Result<Vec<FfiTrustedInfo>, FfiError> {
        Ok(self
            .handle()?
            .trusted()
            .into_iter()
            .map(FfiTrustedInfo::from)
            .collect())
    }

    pub fn peers(&self) -> Result<Vec<FfiPeerInfo>, FfiError> {
        Ok(self
            .handle()?
            .peers()
            .into_iter()
            .map(FfiPeerInfo::from)
            .collect())
    }

    pub fn refresh_peers(&self) -> Result<(), FfiError> {
        self.handle()?.refresh_peers();
        Ok(())
    }

    pub fn remove_trusted(&self, device_id: String) -> Result<(), FfiError> {
        self.handle()?.remove_trusted(&device_id);
        Ok(())
    }

    pub fn set_auto_accept(&self, device_id: String, auto_accept: bool) -> Result<(), FfiError> {
        self.handle()?
            .set_auto_accept(&device_id, auto_accept)
            .map_err(|e| FfiError::Msg {
                msg: format!("{e:#}"),
            })?;
        Ok(())
    }

    pub fn set_peer_auto_copy_text(
        &self,
        device_id: String,
        enabled: bool,
    ) -> Result<(), FfiError> {
        self.handle()?
            .set_peer_auto_copy_text(&device_id, enabled)
            .map_err(|e| FfiError::Msg {
                msg: format!("{e:#}"),
            })?;
        Ok(())
    }

    pub fn set_dnd(&self, enabled: bool) -> Result<(), FfiError> {
        self.handle()?.set_dnd(enabled);
        Ok(())
    }

    pub fn is_dnd(&self) -> Result<bool, FfiError> {
        Ok(self.handle()?.is_dnd())
    }

    pub fn set_peer_manual_addr(
        &self,
        device_id: String,
        addr: Option<String>,
    ) -> Result<(), FfiError> {
        let parsed = match addr.as_deref().map(str::trim) {
            None | Some("") => None,
            Some(s) => Some(parse_manual_addr(s).map_err(|e| FfiError::Msg {
                msg: format!("{e:#}"),
            })?),
        };
        self.handle()?
            .set_peer_manual_addr(&device_id, parsed)
            .map_err(|e| FfiError::Msg {
                msg: format!("{e:#}"),
            })?;
        Ok(())
    }

    pub fn set_advertise_ip(&self, ip: Option<String>) -> Result<FfiPairingQr, FfiError> {
        let parsed = match ip.as_deref().map(str::trim) {
            None | Some("") => None,
            Some(s) => Some(
                s.parse::<std::net::IpAddr>()
                    .map_err(|e| FfiError::from(format!("invalid IP address {s:?}: {e}")))?,
            ),
        };
        Ok(FfiPairingQr::from(self.handle()?.set_advertise_ip(parsed)))
    }

    pub fn list_network_interfaces(&self) -> Result<Vec<FfiNetInterface>, FfiError> {
        Ok(list_network_interfaces()
            .into_iter()
            .map(FfiNetInterface::from)
            .collect())
    }

    pub fn start_web_drop(
        &self,
        items: Vec<FfiSendItem>,
        allow_upload: bool,
    ) -> Result<FfiWebDropInfo, FfiError> {
        self.start_web_drop_with_options(
            items,
            FfiWebDropOptions {
                allow_upload,
                allow_preview: false,
                one_time: false,
                pin: None,
                idle_timeout_secs: aerodrop_core::webdrop::DEFAULT_IDLE_TIMEOUT.as_secs(),
            },
        )
    }

    pub fn start_web_drop_with_options(
        &self,
        items: Vec<FfiSendItem>,
        options: FfiWebDropOptions,
    ) -> Result<FfiWebDropInfo, FfiError> {
        let core_opts = aerodrop_core::WebDropOptions {
            allow_upload: options.allow_upload,
            allow_preview: options.allow_preview,
            one_time: options.one_time,
            pin: options.pin,
            idle_timeout: if options.idle_timeout_secs == 0 {
                None
            } else {
                Some(std::time::Duration::from_secs(options.idle_timeout_secs))
            },
        };
        if items.is_empty() {
            let info = self
                .handle()?
                .start_web_drop_files_with_options(Vec::new(), core_opts)
                .map_err(|e| FfiError::from(format!("{e:#}")))?;
            return Ok(FfiWebDropInfo::from(info));
        }
        #[cfg(unix)]
        {
            fn close_unique_fds(items: &[FfiSendItem]) {
                let mut closed = std::collections::HashSet::new();
                for it in items {
                    if it.fd >= 0 && closed.insert(it.fd) {
                        // SAFETY: caller transferred ownership of each fd to us;
                        // deduplicated close prevents double-close.
                        unsafe {
                            libc::close(it.fd);
                        }
                    }
                }
            }
            let mut seen_fds = std::collections::HashSet::with_capacity(items.len());
            for item in &items {
                let single_name = !item.name.is_empty()
                    && !item.name.contains('/')
                    && !item.name.contains('\\')
                    && aerodrop_core::paths::sanitize_rel_path(&item.name).is_ok();
                if !single_name {
                    close_unique_fds(&items);
                    return Err(FfiError::from(format!(
                        "invalid file name: {:?}",
                        item.name
                    )));
                }
                if item.fd < 0 {
                    close_unique_fds(&items);
                    return Err(FfiError::from(format!("invalid fd {}", item.fd)));
                }
                if !seen_fds.insert(item.fd) {
                    close_unique_fds(&items);
                    return Err(FfiError::from(format!("duplicate fd {}", item.fd)));
                }
            }
            let mut web_files = Vec::with_capacity(items.len());
            for (i, item) in items.iter().enumerate() {
                // SAFETY: fcntl(F_GETFD) validates the fd is open before wrapping.
                let valid = unsafe { libc::fcntl(item.fd, libc::F_GETFD) } != -1;
                if !valid {
                    close_unique_fds(&items[i..]);
                    return Err(FfiError::from(format!("invalid fd {}", item.fd)));
                }
                // SAFETY: fd validated open and unique above; ownership transferred to us.
                let source: Arc<dyn BlockSource> =
                    Arc::new(unsafe { FdSource::from_raw_fd(item.fd, item.size) });
                web_files.push(aerodrop_core::webdrop::WebDropFile {
                    id: i,
                    name: item.name.clone(),
                    size: item.size,
                    source: aerodrop_core::webdrop::WebDropSource::Stream(source),
                });
            }
            let info = self
                .handle()?
                .start_web_drop_files_with_options(web_files, core_opts)
                .map_err(|e| FfiError::from(format!("{e:#}")))?;
            Ok(FfiWebDropInfo::from(info))
        }
        #[cfg(not(unix))]
        {
            let _ = (items, core_opts);
            Err(FfiError::from(
                "non-empty start_web_drop requires unix file descriptors",
            ))
        }
    }

    pub fn web_drop_push_text(&self, text: String) -> Result<(), FfiError> {
        self.handle()?
            .web_drop_push_text(text)
            .map_err(|e| FfiError::from(format!("{e:#}")))
    }

    pub fn stop_web_drop(&self) -> Result<(), FfiError> {
        self.handle()?.stop_web_drop();
        Ok(())
    }

    pub fn web_drop_info(&self) -> Result<Option<FfiWebDropInfo>, FfiError> {
        Ok(self.handle()?.web_drop_info().map(FfiWebDropInfo::from))
    }

    pub fn shutdown(&self) {
        let mut inner = match self.inner.lock() {
            Ok(g) => g,
            Err(_) => return,
        };
        let _ = inner.events_tx.take();
        if let Some(handle) = inner.handle.take() {
            handle.shutdown();
        }
        if let Some(runtime) = inner.runtime.take() {
            runtime.shutdown_background();
        }
        // Detach the forwarder thread; it exits once all event senders drop.
        let _ = inner.forwarder.take();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[derive(Default)]
    struct Collecting {
        events: Arc<Mutex<Vec<FfiEvent>>>,
    }

    impl FfiEventListener for Collecting {
        fn on_event(&self, event: FfiEvent) {
            self.events.lock().unwrap().push(event);
        }
    }

    fn wait_for<F>(events: &Arc<Mutex<Vec<FfiEvent>>>, what: &str, pred: F) -> FfiEvent
    where
        F: Fn(&FfiEvent) -> bool,
    {
        for _ in 0..1000 {
            if let Some(ev) = events.lock().unwrap().iter().find(|e| pred(e)).cloned() {
                return ev;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("timed out waiting for {what}");
    }

    fn config(name: &str, dir: &std::path::Path) -> FfiServiceConfig {
        FfiServiceConfig {
            name: name.to_string(),
            config_dir: dir.to_string_lossy().into_owned(),
            downloads_dir: None,
            port: 0,
            enable_mdns: false,
            streams: 4,
        }
    }

    #[test]
    fn pair_send_decline_and_send_items_error() {
        let dir_a = tempfile::tempdir().unwrap();
        let dir_b = tempfile::tempdir().unwrap();
        let la = Arc::new(Collecting::default());
        let lb = Arc::new(Collecting::default());
        let a = FfiService::start(config("Alice", dir_a.path()), la.clone(), None).unwrap();
        let b = FfiService::start(config("Bob", dir_b.path()), lb.clone(), None).unwrap();

        // Pair B -> A via A's QR URI.
        let qr = a.pairing_qr().unwrap();
        b.pair_with_uri(qr.uri.clone()).unwrap();
        wait_for(&lb.events, "Paired on B", |e| {
            matches!(e, FfiEvent::Paired { .. })
        });
        wait_for(&la.events, "Paired on A", |e| {
            matches!(e, FfiEvent::Paired { .. })
        });
        assert!(b
            .trusted()
            .unwrap()
            .iter()
            .any(|t| t.device_id == a.device_id().unwrap()));
        assert!(a
            .trusted()
            .unwrap()
            .iter()
            .any(|t| t.device_id == b.device_id().unwrap()));
        // auto_accept defaults false; set_auto_accept flips it (and errors on unknown)
        assert!(
            !a.trusted()
                .unwrap()
                .iter()
                .find(|t| t.device_id == b.device_id().unwrap())
                .unwrap()
                .auto_accept
        );
        a.set_auto_accept(b.device_id().unwrap(), true).unwrap();
        assert!(
            a.trusted()
                .unwrap()
                .iter()
                .find(|t| t.device_id == b.device_id().unwrap())
                .unwrap()
                .auto_accept
        );
        a.set_auto_accept(b.device_id().unwrap(), false).unwrap();
        assert!(
            !a.trusted()
                .unwrap()
                .iter()
                .find(|t| t.device_id == b.device_id().unwrap())
                .unwrap()
                .auto_accept
        );
        assert!(a.set_auto_accept("nope".into(), true).is_err());

        // B sends a file; A accepts via respond_offer.
        let src = dir_b.path().join("hello.txt");
        std::fs::write(&src, b"hello ffi").unwrap();
        b.send_files(
            a.device_id().unwrap(),
            vec![src.to_string_lossy().into_owned()],
        )
        .unwrap();
        let offer = wait_for(&la.events, "Offer on A", |e| {
            matches!(e, FfiEvent::Offer { .. })
        });
        let FfiEvent::Offer { transfer_id, .. } = offer else {
            panic!("expected Offer");
        };
        a.respond_offer(transfer_id, true).unwrap();
        wait_for(&lb.events, "Finished ok on B", |e| {
            matches!(e, FfiEvent::Finished { ok: true, .. })
        });
        assert_eq!(
            std::fs::read(dir_a.path().join("downloads").join("hello.txt")).unwrap(),
            b"hello ffi"
        );

        // Decline path.
        let src2 = dir_b.path().join("nope.txt");
        std::fs::write(&src2, b"nope").unwrap();
        b.send_files(
            a.device_id().unwrap(),
            vec![src2.to_string_lossy().into_owned()],
        )
        .unwrap();
        let offer2 = wait_for(
            &la.events,
            "second Offer on A",
            |e| matches!(e, FfiEvent::Offer { transfer_id: t, .. } if *t != transfer_id),
        );
        let FfiEvent::Offer {
            transfer_id: tid2, ..
        } = offer2
        else {
            panic!("expected Offer");
        };
        a.respond_offer(tid2, false).unwrap();
        wait_for(&lb.events, "Finished declined on B", |e| {
            matches!(e, FfiEvent::Finished { ok: false, .. })
        });
        assert!(!dir_a.path().join("downloads").join("nope.txt").exists());

        #[cfg(not(unix))]
        {
            let err = b
                .send_items(
                    a.device_id().unwrap(),
                    vec![FfiSendItem {
                        name: "x.bin".into(),
                        size: 1,
                        fd: 0,
                    }],
                )
                .unwrap_err();
            assert!(err.message().contains("unix"), "{err}");
            // Invalid second name also errors cleanly (non-unix shortcut).
            let err = b
                .send_items(
                    a.device_id().unwrap(),
                    vec![
                        FfiSendItem {
                            name: "ok.bin".into(),
                            size: 1,
                            fd: 0,
                        },
                        FfiSendItem {
                            name: "../evil".into(),
                            size: 1,
                            fd: 1,
                        },
                    ],
                )
                .unwrap_err();
            assert!(!err.message().is_empty(), "{err}");
        }

        #[cfg(unix)]
        {
            // SAFETY: path is a NUL-terminated literal; flags are read-only.
            let fd1 = unsafe { libc::open(c"/dev/null".as_ptr(), libc::O_RDONLY) };
            // SAFETY: same as above.
            let fd2 = unsafe { libc::open(c"/dev/null".as_ptr(), libc::O_RDONLY) };
            assert!(fd1 >= 0 && fd2 >= 0);
            let err = b
                .send_items(
                    a.device_id().unwrap(),
                    vec![
                        FfiSendItem {
                            name: "ok.bin".into(),
                            size: 0,
                            fd: fd1,
                        },
                        FfiSendItem {
                            name: "../evil".into(),
                            size: 0,
                            fd: fd2,
                        },
                    ],
                )
                .unwrap_err();
            assert!(err.message().contains("invalid file name"), "{err}");
            // Both fds were closed by the error path (ownership taken).
            // SAFETY: fds are integers we owned; F_GETFD on a closed fd fails.
            assert_eq!(unsafe { libc::fcntl(fd1, libc::F_GETFD) }, -1);
            // SAFETY: same as above.
            assert_eq!(unsafe { libc::fcntl(fd2, libc::F_GETFD) }, -1);

            // Duplicate fd must be rejected and closed once without double-close.
            let dup_fd = unsafe { libc::open(c"/dev/null".as_ptr(), libc::O_RDONLY) };
            assert!(dup_fd >= 0);
            let err_dup = b
                .send_items(
                    a.device_id().unwrap(),
                    vec![
                        FfiSendItem {
                            name: "first.bin".into(),
                            size: 0,
                            fd: dup_fd,
                        },
                        FfiSendItem {
                            name: "second.bin".into(),
                            size: 0,
                            fd: dup_fd,
                        },
                    ],
                )
                .unwrap_err();
            assert!(err_dup.message().contains("duplicate fd"), "{err_dup}");
            assert_eq!(unsafe { libc::fcntl(dup_fd, libc::F_GETFD) }, -1);
        }

        a.shutdown();
        b.shutdown();
        b.shutdown(); // idempotent
        assert!(b.local_addr().is_err());
    }

    #[test]
    fn refresh_peers_reports_online_then_offline() {
        let dir_a = tempfile::tempdir().unwrap();
        let dir_b = tempfile::tempdir().unwrap();
        let la = Arc::new(Collecting::default());
        let lb = Arc::new(Collecting::default());
        let a = FfiService::start(config("Alice", dir_a.path()), la.clone(), None).unwrap();
        let b = FfiService::start(config("Bob", dir_b.path()), lb.clone(), None).unwrap();

        let qr = a.pairing_qr().unwrap();
        b.pair_with_uri(qr.uri).unwrap();
        wait_for(&la.events, "Paired on A", |e| {
            matches!(e, FfiEvent::Paired { .. })
        });
        wait_for(&lb.events, "Paired on B", |e| {
            matches!(e, FfiEvent::Paired { .. })
        });

        // Initially offline (mDNS disabled).
        assert!(a.peers().unwrap().is_empty());

        a.refresh_peers().unwrap();
        wait_for(&la.events, "first PeersRefreshed", |e| {
            matches!(e, FfiEvent::PeersRefreshed)
        });
        assert!(a
            .peers()
            .unwrap()
            .iter()
            .any(|p| p.device_id == b.device_id().unwrap() && p.trusted));

        // Stop B, clear collected events, and refresh again.
        b.shutdown();
        std::thread::sleep(Duration::from_millis(50));
        la.events.lock().unwrap().clear();
        a.refresh_peers().unwrap();
        wait_for(&la.events, "second PeersRefreshed", |e| {
            matches!(e, FfiEvent::PeersRefreshed)
        });
        assert!(a.peers().unwrap().is_empty());

        a.shutdown();
    }

    #[test]
    fn send_text_delivers_events() {
        let la = Arc::new(Collecting::default());
        let lb = Arc::new(Collecting::default());
        let ta = tempfile::tempdir().unwrap();
        let tb = tempfile::tempdir().unwrap();
        let a = FfiService::start(config("Alice", ta.path()), la.clone(), None).unwrap();
        let b = FfiService::start(config("Bob", tb.path()), lb.clone(), None).unwrap();

        a.pair_with_uri(b.pairing_qr().unwrap().uri).unwrap();
        wait_for(&la.events, "Paired on A", |e| {
            matches!(e, FfiEvent::Paired { .. })
        });
        wait_for(&lb.events, "Paired on B", |e| {
            matches!(e, FfiEvent::Paired { .. })
        });
        b.set_auto_accept(a.device_id().unwrap(), true).unwrap();

        assert!(a.send_text(b.device_id().unwrap(), "   ".into()).is_err());
        a.send_text(b.device_id().unwrap(), "hello ffi".into())
            .unwrap();
        wait_for(&lb.events, "TextReceived on B", |e| {
            matches!(e, FfiEvent::TextReceived { text, .. } if text == "hello ffi")
        });
        wait_for(&la.events, "TextSent on A", |e| {
            matches!(e, FfiEvent::TextSent { ok: true, .. })
        });

        a.shutdown();
        b.shutdown();
    }

    #[test]
    fn manual_addr_and_advertise_ip_roundtrip() {
        let la = Arc::new(Collecting::default());
        let lb = Arc::new(Collecting::default());
        let ta = tempfile::tempdir().unwrap();
        let tb = tempfile::tempdir().unwrap();
        let a = FfiService::start(config("Alice", ta.path()), la.clone(), None).unwrap();
        let b = FfiService::start(config("Bob", tb.path()), lb.clone(), None).unwrap();

        a.pair_with_uri(b.pairing_qr().unwrap().uri).unwrap();
        wait_for(&la.events, "Paired on A", |e| {
            matches!(e, FfiEvent::Paired { .. })
        });
        let b_id = b.device_id().unwrap();
        let b_addr = b.local_addr().unwrap();
        a.set_peer_manual_addr(b_id.clone(), Some(b_addr.clone()))
            .unwrap();
        assert_eq!(
            a.trusted()
                .unwrap()
                .iter()
                .find(|t| t.device_id == b_id)
                .unwrap()
                .manual_addr,
            Some(b_addr)
        );
        assert!(a
            .set_peer_manual_addr(b_id.clone(), Some("bad-addr".into()))
            .is_err());
        a.set_peer_manual_addr(b_id.clone(), None).unwrap();
        assert!(a
            .trusted()
            .unwrap()
            .iter()
            .find(|t| t.device_id == b_id)
            .unwrap()
            .manual_addr
            .is_none());

        let qr = a.set_advertise_ip(Some("100.64.0.10".into())).unwrap();
        assert!(qr.uri.contains("100.64.0.10"));
        assert!(a.set_advertise_ip(Some("nope".into())).is_err());
        let _ifaces = a.list_network_interfaces().unwrap();

        a.shutdown();
        b.shutdown();
    }

    #[test]
    fn web_drop_start_and_stop_via_ffi() {
        let la = Arc::new(Collecting::default());
        let ta = tempfile::tempdir().unwrap();
        let a = FfiService::start(config("Alice", ta.path()), la.clone(), None).unwrap();

        assert!(a.web_drop_info().unwrap().is_none());
        let info = a.start_web_drop(vec![], true).unwrap();
        assert!(info.url.starts_with("http://"));
        assert!(info.qr_width > 0);
        assert_eq!(
            info.qr_modules.len(),
            (info.qr_width * info.qr_width) as usize
        );
        wait_for(&la.events, "WebDropStarted", |e| {
            matches!(e, FfiEvent::WebDropStarted { .. })
        });
        assert!(a.web_drop_info().unwrap().is_some());

        a.stop_web_drop().unwrap();
        wait_for(&la.events, "WebDropStopped", |e| {
            matches!(e, FfiEvent::WebDropStopped { .. })
        });
        assert!(a.web_drop_info().unwrap().is_none());

        a.shutdown();
    }

    #[test]
    fn unpaired_receive_mode_and_respond_offer_with_trust_via_ffi() {
        let la = Arc::new(Collecting::default());
        let ta = tempfile::tempdir().unwrap();
        let a = FfiService::start(config("Alice", ta.path()), la.clone(), None).unwrap();

        assert_eq!(a.receive_mode().unwrap(), FfiReceiveMode::Everyone);
        a.set_receive_mode(FfiReceiveMode::PairedOnly).unwrap();
        assert_eq!(a.receive_mode().unwrap(), FfiReceiveMode::PairedOnly);
        wait_for(&la.events, "ReceiveModeChanged PairedOnly", |e| {
            matches!(
                e,
                FfiEvent::ReceiveModeChanged {
                    mode: FfiReceiveMode::PairedOnly,
                    expires_at_secs: None,
                }
            )
        });

        a.set_receive_mode(FfiReceiveMode::EveryoneTenMin).unwrap();
        assert_eq!(a.receive_mode().unwrap(), FfiReceiveMode::EveryoneTenMin);
        wait_for(&la.events, "ReceiveModeChanged EveryoneTenMin", |e| {
            matches!(
                e,
                FfiEvent::ReceiveModeChanged {
                    mode: FfiReceiveMode::EveryoneTenMin,
                    expires_at_secs: Some(_),
                }
            )
        });

        // Safe no-op for unknown transfer id.
        a.respond_offer_with_trust(999_999, true, true).unwrap();

        a.shutdown();
    }

    #[test]
    fn wave1_dnd_auto_copy_and_web_drop_options_via_ffi() {
        let la = Arc::new(Collecting::default());
        let lb = Arc::new(Collecting::default());
        let ta = tempfile::tempdir().unwrap();
        let tb = tempfile::tempdir().unwrap();
        let a = FfiService::start(config("Alice", ta.path()), la.clone(), None).unwrap();
        let b = FfiService::start(config("Bob", tb.path()), lb.clone(), None).unwrap();

        a.pair_with_uri(b.pairing_qr().unwrap().uri).unwrap();
        wait_for(&la.events, "Paired on A", |e| {
            matches!(e, FfiEvent::Paired { .. })
        });
        let b_id = b.device_id().unwrap();
        a.set_peer_auto_copy_text(b_id.clone(), true).unwrap();
        assert!(
            a.trusted()
                .unwrap()
                .iter()
                .find(|t| t.device_id == b_id)
                .unwrap()
                .auto_copy_text
        );

        assert!(!a.is_dnd().unwrap());
        a.set_dnd(true).unwrap();
        assert!(a.is_dnd().unwrap());
        wait_for(&la.events, "DndChanged true", |e| {
            matches!(e, FfiEvent::DndChanged { enabled: true })
        });

        let wd = a
            .start_web_drop_with_options(
                vec![],
                FfiWebDropOptions {
                    allow_upload: true,
                    allow_preview: true,
                    one_time: true,
                    pin: Some("1234".into()),
                    idle_timeout_secs: 0,
                },
            )
            .unwrap();
        assert!(wd.allow_preview);
        assert!(wd.one_time);
        assert_eq!(wd.pin.as_deref(), Some("1234"));
        assert_eq!(wd.idle_timeout_secs, 0);
        a.web_drop_push_text("note from ffi".into()).unwrap();
        a.stop_web_drop().unwrap();

        a.shutdown();
        b.shutdown();
    }
}
