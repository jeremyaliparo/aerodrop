use crate::history::{self, HistoryDirection, HistoryKind, PersistedHistoryEntry, MAX_HISTORY_ENTRIES};
use aerodrop_core::protocol::Entry;
use aerodrop_core::service::{Direction, Event, PairingQrInfo, PeerInfo, ReceiveMode, TrustedInfo};
use aerodrop_core::WebDropInfo;
use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileKind {
    Folder,
    Image,
    Video,
    Archive,
    File,
}

impl FileKind {
    pub fn from_path(path: &Path, is_dir: bool) -> Self {
        if is_dir {
            return Self::Folder;
        }
        let ext = path
            .extension()
            .and_then(|s| s.to_str())
            .map(|s| s.to_ascii_lowercase())
            .unwrap_or_default();
        match ext.as_str() {
            "png" | "jpg" | "jpeg" | "webp" | "gif" | "heic" | "dng" | "raw" | "bmp" | "svg" => {
                Self::Image
            }
            "mp4" | "mov" | "mkv" | "webm" | "avi" | "m4v" => Self::Video,
            "zip" | "7z" | "rar" | "tar" | "gz" | "xz" | "zst" => Self::Archive,
            _ => Self::File,
        }
    }
}

#[derive(Debug, Clone)]
pub enum QueuedSource {
    Path(PathBuf),
    Bytes(Arc<Vec<u8>>),
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct QueuedItem {
    pub id: u64,
    pub source: QueuedSource,
    pub name: String,
    pub size: u64,
    pub is_dir: bool,
    pub sizing: bool,
    pub kind: FileKind,
}

impl QueuedItem {
    pub fn path(&self) -> Option<&Path> {
        match &self.source {
            QueuedSource::Path(p) => Some(p.as_path()),
            QueuedSource::Bytes(_) => None,
        }
    }
}

/// Format a list of transferred filenames concisely for UI rows.
pub fn summarize_files(files: &[String]) -> String {
    match files.len() {
        0 => "Transfer".to_string(),
        1 => files[0].clone(),
        2 => format!("{}, {}", files[0], files[1]),
        n => format!("{}, {} +{} more", files[0], files[1], n - 2),
    }
}

#[derive(Debug, Clone)]
pub struct TransferRow {
    pub id: u64,
    pub direction: Direction,
    pub target: String,
    pub files: Vec<String>,
    pub bytes: u64,
    pub total: u64,
    pub verification_code: Option<String>,
    pub finished: Option<(bool, String, Instant)>,
    pub started: Option<Instant>,
    samples: VecDeque<(Instant, u64)>,
    pub spark_samples: VecDeque<f32>,
}

impl TransferRow {
    fn new(id: u64, direction: Direction, target: String) -> Self {
        Self {
            id,
            direction,
            target,
            files: Vec::new(),
            bytes: 0,
            total: 0,
            verification_code: None,
            finished: None,
            started: None,
            samples: VecDeque::new(),
            spark_samples: VecDeque::new(),
        }
    }

    /// Recent throughput in decimal MB/s over a ~1 s window ending at `now`.
    pub fn speed_mbps(&self, now: Instant) -> f64 {
        let Some(&(t0, b0)) = self.samples.front() else {
            return 0.0;
        };
        let dt = now.duration_since(t0).as_secs_f64();
        if dt <= 0.01 || self.bytes <= b0 {
            return 0.0;
        }
        (self.bytes - b0) as f64 / 1e6 / dt
    }

    /// Estimated remaining time in seconds based on recent speed.
    pub fn eta_secs(&self, now: Instant) -> Option<f64> {
        if self.finished.is_some() || self.total == 0 || self.bytes >= self.total {
            return None;
        }
        let speed_bps = self.speed_mbps(now) * 1e6;
        if speed_bps <= 10_000.0 {
            return None;
        }
        Some((self.total - self.bytes) as f64 / speed_bps)
    }

    /// Average throughput over [started, finished] in decimal MB/s.
    /// None unless finished (with a Progress-created start), dt >= 0.05s, bytes > 0.
    pub fn avg_mbps(&self) -> Option<f64> {
        let (ok, _, end) = self.finished.as_ref()?;
        let start = self.started.as_ref()?;
        let dt = end.duration_since(*start).as_secs_f64();
        if dt < 0.05 {
            return None;
        }
        let bytes_eff = if *ok {
            self.bytes.max(self.total)
        } else {
            self.bytes
        };
        if bytes_eff == 0 {
            return None;
        }
        Some(bytes_eff as f64 / 1e6 / dt)
    }

    pub fn percent(&self) -> f64 {
        if self.total == 0 {
            if self.finished.is_some() {
                100.0
            } else {
                0.0
            }
        } else {
            (self.bytes as f64 / self.total as f64 * 100.0).min(100.0)
        }
    }
}

#[derive(Debug, Clone)]
pub struct TextOfferInfo {
    pub transfer_id: u64,
    pub from_device_id: String,
    pub from_name: String,
    pub preview: String,
    pub byte_len: u64,
    pub is_paired: bool,
    pub verification_code: Option<String>,
    pub received_at: Instant,
}

impl TextOfferInfo {
    pub fn remaining_secs(&self, now: Instant) -> u64 {
        let elapsed = now.duration_since(self.received_at).as_secs();
        60u64.saturating_sub(elapsed)
    }
}

#[derive(Debug, Clone)]
pub struct OfferInfo {
    pub transfer_id: u64,
    pub from_device_id: String,
    pub from_name: String,
    pub entries: Vec<Entry>,
    pub total_bytes: u64,
    pub is_paired: bool,
    pub verification_code: Option<String>,
    pub dest_dir: PathBuf,
    pub free_bytes: Option<u64>,
    pub has_executable: bool,
    pub received_at: Instant,
}

impl OfferInfo {
    pub fn remaining_secs(&self, now: Instant) -> u64 {
        let elapsed = now.duration_since(self.received_at).as_secs();
        60u64.saturating_sub(elapsed)
    }

    pub fn remaining_fraction(&self, now: Instant) -> f32 {
        let elapsed = now.duration_since(self.received_at).as_secs_f32();
        (1.0 - elapsed / 60.0).clamp(0.0, 1.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToastKind {
    Info,
    Success,
    Warning,
    Error,
}

#[derive(Debug, Default)]
pub struct AppState {
    pub trusted: Vec<TrustedInfo>,
    pub peers: Vec<PeerInfo>,
    pub receive_mode: ReceiveMode,
    pub receive_mode_expires_at_secs: Option<u64>,
    pub dnd: bool,
    pub qr: Option<PairingQrInfo>,
    pub web_drop: Option<WebDropInfo>,
    pub offer: Option<OfferInfo>,
    pub pending_offers: VecDeque<OfferInfo>,
    pub text_offer: Option<TextOfferInfo>,
    pub latest_received_text: Option<(String, String)>,
    pub transfers: Vec<TransferRow>,
    pub history: VecDeque<PersistedHistoryEntry>,
    pub history_dirty: bool,
    pending_outbound_paths: HashMap<String, VecDeque<Vec<PathBuf>>>,
    pub queue: Vec<QueuedItem>,
    pub toast: Option<(String, Instant)>,
    pub toast_kind: Option<ToastKind>,
    pub listening: Option<SocketAddr>,
    pub refreshing_peers: bool,
    next_queue_id: u64,
}

pub fn dir_size(path: &Path) -> u64 {
    let mut total = 0u64;
    if let Ok(rd) = std::fs::read_dir(path) {
        for entry in rd.flatten() {
            let p = entry.path();
            let Ok(ft) = entry.file_type() else { continue };
            if ft.is_symlink() {
                continue;
            } else if ft.is_file() {
                total += entry.metadata().map(|m| m.len()).unwrap_or(0);
            } else if ft.is_dir() {
                total += dir_size(&p);
            }
        }
    }
    total
}

fn path_size(path: &Path) -> u64 {
    match std::fs::symlink_metadata(path) {
        Ok(md) if md.file_type().is_dir() => dir_size(path),
        Ok(md) if md.is_file() => md.len(),
        _ => 0,
    }
}

impl AppState {
    pub fn new() -> Self {
        Self::default()
    }

    fn alloc_queue_id(&mut self) -> u64 {
        self.next_queue_id += 1;
        self.next_queue_id
    }

    /// Synchronous helper retained for unit tests and CLI demo staging.
    pub fn add_paths(&mut self, paths: Vec<PathBuf>) {
        for p in paths {
            let is_dir = std::fs::symlink_metadata(&p)
                .map(|m| m.file_type().is_dir())
                .unwrap_or(false);
            let name = p
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| p.display().to_string());
            let size = path_size(&p);
            let id = self.alloc_queue_id();
            let kind = FileKind::from_path(&p, is_dir);
            self.queue.push(QueuedItem {
                id,
                source: QueuedSource::Path(p),
                name,
                size,
                is_dir,
                sizing: false,
                kind,
            });
        }
    }

    /// UI-thread safe queueing: files resolve immediately; directories return
    /// `(id, path)` pairs to be measured off the UI thread.
    pub fn add_paths_fast(&mut self, paths: Vec<PathBuf>) -> Vec<(u64, PathBuf)> {
        let mut pending_dirs = Vec::new();
        for p in paths {
            let meta = std::fs::symlink_metadata(&p).ok();
            let is_dir = meta.as_ref().map(|m| m.file_type().is_dir()).unwrap_or(false);
            let size = if is_dir {
                0
            } else {
                meta.map(|m| m.len()).unwrap_or(0)
            };
            let name = p
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| p.display().to_string());
            let id = self.alloc_queue_id();
            let kind = FileKind::from_path(&p, is_dir);
            if is_dir {
                pending_dirs.push((id, p.clone()));
            }
            self.queue.push(QueuedItem {
                id,
                source: QueuedSource::Path(p),
                name,
                size,
                is_dir,
                sizing: is_dir,
                kind,
            });
        }
        pending_dirs
    }

    pub fn set_item_size(&mut self, id: u64, size: u64) {
        if let Some(item) = self.queue.iter_mut().find(|q| q.id == id) {
            item.size = size;
            item.sizing = false;
        }
    }

    #[allow(dead_code)]
    pub fn remove_queue(&mut self, idx: usize) {
        if idx < self.queue.len() {
            self.queue.remove(idx);
        }
    }

    pub fn remove_queue_by_id(&mut self, id: u64) {
        self.queue.retain(|q| q.id != id);
    }

    pub fn clear_queue(&mut self) {
        self.queue.clear();
    }

    pub fn queue_total(&self) -> u64 {
        self.queue.iter().map(|q| q.size).sum()
    }

    pub fn queue_has_sizing(&self) -> bool {
        self.queue.iter().any(|q| q.sizing)
    }

    /// Queue an in-memory item (such as a pasted clipboard screenshot) with zero temp files.
    pub fn add_memory_item(&mut self, name: String, bytes: Vec<u8>, kind: FileKind) -> u64 {
        let size = bytes.len() as u64;
        let id = self.alloc_queue_id();
        self.queue.push(QueuedItem {
            id,
            source: QueuedSource::Bytes(Arc::new(bytes)),
            name,
            size,
            is_dir: false,
            sizing: false,
            kind,
        });
        id
    }

    pub fn take_queue_items(&mut self) -> Vec<QueuedItem> {
        self.queue.drain(..).collect()
    }

    pub fn take_queue(&mut self) -> Vec<PathBuf> {
        self.queue
            .drain(..)
            .filter_map(|q| match q.source {
                QueuedSource::Path(p) => Some(p),
                QueuedSource::Bytes(_) => None,
            })
            .collect()
    }

    pub fn is_online(&self, device_id: &str) -> bool {
        self.peers.iter().any(|p| p.device_id == device_id)
    }

    #[allow(dead_code)]
    pub fn peer_addr(&self, device_id: &str) -> Option<SocketAddr> {
        self.peers
            .iter()
            .find(|p| p.device_id == device_id)
            .map(|p| p.addr)
    }

    pub fn display_target(&self, raw: &str) -> String {
        self.trusted
            .iter()
            .find(|t| t.device_id == raw)
            .map(|t| t.name.clone())
            .or_else(|| {
                self.peers
                    .iter()
                    .find(|p| p.device_id == raw)
                    .map(|p| p.name.clone())
            })
            .unwrap_or_else(|| raw.to_string())
    }

    #[allow(dead_code)]
    pub(crate) fn toast(&mut self, text: String, now: Instant) {
        self.toast_with_kind(text, ToastKind::Info, now);
    }

    pub(crate) fn toast_with_kind(&mut self, text: String, kind: ToastKind, now: Instant) {
        self.toast = Some((text, now + Duration::from_secs(5)));
        self.toast_kind = Some(kind);
    }

    pub fn apply_event(&mut self, ev: Event, now: Instant) {
        match ev {
            Event::Peers(peers) => self.peers = peers,
            Event::PeersRefreshed => {
                if self.refreshing_peers {
                    self.refreshing_peers = false;
                    let online = self
                        .trusted
                        .iter()
                        .filter(|d| self.is_online(&d.device_id))
                        .count();
                    let total = self.trusted.len();
                    let nearby = self
                        .peers
                        .iter()
                        .filter(|p| !self.trusted.iter().any(|t| t.device_id == p.device_id))
                        .count();
                    let msg = match (total > 0, nearby > 0) {
                        (true, true) => {
                            format!("Devices refreshed · {online} of {total} online, {nearby} nearby")
                        }
                        (true, false) => {
                            format!("Devices refreshed · {online} of {total} online")
                        }
                        (false, true) => format!("Devices refreshed · {nearby} nearby on Wi-Fi"),
                        (false, false) => "Devices refreshed".to_string(),
                    };
                    let kind = if online > 0 || nearby > 0 || total == 0 {
                        ToastKind::Success
                    } else {
                        ToastKind::Info
                    };
                    self.toast_with_kind(msg, kind, now);
                }
            }
            Event::Trusted(trusted) => self.trusted = trusted,
            Event::PairingQr(qr) => self.qr = Some(qr),
            Event::ReceiveModeChanged {
                mode,
                expires_at_secs,
            } => {
                self.receive_mode = mode;
                self.receive_mode_expires_at_secs = expires_at_secs;
            }
            Event::DndChanged(enabled) => {
                self.dnd = enabled;
            }
            Event::Paired(info) => {
                if let Some(slot) = self
                    .trusted
                    .iter_mut()
                    .find(|t| t.device_id == info.device_id)
                {
                    *slot = info.clone();
                } else {
                    self.trusted.push(info.clone());
                }
                self.toast_with_kind(format!("{} paired", info.name), ToastKind::Success, now);
            }
            Event::Offer {
                transfer_id,
                from_device_id,
                from_name,
                entries,
                total_bytes,
                is_paired,
                verification_code,
            } => {
                let has_executable = entries
                    .iter()
                    .any(|e| !e.is_dir && aerodrop_core::is_executable_or_script(&e.rel_path));
                let info = OfferInfo {
                    transfer_id,
                    from_device_id,
                    from_name,
                    entries,
                    total_bytes,
                    is_paired,
                    verification_code,
                    dest_dir: PathBuf::new(),
                    free_bytes: None,
                    has_executable,
                    received_at: now,
                };
                if self.offer.is_none() {
                    self.offer = Some(info);
                } else {
                    self.pending_offers.push_back(info);
                }
            }
            Event::TransferStarted {
                transfer_id,
                direction,
                target,
                files,
                total,
                verification_code,
            } => {
                let target_label = self.display_target(&target);
                let idx = match self
                    .transfers
                    .iter()
                    .position(|t| t.id == transfer_id && t.direction == direction)
                {
                    Some(i) => i,
                    None => {
                        let mut row = TransferRow::new(transfer_id, direction, target_label);
                        row.started = Some(now);
                        self.transfers.push(row);
                        self.transfers.len() - 1
                    }
                };
                if let Some(row) = self.transfers.get_mut(idx) {
                    row.files = files;
                    row.total = total;
                    row.verification_code = verification_code;
                    if row.started.is_none() {
                        row.started = Some(now);
                    }
                }
            }
            Event::Progress {
                transfer_id,
                direction,
                target,
                bytes,
                total,
            } => {
                let target_label = self.display_target(&target);
                let idx = match self
                    .transfers
                    .iter()
                    .position(|t| t.id == transfer_id && t.direction == direction)
                {
                    Some(i) => i,
                    None => {
                        let mut row = TransferRow::new(transfer_id, direction, target_label);
                        row.started = Some(now);
                        self.transfers.push(row);
                        self.transfers.len() - 1
                    }
                };
                let Some(row) = self.transfers.get_mut(idx) else {
                    return;
                };
                row.bytes = bytes;
                row.total = total;
                row.samples.push_back((now, bytes));
                // Keep roughly the last second (plus one boundary sample).
                let window_start = now.checked_sub(Duration::from_secs(1)).unwrap_or(now);
                while row.samples.len() > 2 {
                    let second = row.samples[1].0;
                    if second < window_start {
                        row.samples.pop_front();
                    } else {
                        break;
                    }
                }
                let spd = row.speed_mbps(now) as f32;
                if spd > 0.0 || row.spark_samples.is_empty() {
                    row.spark_samples.push_back(spd);
                    while row.spark_samples.len() > 48 {
                        row.spark_samples.pop_front();
                    }
                }
            }
            Event::Finished {
                transfer_id,
                direction,
                target,
                ok,
                message,
                files,
            } => {
                let target_label = self.display_target(&target);
                let idx = match self
                    .transfers
                    .iter()
                    .position(|t| t.id == transfer_id && t.direction == direction)
                {
                    Some(i) => i,
                    None => {
                        self.transfers
                            .push(TransferRow::new(transfer_id, direction, target_label));
                        self.transfers.len() - 1
                    }
                };
                let Some(row) = self.transfers.get_mut(idx) else {
                    return;
                };
                if ok && row.total > 0 {
                    row.bytes = row.total;
                }
                if !files.is_empty() {
                    row.files = files;
                }
                row.finished = Some((ok, message.clone(), now));
                let target_device_id = self
                    .trusted
                    .iter()
                    .find(|d| d.name == target || d.device_id == target)
                    .map(|d| d.device_id.clone())
                    .or_else(|| {
                        self.peers
                            .iter()
                            .find(|p| p.name == target || p.device_id == target)
                            .map(|p| p.device_id.clone())
                    });
                let source_paths = if direction == Direction::Outgoing {
                    target_device_id
                        .as_deref()
                        .and_then(|id| {
                            self.pending_outbound_paths
                                .get_mut(id)
                                .and_then(|q| q.pop_front())
                        })
                        .unwrap_or_default()
                } else {
                    Vec::new()
                };
                let entry = PersistedHistoryEntry {
                    direction: HistoryDirection::from(row.direction),
                    kind: HistoryKind::Files,
                    target: row.target.clone(),
                    target_device_id,
                    files: row.files.clone(),
                    source_paths,
                    text: None,
                    bytes: row.bytes,
                    avg_mbps: row.avg_mbps(),
                    ok,
                    message: message.clone(),
                    timestamp_secs: history::now_unix_secs(),
                };
                let row_target = row.target.clone();
                let is_cancelled = !ok && message.to_ascii_lowercase().contains("cancel");
                self.push_history(entry);
                if ok {
                    let verb = if direction == Direction::Incoming {
                        "Received from"
                    } else {
                        "Sent to"
                    };
                    self.toast_with_kind(
                        format!("{verb} {row_target}"),
                        ToastKind::Success,
                        now,
                    );
                } else if is_cancelled {
                    self.toast_with_kind(
                        format!("Transfer cancelled · {row_target}"),
                        ToastKind::Warning,
                        now,
                    );
                } else {
                    self.toast_with_kind(
                        format!("Transfer failed: {message}"),
                        ToastKind::Error,
                        now,
                    );
                }
                // Cap the active list at 8, dropping the oldest rows first.
                while self.transfers.len() > 8 {
                    self.transfers.remove(0);
                }
            }
            Event::TextOffer {
                transfer_id,
                from_device_id,
                from_name,
                preview,
                byte_len,
                is_paired,
                verification_code,
            } => {
                let label = self.display_target(&from_name);
                self.text_offer = Some(TextOfferInfo {
                    transfer_id,
                    from_device_id,
                    from_name: label,
                    preview,
                    byte_len,
                    is_paired,
                    verification_code,
                    received_at: now,
                });
            }
            Event::TextReceived {
                from_device_id,
                from_name,
                text,
                ..
            } => {
                let label = self.display_target(&from_name);
                self.latest_received_text = Some((label.clone(), text.clone()));
                self.push_history(PersistedHistoryEntry {
                    direction: HistoryDirection::Incoming,
                    kind: HistoryKind::Text,
                    target: label.clone(),
                    target_device_id: Some(from_device_id),
                    files: Vec::new(),
                    source_paths: Vec::new(),
                    bytes: text.len() as u64,
                    text: Some(text),
                    avg_mbps: None,
                    ok: true,
                    message: String::new(),
                    timestamp_secs: history::now_unix_secs(),
                });
                self.toast_with_kind(format!("Text received from {label}"), ToastKind::Success, now);
            }
            Event::TextSent {
                target,
                text,
                ok,
                message,
                ..
            } => {
                let label = self.display_target(&target);
                let target_device_id = self
                    .trusted
                    .iter()
                    .find(|d| d.name == target || d.device_id == target)
                    .map(|d| d.device_id.clone())
                    .or_else(|| {
                        self.peers
                            .iter()
                            .find(|p| p.name == target || p.device_id == target)
                            .map(|p| p.device_id.clone())
                    });
                self.push_history(PersistedHistoryEntry {
                    direction: HistoryDirection::Outgoing,
                    kind: HistoryKind::Text,
                    target: label.clone(),
                    target_device_id,
                    files: Vec::new(),
                    source_paths: Vec::new(),
                    bytes: text.len() as u64,
                    text: Some(text),
                    avg_mbps: None,
                    ok,
                    message: message.clone(),
                    timestamp_secs: history::now_unix_secs(),
                });
                if ok {
                    self.toast_with_kind(format!("Sent text to {label}"), ToastKind::Success, now);
                } else {
                    self.toast_with_kind(
                        format!("Send text failed: {message}"),
                        ToastKind::Error,
                        now,
                    );
                }
            }
            Event::WebDropStarted(info) => {
                self.web_drop = Some(info);
            }
            Event::WebDropStopped { reason } => {
                self.web_drop = None;
                if reason == "expired" {
                    self.toast_with_kind(
                        "Guest Web Drop expired after idle timeout".to_string(),
                        ToastKind::Info,
                        now,
                    );
                } else if reason == "burned" {
                    self.toast_with_kind(
                        "One-time Web Drop link burned after download".to_string(),
                        ToastKind::Info,
                        now,
                    );
                }
            }
            Event::WebDropActivity {
                direction,
                name,
                bytes,
                peer_ip,
            } => {
                let peer = format!("Web Guest ({peer_ip})");
                self.push_history(PersistedHistoryEntry {
                    direction: HistoryDirection::from(direction),
                    kind: HistoryKind::Files,
                    target: peer.clone(),
                    target_device_id: None,
                    files: vec![name.clone()],
                    source_paths: Vec::new(),
                    bytes,
                    text: None,
                    avg_mbps: None,
                    ok: true,
                    message: String::new(),
                    timestamp_secs: history::now_unix_secs(),
                });
                let verb = match direction {
                    Direction::Incoming => "received from",
                    Direction::Outgoing => "downloaded by",
                };
                self.toast_with_kind(
                    format!("{name} {verb} {peer}"),
                    ToastKind::Success,
                    now,
                );
            }
            Event::Error(msg) => self.toast_with_kind(msg, ToastKind::Error, now),
        }
    }

    pub fn record_outbound_paths(&mut self, device_id: &str, paths: Vec<PathBuf>) {
        self.pending_outbound_paths
            .entry(device_id.to_string())
            .or_default()
            .push_back(paths);
    }

    pub fn push_history(&mut self, entry: PersistedHistoryEntry) {
        self.history.push_front(entry);
        while self.history.len() > MAX_HISTORY_ENTRIES {
            self.history.pop_back();
        }
        self.history_dirty = true;
    }

    pub fn clear_history(&mut self) {
        self.history.clear();
        self.history_dirty = true;
    }

    pub fn clear_offer(&mut self) {
        self.offer = self.pending_offers.pop_front();
    }

    pub fn clear_text_offer(&mut self) {
        self.text_offer = None;
    }

    pub fn begin_refresh_peers(&mut self) {
        self.refreshing_peers = true;
    }

    /// Expire toasts and prune long-finished active rows (history stays persisted).
    pub fn tick(&mut self, now: Instant) {
        if let Some((_, expiry)) = &self.toast {
            if now >= *expiry {
                self.toast = None;
                self.toast_kind = None;
            }
        }
        self.transfers.retain(|t| match &t.finished {
            Some((_, _, at)) => now.duration_since(*at) <= Duration::from_secs(30),
            None => true,
        });
        self.pending_offers
            .retain(|o| now.duration_since(o.received_at) < Duration::from_secs(60));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aerodrop_core::service::TrustedInfo;
    use std::fs;

    fn progress(id: u64, bytes: u64, total: u64) -> Event {
        Event::Progress {
            transfer_id: id,
            direction: Direction::Outgoing,
            target: "Peer".into(),
            bytes,
            total,
        }
    }

    #[test]
    fn progress_speed_and_finished() {
        let mut s = AppState::new();
        let t0 = Instant::now();
        s.apply_event(progress(1, 0, 100_000_000), t0);
        s.apply_event(
            progress(1, 5_000_000, 100_000_000),
            t0 + Duration::from_millis(500),
        );
        s.apply_event(
            progress(1, 10_000_000, 100_000_000),
            t0 + Duration::from_secs(1),
        );
        assert_eq!(s.transfers.len(), 1);
        let speed = s.transfers[0].speed_mbps(t0 + Duration::from_secs(1));
        assert!((speed - 10.0).abs() < 0.01, "speed {speed}");
        assert!((s.transfers[0].percent() - 10.0).abs() < 0.01);
        assert!(!s.transfers[0].spark_samples.is_empty());
        s.apply_event(
            Event::Finished {
                transfer_id: 1,
                direction: Direction::Outgoing,
                target: "Peer".into(),
                ok: true,
                message: String::new(),
                files: vec!["movie.mp4".into()],
            },
            t0 + Duration::from_secs(1),
        );
        assert!(s.transfers[0].finished.as_ref().unwrap().0);
        assert_eq!(s.transfers[0].percent(), 100.0);
        assert_eq!(s.history.len(), 1);
        assert_eq!(s.history[0].files, vec!["movie.mp4".to_string()]);
        // pruned from active rows after 30s idle, preserved in history
        s.tick(t0 + Duration::from_secs(32));
        assert!(s.transfers.is_empty());
        assert_eq!(s.history.len(), 1);
    }

    #[test]
    fn avg_mbps_finished_and_tiny_dt_and_finished_only() {
        let mut s = AppState::new();
        let t0 = Instant::now();
        s.apply_event(progress(1, 50_000_000, 100_000_000), t0);
        s.apply_event(
            progress(1, 100_000_000, 100_000_000),
            t0 + Duration::from_secs(1),
        );
        assert_eq!(s.transfers[0].started, Some(t0));
        assert!(s.transfers[0].avg_mbps().is_none(), "not finished yet");
        s.apply_event(
            Event::Finished {
                transfer_id: 1,
                direction: Direction::Outgoing,
                target: "Peer".into(),
                ok: true,
                message: String::new(),
                files: vec![],
            },
            t0 + Duration::from_secs(2),
        );
        let avg = s.transfers[0].avg_mbps().expect("avg after finish");
        assert!((avg - 50.0).abs() < 0.01, "avg {avg}");
        assert_eq!(s.transfers[0].started, Some(t0), "start kept on update");

        // dt < 0.05 s -> None
        let mut s2 = AppState::new();
        s2.apply_event(progress(2, 10_000_000, 10_000_000), t0);
        s2.apply_event(
            Event::Finished {
                transfer_id: 2,
                direction: Direction::Outgoing,
                target: "Peer".into(),
                ok: true,
                message: String::new(),
                files: vec![],
            },
            t0 + Duration::from_millis(10),
        );
        assert!(s2.transfers[0].avg_mbps().is_none());

        // Finished-only row (no Progress) -> started None -> avg None
        let mut s3 = AppState::new();
        s3.apply_event(
            Event::Finished {
                transfer_id: 3,
                direction: Direction::Outgoing,
                target: "Peer".into(),
                ok: true,
                message: String::new(),
                files: vec![],
            },
            t0 + Duration::from_secs(1),
        );
        assert_eq!(s3.transfers[0].started, None);
        assert!(s3.transfers[0].avg_mbps().is_none());
    }

    #[test]
    fn offer_set_clear_and_toast_expiry() {
        let mut s = AppState::new();
        let t0 = Instant::now();
        s.apply_event(
            Event::Offer {
                transfer_id: 7,
                from_device_id: "dev1".into(),
                from_name: "Alice".into(),
                entries: vec![],
                total_bytes: 42,
                is_paired: true,
                verification_code: None,
            },
            t0,
        );
        assert_eq!(s.offer.as_ref().unwrap().from_name, "Alice");
        assert_eq!(s.offer.as_ref().unwrap().remaining_secs(t0), 60);
        s.clear_offer();
        assert!(s.offer.is_none());
        s.apply_event(Event::Error("boom".into()), t0);
        assert_eq!(s.toast.as_ref().unwrap().0, "boom");
        s.tick(t0 + Duration::from_secs(4));
        assert!(s.toast.is_some());
        s.tick(t0 + Duration::from_secs(6));
        assert!(s.toast.is_none());
    }

    #[test]
    fn offers_queue_promote_and_expire() {
        let mut s = AppState::new();
        let t0 = Instant::now();
        for (id, name) in [(1u64, "Alice"), (2u64, "Bob"), (3u64, "Carol")] {
            s.apply_event(
                Event::Offer {
                    transfer_id: id,
                    from_device_id: format!("dev-{id}"),
                    from_name: name.into(),
                    entries: vec![],
                    total_bytes: id * 10,
                    is_paired: true,
                    verification_code: None,
                },
                t0,
            );
        }
        assert_eq!(s.offer.as_ref().unwrap().from_name, "Alice");
        assert_eq!(s.pending_offers.len(), 2);

        s.clear_offer();
        assert_eq!(s.offer.as_ref().unwrap().from_name, "Bob");
        assert_eq!(s.pending_offers.len(), 1);

        // Expire Carol after 60s.
        s.tick(t0 + Duration::from_secs(61));
        assert!(s.pending_offers.is_empty());
        s.clear_offer();
        assert!(s.offer.is_none());
    }

    #[test]
    fn paired_toast_and_trusted_upsert() {
        let mut s = AppState::new();
        let info = TrustedInfo {
            device_id: "dev9".into(),
            name: "Phone".into(),
            server_fp: [1u8; 32],
            last_addr: None,
            manual_addr: None,
            added_at_secs: 0,
            auto_accept: false,
            receive_dir: None,
            auto_copy_text: false,
        };
        s.apply_event(Event::Paired(info.clone()), Instant::now());
        assert_eq!(s.trusted.len(), 1);
        assert!(s.toast.as_ref().unwrap().0.contains("Phone"));
        s.apply_event(Event::Paired(info), Instant::now());
        assert_eq!(s.trusted.len(), 1);
    }

    #[test]
    fn queue_add_remove_clear_total_and_fast_sizing() {
        let td = tempfile::tempdir().unwrap();
        let f = td.path().join("a.txt");
        fs::write(&f, b"12345").unwrap();
        let sub = td.path().join("folder");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("b.txt"), b"123").unwrap();
        let mut s = AppState::new();
        let pending = s.add_paths_fast(vec![f.clone(), sub.clone()]);
        assert_eq!(s.queue.len(), 2);
        assert_eq!(pending.len(), 1);
        assert!(s.queue[1].sizing);
        s.set_item_size(pending[0].0, dir_size(&pending[0].1));
        assert!(!s.queue[1].sizing);
        assert_eq!(s.queue_total(), 8);
        assert_eq!(s.queue[0].name, "a.txt");
        s.remove_queue(0);
        assert_eq!(s.queue_total(), 3);
        s.clear_queue();
        assert!(s.queue.is_empty());
        s.add_paths(vec![f]);
        assert_eq!(s.take_queue().len(), 1);
        assert!(s.queue.is_empty());
    }

    #[test]
    fn started_and_summarize_files() {
        assert_eq!(summarize_files(&[]), "Transfer");
        assert_eq!(summarize_files(&["a.png".into()]), "a.png");
        assert_eq!(
            summarize_files(&["a.png".into(), "b.png".into()]),
            "a.png, b.png"
        );
        assert_eq!(
            summarize_files(&["a.png".into(), "b.png".into(), "c.png".into()]),
            "a.png, b.png +1 more"
        );

        let mut s = AppState::new();
        let t0 = Instant::now();
        s.apply_event(
            Event::TransferStarted {
                transfer_id: 9,
                direction: Direction::Outgoing,
                target: "Phone".into(),
                files: vec!["clip.mov".into()],
                total: 1000,
                verification_code: None,
            },
            t0,
        );
        assert_eq!(s.transfers[0].files, vec!["clip.mov".to_string()]);
    }

    #[test]
    fn text_offer_received_and_sent_update_history() {
        let mut s = AppState::new();
        let t0 = Instant::now();
        s.apply_event(
            Event::TextOffer {
                transfer_id: 1,
                from_device_id: "d1".into(),
                from_name: "Phone".into(),
                preview: "hello".into(),
                byte_len: 5,
                is_paired: true,
                verification_code: None,
            },
            t0,
        );
        assert_eq!(s.text_offer.as_ref().unwrap().from_name, "Phone");
        s.clear_text_offer();
        assert!(s.text_offer.is_none());

        s.apply_event(
            Event::TextReceived {
                transfer_id: 1,
                from_device_id: "d1".into(),
                from_name: "Phone".into(),
                text: "https://example.com".into(),
            },
            t0,
        );
        assert!(s.history_dirty);
        assert_eq!(s.history.len(), 1);
        assert_eq!(s.history[0].kind, HistoryKind::Text);
        assert_eq!(s.latest_received_text.as_ref().unwrap().1, "https://example.com");

        s.history_dirty = false;
        s.apply_event(
            Event::TextSent {
                transfer_id: 2,
                target: "Phone".into(),
                text: "hi back".into(),
                ok: true,
                message: String::new(),
            },
            t0,
        );
        assert!(s.history_dirty);
        assert_eq!(s.history.len(), 2);
        assert_eq!(s.history[0].direction, HistoryDirection::Outgoing);
        assert_eq!(s.history[0].text.as_deref(), Some("hi back"));
    }

    #[test]
    fn refresh_peers_updates_flag_and_toast() {
        let mut s = AppState::new();
        let t0 = Instant::now();
        s.apply_event(
            Event::Trusted(vec![TrustedInfo {
                device_id: "dev1".into(),
                name: "Phone".into(),
                server_fp: [1u8; 32],
                last_addr: None,
                manual_addr: None,
                added_at_secs: 0,
                auto_accept: false,
                receive_dir: None,
                auto_copy_text: false,
            }]),
            t0,
        );
        assert!(!s.refreshing_peers);
        s.begin_refresh_peers();
        assert!(s.refreshing_peers);
        s.apply_event(
            Event::Peers(vec![PeerInfo {
                device_id: "dev1".into(),
                name: "Phone".into(),
                addr: "127.0.0.1:47820".parse().unwrap(),
                addrs: vec!["127.0.0.1:47820".parse().unwrap()],
                server_fp: Some([1u8; 32]),
                trusted: true,
            }]),
            t0,
        );
        s.apply_event(Event::PeersRefreshed, t0);
        assert!(!s.refreshing_peers);
        assert_eq!(
            s.toast.as_ref().unwrap().0,
            "Devices refreshed · 1 of 1 online"
        );
        assert_eq!(s.toast_kind, Some(ToastKind::Success));

        s.begin_refresh_peers();
        s.apply_event(Event::Peers(vec![]), t0);
        s.apply_event(Event::PeersRefreshed, t0);
        assert!(!s.refreshing_peers);
        assert_eq!(
            s.toast.as_ref().unwrap().0,
            "Devices refreshed · 0 of 1 online"
        );
        assert_eq!(s.toast_kind, Some(ToastKind::Info));
    }

    #[test]
    fn web_drop_events_update_state_and_history() {
        let mut s = AppState::new();
        let t0 = Instant::now();
        let info = WebDropInfo {
            url: "http://127.0.0.1:12345/s/abcd/".into(),
            addr: "127.0.0.1:12345".parse().unwrap(),
            token: "abcd".into(),
            files_count: 1,
            total_bytes: 128,
            allow_upload: true,
            allow_preview: false,
            one_time: false,
            pin: None,
            idle_timeout_secs: 900,
            expires_at_secs: 9999,
        };
        s.apply_event(Event::WebDropStarted(info), t0);
        assert!(s.web_drop.is_some());

        s.apply_event(
            Event::WebDropActivity {
                direction: Direction::Incoming,
                name: "guest.png".into(),
                bytes: 512,
                peer_ip: "192.168.1.99".into(),
            },
            t0,
        );
        assert_eq!(s.history.len(), 1);
        assert!(s.history_dirty);
        assert_eq!(s.history[0].target, "Web Guest (192.168.1.99)");
        assert_eq!(s.history[0].files, vec!["guest.png"]);

        s.apply_event(
            Event::WebDropStopped {
                reason: "expired".into(),
            },
            t0,
        );
        assert!(s.web_drop.is_none());
        assert!(s.toast.as_ref().unwrap().0.contains("expired"));
    }

    #[test]
    fn nearby_peer_display_target_receive_mode_and_unpaired_offer() {
        let mut s = AppState::new();
        let t0 = Instant::now();
        s.apply_event(
            Event::Peers(vec![PeerInfo {
                device_id: "abcd1234".into(),
                name: "Nearby Phone".into(),
                addr: "192.168.1.44:47820".parse().unwrap(),
                addrs: vec!["192.168.1.44:47820".parse().unwrap()],
                server_fp: Some([4u8; 32]),
                trusted: false,
            }]),
            t0,
        );
        assert_eq!(s.display_target("abcd1234"), "Nearby Phone");
        assert_eq!(s.receive_mode, ReceiveMode::Everyone);

        s.apply_event(
            Event::ReceiveModeChanged {
                mode: ReceiveMode::EveryoneTenMin,
                expires_at_secs: Some(1234),
            },
            t0,
        );
        assert_eq!(s.receive_mode, ReceiveMode::EveryoneTenMin);
        assert_eq!(s.receive_mode_expires_at_secs, Some(1234));

        s.apply_event(
            Event::Offer {
                transfer_id: 55,
                from_device_id: "abcd1234".into(),
                from_name: "Nearby Phone".into(),
                entries: vec![],
                total_bytes: 12,
                is_paired: false,
                verification_code: Some("4207".into()),
            },
            t0,
        );
        let offer = s.offer.as_ref().unwrap();
        assert!(!offer.is_paired);
        assert_eq!(offer.verification_code.as_deref(), Some("4207"));

        s.begin_refresh_peers();
        s.apply_event(Event::PeersRefreshed, t0);
        assert_eq!(
            s.toast.as_ref().unwrap().0,
            "Devices refreshed · 1 nearby on Wi-Fi"
        );
    }

    #[test]
    fn memory_queue_dnd_and_executable_offer_flag() {
        let mut s = AppState::new();
        let id = s.add_memory_item("clip.png".into(), vec![1, 2, 3, 4], FileKind::Image);
        assert_eq!(s.queue.len(), 1);
        assert_eq!(s.queue[0].id, id);
        assert!(s.queue[0].path().is_none());
        assert_eq!(s.queue_total(), 4);
        let drained = s.take_queue_items();
        assert_eq!(drained.len(), 1);
        assert!(s.queue.is_empty());

        s.apply_event(Event::DndChanged(true), Instant::now());
        assert!(s.dnd);

        s.apply_event(
            Event::Offer {
                transfer_id: 99,
                from_device_id: "d1".into(),
                from_name: "Sender".into(),
                entries: vec![Entry {
                    rel_path: "tools/run.ps1".into(),
                    is_dir: false,
                    size: 100,
                }],
                total_bytes: 100,
                is_paired: true,
                verification_code: None,
            },
            Instant::now(),
        );
        assert!(s.offer.as_ref().unwrap().has_executable);
    }
}
