// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Jeremy Aliparo

use crate::io::{BlockSource, FileSource};
use crate::paths::sanitize_rel_path;
use crate::protocol::MAX_TEXT_DROP_BYTES;
use crate::target::{DirTarget, ReceiveTarget};
use anyhow::{bail, Context, Result};
use ring::rand::SecureRandom as _;
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, mpsc, OwnedSemaphorePermit, Semaphore};
use tokio::task::AbortHandle;

/// Default idle timeout before an active Guest Web Drop session expires.
pub const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(15 * 60);
const MAX_HEADER_BYTES: usize = 32 * 1024;
const MAX_CONCURRENT_CONNS: usize = 64;
const MAX_SSE_CONNS: usize = 8;
const MAX_SHARED_FILES: usize = 500;
const MAX_SCRATCHPAD_ITEMS: usize = 20;
const MAX_PIN_FAILURES: u32 = 25;
const MAX_CACHED_SOURCES: usize = 32;
const IO_CHUNK: usize = 256 * 1024;
const STREAM_CHUNK: usize = 512 * 1024;
const PREVIEW_INITIAL_CHUNK: u64 = 2 * 1024 * 1024;
const PREVIEW_STREAM_CHUNK: u64 = 4 * 1024 * 1024;
const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(15);
const KEEP_ALIVE_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_KEEP_ALIVE_REQS: usize = 200;
const BODY_IO_TIMEOUT: Duration = Duration::from_secs(60);
const UPLOAD_FILE_ID_BIT: u64 = 1u64 << 63;

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn ct_eq_bytes(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    std::hint::black_box(diff) == 0
}

fn random_token_hex() -> String {
    let mut buf = [0u8; 16];
    ring::rand::SystemRandom::new()
        .fill(&mut buf)
        .expect("CSPRNG failure");
    hex::encode(buf)
}

/// Generate a random 4-digit numeric PIN (`"0000".."9999"`) using a CSPRNG.
pub fn generate_random_pin() -> String {
    let mut buf = [0u8; 4];
    ring::rand::SystemRandom::new()
        .fill(&mut buf)
        .expect("CSPRNG failure");
    let n = u32::from_be_bytes(buf) % 10_000;
    format!("{n:04}")
}

/// Validate a 4-digit ASCII PIN string.
pub fn validate_pin(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.len() != 4 || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
        bail!("PIN must be exactly 4 digits");
    }
    Ok(trimmed.to_string())
}

fn compute_pin_cookie(token: &str, pin: &str) -> String {
    let mut h = blake3::Hasher::new();
    h.update(b"aerodrop-webdrop-pin-v1:");
    h.update(token.as_bytes());
    h.update(b":");
    h.update(pin.as_bytes());
    hex::encode(h.finalize().as_bytes())
}

fn format_url(ip: IpAddr, port: u16, token: &str) -> String {
    match ip {
        IpAddr::V4(v4) => format!("http://{v4}:{port}/s/{token}/"),
        IpAddr::V6(v6) => format!("http://[{v6}]:{port}/s/{token}/"),
    }
}

fn html_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn percent_encode_rfc5987(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for b in input.bytes() {
        let unreserved = b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~');
        if unreserved {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn content_disposition_for(kind: &str, name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or("download");
    let mut ascii = String::with_capacity(base.len());
    for ch in base.chars() {
        if ch.is_ascii_graphic() && !matches!(ch, '"' | '\\' | ';') {
            ascii.push(ch);
        } else if ch == ' ' {
            ascii.push(' ');
        } else {
            ascii.push('_');
        }
    }
    let fallback = if ascii.trim().is_empty() {
        "download"
    } else {
        ascii.trim()
    };
    let encoded = percent_encode_rfc5987(base);
    format!("{kind}; filename=\"{fallback}\"; filename*=UTF-8''{encoded}")
}

fn safe_preview_mime(name: &str) -> Option<&'static str> {
    let leaf = name.rsplit(['/', '\\']).next().unwrap_or(name);
    let (_, ext) = leaf.rsplit_once('.')?;
    match ext.to_ascii_lowercase().as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "webp" => Some("image/webp"),
        "gif" => Some("image/gif"),
        "mp4" | "m4v" => Some("video/mp4"),
        "webm" => Some("video/webm"),
        "mp3" => Some("audio/mpeg"),
        "m4a" => Some("audio/mp4"),
        "ogg" => Some("audio/ogg"),
        "wav" => Some("audio/wav"),
        "flac" => Some("audio/flac"),
        "pdf" => Some("application/pdf"),
        _ => None,
    }
}

fn sanitize_upload_name(raw: &str) -> String {
    let decoded = percent_decode(raw);
    let leaf = decoded
        .rsplit(['/', '\\'])
        .find(|s| !s.is_empty())
        .unwrap_or("");
    let cleaned = leaf.trim();
    if let Ok(ok) = sanitize_rel_path(cleaned) {
        if !ok.is_empty() && !ok.contains('/') {
            return ok;
        }
    }
    "guest-upload.bin".to_string()
}

fn sanitize_zip_entry_name(raw: &str, used: &mut HashSet<String>) -> String {
    let cleaned = raw.replace('\\', "/");
    let base = sanitize_rel_path(&cleaned).unwrap_or_else(|_| "file.bin".to_string());
    if used.insert(base.clone()) {
        return base;
    }
    let (prefix, leaf) = match base.rsplit_once('/') {
        Some((p, l)) => (Some(p), l),
        None => (None, base.as_str()),
    };
    let (stem, ext) = match leaf.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() => (s, format!(".{e}")),
        _ => (leaf, String::new()),
    };
    for i in 1u64.. {
        let candidate = match prefix {
            Some(p) => format!("{p}/{stem} ({i}){ext}"),
            None => format!("{stem} ({i}){ext}"),
        };
        if used.insert(candidate.clone()) {
            return candidate;
        }
    }
    base
}

fn crc32_update(mut crc: u32, data: &[u8]) -> u32 {
    crc = !crc;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

fn fmt_bytes_human(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", UNITS[i])
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ByteRange {
    Range {
        start: u64,
        end: u64, // inclusive
        open_ended: bool,
    },
    Unsatisfiable,
}

fn parse_byte_range(header: &str, total_size: u64) -> Option<ByteRange> {
    let spec = header.trim().strip_prefix("bytes=")?.trim();
    if spec.contains(',') {
        return None;
    }
    let (start_s, end_s) = spec.split_once('-')?;
    let start_s = start_s.trim();
    let end_s = end_s.trim();
    if total_size == 0 {
        return Some(ByteRange::Unsatisfiable);
    }
    if start_s.is_empty() {
        let suffix: u64 = end_s.parse().ok()?;
        if suffix == 0 {
            return Some(ByteRange::Unsatisfiable);
        }
        let start = total_size.saturating_sub(suffix);
        return Some(ByteRange::Range {
            start,
            end: total_size - 1,
            open_ended: false,
        });
    }
    let start: u64 = start_s.parse().ok()?;
    if start >= total_size {
        return Some(ByteRange::Unsatisfiable);
    }
    if end_s.is_empty() {
        return Some(ByteRange::Range {
            start,
            end: total_size - 1,
            open_ended: true,
        });
    }
    let end: u64 = end_s.parse().ok()?;
    if end < start {
        return Some(ByteRange::Unsatisfiable);
    }
    Some(ByteRange::Range {
        start,
        end: end.min(total_size - 1),
        open_ended: false,
    })
}

#[derive(Clone)]
pub enum WebDropSource {
    Path(PathBuf),
    Stream(Arc<dyn BlockSource>),
}

#[derive(Clone)]
pub struct WebDropFile {
    pub id: usize,
    pub name: String,
    pub size: u64,
    pub source: WebDropSource,
}

/// Configurable options for a Guest Web Drop v2 session.
#[derive(Debug, Clone)]
pub struct WebDropOptions {
    pub allow_upload: bool,
    pub allow_preview: bool,
    pub one_time: bool,
    pub pin: Option<String>,
    pub idle_timeout: Option<Duration>,
}

impl Default for WebDropOptions {
    fn default() -> Self {
        Self {
            allow_upload: true,
            allow_preview: false,
            one_time: false,
            pin: None,
            idle_timeout: Some(DEFAULT_IDLE_TIMEOUT),
        }
    }
}

#[derive(Debug, Clone)]
pub struct WebDropInfo {
    pub url: String,
    pub addr: SocketAddr,
    pub token: String,
    pub files_count: usize,
    pub total_bytes: u64,
    pub allow_upload: bool,
    pub allow_preview: bool,
    pub one_time: bool,
    pub pin: Option<String>,
    pub idle_timeout_secs: u64,
    pub expires_at_secs: u64,
}

#[derive(Debug, Clone)]
pub enum WebDropEvent {
    Downloaded {
        file_name: String,
        bytes: u64,
        peer_ip: String,
    },
    Uploaded {
        file_name: String,
        bytes: u64,
        peer_ip: String,
    },
    TextUploaded {
        text: String,
        peer_ip: String,
    },
    Burned,
    Expired,
    Stopped,
}

#[derive(Debug, Clone, Serialize)]
pub struct ScratchpadItem {
    pub id: u64,
    pub from: String,
    pub text: String,
}

pub struct WebDropConfig {
    pub bind: IpAddr,
    pub advertise_ip: IpAddr,
    pub port: u16,
    pub device_name: String,
    pub files: Vec<WebDropFile>,
    pub allow_upload: bool,
    pub allow_preview: bool,
    pub one_time: bool,
    pub pin: Option<String>,
    pub downloads_dir: PathBuf,
    pub receive_target: Option<Arc<dyn ReceiveTarget>>,
    pub idle_timeout: Option<Duration>,
}

/// Flatten files and directories into `WebDropFile` entries (skipping symlinks,
/// capping at `MAX_SHARED_FILES`).
pub fn collect_web_drop_files(paths: &[PathBuf]) -> Vec<WebDropFile> {
    let mut out = Vec::new();
    for p in paths {
        if out.len() >= MAX_SHARED_FILES {
            break;
        }
        let Ok(meta) = std::fs::symlink_metadata(p) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_file() {
            let name = p
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "file".to_string());
            let id = out.len();
            out.push(WebDropFile {
                id,
                name,
                size: meta.len(),
                source: WebDropSource::Path(p.clone()),
            });
        } else if meta.is_dir() {
            let prefix = p
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            collect_dir_recursive(p, &prefix, &mut out);
        }
    }
    out
}

fn collect_dir_recursive(dir: &Path, prefix: &str, out: &mut Vec<WebDropFile>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<_> = rd.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        if out.len() >= MAX_SHARED_FILES {
            break;
        }
        let path = entry.path();
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() {
            continue;
        }
        let leaf = entry.file_name().to_string_lossy().into_owned();
        let rel = if prefix.is_empty() {
            leaf
        } else {
            format!("{prefix}/{leaf}")
        };
        if ft.is_dir() {
            collect_dir_recursive(&path, &rel, out);
        } else if ft.is_file() {
            let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
            let id = out.len();
            out.push(WebDropFile {
                id,
                name: rel,
                size,
                source: WebDropSource::Path(path),
            });
        }
    }
}

struct ServerHandles {
    accept: Option<AbortHandle>,
    watch: Option<AbortHandle>,
}

struct ServerState {
    token: String,
    device_name: String,
    files: Vec<WebDropFile>,
    allow_upload: bool,
    allow_preview: bool,
    one_time: bool,
    pin: Option<String>,
    pin_cookie: Option<String>,
    failed_pin_attempts: AtomicU32,
    downloads_dir: PathBuf,
    receive_target: Option<Arc<dyn ReceiveTarget>>,
    started: Instant,
    last_activity_ms: AtomicU64,
    next_upload_id: AtomicU64,
    next_note_id: AtomicU64,
    scratchpad: Mutex<Vec<ScratchpadItem>>,
    sse_tx: broadcast::Sender<ScratchpadItem>,
    sse_sem: Arc<Semaphore>,
    cached_sources: Mutex<HashMap<usize, Arc<dyn BlockSource>>>,
    burned: AtomicBool,
    stopped: Arc<AtomicBool>,
    handles: Mutex<ServerHandles>,
    on_event: Arc<dyn Fn(WebDropEvent) + Send + Sync>,
}

impl ServerState {
    fn touch(&self) {
        self.last_activity_ms
            .store(self.started.elapsed().as_millis() as u64, Ordering::Relaxed);
    }

    fn append_note(&self, from: String, text: String) -> ScratchpadItem {
        let id = self.next_note_id.fetch_add(1, Ordering::Relaxed);
        let item = ScratchpadItem { id, from, text };
        {
            let mut list = self.scratchpad.lock().unwrap();
            list.push(item.clone());
            if list.len() > MAX_SCRATCHPAD_ITEMS {
                let overflow = list.len() - MAX_SCRATCHPAD_ITEMS;
                list.drain(0..overflow);
            }
        }
        let _ = self.sse_tx.send(item.clone());
        item
    }

    fn burn_now(&self) {
        if !self.burned.swap(true, Ordering::AcqRel) {
            if !self.stopped.swap(true, Ordering::AcqRel) {
                let mut h = self.handles.lock().unwrap();
                if let Some(a) = h.accept.take() {
                    a.abort();
                }
                if let Some(w) = h.watch.take() {
                    w.abort();
                }
                drop(h);
                self.cached_sources.lock().unwrap().clear();
                (self.on_event)(WebDropEvent::Burned);
            }
        }
    }

    fn is_pin_authorized(&self, req: &ParsedRequest) -> bool {
        let (Some(pin), Some(expected_cookie)) = (&self.pin, &self.pin_cookie) else {
            return true;
        };
        if let Some(hdr_pin) = req.headers.get("x-aerodrop-pin") {
            if ct_eq_bytes(hdr_pin.trim().as_bytes(), pin.as_bytes()) {
                return true;
            }
        }
        if let Some(cookie_hdr) = req.headers.get("cookie") {
            for part in cookie_hdr.split(';') {
                let trimmed = part.trim();
                if let Some(val) = trimmed.strip_prefix("aerodrop_pin=") {
                    if ct_eq_bytes(val.trim().as_bytes(), expected_cookie.as_bytes()) {
                        return true;
                    }
                }
            }
        }
        false
    }
}

/// Temporary, token-protected HTTP/1.1 LAN file sharing server.
pub struct WebDropServer {
    info: WebDropInfo,
    state: Arc<ServerState>,
}

impl WebDropServer {
    pub fn start_on(
        rt: &tokio::runtime::Handle,
        config: WebDropConfig,
        on_event: Arc<dyn Fn(WebDropEvent) + Send + Sync>,
    ) -> Result<Self> {
        let pin = match config.pin {
            Some(ref raw) if !raw.trim().is_empty() => Some(validate_pin(raw)?),
            _ => None,
        };
        let std_listener = std::net::TcpListener::bind((config.bind, config.port))
            .context("bind web drop listener")?;
        std_listener
            .set_nonblocking(true)
            .context("set web drop nonblocking")?;
        let local_addr = std_listener.local_addr()?;
        let _guard = rt.enter();
        let listener = TcpListener::from_std(std_listener).context("adopt web drop listener")?;

        let token = random_token_hex();
        let pin_cookie = pin.as_deref().map(|p| compute_pin_cookie(&token, p));
        let url = format_url(config.advertise_ip, local_addr.port(), &token);
        let total_bytes: u64 = config.files.iter().map(|f| f.size).sum();
        let idle_timeout_secs = config.idle_timeout.map(|d| d.as_secs()).unwrap_or(0);
        let expires_at_secs = config
            .idle_timeout
            .map(|d| now_unix_secs().saturating_add(d.as_secs()))
            .unwrap_or(0);

        let info = WebDropInfo {
            url,
            addr: SocketAddr::new(config.advertise_ip, local_addr.port()),
            token: token.clone(),
            files_count: config.files.len(),
            total_bytes,
            allow_upload: config.allow_upload,
            allow_preview: config.allow_preview,
            one_time: config.one_time,
            pin: pin.clone(),
            idle_timeout_secs,
            expires_at_secs,
        };

        let (sse_tx, _) = broadcast::channel(32);
        let stopped = Arc::new(AtomicBool::new(false));
        let state = Arc::new(ServerState {
            token,
            device_name: config.device_name,
            files: config.files,
            allow_upload: config.allow_upload,
            allow_preview: config.allow_preview,
            one_time: config.one_time,
            pin,
            pin_cookie,
            failed_pin_attempts: AtomicU32::new(0),
            downloads_dir: config.downloads_dir,
            receive_target: config.receive_target,
            started: Instant::now(),
            last_activity_ms: AtomicU64::new(0),
            next_upload_id: AtomicU64::new(1),
            next_note_id: AtomicU64::new(1),
            scratchpad: Mutex::new(Vec::new()),
            sse_tx,
            sse_sem: Arc::new(Semaphore::new(MAX_SSE_CONNS)),
            cached_sources: Mutex::new(HashMap::new()),
            burned: AtomicBool::new(false),
            stopped: stopped.clone(),
            handles: Mutex::new(ServerHandles {
                accept: None,
                watch: None,
            }),
            on_event: on_event.clone(),
        });

        let sem = Arc::new(Semaphore::new(MAX_CONCURRENT_CONNS));
        let accept_state = state.clone();
        let accept_stopped = stopped.clone();
        let accept_task = rt.spawn(async move {
            while !accept_stopped.load(Ordering::Acquire) {
                match listener.accept().await {
                    Ok((stream, peer_addr)) => {
                        let Ok(permit) = sem.clone().try_acquire_owned() else {
                            drop(stream);
                            continue;
                        };
                        let st = accept_state.clone();
                        tokio::spawn(async move {
                            let _ = handle_http_conn(stream, peer_addr, st, Some(permit)).await;
                        });
                    }
                    Err(_) => {
                        if accept_stopped.load(Ordering::Acquire) {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(25)).await;
                    }
                }
            }
        });
        let accept_handle = accept_task.abort_handle();

        let watch_handle = config.idle_timeout.map(|idle_timeout| {
            let check_interval = idle_timeout
                .checked_div(4)
                .unwrap_or(Duration::from_secs(1))
                .clamp(Duration::from_millis(25), Duration::from_secs(5));
            let watch_state = state.clone();
            let watch_stopped = stopped.clone();
            let watch_accept = accept_handle.clone();
            let watch_event = on_event.clone();
            rt.spawn(async move {
                loop {
                    tokio::time::sleep(check_interval).await;
                    if watch_stopped.load(Ordering::Acquire) {
                        return;
                    }
                    let elapsed = watch_state.started.elapsed().as_millis() as u64;
                    let last = watch_state.last_activity_ms.load(Ordering::Relaxed);
                    if elapsed.saturating_sub(last) >= idle_timeout.as_millis() as u64 {
                        if !watch_stopped.swap(true, Ordering::AcqRel) {
                            watch_accept.abort();
                            watch_event(WebDropEvent::Expired);
                        }
                        return;
                    }
                }
            })
            .abort_handle()
        });

        {
            let mut h = state.handles.lock().unwrap();
            h.accept = Some(accept_handle);
            h.watch = watch_handle;
        }

        Ok(Self { info, state })
    }

    pub fn info(&self) -> WebDropInfo {
        self.info.clone()
    }

    /// Push a note or link from the host to all connected guest browsers via SSE.
    pub fn push_text(&self, text: String) -> Result<()> {
        if self.state.stopped.load(Ordering::Acquire) {
            bail!("Web Drop session has ended");
        }
        let trimmed = text.trim();
        if trimmed.is_empty() {
            bail!("text is empty");
        }
        if text.len() > MAX_TEXT_DROP_BYTES {
            bail!("text exceeds maximum size of {MAX_TEXT_DROP_BYTES} bytes");
        }
        self.state.touch();
        self.state
            .append_note(self.state.device_name.clone(), text);
        Ok(())
    }

    pub fn stop(&self) {
        if !self.state.stopped.swap(true, Ordering::AcqRel) {
            let mut h = self.state.handles.lock().unwrap();
            if let Some(a) = h.accept.take() {
                a.abort();
            }
            if let Some(w) = h.watch.take() {
                w.abort();
            }
            drop(h);
            self.state.cached_sources.lock().unwrap().clear();
            (self.state.on_event)(WebDropEvent::Stopped);
        }
    }
}

impl Drop for WebDropServer {
    fn drop(&mut self) {
        self.state.stopped.store(true, Ordering::Release);
        let mut h = self.state.handles.lock().unwrap();
        if let Some(a) = h.accept.take() {
            a.abort();
        }
        if let Some(w) = h.watch.take() {
            w.abort();
        }
        drop(h);
        self.state.cached_sources.lock().unwrap().clear();
    }
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|pos| pos + 4)
}

struct ParsedRequest {
    method: String,
    path: String,
    query: String,
    version: String,
    headers: HashMap<String, String>,
    body_prefix: Vec<u8>,
}

impl ParsedRequest {
    fn wants_keep_alive(&self) -> bool {
        if let Some(conn) = self.headers.get("connection") {
            let mut explicit_keep = false;
            for tok in conn.split(',') {
                let t = tok.trim();
                if t.eq_ignore_ascii_case("close") {
                    return false;
                }
                if t.eq_ignore_ascii_case("keep-alive") {
                    explicit_keep = true;
                }
            }
            if explicit_keep {
                return true;
            }
        }
        self.version == "HTTP/1.1"
    }
}

async fn read_request_head(
    stream: &mut TcpStream,
    leftover: &mut Vec<u8>,
    timeout: Duration,
    is_keep_alive_wait: bool,
) -> Result<Option<ParsedRequest>> {
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        if let Some(end) = find_header_end(leftover) {
            break end;
        }
        if leftover.len() > MAX_HEADER_BYTES {
            bail!("headers too large");
        }
        let n = match tokio::time::timeout(timeout, stream.read(&mut chunk)).await {
            Ok(Ok(n)) => n,
            Ok(Err(e)) => return Err(e.into()),
            Err(_) => {
                if is_keep_alive_wait && leftover.is_empty() {
                    return Ok(None);
                }
                return Err(anyhow::anyhow!("header read timed out"));
            }
        };
        if n == 0 {
            if leftover.is_empty() {
                return Ok(None);
            }
            bail!("truncated request headers");
        }
        leftover.extend_from_slice(&chunk[..n]);
    };

    let head = std::str::from_utf8(&leftover[..header_end - 4])
        .map_err(|_| anyhow::anyhow!("invalid utf8 headers"))?;
    let mut lines = head.split("\r\n");
    let Some(req_line) = lines.next() else {
        bail!("missing request line");
    };
    let mut parts = req_line.split_whitespace();
    let (Some(method), Some(raw_target), Some(version)) =
        (parts.next(), parts.next(), parts.next())
    else {
        bail!("malformed request line");
    };
    let (path, query) = match raw_target.split_once('?') {
        Some((p, q)) => (p.to_string(), q.to_string()),
        None => (raw_target.to_string(), String::new()),
    };
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    let method_up = method.to_ascii_uppercase();
    let version_up = version.to_ascii_uppercase();
    leftover.drain(..header_end);
    let body_prefix = if method_up == "POST" {
        std::mem::take(leftover)
    } else {
        Vec::new()
    };
    Ok(Some(ParsedRequest {
        method: method_up,
        path,
        query,
        version: version_up,
        headers,
        body_prefix,
    }))
}

async fn send_response_ext(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    extra_headers: &[(&str, String)],
    body: &[u8],
    is_head: bool,
    keep_alive: bool,
    cache_control: &str,
) -> Result<()> {
    let conn_hdr = if keep_alive {
        "Connection: keep-alive\r\nKeep-Alive: timeout=30, max=200\r\n"
    } else {
        "Connection: close\r\n"
    };
    let mut head = format!(
        "HTTP/1.1 {status}\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {}\r\n\
         {conn_hdr}\
         X-Content-Type-Options: nosniff\r\n\
         X-Frame-Options: DENY\r\n\
         Referrer-Policy: no-referrer\r\n\
         Cache-Control: {cache_control}\r\n",
        body.len()
    );
    for (k, v) in extra_headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes()).await?;
    if !is_head && !body.is_empty() {
        stream.write_all(body).await?;
    }
    stream.flush().await?;
    Ok(())
}

async fn send_response(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    extra_headers: &[(&str, String)],
    body: &[u8],
) -> Result<()> {
    send_response_ext(
        stream,
        status,
        content_type,
        extra_headers,
        body,
        false,
        false,
        "no-store",
    )
    .await
}

fn query_param(query: &str, key: &str) -> Option<String> {
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            if k == key {
                return Some(v.to_string());
            }
        }
    }
    None
}

async fn handle_http_conn(
    mut stream: TcpStream,
    peer_addr: SocketAddr,
    state: Arc<ServerState>,
    conn_permit: Option<OwnedSemaphorePermit>,
) -> Result<()> {
    crate::transfer::tune_tcp(&stream);
    let peer_ip = peer_addr.ip().to_string();
    let mut leftover = Vec::with_capacity(2048);

    for req_count in 0..MAX_KEEP_ALIVE_REQS {
        if state.stopped.load(Ordering::Acquire) {
            return Ok(());
        }
        let is_keep_alive_wait = req_count > 0;
        let timeout = if is_keep_alive_wait {
            KEEP_ALIVE_IDLE_TIMEOUT
        } else {
            HEADER_READ_TIMEOUT
        };
        let Some(req) =
            read_request_head(&mut stream, &mut leftover, timeout, is_keep_alive_wait).await?
        else {
            return Ok(());
        };

        let keep_alive = req.wants_keep_alive()
            && (req_count + 1 < MAX_KEEP_ALIVE_REQS)
            && !state.stopped.load(Ordering::Acquire);
        let is_head = req.method == "HEAD";

        // Every route must start with /s/<token> verified in constant time.
        let Some(rest) = req.path.strip_prefix("/s/") else {
            return send_response_ext(
                &mut stream,
                "404 Not Found",
                "text/plain; charset=utf-8",
                &[],
                b"Not Found",
                is_head,
                false,
                "no-store",
            )
            .await;
        };
        let (candidate_token, subpath) = match rest.split_once('/') {
            Some((tok, sub)) => (tok, Some(sub)),
            None => (rest, None),
        };
        if !ct_eq_bytes(candidate_token.as_bytes(), state.token.as_bytes()) {
            return send_response_ext(
                &mut stream,
                "404 Not Found",
                "text/plain; charset=utf-8",
                &[],
                b"Not Found",
                is_head,
                false,
                "no-store",
            )
            .await;
        }

        state.touch();

        let Some(subpath) = subpath else {
            if req.method == "GET" || is_head {
                let loc = format!("/s/{}/", state.token);
                send_response_ext(
                    &mut stream,
                    "302 Found",
                    "text/plain; charset=utf-8",
                    &[("Location", loc)],
                    b"",
                    is_head,
                    keep_alive,
                    "no-store",
                )
                .await?;
                if !keep_alive {
                    return Ok(());
                }
                continue;
            }
            return send_response(
                &mut stream,
                "405 Method Not Allowed",
                "text/plain; charset=utf-8",
                &[],
                b"Method Not Allowed",
            )
            .await;
        };

        if req.method == "POST" && subpath == "auth" {
            return handle_pin_auth(&mut stream, &req, &state).await;
        }

        if !state.is_pin_authorized(&req) {
            if (req.method == "GET" || is_head) && subpath.is_empty() {
                let html = render_pin_page(&state);
                let csp = "default-src 'none'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; connect-src 'self'".to_string();
                return send_response_ext(
                    &mut stream,
                    "200 OK",
                    "text/html; charset=utf-8",
                    &[("Content-Security-Policy", csp)],
                    html.as_bytes(),
                    is_head,
                    false,
                    "no-store",
                )
                .await;
            }
            return send_response_ext(
                &mut stream,
                "401 Unauthorized",
                "text/plain; charset=utf-8",
                &[],
                b"PIN required",
                is_head,
                false,
                "no-store",
            )
            .await;
        }

        match (req.method.as_str(), subpath) {
            ("GET" | "HEAD", "") => {
                let html = render_page(&state);
                let csp = if state.allow_preview {
                    "default-src 'none'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; connect-src 'self'; img-src 'self'; media-src 'self'"
                } else {
                    "default-src 'none'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; connect-src 'self'"
                }
                .to_string();
                send_response_ext(
                    &mut stream,
                    "200 OK",
                    "text/html; charset=utf-8",
                    &[("Content-Security-Policy", csp)],
                    html.as_bytes(),
                    is_head,
                    keep_alive,
                    "no-store",
                )
                .await?;
                if !keep_alive {
                    return Ok(());
                }
            }
            ("GET", "events") => {
                return handle_sse_events(stream, state, conn_permit).await;
            }
            ("GET", "archive.zip") => {
                return serve_zip_archive(&mut stream, &state, peer_ip).await;
            }
            ("GET" | "HEAD", s) if s.starts_with("file/") => {
                let id_str = &s["file/".len()..];
                let Ok(file_id) = id_str.parse::<usize>() else {
                    return send_response_ext(
                        &mut stream,
                        "404 Not Found",
                        "text/plain; charset=utf-8",
                        &[],
                        b"Not Found",
                        is_head,
                        false,
                        "no-store",
                    )
                    .await;
                };
                let Some(file) = state.files.iter().find(|f| f.id == file_id).cloned() else {
                    return send_response_ext(
                        &mut stream,
                        "404 Not Found",
                        "text/plain; charset=utf-8",
                        &[],
                        b"Not Found",
                        is_head,
                        false,
                        "no-store",
                    )
                    .await;
                };
                let file_keep_alive = keep_alive && (is_head || !state.one_time);
                serve_file_stream(
                    &mut stream,
                    &req,
                    &state,
                    &file,
                    "application/octet-stream",
                    "attachment",
                    !is_head,
                    false,
                    is_head,
                    file_keep_alive,
                    peer_ip.clone(),
                )
                .await?;
                if !file_keep_alive || state.stopped.load(Ordering::Acquire) {
                    return Ok(());
                }
            }
            ("GET" | "HEAD", s) if s.starts_with("preview/") => {
                if !state.allow_preview {
                    return send_response_ext(
                        &mut stream,
                        "403 Forbidden",
                        "text/plain; charset=utf-8",
                        &[],
                        b"Inline preview disabled",
                        is_head,
                        false,
                        "no-store",
                    )
                    .await;
                }
                let id_str = &s["preview/".len()..];
                let Ok(file_id) = id_str.parse::<usize>() else {
                    return send_response_ext(
                        &mut stream,
                        "404 Not Found",
                        "text/plain; charset=utf-8",
                        &[],
                        b"Not Found",
                        is_head,
                        false,
                        "no-store",
                    )
                    .await;
                };
                let Some(file) = state.files.iter().find(|f| f.id == file_id).cloned() else {
                    return send_response_ext(
                        &mut stream,
                        "404 Not Found",
                        "text/plain; charset=utf-8",
                        &[],
                        b"Not Found",
                        is_head,
                        false,
                        "no-store",
                    )
                    .await;
                };
                let Some(mime) = safe_preview_mime(&file.name) else {
                    return send_response_ext(
                        &mut stream,
                        "415 Unsupported Media Type",
                        "text/plain; charset=utf-8",
                        &[],
                        b"File type does not support inline preview",
                        is_head,
                        false,
                        "no-store",
                    )
                    .await;
                };
                serve_file_stream(
                    &mut stream,
                    &req,
                    &state,
                    &file,
                    mime,
                    "inline",
                    false,
                    true,
                    is_head,
                    keep_alive,
                    peer_ip.clone(),
                )
                .await?;
                if !keep_alive || state.stopped.load(Ordering::Acquire) {
                    return Ok(());
                }
            }
            ("POST", "upload") => {
                return handle_upload(&mut stream, &req, &state, peer_ip).await;
            }
            ("POST", "text") => {
                return handle_text_upload(&mut stream, &req, &state, peer_ip).await;
            }
            ("GET" | "HEAD" | "POST", _) => {
                return send_response_ext(
                    &mut stream,
                    "404 Not Found",
                    "text/plain; charset=utf-8",
                    &[],
                    b"Not Found",
                    is_head,
                    false,
                    "no-store",
                )
                .await;
            }
            _ => {
                return send_response(
                    &mut stream,
                    "405 Method Not Allowed",
                    "text/plain; charset=utf-8",
                    &[],
                    b"Method Not Allowed",
                )
                .await;
            }
        }
    }
    Ok(())
}

async fn handle_pin_auth(
    stream: &mut TcpStream,
    req: &ParsedRequest,
    state: &Arc<ServerState>,
) -> Result<()> {
    let (Some(expected_pin), Some(cookie_val)) = (&state.pin, &state.pin_cookie) else {
        return send_response(stream, "200 OK", "application/json", &[], br#"{"ok":true}"#).await;
    };
    if state.failed_pin_attempts.load(Ordering::Relaxed) >= MAX_PIN_FAILURES {
        return send_response(
            stream,
            "429 Too Many Requests",
            "text/plain; charset=utf-8",
            &[],
            b"Too many invalid PIN attempts",
        )
        .await;
    }
    let content_len = req
        .headers
        .get("content-length")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(0)
        .min(64);
    let mut body = Vec::with_capacity(content_len);
    let take = req.body_prefix.len().min(content_len);
    body.extend_from_slice(&req.body_prefix[..take]);
    while body.len() < content_len {
        let mut buf = [0u8; 64];
        let want = content_len - body.len();
        let n = tokio::time::timeout(BODY_IO_TIMEOUT, stream.read(&mut buf[..want]))
            .await
            .map_err(|_| anyhow::anyhow!("auth body read timed out"))??;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&buf[..n]);
    }
    let submitted = String::from_utf8_lossy(&body).trim().to_string();
    if ct_eq_bytes(submitted.as_bytes(), expected_pin.as_bytes()) {
        let cookie = format!(
            "aerodrop_pin={cookie_val}; Path=/s/{}/; HttpOnly; SameSite=Strict",
            state.token
        );
        return send_response(
            stream,
            "200 OK",
            "application/json",
            &[("Set-Cookie", cookie)],
            br#"{"ok":true}"#,
        )
        .await;
    }
    state.failed_pin_attempts.fetch_add(1, Ordering::Relaxed);
    tokio::time::sleep(Duration::from_millis(500)).await;
    send_response(
        stream,
        "401 Unauthorized",
        "application/json",
        &[],
        br#"{"ok":false,"error":"Incorrect PIN"}"#,
    )
    .await
}

async fn handle_sse_events(
    mut stream: TcpStream,
    state: Arc<ServerState>,
    mut conn_permit: Option<OwnedSemaphorePermit>,
) -> Result<()> {
    let Ok(_sse_permit) = state.sse_sem.clone().try_acquire_owned() else {
        return send_response(
            &mut stream,
            "503 Service Unavailable",
            "text/plain; charset=utf-8",
            &[],
            b"Too many live note listeners",
        )
        .await;
    };
    // Release the general HTTP slot so persistent SSE tabs do not starve media streaming.
    drop(conn_permit.take());
    let head = "HTTP/1.1 200 OK\r\n\
                Content-Type: text/event-stream; charset=utf-8\r\n\
                Cache-Control: no-store\r\n\
                Connection: keep-alive\r\n\
                X-Accel-Buffering: no\r\n\
                X-Content-Type-Options: nosniff\r\n\r\n";
    stream.write_all(head.as_bytes()).await?;
    stream.flush().await?;

    let mut rx = state.sse_tx.subscribe();
    let initial = state.scratchpad.lock().unwrap().clone();
    let mut max_sent = 0u64;
    for note in initial {
        max_sent = max_sent.max(note.id);
        let payload = serde_json::to_string(&note).unwrap_or_else(|_| "{}".into());
        let frame = format!("data: {payload}\n\n");
        if stream.write_all(frame.as_bytes()).await.is_err() {
            return Ok(());
        }
    }
    if stream.flush().await.is_err() {
        return Ok(());
    }

    let mut keepalive = tokio::time::interval(Duration::from_secs(20));
    keepalive.tick().await;
    let mut stop_poll = tokio::time::interval(Duration::from_millis(250));
    stop_poll.tick().await;

    loop {
        if state.stopped.load(Ordering::Acquire) {
            break;
        }
        tokio::select! {
            _ = stop_poll.tick() => {
                if state.stopped.load(Ordering::Acquire) {
                    break;
                }
            }
            _ = keepalive.tick() => {
                if stream.write_all(b": keepalive\n\n").await.is_err() {
                    break;
                }
                if stream.flush().await.is_err() {
                    break;
                }
            }
            msg = rx.recv() => {
                match msg {
                    Ok(note) => {
                        if note.id <= max_sent {
                            continue;
                        }
                        max_sent = note.id;
                        let payload = serde_json::to_string(&note).unwrap_or_else(|_| "{}".into());
                        let frame = format!("data: {payload}\n\n");
                        if stream.write_all(frame.as_bytes()).await.is_err() {
                            break;
                        }
                        if stream.flush().await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    }
    Ok(())
}

async fn open_web_drop_source(
    state: &Arc<ServerState>,
    file: &WebDropFile,
) -> Result<Arc<dyn BlockSource>> {
    match &file.source {
        WebDropSource::Path(p) => {
            if let Some(cached) = state.cached_sources.lock().unwrap().get(&file.id).cloned() {
                return Ok(cached);
            }
            let p = p.clone();
            let src: Arc<dyn BlockSource> =
                Arc::new(tokio::task::spawn_blocking(move || FileSource::open(&p))
                    .await?
                    .context("open shared file")?);
            let mut cache = state.cached_sources.lock().unwrap();
            if cache.len() >= MAX_CACHED_SOURCES {
                cache.clear();
            }
            cache.insert(file.id, src.clone());
            Ok(src)
        }
        WebDropSource::Stream(s) => Ok(s.clone()),
    }
}

async fn stream_range_pipelined(
    stream: &mut TcpStream,
    state: &Arc<ServerState>,
    source: Arc<dyn BlockSource>,
    start: u64,
    content_len: u64,
) -> Result<u64> {
    if content_len == 0 {
        return Ok(0);
    }

    // Fast single-shot path for small probes and images (avoids channel setup).
    if content_len <= STREAM_CHUNK as u64 {
        let want = content_len as usize;
        let chunk = tokio::task::spawn_blocking(move || -> std::io::Result<Vec<u8>> {
            let mut buf = vec![0u8; want];
            let mut filled = 0;
            while filled < want {
                let n = source.read_at(start + filled as u64, &mut buf[filled..])?;
                if n == 0 {
                    break;
                }
                filled += n;
            }
            buf.truncate(filled);
            Ok(buf)
        })
        .await??;
        if chunk.is_empty() {
            bail!("unexpected EOF while reading shared file");
        }
        tokio::time::timeout(BODY_IO_TIMEOUT, stream.write_all(&chunk))
            .await
            .map_err(|_| anyhow::anyhow!("download write timed out"))??;
        state.touch();
        return Ok(chunk.len() as u64);
    }

    // Pipelined double-buffered read-ahead with 4 reusable 512 KiB buffers.
    const POOL_BUFFERS: usize = 4;
    let (data_tx, mut data_rx) = mpsc::channel::<std::io::Result<(Vec<u8>, usize)>>(POOL_BUFFERS);
    let (free_tx, mut free_rx) = mpsc::channel::<Vec<u8>>(POOL_BUFFERS);
    for _ in 0..POOL_BUFFERS {
        let _ = free_tx.try_send(vec![0u8; STREAM_CHUNK]);
    }

    let reader_state = state.clone();
    let reader_task = tokio::task::spawn_blocking(move || {
        let mut offset = start;
        let mut remaining = content_len;
        while remaining > 0 {
            if reader_state.stopped.load(Ordering::Acquire) {
                break;
            }
            let Some(mut buf) = free_rx.blocking_recv() else {
                break;
            };
            let want = remaining.min(buf.len() as u64) as usize;
            let mut filled = 0usize;
            let mut read_err: Option<std::io::Error> = None;
            while filled < want {
                match source.read_at(offset + filled as u64, &mut buf[filled..want]) {
                    Ok(0) => break,
                    Ok(n) => filled += n,
                    Err(e) => {
                        read_err = Some(e);
                        break;
                    }
                }
            }
            if let Some(e) = read_err {
                let _ = data_tx.blocking_send(Err(e));
                return;
            }
            if filled == 0 {
                let _ = data_tx.blocking_send(Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "unexpected EOF while reading shared file",
                )));
                return;
            }
            offset += filled as u64;
            remaining -= filled as u64;
            if data_tx.blocking_send(Ok((buf, filled))).is_err() {
                return;
            }
        }
    });

    let mut sent = 0u64;
    while sent < content_len {
        if state.stopped.load(Ordering::Acquire) {
            break;
        }
        let Some(item) = data_rx.recv().await else {
            break;
        };
        let (buf, filled) = item?;
        let write_res = tokio::time::timeout(BODY_IO_TIMEOUT, stream.write_all(&buf[..filled]))
            .await
            .map_err(|_| anyhow::anyhow!("download write timed out"));
        if let Err(e) = write_res {
            drop(data_rx);
            drop(free_tx);
            let _ = reader_task.await;
            return Err(e);
        }
        if let Err(e) = write_res.unwrap() {
            drop(data_rx);
            drop(free_tx);
            let _ = reader_task.await;
            return Err(e.into());
        }
        sent += filled as u64;
        state.touch();
        let _ = free_tx.try_send(buf);
    }

    drop(data_rx);
    drop(free_tx);
    let _ = reader_task.await;
    Ok(sent)
}

#[allow(clippy::too_many_arguments)]
async fn serve_file_stream(
    stream: &mut TcpStream,
    req: &ParsedRequest,
    state: &Arc<ServerState>,
    file: &WebDropFile,
    content_type: &str,
    disposition_kind: &str,
    count_for_burn: bool,
    is_preview: bool,
    is_head: bool,
    keep_alive: bool,
    peer_ip: String,
) -> Result<()> {
    let source = open_web_drop_source(state, file).await?;
    let total_size = source.len();
    let disposition = content_disposition_for(disposition_kind, &file.name);
    let token_prefix = &state.token[..state.token.len().min(12)];
    let etag = format!("\"ad-{token_prefix}-{}-{total_size}\"", file.id);

    let if_range_ok = match req.headers.get("if-range") {
        Some(raw) => raw.trim() == etag,
        None => true,
    };

    let (status, start, end, is_partial) = if if_range_ok {
        match req.headers.get("range") {
            Some(raw) => match parse_byte_range(raw, total_size) {
                Some(ByteRange::Range {
                    start,
                    mut end,
                    open_ended,
                }) => {
                    // Bound open-ended preview ranges so video seeks and moov probes do not
                    // flood the Wi-Fi send buffer; browser fetches the next chunk over Keep-Alive.
                    if is_preview && open_ended && total_size > 0 {
                        let cap = if start == 0 {
                            PREVIEW_INITIAL_CHUNK
                        } else {
                            PREVIEW_STREAM_CHUNK
                        };
                        end = end.min(start.saturating_add(cap - 1));
                    }
                    ("206 Partial Content", start, end, true)
                }
                Some(ByteRange::Unsatisfiable) => {
                    return send_response_ext(
                        stream,
                        "416 Range Not Satisfiable",
                        "text/plain; charset=utf-8",
                        &[("Content-Range", format!("bytes */{total_size}")), ("ETag", etag)],
                        b"Range Not Satisfiable",
                        is_head,
                        keep_alive,
                        "no-store",
                    )
                    .await;
                }
                None => ("200 OK", 0, total_size.saturating_sub(1), false),
            },
            None => ("200 OK", 0, total_size.saturating_sub(1), false),
        }
    } else {
        ("200 OK", 0, total_size.saturating_sub(1), false)
    };

    let content_len = if total_size == 0 {
        0
    } else {
        end - start + 1
    };
    let conn_hdr = if keep_alive {
        "Connection: keep-alive\r\nKeep-Alive: timeout=30, max=200\r\n"
    } else {
        "Connection: close\r\n"
    };
    let cache_control = if is_preview {
        "private, max-age=3600, no-transform"
    } else {
        "no-store"
    };
    let mut head = format!(
        "HTTP/1.1 {status}\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {content_len}\r\n\
         Accept-Ranges: bytes\r\n\
         ETag: {etag}\r\n\
         Content-Disposition: {disposition}\r\n\
         {conn_hdr}\
         X-Content-Type-Options: nosniff\r\n\
         X-Frame-Options: DENY\r\n\
         Referrer-Policy: no-referrer\r\n\
         Cache-Control: {cache_control}\r\n"
    );
    if is_partial {
        head.push_str(&format!("Content-Range: bytes {start}-{end}/{total_size}\r\n"));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes()).await?;

    if is_head {
        stream.flush().await?;
        return Ok(());
    }

    let sent = stream_range_pipelined(stream, state, source, start, content_len).await?;
    let offset = start + sent;
    stream.flush().await?;

    if count_for_burn {
        (state.on_event)(WebDropEvent::Downloaded {
            file_name: file.name.clone(),
            bytes: sent,
            peer_ip,
        });
        let reached_end = total_size == 0 || offset == total_size;
        if state.one_time && (!is_partial || reached_end) {
            state.burn_now();
        }
    }
    Ok(())
}

async fn serve_zip_archive(
    stream: &mut TcpStream,
    state: &Arc<ServerState>,
    peer_ip: String,
) -> Result<()> {
    if state.files.is_empty() {
        return send_response(
            stream,
            "404 Not Found",
            "text/plain; charset=utf-8",
            &[],
            b"No files shared",
        )
        .await;
    }

    // Build deterministic entry plan and exact Content-Length for zero-RAM STORE ZIP streaming.
    let mut used = HashSet::new();
    let mut entries: Vec<(WebDropFile, String, u64)> = Vec::with_capacity(state.files.len());
    let mut total_bytes: u64 = 0;
    let mut content_len: u64 = 0;
    let mut central_dir_len: u64 = 0;
    let mut local_offset: u64 = 0;

    for f in &state.files {
        let name = sanitize_zip_entry_name(&f.name, &mut used);
        let nlen = name.len() as u64;
        if f.size >= u32::MAX as u64 {
            return send_response(
                stream,
                "413 Payload Too Large",
                "text/plain; charset=utf-8",
                &[],
                b"Archive contains a file over 4 GiB; download files individually",
            )
            .await;
        }
        let rec_len = 30 + nlen + f.size + 16; // local header + name + payload + data descriptor
        let cd_len = 46 + nlen;
        entries.push((f.clone(), name, local_offset));
        local_offset = local_offset.saturating_add(rec_len);
        content_len = content_len.saturating_add(rec_len);
        central_dir_len = central_dir_len.saturating_add(cd_len);
        total_bytes = total_bytes.saturating_add(f.size);
    }
    let cd_offset = local_offset;
    content_len = content_len.saturating_add(central_dir_len + 22);
    if cd_offset >= u32::MAX as u64 || central_dir_len >= u32::MAX as u64 {
        return send_response(
            stream,
            "413 Payload Too Large",
            "text/plain; charset=utf-8",
            &[],
            b"Archive exceeds 4 GiB ZIP limit; download files individually",
        )
        .await;
    }

    let head = format!(
        "HTTP/1.1 200 OK\r\n\
         Content-Type: application/zip\r\n\
         Content-Length: {content_len}\r\n\
         Content-Disposition: attachment; filename=\"aerodrop-files.zip\"\r\n\
         Connection: close\r\n\
         X-Content-Type-Options: nosniff\r\n\
         X-Frame-Options: DENY\r\n\
         Referrer-Policy: no-referrer\r\n\
         Cache-Control: no-store\r\n\r\n"
    );
    stream.write_all(head.as_bytes()).await?;

    let mut central_records: Vec<(String, u32, u32, u32)> = Vec::with_capacity(entries.len());
    for (file, name, offset) in entries {
        let name_bytes = name.as_bytes();
        // Local file header (STORE, version 2.0, GP flags 0x0808 = data descriptor + UTF-8).
        let mut lfh = Vec::with_capacity(30 + name_bytes.len());
        lfh.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        lfh.extend_from_slice(&20u16.to_le_bytes()); // version needed
        lfh.extend_from_slice(&0x0808u16.to_le_bytes()); // data descriptor + UTF-8
        lfh.extend_from_slice(&0u16.to_le_bytes()); // STORE
        lfh.extend_from_slice(&0u16.to_le_bytes()); // mod time
        lfh.extend_from_slice(&0u16.to_le_bytes()); // mod date
        lfh.extend_from_slice(&0u32.to_le_bytes()); // crc32 (in descriptor)
        lfh.extend_from_slice(&0u32.to_le_bytes()); // comp size (in descriptor)
        lfh.extend_from_slice(&0u32.to_le_bytes()); // uncomp size (in descriptor)
        lfh.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        lfh.extend_from_slice(&0u16.to_le_bytes()); // extra len
        lfh.extend_from_slice(name_bytes);
        tokio::time::timeout(BODY_IO_TIMEOUT, stream.write_all(&lfh))
            .await
            .map_err(|_| anyhow::anyhow!("zip header write timed out"))??;

        let source = open_web_drop_source(state, &file).await?;
        let mut crc = 0u32;
        let mut pos = 0u64;
        while pos < file.size {
            let want = (file.size - pos).min(IO_CHUNK as u64) as usize;
            let src = source.clone();
            let off = pos;
            let chunk = tokio::task::spawn_blocking(move || -> std::io::Result<Vec<u8>> {
                let mut buf = vec![0u8; want];
                let mut filled = 0;
                while filled < want {
                    let n = src.read_at(off + filled as u64, &mut buf[filled..])?;
                    if n == 0 {
                        break;
                    }
                    filled += n;
                }
                buf.truncate(filled);
                Ok(buf)
            })
            .await??;
            if chunk.is_empty() {
                bail!("unexpected EOF while zipping {}", file.name);
            }
            crc = crc32_update(crc, &chunk);
            tokio::time::timeout(BODY_IO_TIMEOUT, stream.write_all(&chunk))
                .await
                .map_err(|_| anyhow::anyhow!("zip write timed out"))??;
            pos += chunk.len() as u64;
            state.touch();
        }

        let size_u32 = pos as u32;
        let mut desc = [0u8; 16];
        desc[0..4].copy_from_slice(&0x0807_4b50u32.to_le_bytes());
        desc[4..8].copy_from_slice(&crc.to_le_bytes());
        desc[8..12].copy_from_slice(&size_u32.to_le_bytes());
        desc[12..16].copy_from_slice(&size_u32.to_le_bytes());
        tokio::time::timeout(BODY_IO_TIMEOUT, stream.write_all(&desc))
            .await
            .map_err(|_| anyhow::anyhow!("zip descriptor write timed out"))??;

        central_records.push((name, crc, size_u32, offset as u32));
    }

    let mut cd = Vec::with_capacity(central_dir_len as usize + 22);
    for (name, crc, size_u32, local_off) in &central_records {
        let nb = name.as_bytes();
        cd.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        cd.extend_from_slice(&20u16.to_le_bytes()); // version made by
        cd.extend_from_slice(&20u16.to_le_bytes()); // version needed
        cd.extend_from_slice(&0x0808u16.to_le_bytes()); // data descriptor + UTF-8
        cd.extend_from_slice(&0u16.to_le_bytes()); // STORE
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&crc.to_le_bytes());
        cd.extend_from_slice(&size_u32.to_le_bytes());
        cd.extend_from_slice(&size_u32.to_le_bytes());
        cd.extend_from_slice(&(nb.len() as u16).to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes()); // extra len
        cd.extend_from_slice(&0u16.to_le_bytes()); // comment len
        cd.extend_from_slice(&0u16.to_le_bytes()); // disk start
        cd.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
        cd.extend_from_slice(&0u32.to_le_bytes()); // external attrs
        cd.extend_from_slice(&local_off.to_le_bytes());
        cd.extend_from_slice(nb);
    }

    let count_u16 = central_records.len() as u16;
    cd.extend_from_slice(&0x0605_4b50u32.to_le_bytes()); // EOCD
    cd.extend_from_slice(&0u16.to_le_bytes());
    cd.extend_from_slice(&0u16.to_le_bytes());
    cd.extend_from_slice(&count_u16.to_le_bytes());
    cd.extend_from_slice(&count_u16.to_le_bytes());
    cd.extend_from_slice(&(central_dir_len as u32).to_le_bytes());
    cd.extend_from_slice(&(cd_offset as u32).to_le_bytes());
    cd.extend_from_slice(&0u16.to_le_bytes());
    stream.write_all(&cd).await?;
    stream.flush().await?;

    (state.on_event)(WebDropEvent::Downloaded {
        file_name: "aerodrop-files.zip".into(),
        bytes: total_bytes,
        peer_ip,
    });
    if state.one_time {
        state.burn_now();
    }
    Ok(())
}

async fn handle_upload(
    stream: &mut TcpStream,
    req: &ParsedRequest,
    state: &Arc<ServerState>,
    peer_ip: String,
) -> Result<()> {
    if !state.allow_upload {
        return send_response(
            stream,
            "403 Forbidden",
            "text/plain; charset=utf-8",
            &[],
            b"Uploads disabled",
        )
        .await;
    }
    if req.headers.contains_key("transfer-encoding") {
        return send_response(
            stream,
            "411 Length Required",
            "text/plain; charset=utf-8",
            &[],
            b"Chunked encoding not supported",
        )
        .await;
    }
    let Some(content_len) = req
        .headers
        .get("content-length")
        .and_then(|s| s.parse::<u64>().ok())
    else {
        return send_response(
            stream,
            "411 Length Required",
            "text/plain; charset=utf-8",
            &[],
            b"Content-Length required",
        )
        .await;
    };

    let raw_name = req
        .headers
        .get("x-file-name")
        .cloned()
        .or_else(|| query_param(&req.query, "name"))
        .unwrap_or_else(|| "guest-upload.bin".to_string());
    let safe_name = sanitize_upload_name(&raw_name);

    let target: Arc<dyn ReceiveTarget> = state
        .receive_target
        .clone()
        .unwrap_or_else(|| Arc::new(DirTarget::new(state.downloads_dir.clone())));
    let file_id = UPLOAD_FILE_ID_BIT | state.next_upload_id.fetch_add(1, Ordering::Relaxed);

    let t_open = target.clone();
    let name_open = safe_name.clone();
    let sink = tokio::task::spawn_blocking(move || t_open.open(file_id, &name_open, content_len))
        .await?
        .map_err(|e| anyhow::anyhow!("open upload target: {e}"))?;

    let mut written = 0u64;
    let mut write_err: Option<anyhow::Error> = None;

    if !req.body_prefix.is_empty() {
        let take = req.body_prefix.len().min(content_len as usize);
        let initial = req.body_prefix[..take].to_vec();
        let sk = sink.clone();
        let res = tokio::task::spawn_blocking(move || sk.write_at(0, &initial)).await;
        match res {
            Ok(Ok(())) => {
                written += take as u64;
                state.touch();
            }
            Ok(Err(e)) => write_err = Some(e.into()),
            Err(e) => write_err = Some(e.into()),
        }
    }

    let mut read_buf = vec![0u8; IO_CHUNK];
    while write_err.is_none() && written < content_len {
        let want = (content_len - written).min(IO_CHUNK as u64) as usize;
        let n =
            match tokio::time::timeout(BODY_IO_TIMEOUT, stream.read(&mut read_buf[..want])).await {
                Ok(Ok(n)) => n,
                Ok(Err(e)) => {
                    write_err = Some(e.into());
                    break;
                }
                Err(_) => {
                    write_err = Some(anyhow::anyhow!("upload timed out"));
                    break;
                }
            };
        if n == 0 {
            write_err = Some(anyhow::anyhow!("upload disconnected early"));
            break;
        }
        let chunk = read_buf[..n].to_vec();
        let sk = sink.clone();
        let off = written;
        let res = tokio::task::spawn_blocking(move || sk.write_at(off, &chunk)).await;
        match res {
            Ok(Ok(())) => {
                written += n as u64;
                state.touch();
            }
            Ok(Err(e)) => write_err = Some(e.into()),
            Err(e) => write_err = Some(e.into()),
        }
    }

    // Release file handle before abort or commit (avoids Windows sharing violations).
    drop(sink);

    if let Some(err) = write_err {
        let t_abort = target.clone();
        let _ = tokio::task::spawn_blocking(move || t_abort.abort(file_id)).await;
        let _ = send_response(
            stream,
            "400 Bad Request",
            "text/plain; charset=utf-8",
            &[],
            format!("Upload failed: {err}").as_bytes(),
        )
        .await;
        return Err(err);
    }

    let t_commit = target.clone();
    let commit_res = tokio::task::spawn_blocking(move || t_commit.commit(file_id)).await?;
    if let Err(err) = commit_res {
        let _ = send_response(
            stream,
            "500 Internal Server Error",
            "text/plain; charset=utf-8",
            &[],
            format!("Commit failed: {err}").as_bytes(),
        )
        .await;
        bail!("commit upload failed: {err}");
    }

    (state.on_event)(WebDropEvent::Uploaded {
        file_name: safe_name.clone(),
        bytes: written,
        peer_ip,
    });
    let json = serde_json::json!({
        "ok": true,
        "name": safe_name,
        "bytes": written,
    })
    .to_string();
    send_response(stream, "200 OK", "application/json", &[], json.as_bytes()).await
}

async fn handle_text_upload(
    stream: &mut TcpStream,
    req: &ParsedRequest,
    state: &Arc<ServerState>,
    peer_ip: String,
) -> Result<()> {
    if !state.allow_upload {
        return send_response(
            stream,
            "403 Forbidden",
            "text/plain; charset=utf-8",
            &[],
            b"Uploads disabled",
        )
        .await;
    }
    if req.headers.contains_key("transfer-encoding") {
        return send_response(
            stream,
            "411 Length Required",
            "text/plain; charset=utf-8",
            &[],
            b"Chunked encoding not supported",
        )
        .await;
    }
    let Some(content_len) = req
        .headers
        .get("content-length")
        .and_then(|s| s.parse::<u64>().ok())
    else {
        return send_response(
            stream,
            "411 Length Required",
            "text/plain; charset=utf-8",
            &[],
            b"Content-Length required",
        )
        .await;
    };
    if content_len > MAX_TEXT_DROP_BYTES as u64 {
        return send_response(
            stream,
            "413 Payload Too Large",
            "text/plain; charset=utf-8",
            &[],
            b"Text exceeds 256 KiB limit",
        )
        .await;
    }
    let target_len = content_len as usize;
    let mut body = Vec::with_capacity(target_len);
    let prefix_take = req.body_prefix.len().min(target_len);
    body.extend_from_slice(&req.body_prefix[..prefix_take]);
    while body.len() < target_len {
        let mut buf = vec![0u8; (target_len - body.len()).min(IO_CHUNK)];
        let n = tokio::time::timeout(BODY_IO_TIMEOUT, stream.read(&mut buf))
            .await
            .map_err(|_| anyhow::anyhow!("text upload timed out"))??;
        if n == 0 {
            return send_response(
                stream,
                "400 Bad Request",
                "text/plain; charset=utf-8",
                &[],
                b"Truncated body",
            )
            .await;
        }
        body.extend_from_slice(&buf[..n]);
    }
    let Ok(text) = String::from_utf8(body) else {
        return send_response(
            stream,
            "400 Bad Request",
            "text/plain; charset=utf-8",
            &[],
            b"Invalid UTF-8",
        )
        .await;
    };
    if text.trim().is_empty() {
        return send_response(
            stream,
            "400 Bad Request",
            "text/plain; charset=utf-8",
            &[],
            b"Text is empty",
        )
        .await;
    }
    state.touch();
    state.append_note(format!("Guest ({peer_ip})"), text.clone());
    (state.on_event)(WebDropEvent::TextUploaded { text, peer_ip });
    send_response(stream, "200 OK", "application/json", &[], br#"{"ok":true}"#).await
}

fn render_pin_page(state: &ServerState) -> String {
    let dev = html_escape(&state.device_name);
    format!(
        r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>Enter PIN - aerodrop</title>
<style>
:root{{--bg:#f4f7fb;--card:#fff;--subtle:#eef3f9;--fg:#0f172a;--muted:#64748b;--border:#d8e2ee;--accent:#2563eb;--err:#dc2626}}
@media(prefers-color-scheme:dark){{:root{{--bg:#0b1220;--card:#131c2e;--subtle:#1a253b;--fg:#f1f5f9;--muted:#94a3b8;--border:#25334d;--accent:#3b82f6;--err:#ef4444}}}}
*{{box-sizing:border-box}}
body{{margin:0;min-height:100vh;display:flex;align-items:center;justify-content:center;padding:24px;font-family:-apple-system,BlinkMacSystemFont,"Segoe UI",Roboto,sans-serif;background:var(--bg);color:var(--fg)}}
.card{{width:100%;max-width:340px;background:var(--card);border:1px solid var(--border);border-radius:16px;padding:24px;text-align:center;box-shadow:0 6px 24px rgba(0,0,0,0.08)}}
h1{{margin:0 0 6px;font-size:18px}}
p{{margin:0 0 18px;font-size:13px;color:var(--muted)}}
input{{width:100%;font-size:24px;letter-spacing:10px;text-align:center;padding:12px;border-radius:12px;border:1px solid var(--border);background:var(--subtle);color:var(--fg);margin-bottom:12px}}
button{{width:100%;padding:11px;border:0;border-radius:999px;background:var(--accent);color:#fff;font-size:14px;font-weight:600;cursor:pointer}}
.err{{color:var(--err);font-size:12px;min-height:18px;margin-top:10px}}
</style>
</head>
<body>
<form class="card" id="pin-form">
  <h1>Enter 4-digit PIN</h1>
  <p>Shown on {dev} for this Web Drop session.</p>
  <input id="pin" type="password" inputmode="numeric" maxlength="4" pattern="[0-9]{{4}}" autocomplete="one-time-code" placeholder="0000" autofocus />
  <button type="submit">Unlock</button>
  <div class="err" id="err"></div>
</form>
<script>
document.getElementById('pin-form').addEventListener('submit',function(e){{
  e.preventDefault();
  var val=document.getElementById('pin').value.trim();
  var err=document.getElementById('err');
  err.textContent='';
  fetch('auth',{{method:'POST',headers:{{'Content-Type':'text/plain'}},body:val}})
    .then(function(r){{if(r.ok){{location.reload();}}else{{err.textContent=r.status===429?'Too many attempts':'Incorrect PIN';}}}})
    .catch(function(){{err.textContent='Network error';}});
}});
</script>
</body>
</html>"#
    )
}

fn render_page(state: &ServerState) -> String {
    let dev = html_escape(&state.device_name);
    let badge_text = if state.one_time {
        "One-time link"
    } else if state.allow_preview {
        "Preview enabled"
    } else {
        "LAN session"
    };
    let files_html = if state.files.is_empty() {
        "<p class=\"muted\">No files are currently shared for download.</p>".to_string()
    } else {
        let video_count = if state.allow_preview {
            state
                .files
                .iter()
                .filter(|f| {
                    safe_preview_mime(&f.name)
                        .is_some_and(|m| m.starts_with("video/"))
                })
                .count()
        } else {
            0
        };
        let audio_count = if state.allow_preview {
            state
                .files
                .iter()
                .filter(|f| {
                    safe_preview_mime(&f.name)
                        .is_some_and(|m| m.starts_with("audio/"))
                })
                .count()
        } else {
            0
        };
        let video_preload = if video_count > 1 { "none" } else { "metadata" };
        let audio_preload = if audio_count > 1 { "none" } else { "metadata" };
        let mut rows = String::new();
        for f in &state.files {
            let esc_name = html_escape(&f.name);
            let size = fmt_bytes_human(f.size);
            let preview_html = if state.allow_preview {
                match safe_preview_mime(&f.name) {
                    Some(m) if m.starts_with("image/") => format!(
                        "<div class=\"preview\"><img src=\"preview/{id}\" alt=\"{esc_name}\" loading=\"lazy\" /></div>",
                        id = f.id
                    ),
                    Some(m) if m.starts_with("video/") => format!(
                        "<div class=\"preview\"><video src=\"preview/{id}\" controls playsinline preload=\"{video_preload}\"></video></div>",
                        id = f.id
                    ),
                    Some(m) if m.starts_with("audio/") => format!(
                        "<div class=\"preview\"><audio src=\"preview/{id}\" controls preload=\"{audio_preload}\"></audio></div>",
                        id = f.id
                    ),
                    _ => String::new(),
                }
            } else {
                String::new()
            };
            rows.push_str(&format!(
                "<div class=\"file-card\"><div class=\"file-row\"><div class=\"file-meta\"><div class=\"file-name\">{esc_name}</div><div class=\"file-size\">{size}</div></div><a class=\"btn\" href=\"file/{id}\">Download</a></div>{preview_html}</div>",
                id = f.id
            ));
        }
        if state.files.len() > 1 {
            rows.push_str(
                "<div class=\"row-end\"><a class=\"btn btn-primary\" href=\"archive.zip\">Download all (.zip)</a></div>",
            );
        }
        rows
    };

    let upload_section = if state.allow_upload {
        r#"<section class="card">
<h2>Send files back</h2>
<div class="drop" id="drop-zone">
  <p>Drop files here or choose from your device</p>
  <input type="file" id="file-input" multiple />
  <label class="btn btn-primary" for="file-input">Choose files</label>
</div>
<div id="upload-list"></div>
</section>
<section class="card">
<h2>Send text or link</h2>
<textarea id="text-input" rows="3" placeholder="Paste a link, note, or code..."></textarea>
<div class="row-end"><span id="text-status" class="muted"></span><button class="btn btn-primary" id="text-send" type="button">Send text</button></div>
</section>"#
    } else {
        ""
    };

    format!(
        r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>aerodrop Guest Web Drop</title>
<style>
:root{{--bg:#f4f7fb;--card:#fff;--subtle:#eef3f9;--fg:#0f172a;--muted:#64748b;--border:#d8e2ee;--accent:#2563eb;--accent-fg:#fff;--ok:#16a34a;--err:#dc2626}}
@media(prefers-color-scheme:dark){{:root{{--bg:#0b1220;--card:#131c2e;--subtle:#1a253b;--fg:#f1f5f9;--muted:#94a3b8;--border:#25334d;--accent:#3b82f6;--accent-fg:#fff;--ok:#22c55e;--err:#ef4444}}}}
*{{box-sizing:border-box}}
body{{margin:0;padding:24px 16px 40px;font-family:-apple-system,BlinkMacSystemFont,"Segoe UI",Roboto,sans-serif;background:var(--bg);color:var(--fg)}}
main{{max-width:640px;margin:0 auto;display:flex;flex-direction:column;gap:16px}}
header{{display:flex;align-items:center;justify-content:space-between;gap:12px}}
h1{{margin:0;font-size:20px;font-weight:650}}
h2{{margin:0 0 12px;font-size:15px;font-weight:600}}
.badge{{font-size:11px;padding:4px 10px;border-radius:999px;background:var(--subtle);border:1px solid var(--border);color:var(--muted);white-space:nowrap}}
.card{{background:var(--card);border:1px solid var(--border);border-radius:16px;padding:18px;box-shadow:0 4px 18px rgba(0,0,0,0.06)}}
.file-card{{margin-bottom:8px;border-radius:12px;background:var(--subtle);border:1px solid var(--border);overflow:hidden}}
.file-row{{display:flex;align-items:center;justify-content:space-between;gap:12px;padding:10px 12px}}
.file-meta{{min-width:0;flex:1}}
.file-name{{font-size:14px;font-weight:500;overflow:hidden;text-overflow:ellipsis;white-space:nowrap}}
.file-size,.muted{{font-size:12px;color:var(--muted)}}
.preview{{padding:0 12px 12px}}
.preview img,.preview video{{max-width:100%;max-height:320px;border-radius:10px;display:block}}
.preview audio{{width:100%}}
.btn{{display:inline-flex;align-items:center;justify-content:center;padding:8px 14px;border-radius:999px;border:1px solid var(--border);background:var(--card);color:var(--fg);text-decoration:none;font-size:13px;font-weight:500;cursor:pointer;white-space:nowrap}}
.btn-sm{{padding:4px 10px;font-size:11px}}
.btn-primary{{background:var(--accent);border-color:var(--accent);color:var(--accent-fg)}}
.drop{{border:1.5px dashed var(--border);border-radius:14px;padding:22px 16px;text-align:center;background:var(--subtle)}}
.drop.over{{border-color:var(--accent)}}
.drop p{{margin:0 0 12px;font-size:13px;color:var(--muted)}}
#file-input{{display:none}}
textarea{{width:100%;border-radius:12px;border:1px solid var(--border);background:var(--subtle);color:var(--fg);padding:10px 12px;font:inherit;font-size:14px;resize:vertical}}
.row-end{{display:flex;align-items:center;justify-content:flex-end;gap:10px;margin-top:10px}}
.up-item,.note-item{{margin-top:10px;padding:10px 12px;border-radius:12px;background:var(--subtle);border:1px solid var(--border);font-size:13px}}
.up-top,.note-top{{display:flex;justify-content:space-between;align-items:center;gap:8px;margin-bottom:6px}}
.note-body{{white-space:pre-wrap;word-break:break-word;margin:0;font-size:13px}}
.note-actions{{display:flex;gap:6px}}
.bar{{height:6px;border-radius:999px;background:var(--border);overflow:hidden}}
.bar>div{{height:100%;width:0;background:var(--accent);transition:width .1s}}
.ok{{color:var(--ok)}}.err{{color:var(--err)}}
</style>
</head>
<body>
<main>
<header>
  <div>
    <h1>aerodrop Guest Web Drop</h1>
    <div class="muted">Connected to {dev}</div>
  </div>
  <span class="badge">{badge_text}</span>
</header>
<section class="card">
  <h2>Shared files</h2>
  {files_html}
</section>
<section class="card" id="notes-card" style="display:none">
  <h2>Shared notes &amp; links</h2>
  <div id="notes-list"></div>
</section>
{upload_section}
</main>
<script>
(function(){{
  var notesCard=document.getElementById('notes-card');
  var notesList=document.getElementById('notes-list');
  var seenNotes={{}};
  function extractUrl(t){{
    var m=t.match(/https?:\/\/[^\s<>"']+/i);
    return m?m[0]:null;
  }}
  function renderNote(note){{
    if(!note||seenNotes[note.id])return;
    seenNotes[note.id]=true;
    notesCard.style.display='block';
    var box=document.createElement('div');
    box.className='note-item';
    var top=document.createElement('div');
    top.className='note-top';
    var who=document.createElement('span');
    who.className='muted';
    who.textContent=note.from||'Host';
    var acts=document.createElement('div');
    acts.className='note-actions';
    var cp=document.createElement('button');
    cp.type='button';cp.className='btn btn-sm';cp.textContent='Copy';
    cp.addEventListener('click',function(){{
      if(navigator.clipboard){{navigator.clipboard.writeText(note.text);cp.textContent='Copied';setTimeout(function(){{cp.textContent='Copy';}},1500);}}
    }});
    acts.appendChild(cp);
    var u=extractUrl(note.text||'');
    if(u){{
      var a=document.createElement('a');
      a.className='btn btn-sm';a.href=u;a.target='_blank';a.rel='noopener noreferrer';a.textContent='Open';
      acts.appendChild(a);
    }}
    top.appendChild(who);top.appendChild(acts);
    var body=document.createElement('p');
    body.className='note-body';
    body.textContent=note.text||'';
    box.appendChild(top);box.appendChild(body);
    notesList.prepend(box);
  }}
  if(window.EventSource){{
    var es=new EventSource('events');
    es.onmessage=function(ev){{try{{renderNote(JSON.parse(ev.data));}}catch(_e){{}}}};
  }}
  var dz=document.getElementById('drop-zone');
  var fi=document.getElementById('file-input');
  var list=document.getElementById('upload-list');
  function uploadFile(file){{
    var item=document.createElement('div');
    item.className='up-item';
    var top=document.createElement('div');
    top.className='up-top';
    var nm=document.createElement('span');
    nm.textContent=file.name;
    var st=document.createElement('span');
    st.className='muted';
    st.textContent='0%';
    top.appendChild(nm);top.appendChild(st);
    var bar=document.createElement('div');bar.className='bar';
    var fill=document.createElement('div');bar.appendChild(fill);
    item.appendChild(top);item.appendChild(bar);
    list.prepend(item);
    var started=Date.now();
    var xhr=new XMLHttpRequest();
    xhr.open('POST','upload',true);
    xhr.setRequestHeader('X-File-Name',encodeURIComponent(file.name));
    xhr.upload.onprogress=function(e){{
      if(!e.lengthComputable)return;
      var pct=Math.round((e.loaded/e.total)*100);
      var dt=Math.max(0.05,(Date.now()-started)/1000);
      var mbps=(e.loaded/1048576)/dt;
      fill.style.width=pct+'%';
      st.textContent=pct+'% · '+mbps.toFixed(1)+' MB/s';
    }};
    xhr.onload=function(){{
      if(xhr.status>=200&&xhr.status<300){{fill.style.width='100%';st.className='ok';st.textContent='Sent';}}
      else{{st.className='err';st.textContent='Failed ('+xhr.status+')';}}
    }};
    xhr.onerror=function(){{st.className='err';st.textContent='Network error';}};
    xhr.send(file);
  }}
  if(fi){{
    fi.addEventListener('change',function(){{Array.prototype.forEach.call(fi.files,uploadFile);fi.value='';}});
  }}
  if(dz){{
    ['dragenter','dragover'].forEach(function(ev){{dz.addEventListener(ev,function(e){{e.preventDefault();dz.classList.add('over');}});}});
    ['dragleave','drop'].forEach(function(ev){{dz.addEventListener(ev,function(e){{e.preventDefault();dz.classList.remove('over');}});}});
    dz.addEventListener('drop',function(e){{if(e.dataTransfer&&e.dataTransfer.files)Array.prototype.forEach.call(e.dataTransfer.files,uploadFile);}});
  }}
  var ts=document.getElementById('text-send');
  var ti=document.getElementById('text-input');
  var tst=document.getElementById('text-status');
  if(ts&&ti){{
    ts.addEventListener('click',function(){{
      var val=ti.value;
      if(!val.trim()){{tst.textContent='Enter some text';return;}}
      tst.textContent='Sending...';
      fetch('text',{{method:'POST',headers:{{'Content-Type':'text/plain; charset=utf-8'}},body:val}})
        .then(function(r){{if(r.ok){{ti.value='';tst.className='ok';tst.textContent='Sent';}}else{{tst.className='err';tst.textContent='Failed ('+r.status+')';}}}})
        .catch(function(){{tst.className='err';tst.textContent='Network error';}});
    }});
  }}
}})();
</script>
</body>
</html>"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    async fn raw_http_bytes(addr: SocketAddr, req: &[u8]) -> Vec<u8> {
        let mut s = TcpStream::connect(addr).await.unwrap();
        s.write_all(req).await.unwrap();
        s.flush().await.unwrap();
        let _ = s.shutdown().await;
        let mut out = Vec::new();
        let _ = s.read_to_end(&mut out).await;
        out
    }

    async fn raw_http(addr: SocketAddr, req: &[u8]) -> String {
        String::from_utf8_lossy(&raw_http_bytes(addr, req).await).into_owned()
    }

    fn start_test_server_cfg(
        dir: &Path,
        files: Vec<WebDropFile>,
        options: WebDropOptions,
    ) -> (WebDropServer, Arc<Mutex<Vec<WebDropEvent>>>) {
        let events = Arc::new(Mutex::new(Vec::new()));
        let ev_cb = events.clone();
        let srv = WebDropServer::start_on(
            &tokio::runtime::Handle::current(),
            WebDropConfig {
                bind: IpAddr::from([127, 0, 0, 1]),
                advertise_ip: IpAddr::from([127, 0, 0, 1]),
                port: 0,
                device_name: "Test <PC>".into(),
                files,
                allow_upload: options.allow_upload,
                allow_preview: options.allow_preview,
                one_time: options.one_time,
                pin: options.pin,
                downloads_dir: dir.to_path_buf(),
                receive_target: None,
                idle_timeout: options.idle_timeout,
            },
            Arc::new(move |ev| ev_cb.lock().unwrap().push(ev)),
        )
        .unwrap();
        (srv, events)
    }

    fn start_test_server(
        dir: &Path,
        files: Vec<WebDropFile>,
        allow_upload: bool,
        idle_timeout: Duration,
    ) -> (WebDropServer, Arc<Mutex<Vec<WebDropEvent>>>) {
        start_test_server_cfg(
            dir,
            files,
            WebDropOptions {
                allow_upload,
                idle_timeout: Some(idle_timeout),
                ..Default::default()
            },
        )
    }

    #[tokio::test]
    async fn rejects_missing_and_wrong_token() {
        let td = tempfile::tempdir().unwrap();
        let (srv, _) = start_test_server(td.path(), vec![], true, DEFAULT_IDLE_TIMEOUT);
        let addr = srv.info().addr;

        let r1 = raw_http(addr, b"GET / HTTP/1.1\r\nHost: x\r\n\r\n").await;
        assert!(r1.starts_with("HTTP/1.1 404"), "{r1}");
        let r2 = raw_http(addr, b"GET /s/bad/ HTTP/1.1\r\nHost: x\r\n\r\n").await;
        assert!(r2.starts_with("HTTP/1.1 404"), "{r2}");
        let wrong = "0".repeat(32);
        let r3 = raw_http(
            addr,
            format!("GET /s/{wrong}/ HTTP/1.1\r\nHost: x\r\n\r\n").as_bytes(),
        )
        .await;
        assert!(r3.starts_with("HTTP/1.1 404"), "{r3}");
        srv.stop();
    }

    #[tokio::test]
    async fn serves_html_and_streams_download() {
        let td = tempfile::tempdir().unwrap();
        let shared = td.path().join("report.txt");
        let payload = b"hello from guest web drop!".to_vec();
        std::fs::write(&shared, &payload).unwrap();
        let files = vec![WebDropFile {
            id: 0,
            name: "report <1>.txt".into(),
            size: payload.len() as u64,
            source: WebDropSource::Path(shared),
        }];
        let (srv, events) = start_test_server(td.path(), files, false, DEFAULT_IDLE_TIMEOUT);
        let info = srv.info();

        let page = raw_http(
            info.addr,
            format!("GET /s/{}/ HTTP/1.1\r\nHost: x\r\n\r\n", info.token).as_bytes(),
        )
        .await;
        assert!(page.starts_with("HTTP/1.1 200 OK"), "{page}");
        assert!(page.contains("Content-Security-Policy:"), "{page}");
        assert!(page.contains("Test &lt;PC&gt;"), "device name must be escaped");
        assert!(page.contains("report &lt;1&gt;.txt"), "filename must be escaped");
        assert!(!page.contains("Send files back"), "upload hidden when disabled");

        let dl = raw_http(
            info.addr,
            format!("GET /s/{}/file/0 HTTP/1.1\r\nHost: x\r\n\r\n", info.token).as_bytes(),
        )
        .await;
        assert!(dl.starts_with("HTTP/1.1 200 OK"), "{dl}");
        assert!(dl.contains("Accept-Ranges: bytes"), "{dl}");
        assert!(dl.contains("Content-Disposition: attachment;"), "{dl}");
        assert!(dl.ends_with("hello from guest web drop!"), "{dl}");
        assert!(events
            .lock()
            .unwrap()
            .iter()
            .any(|e| matches!(e, WebDropEvent::Downloaded { bytes: 26, .. })));
        srv.stop();
    }

    #[tokio::test]
    async fn range_requests_and_opt_in_preview() {
        let td = tempfile::tempdir().unwrap();
        let data = b"0123456789abcdef".to_vec();
        let files = vec![
            WebDropFile {
                id: 0,
                name: "clip.mp4".into(),
                size: data.len() as u64,
                source: WebDropSource::Stream(Arc::new(crate::io::BytesSource::new(data.clone()))),
            },
            WebDropFile {
                id: 1,
                name: "page.html".into(),
                size: 5,
                source: WebDropSource::Stream(Arc::new(crate::io::BytesSource::new(b"<b>x</b>"[..5].to_vec()))),
            },
        ];
        let (srv_off, _) = start_test_server_cfg(
            td.path(),
            files.clone(),
            WebDropOptions {
                allow_preview: false,
                ..Default::default()
            },
        );
        let ioff = srv_off.info();
        let denied = raw_http(
            ioff.addr,
            format!("GET /s/{}/preview/0 HTTP/1.1\r\nHost: x\r\n\r\n", ioff.token).as_bytes(),
        )
        .await;
        assert!(denied.starts_with("HTTP/1.1 403"), "{denied}");
        srv_off.stop();

        let (srv, _) = start_test_server_cfg(
            td.path(),
            files,
            WebDropOptions {
                allow_preview: true,
                ..Default::default()
            },
        );
        let info = srv.info();

        let partial = raw_http(
            info.addr,
            format!(
                "GET /s/{}/preview/0 HTTP/1.1\r\nHost: x\r\nRange: bytes=4-7\r\n\r\n",
                info.token
            )
            .as_bytes(),
        )
        .await;
        assert!(partial.starts_with("HTTP/1.1 206 Partial Content"), "{partial}");
        assert!(partial.contains("Content-Type: video/mp4"), "{partial}");
        assert!(partial.contains("Content-Range: bytes 4-7/16"), "{partial}");
        assert!(partial.ends_with("4567"), "{partial}");

        let suffix = raw_http(
            info.addr,
            format!(
                "GET /s/{}/file/0 HTTP/1.1\r\nHost: x\r\nRange: bytes=-4\r\n\r\n",
                info.token
            )
            .as_bytes(),
        )
        .await;
        assert!(suffix.starts_with("HTTP/1.1 206 Partial Content"), "{suffix}");
        assert!(suffix.ends_with("cdef"), "{suffix}");

        let bad_range = raw_http(
            info.addr,
            format!(
                "GET /s/{}/file/0 HTTP/1.1\r\nHost: x\r\nRange: bytes=99-100\r\n\r\n",
                info.token
            )
            .as_bytes(),
        )
        .await;
        assert!(bad_range.starts_with("HTTP/1.1 416"), "{bad_range}");

        let no_html_preview = raw_http(
            info.addr,
            format!("GET /s/{}/preview/1 HTTP/1.1\r\nHost: x\r\n\r\n", info.token).as_bytes(),
        )
        .await;
        assert!(no_html_preview.starts_with("HTTP/1.1 415"), "{no_html_preview}");
        srv.stop();
    }

    #[tokio::test]
    async fn streaming_zip_archive_structure_and_crc() {
        let td = tempfile::tempdir().unwrap();
        let a = b"alpha-content".to_vec();
        let b = b"beta-second-file".to_vec();
        let files = vec![
            WebDropFile {
                id: 0,
                name: "a.txt".into(),
                size: a.len() as u64,
                source: WebDropSource::Stream(Arc::new(crate::io::BytesSource::new(a.clone()))),
            },
            WebDropFile {
                id: 1,
                name: "sub/a.txt".into(),
                size: b.len() as u64,
                source: WebDropSource::Stream(Arc::new(crate::io::BytesSource::new(b.clone()))),
            },
        ];
        let (srv, _) = start_test_server(td.path(), files, false, DEFAULT_IDLE_TIMEOUT);
        let info = srv.info();
        let raw = raw_http_bytes(
            info.addr,
            format!("GET /s/{}/archive.zip HTTP/1.1\r\nHost: x\r\n\r\n", info.token).as_bytes(),
        )
        .await;
        let sep = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        let head = String::from_utf8_lossy(&raw[..sep]);
        let body = &raw[sep + 4..];
        assert!(head.starts_with("HTTP/1.1 200 OK"), "{head}");
        assert!(head.contains("Content-Type: application/zip"), "{head}");
        assert_eq!(&body[0..4], &0x0403_4b50u32.to_le_bytes());
        assert!(body.windows(a.len()).any(|w| w == a.as_slice()));
        assert!(body.windows(b.len()).any(|w| w == b.as_slice()));
        let eocd = &body[body.len() - 22..];
        assert_eq!(&eocd[0..4], &0x0605_4b50u32.to_le_bytes());
        assert_eq!(u16::from_le_bytes([eocd[10], eocd[11]]), 2);
        assert_eq!(crc32_update(0, b"123456789"), 0xCBF4_3926);
        srv.stop();
    }

    #[tokio::test]
    async fn pin_gate_and_one_time_burn() {
        let td = tempfile::tempdir().unwrap();
        let files = vec![WebDropFile {
            id: 0,
            name: "secret.txt".into(),
            size: 11,
            source: WebDropSource::Stream(Arc::new(crate::io::BytesSource::new(
                b"once-only!!".to_vec(),
            ))),
        }];
        let (srv, events) = start_test_server_cfg(
            td.path(),
            files,
            WebDropOptions {
                allow_upload: false,
                allow_preview: false,
                one_time: true,
                pin: Some("4829".into()),
                idle_timeout: None,
            },
        );
        let info = srv.info();
        assert_eq!(info.pin.as_deref(), Some("4829"));
        assert_eq!(info.expires_at_secs, 0);

        let pin_html = raw_http(
            info.addr,
            format!("GET /s/{}/ HTTP/1.1\r\nHost: x\r\n\r\n", info.token).as_bytes(),
        )
        .await;
        assert!(pin_html.contains("Enter 4-digit PIN"), "{pin_html}");

        let unauth_dl = raw_http(
            info.addr,
            format!("GET /s/{}/file/0 HTTP/1.1\r\nHost: x\r\n\r\n", info.token).as_bytes(),
        )
        .await;
        assert!(unauth_dl.starts_with("HTTP/1.1 401"), "{unauth_dl}");

        let wrong_pin = raw_http(
            info.addr,
            format!(
                "POST /s/{}/auth HTTP/1.1\r\nHost: x\r\nContent-Length: 4\r\n\r\n0000",
                info.token
            )
            .as_bytes(),
        )
        .await;
        assert!(wrong_pin.starts_with("HTTP/1.1 401"), "{wrong_pin}");

        let good_pin = raw_http(
            info.addr,
            format!(
                "POST /s/{}/auth HTTP/1.1\r\nHost: x\r\nContent-Length: 4\r\n\r\n4829",
                info.token
            )
            .as_bytes(),
        )
        .await;
        assert!(good_pin.starts_with("HTTP/1.1 200 OK"), "{good_pin}");
        let cookie_line = good_pin
            .lines()
            .find(|l| l.to_ascii_lowercase().starts_with("set-cookie:"))
            .unwrap();
        let cookie_pair = cookie_line
            .split_once(':')
            .unwrap()
            .1
            .trim()
            .split(';')
            .next()
            .unwrap();

        let dl = raw_http(
            info.addr,
            format!(
                "GET /s/{}/file/0 HTTP/1.1\r\nHost: x\r\nCookie: {cookie_pair}\r\n\r\n",
                info.token
            )
            .as_bytes(),
        )
        .await;
        assert!(dl.starts_with("HTTP/1.1 200 OK"), "{dl}");
        assert!(dl.ends_with("once-only!!"), "{dl}");
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert!(events
            .lock()
            .unwrap()
            .iter()
            .any(|e| matches!(e, WebDropEvent::Burned)));
        assert!(TcpStream::connect(info.addr).await.is_err());
    }

    #[tokio::test]
    async fn sse_scratchpad_pushes_host_notes() {
        let td = tempfile::tempdir().unwrap();
        let (srv, _) = start_test_server_cfg(
            td.path(),
            vec![],
            WebDropOptions {
                idle_timeout: None,
                ..Default::default()
            },
        );
        let info = srv.info();
        srv.push_text("hello guest browser".into()).unwrap();

        let mut s = TcpStream::connect(info.addr).await.unwrap();
        let req = format!("GET /s/{}/events HTTP/1.1\r\nHost: x\r\n\r\n", info.token);
        s.write_all(req.as_bytes()).await.unwrap();
        s.flush().await.unwrap();

        let mut buf = vec![0u8; 4096];
        let mut received = String::new();
        for _ in 0..8 {
            let n = tokio::time::timeout(Duration::from_secs(2), s.read(&mut buf))
                .await
                .unwrap()
                .unwrap();
            if n == 0 {
                break;
            }
            received.push_str(&String::from_utf8_lossy(&buf[..n]));
            if received.contains("hello guest browser") {
                break;
            }
        }
        assert!(received.contains("text/event-stream"), "{received}");
        assert!(received.contains("hello guest browser"), "{received}");

        srv.push_text("second live note".into()).unwrap();
        for _ in 0..8 {
            let n = tokio::time::timeout(Duration::from_secs(2), s.read(&mut buf))
                .await
                .unwrap()
                .unwrap();
            if n == 0 {
                break;
            }
            received.push_str(&String::from_utf8_lossy(&buf[..n]));
            if received.contains("second live note") {
                break;
            }
        }
        assert!(received.contains("second live note"), "{received}");
        srv.stop();
    }

    #[tokio::test]
    async fn upload_streams_file_sanitizes_name_and_handles_text() {
        let td = tempfile::tempdir().unwrap();
        let dl_dir = td.path().join("inbox");
        let (srv, events) = start_test_server(&dl_dir, vec![], true, DEFAULT_IDLE_TIMEOUT);
        let info = srv.info();

        let body = b"guest-photo-bytes";
        let req = format!(
            "POST /s/{}/upload HTTP/1.1\r\nHost: x\r\nX-File-Name: ..%2Fevil%2Fphoto.jpg\r\nContent-Length: {}\r\n\r\n",
            info.token,
            body.len()
        );
        let mut s = TcpStream::connect(info.addr).await.unwrap();
        s.write_all(req.as_bytes()).await.unwrap();
        s.write_all(body).await.unwrap();
        s.flush().await.unwrap();
        let mut resp = Vec::new();
        s.read_to_end(&mut resp).await.unwrap();
        let resp_str = String::from_utf8_lossy(&resp);
        assert!(resp_str.starts_with("HTTP/1.1 200 OK"), "{resp_str}");
        assert_eq!(std::fs::read(dl_dir.join("photo.jpg")).unwrap(), body);
        assert!(events
            .lock()
            .unwrap()
            .iter()
            .any(|e| matches!(e, WebDropEvent::Uploaded { file_name, bytes: 17, .. } if file_name == "photo.jpg")));

        let text = "https://example.com/shared";
        let treq = format!(
            "POST /s/{}/text HTTP/1.1\r\nHost: x\r\nContent-Length: {}\r\n\r\n{}",
            info.token,
            text.len(),
            text
        );
        let tresp = raw_http(info.addr, treq.as_bytes()).await;
        assert!(tresp.starts_with("HTTP/1.1 200 OK"), "{tresp}");
        assert!(events
            .lock()
            .unwrap()
            .iter()
            .any(|e| matches!(e, WebDropEvent::TextUploaded { text: t, .. } if t == text)));
        srv.stop();
    }

    #[tokio::test]
    async fn upload_abort_cleans_partial_on_truncation() {
        let td = tempfile::tempdir().unwrap();
        let dl_dir = td.path().join("inbox");
        let (srv, _) = start_test_server(&dl_dir, vec![], true, DEFAULT_IDLE_TIMEOUT);
        let info = srv.info();

        {
            let mut s = TcpStream::connect(info.addr).await.unwrap();
            let req = format!(
                "POST /s/{}/upload HTTP/1.1\r\nHost: x\r\nX-File-Name: partial.bin\r\nContent-Length: 1000\r\n\r\nshort",
                info.token
            );
            s.write_all(req.as_bytes()).await.unwrap();
            s.flush().await.unwrap();
            drop(s);
        }
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(!dl_dir.join("partial.bin").exists());
        if dl_dir.exists() {
            let entries: Vec<_> = std::fs::read_dir(&dl_dir).unwrap().flatten().collect();
            assert!(entries.is_empty(), "leftover files: {entries:?}");
        }
        srv.stop();
    }

    #[tokio::test]
    async fn idle_timeout_expires_server() {
        let td = tempfile::tempdir().unwrap();
        let (srv, events) = start_test_server(td.path(), vec![], true, Duration::from_millis(180));
        tokio::time::sleep(Duration::from_millis(320)).await;
        assert!(events
            .lock()
            .unwrap()
            .iter()
            .any(|e| matches!(e, WebDropEvent::Expired)));
        assert!(TcpStream::connect(srv.info().addr).await.is_err());
    }

    async fn read_one_http_response_head(
        stream: &mut TcpStream,
        leftover: &mut Vec<u8>,
    ) -> String {
        let mut tmp = vec![0u8; 64 * 1024];
        let sep = loop {
            if let Some(end) = find_header_end(leftover) {
                break end;
            }
            let n = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut tmp))
                .await
                .unwrap()
                .unwrap();
            assert!(n > 0, "unexpected EOF while reading response headers");
            leftover.extend_from_slice(&tmp[..n]);
        };
        let head = String::from_utf8_lossy(&leftover[..sep]).into_owned();
        leftover.drain(..sep);
        head
    }

    async fn read_http_response_with_body(
        stream: &mut TcpStream,
        leftover: &mut Vec<u8>,
        expect_body: bool,
    ) -> (String, Vec<u8>) {
        let head = read_one_http_response_head(stream, leftover).await;
        if !expect_body {
            return (head, Vec::new());
        }
        let content_len = head
            .lines()
            .find_map(|line| {
                let (k, v) = line.split_once(':')?;
                if k.trim().eq_ignore_ascii_case("content-length") {
                    v.trim().parse::<usize>().ok()
                } else {
                    None
                }
            })
            .unwrap_or(0);
        let mut tmp = vec![0u8; 64 * 1024];
        while leftover.len() < content_len {
            let n = tokio::time::timeout(Duration::from_secs(10), stream.read(&mut tmp))
                .await
                .unwrap()
                .unwrap();
            assert!(n > 0, "unexpected EOF while reading response body ({}/{})", leftover.len(), content_len);
            leftover.extend_from_slice(&tmp[..n]);
        }
        let body = leftover.drain(..content_len).collect();
        (head, body)
    }

    #[tokio::test]
    async fn head_and_keep_alive_multiple_range_requests_on_single_socket() {
        let td = tempfile::tempdir().unwrap();
        let total = 10 * 1024 * 1024usize;
        let data = vec![0x5Au8; total];
        let files = vec![WebDropFile {
            id: 0,
            name: "movie.mp4".into(),
            size: total as u64,
            source: WebDropSource::Stream(Arc::new(crate::io::BytesSource::new(data))),
        }];
        let (srv, _) = start_test_server_cfg(
            td.path(),
            files,
            WebDropOptions {
                allow_preview: true,
                allow_upload: false,
                ..Default::default()
            },
        );
        let info = srv.info();

        let mut s = TcpStream::connect(info.addr).await.unwrap();
        let mut leftover = Vec::new();

        // 1. HEAD /preview/0 returns headers, ETag, private cache, keep-alive, and empty body.
        let r1 = format!("HEAD /s/{}/preview/0 HTTP/1.1\r\nHost: x\r\n\r\n", info.token);
        s.write_all(r1.as_bytes()).await.unwrap();
        s.flush().await.unwrap();
        let (h1, b1) = read_http_response_with_body(&mut s, &mut leftover, false).await;
        assert!(h1.starts_with("HTTP/1.1 200 OK"), "{h1}");
        assert!(h1.contains("Accept-Ranges: bytes"), "{h1}");
        assert!(h1.contains("ETag: \"ad-"), "{h1}");
        assert!(h1.contains("Cache-Control: private, max-age=3600, no-transform"), "{h1}");
        assert!(h1.contains("Connection: keep-alive"), "{h1}");
        assert!(b1.is_empty());

        // 2. Open-ended Range: bytes=0- on /preview/0 is bounded to 2 MiB.
        let r2 = format!(
            "GET /s/{}/preview/0 HTTP/1.1\r\nHost: x\r\nRange: bytes=0-\r\n\r\n",
            info.token
        );
        s.write_all(r2.as_bytes()).await.unwrap();
        s.flush().await.unwrap();
        let (h2, b2) = read_http_response_with_body(&mut s, &mut leftover, true).await;
        assert!(h2.starts_with("HTTP/1.1 206 Partial Content"), "{h2}");
        assert!(h2.contains(&format!("Content-Range: bytes 0-2097151/{total}")), "{h2}");
        assert!(h2.contains("Connection: keep-alive"), "{h2}");
        assert_eq!(b2.len(), 2 * 1024 * 1024);

        // 3. Subsequent open-ended range on the SAME socket is bounded to 4 MiB.
        let r3 = format!(
            "GET /s/{}/preview/0 HTTP/1.1\r\nHost: x\r\nRange: bytes=2097152-\r\n\r\n",
            info.token
        );
        s.write_all(r3.as_bytes()).await.unwrap();
        s.flush().await.unwrap();
        let (h3, b3) = read_http_response_with_body(&mut s, &mut leftover, true).await;
        assert!(h3.starts_with("HTTP/1.1 206 Partial Content"), "{h3}");
        assert!(h3.contains(&format!("Content-Range: bytes 2097152-6291455/{total}")), "{h3}");
        assert_eq!(b3.len(), 4 * 1024 * 1024);

        // 4. Open-ended range on /file/0 stays uncapped and honors Connection: close.
        let r4 = format!(
            "GET /s/{}/file/0 HTTP/1.1\r\nHost: x\r\nRange: bytes=0-\r\nConnection: close\r\n\r\n",
            info.token
        );
        s.write_all(r4.as_bytes()).await.unwrap();
        s.flush().await.unwrap();
        let (h4, b4) = read_http_response_with_body(&mut s, &mut leftover, true).await;
        assert!(h4.starts_with("HTTP/1.1 206 Partial Content"), "{h4}");
        assert!(h4.contains(&format!("Content-Range: bytes 0-{}/{total}", total - 1)), "{h4}");
        assert!(h4.contains("Cache-Control: no-store"), "{h4}");
        assert!(h4.contains("Connection: close"), "{h4}");
        assert_eq!(b4.len(), total);

        srv.stop();
    }

    #[tokio::test]
    async fn preview_multi_video_uses_preload_none_and_single_uses_metadata() {
        let td = tempfile::tempdir().unwrap();
        let one = vec![WebDropFile {
            id: 0,
            name: "solo.mp4".into(),
            size: 16,
            source: WebDropSource::Stream(Arc::new(crate::io::BytesSource::new(vec![0u8; 16]))),
        }];
        let (srv1, _) = start_test_server_cfg(
            td.path(),
            one,
            WebDropOptions {
                allow_preview: true,
                ..Default::default()
            },
        );
        let i1 = srv1.info();
        let html1 = raw_http(
            i1.addr,
            format!("GET /s/{}/ HTTP/1.1\r\nHost: x\r\n\r\n", i1.token).as_bytes(),
        )
        .await;
        assert!(html1.contains("playsinline preload=\"metadata\""), "{html1}");
        srv1.stop();

        let two = vec![
            WebDropFile {
                id: 0,
                name: "one.mp4".into(),
                size: 16,
                source: WebDropSource::Stream(Arc::new(crate::io::BytesSource::new(vec![0u8; 16]))),
            },
            WebDropFile {
                id: 1,
                name: "two.webm".into(),
                size: 16,
                source: WebDropSource::Stream(Arc::new(crate::io::BytesSource::new(vec![0u8; 16]))),
            },
        ];
        let (srv2, _) = start_test_server_cfg(
            td.path(),
            two,
            WebDropOptions {
                allow_preview: true,
                ..Default::default()
            },
        );
        let i2 = srv2.info();
        let html2 = raw_http(
            i2.addr,
            format!("GET /s/{}/ HTTP/1.1\r\nHost: x\r\n\r\n", i2.token).as_bytes(),
        )
        .await;
        assert!(html2.contains("playsinline preload=\"none\""), "{html2}");
        srv2.stop();
    }

    #[tokio::test]
    async fn if_range_mismatch_falls_back_to_full_200() {
        let td = tempfile::tempdir().unwrap();
        let payload = b"0123456789abcdef".to_vec();
        let files = vec![WebDropFile {
            id: 0,
            name: "clip.mp4".into(),
            size: payload.len() as u64,
            source: WebDropSource::Stream(Arc::new(crate::io::BytesSource::new(payload))),
        }];
        let (srv, _) = start_test_server_cfg(
            td.path(),
            files,
            WebDropOptions {
                allow_preview: true,
                ..Default::default()
            },
        );
        let info = srv.info();

        let head = raw_http(
            info.addr,
            format!("HEAD /s/{}/preview/0 HTTP/1.1\r\nHost: x\r\n\r\n", info.token).as_bytes(),
        )
        .await;
        let etag = head
            .lines()
            .find_map(|l| l.strip_prefix("ETag: "))
            .unwrap()
            .trim()
            .to_string();

        let matched = raw_http(
            info.addr,
            format!(
                "GET /s/{}/preview/0 HTTP/1.1\r\nHost: x\r\nRange: bytes=2-5\r\nIf-Range: {etag}\r\n\r\n",
                info.token
            )
            .as_bytes(),
        )
        .await;
        assert!(matched.starts_with("HTTP/1.1 206 Partial Content"), "{matched}");
        assert!(matched.ends_with("2345"), "{matched}");

        let mismatched = raw_http(
            info.addr,
            format!(
                "GET /s/{}/preview/0 HTTP/1.1\r\nHost: x\r\nRange: bytes=2-5\r\nIf-Range: \"stale-etag\"\r\n\r\n",
                info.token
            )
            .as_bytes(),
        )
        .await;
        assert!(mismatched.starts_with("HTTP/1.1 200 OK"), "{mismatched}");
        assert!(mismatched.ends_with("0123456789abcdef"), "{mismatched}");
        srv.stop();
    }
}
