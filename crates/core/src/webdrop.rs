use crate::io::{BlockSource, FileSource};
use crate::paths::sanitize_rel_path;
use crate::protocol::MAX_TEXT_DROP_BYTES;
use crate::target::{DirTarget, ReceiveTarget};
use anyhow::{bail, Context, Result};
use ring::rand::SecureRandom as _;
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tokio::task::AbortHandle;

/// Default idle timeout before an active Guest Web Drop session expires.
pub const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(15 * 60);
const MAX_HEADER_BYTES: usize = 32 * 1024;
const MAX_CONCURRENT_CONNS: usize = 16;
const MAX_SHARED_FILES: usize = 500;
const IO_CHUNK: usize = 64 * 1024;
const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(15);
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

fn content_disposition_attachment(name: &str) -> String {
    let base = name
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("download");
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
    format!("attachment; filename=\"{fallback}\"; filename*=UTF-8''{encoded}")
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

#[derive(Debug, Clone)]
pub struct WebDropInfo {
    pub url: String,
    pub addr: SocketAddr,
    pub token: String,
    pub files_count: usize,
    pub total_bytes: u64,
    pub allow_upload: bool,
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
    Expired,
    Stopped,
}

pub struct WebDropConfig {
    pub bind: IpAddr,
    pub advertise_ip: IpAddr,
    pub port: u16,
    pub device_name: String,
    pub files: Vec<WebDropFile>,
    pub allow_upload: bool,
    pub downloads_dir: PathBuf,
    pub receive_target: Option<Arc<dyn ReceiveTarget>>,
    pub idle_timeout: Duration,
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

struct ServerState {
    token: String,
    device_name: String,
    files: Vec<WebDropFile>,
    allow_upload: bool,
    downloads_dir: PathBuf,
    receive_target: Option<Arc<dyn ReceiveTarget>>,
    started: Instant,
    last_activity_ms: AtomicU64,
    next_upload_id: AtomicU64,
    on_event: Arc<dyn Fn(WebDropEvent) + Send + Sync>,
}

impl ServerState {
    fn touch(&self) {
        self.last_activity_ms
            .store(self.started.elapsed().as_millis() as u64, Ordering::Relaxed);
    }
}

/// Temporary, token-protected HTTP/1.1 LAN file sharing server.
pub struct WebDropServer {
    info: WebDropInfo,
    stopped: Arc<AtomicBool>,
    accept_handle: AbortHandle,
    watch_handle: AbortHandle,
    on_event: Arc<dyn Fn(WebDropEvent) + Send + Sync>,
}

impl WebDropServer {
    pub fn start_on(
        rt: &tokio::runtime::Handle,
        config: WebDropConfig,
        on_event: Arc<dyn Fn(WebDropEvent) + Send + Sync>,
    ) -> Result<Self> {
        let std_listener = std::net::TcpListener::bind((config.bind, config.port))
            .context("bind web drop listener")?;
        std_listener
            .set_nonblocking(true)
            .context("set web drop nonblocking")?;
        let local_addr = std_listener.local_addr()?;
        let _guard = rt.enter();
        let listener = TcpListener::from_std(std_listener).context("adopt web drop listener")?;

        let token = random_token_hex();
        let url = format_url(config.advertise_ip, local_addr.port(), &token);
        let total_bytes: u64 = config.files.iter().map(|f| f.size).sum();
        let expires_at_secs = now_unix_secs().saturating_add(config.idle_timeout.as_secs());

        let info = WebDropInfo {
            url,
            addr: SocketAddr::new(config.advertise_ip, local_addr.port()),
            token: token.clone(),
            files_count: config.files.len(),
            total_bytes,
            allow_upload: config.allow_upload,
            expires_at_secs,
        };

        let state = Arc::new(ServerState {
            token,
            device_name: config.device_name,
            files: config.files,
            allow_upload: config.allow_upload,
            downloads_dir: config.downloads_dir,
            receive_target: config.receive_target,
            started: Instant::now(),
            last_activity_ms: AtomicU64::new(0),
            next_upload_id: AtomicU64::new(1),
            on_event: on_event.clone(),
        });

        let stopped = Arc::new(AtomicBool::new(false));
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
                            let _permit = permit;
                            let _ = handle_http_conn(stream, peer_addr, st).await;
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

        let idle_timeout = config.idle_timeout;
        let check_interval = idle_timeout
            .checked_div(4)
            .unwrap_or(Duration::from_secs(1))
            .clamp(Duration::from_millis(25), Duration::from_secs(5));
        let watch_state = state;
        let watch_stopped = stopped.clone();
        let watch_accept = accept_handle.clone();
        let watch_event = on_event.clone();
        let watch_task = rt.spawn(async move {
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
        });

        Ok(Self {
            info,
            stopped,
            accept_handle,
            watch_handle: watch_task.abort_handle(),
            on_event,
        })
    }

    pub fn info(&self) -> WebDropInfo {
        self.info.clone()
    }

    pub fn stop(&self) {
        if !self.stopped.swap(true, Ordering::AcqRel) {
            self.accept_handle.abort();
            self.watch_handle.abort();
            (self.on_event)(WebDropEvent::Stopped);
        }
    }
}

impl Drop for WebDropServer {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Release);
        self.accept_handle.abort();
        self.watch_handle.abort();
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
    headers: HashMap<String, String>,
    body_prefix: Vec<u8>,
}

async fn read_request_head(stream: &mut TcpStream) -> Result<Option<ParsedRequest>> {
    let mut buf = Vec::with_capacity(2048);
    let mut chunk = [0u8; 2048];
    let header_end = loop {
        let n = tokio::time::timeout(HEADER_READ_TIMEOUT, stream.read(&mut chunk))
            .await
            .map_err(|_| anyhow::anyhow!("header read timed out"))??;
        if n == 0 {
            if buf.is_empty() {
                return Ok(None);
            }
            bail!("truncated request headers");
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(end) = find_header_end(&buf) {
            break end;
        }
        if buf.len() > MAX_HEADER_BYTES {
            bail!("headers too large");
        }
    };

    let head = std::str::from_utf8(&buf[..header_end - 4])
        .map_err(|_| anyhow::anyhow!("invalid utf8 headers"))?;
    let mut lines = head.split("\r\n");
    let Some(req_line) = lines.next() else {
        bail!("missing request line");
    };
    let mut parts = req_line.split_whitespace();
    let (Some(method), Some(raw_target), Some(_version)) =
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
    let body_prefix = buf[header_end..].to_vec();
    Ok(Some(ParsedRequest {
        method: method.to_ascii_uppercase(),
        path,
        query,
        headers,
        body_prefix,
    }))
}

async fn send_response(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    extra_headers: &[(&str, String)],
    body: &[u8],
) -> Result<()> {
    let mut head = format!(
        "HTTP/1.1 {status}\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\
         X-Content-Type-Options: nosniff\r\n\
         X-Frame-Options: DENY\r\n\
         Referrer-Policy: no-referrer\r\n\
         Cache-Control: no-store\r\n",
        body.len()
    );
    for (k, v) in extra_headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes()).await?;
    if !body.is_empty() {
        stream.write_all(body).await?;
    }
    stream.flush().await?;
    Ok(())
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
) -> Result<()> {
    let _ = stream.set_nodelay(true);
    let Some(req) = read_request_head(&mut stream).await? else {
        return Ok(());
    };
    let peer_ip = peer_addr.ip().to_string();

    // Every route must start with /s/<token> verified in constant time.
    let Some(rest) = req.path.strip_prefix("/s/") else {
        return send_response(&mut stream, "404 Not Found", "text/plain; charset=utf-8", &[], b"Not Found").await;
    };
    let (candidate_token, subpath) = match rest.split_once('/') {
        Some((tok, sub)) => (tok, Some(sub)),
        None => (rest, None),
    };
    if !ct_eq_bytes(candidate_token.as_bytes(), state.token.as_bytes()) {
        return send_response(&mut stream, "404 Not Found", "text/plain; charset=utf-8", &[], b"Not Found").await;
    }

    state.touch();

    let Some(subpath) = subpath else {
        if req.method == "GET" {
            let loc = format!("/s/{}/", state.token);
            return send_response(
                &mut stream,
                "302 Found",
                "text/plain; charset=utf-8",
                &[("Location", loc)],
                b"",
            )
            .await;
        }
        return send_response(&mut stream, "405 Method Not Allowed", "text/plain; charset=utf-8", &[], b"Method Not Allowed").await;
    };

    match (req.method.as_str(), subpath) {
        ("GET", "") => {
            let html = render_page(&state);
            let csp = "default-src 'none'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; connect-src 'self'".to_string();
            send_response(
                &mut stream,
                "200 OK",
                "text/html; charset=utf-8",
                &[("Content-Security-Policy", csp)],
                html.as_bytes(),
            )
            .await
        }
        ("GET", s) if s.starts_with("file/") => {
            let id_str = &s["file/".len()..];
            let Ok(file_id) = id_str.parse::<usize>() else {
                return send_response(&mut stream, "404 Not Found", "text/plain; charset=utf-8", &[], b"Not Found").await;
            };
            let Some(file) = state.files.iter().find(|f| f.id == file_id).cloned() else {
                return send_response(&mut stream, "404 Not Found", "text/plain; charset=utf-8", &[], b"Not Found").await;
            };
            serve_file_download(&mut stream, &state, &file, peer_ip).await
        }
        ("POST", "upload") => {
            handle_upload(&mut stream, &req, &state, peer_ip).await
        }
        ("POST", "text") => {
            handle_text_upload(&mut stream, &req, &state, peer_ip).await
        }
        ("GET" | "POST", _) => {
            send_response(&mut stream, "404 Not Found", "text/plain; charset=utf-8", &[], b"Not Found").await
        }
        _ => {
            send_response(&mut stream, "405 Method Not Allowed", "text/plain; charset=utf-8", &[], b"Method Not Allowed").await
        }
    }
}

async fn serve_file_download(
    stream: &mut TcpStream,
    state: &Arc<ServerState>,
    file: &WebDropFile,
    peer_ip: String,
) -> Result<()> {
    let source: Arc<dyn BlockSource> = match &file.source {
        WebDropSource::Path(p) => {
            let p = p.clone();
            let src = tokio::task::spawn_blocking(move || FileSource::open(&p))
                .await?
                .context("open shared file")?;
            Arc::new(src)
        }
        WebDropSource::Stream(s) => s.clone(),
    };
    let size = source.len();
    let disposition = content_disposition_attachment(&file.name);
    let head = format!(
        "HTTP/1.1 200 OK\r\n\
         Content-Type: application/octet-stream\r\n\
         Content-Length: {size}\r\n\
         Content-Disposition: {disposition}\r\n\
         Connection: close\r\n\
         X-Content-Type-Options: nosniff\r\n\
         X-Frame-Options: DENY\r\n\
         Referrer-Policy: no-referrer\r\n\
         Cache-Control: no-store\r\n\r\n"
    );
    stream.write_all(head.as_bytes()).await?;

    let mut offset = 0u64;
    while offset < size {
        let want = (size - offset).min(IO_CHUNK as u64) as usize;
        let src = source.clone();
        let off = offset;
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
            bail!("unexpected EOF while reading shared file");
        }
        tokio::time::timeout(BODY_IO_TIMEOUT, stream.write_all(&chunk))
            .await
            .map_err(|_| anyhow::anyhow!("download write timed out"))??;
        offset += chunk.len() as u64;
        state.touch();
    }
    stream.flush().await?;
    (state.on_event)(WebDropEvent::Downloaded {
        file_name: file.name.clone(),
        bytes: offset,
        peer_ip,
    });
    Ok(())
}

async fn handle_upload(
    stream: &mut TcpStream,
    req: &ParsedRequest,
    state: &Arc<ServerState>,
    peer_ip: String,
) -> Result<()> {
    if !state.allow_upload {
        return send_response(stream, "403 Forbidden", "text/plain; charset=utf-8", &[], b"Uploads disabled").await;
    }
    if req.headers.contains_key("transfer-encoding") {
        return send_response(stream, "411 Length Required", "text/plain; charset=utf-8", &[], b"Chunked encoding not supported").await;
    }
    let Some(content_len) = req
        .headers
        .get("content-length")
        .and_then(|s| s.parse::<u64>().ok())
    else {
        return send_response(stream, "411 Length Required", "text/plain; charset=utf-8", &[], b"Content-Length required").await;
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
        let n = match tokio::time::timeout(BODY_IO_TIMEOUT, stream.read(&mut read_buf[..want])).await {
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
        return send_response(stream, "403 Forbidden", "text/plain; charset=utf-8", &[], b"Uploads disabled").await;
    }
    if req.headers.contains_key("transfer-encoding") {
        return send_response(stream, "411 Length Required", "text/plain; charset=utf-8", &[], b"Chunked encoding not supported").await;
    }
    let Some(content_len) = req
        .headers
        .get("content-length")
        .and_then(|s| s.parse::<u64>().ok())
    else {
        return send_response(stream, "411 Length Required", "text/plain; charset=utf-8", &[], b"Content-Length required").await;
    };
    if content_len > MAX_TEXT_DROP_BYTES as u64 {
        return send_response(stream, "413 Payload Too Large", "text/plain; charset=utf-8", &[], b"Text exceeds 256 KiB limit").await;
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
            return send_response(stream, "400 Bad Request", "text/plain; charset=utf-8", &[], b"Truncated body").await;
        }
        body.extend_from_slice(&buf[..n]);
    }
    let Ok(text) = String::from_utf8(body) else {
        return send_response(stream, "400 Bad Request", "text/plain; charset=utf-8", &[], b"Invalid UTF-8").await;
    };
    if text.trim().is_empty() {
        return send_response(stream, "400 Bad Request", "text/plain; charset=utf-8", &[], b"Text is empty").await;
    }
    state.touch();
    (state.on_event)(WebDropEvent::TextUploaded { text, peer_ip });
    send_response(stream, "200 OK", "application/json", &[], br#"{"ok":true}"#).await
}

fn render_page(state: &ServerState) -> String {
    let dev = html_escape(&state.device_name);
    let files_html = if state.files.is_empty() {
        "<p class=\"muted\">No files are currently shared for download.</p>".to_string()
    } else {
        let mut rows = String::new();
        for f in &state.files {
            let esc_name = html_escape(&f.name);
            let size = fmt_bytes_human(f.size);
            rows.push_str(&format!(
                "<div class=\"file-row\"><div class=\"file-meta\"><div class=\"file-name\">{esc_name}</div><div class=\"file-size\">{size}</div></div><a class=\"btn\" href=\"file/{id}\" data-dl=\"1\">Download</a></div>",
                id = f.id
            ));
        }
        if state.files.len() > 1 {
            rows.push_str(
                "<div class=\"row-end\"><button class=\"btn btn-primary\" id=\"dl-all\" type=\"button\">Download all</button></div>",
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
.badge{{font-size:11px;padding:4px 10px;border-radius:999px;background:var(--subtle);border:1px solid var(--border);color:var(--muted)}}
.card{{background:var(--card);border:1px solid var(--border);border-radius:16px;padding:18px;box-shadow:0 4px 18px rgba(0,0,0,0.06)}}
.file-row{{display:flex;align-items:center;justify-content:space-between;gap:12px;padding:10px 12px;border-radius:12px;background:var(--subtle);border:1px solid var(--border);margin-bottom:8px}}
.file-meta{{min-width:0;flex:1}}
.file-name{{font-size:14px;font-weight:500;overflow:hidden;text-overflow:ellipsis;white-space:nowrap}}
.file-size,.muted{{font-size:12px;color:var(--muted)}}
.btn{{display:inline-flex;align-items:center;justify-content:center;padding:8px 14px;border-radius:999px;border:1px solid var(--border);background:var(--card);color:var(--fg);text-decoration:none;font-size:13px;font-weight:500;cursor:pointer;white-space:nowrap}}
.btn-primary{{background:var(--accent);border-color:var(--accent);color:var(--accent-fg)}}
.drop{{border:1.5px dashed var(--border);border-radius:14px;padding:22px 16px;text-align:center;background:var(--subtle)}}
.drop.over{{border-color:var(--accent)}}
.drop p{{margin:0 0 12px;font-size:13px;color:var(--muted)}}
#file-input{{display:none}}
textarea{{width:100%;border-radius:12px;border:1px solid var(--border);background:var(--subtle);color:var(--fg);padding:10px 12px;font:inherit;font-size:14px;resize:vertical}}
.row-end{{display:flex;align-items:center;justify-content:flex-end;gap:10px;margin-top:10px}}
.up-item{{margin-top:10px;padding:10px 12px;border-radius:12px;background:var(--subtle);border:1px solid var(--border);font-size:13px}}
.up-top{{display:flex;justify-content:space-between;gap:8px;margin-bottom:6px}}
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
  <span class="badge">LAN session</span>
</header>
<section class="card">
  <h2>Shared files</h2>
  {files_html}
</section>
{upload_section}
</main>
<script>
(function(){{
  var dlAll=document.getElementById('dl-all');
  if(dlAll){{
    dlAll.addEventListener('click',function(){{
      var links=document.querySelectorAll('a[data-dl]');
      links.forEach(function(a,i){{setTimeout(function(){{a.click();}},i*250);}});
    }});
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

    async fn raw_http(addr: SocketAddr, req: &[u8]) -> String {
        let mut s = TcpStream::connect(addr).await.unwrap();
        s.write_all(req).await.unwrap();
        s.flush().await.unwrap();
        let mut out = Vec::new();
        let _ = s.read_to_end(&mut out).await;
        String::from_utf8_lossy(&out).into_owned()
    }

    fn start_test_server(
        dir: &Path,
        files: Vec<WebDropFile>,
        allow_upload: bool,
        idle_timeout: Duration,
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
                allow_upload,
                downloads_dir: dir.to_path_buf(),
                receive_target: None,
                idle_timeout,
            },
            Arc::new(move |ev| ev_cb.lock().unwrap().push(ev)),
        )
        .unwrap();
        (srv, events)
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
        let r3 = raw_http(addr, format!("GET /s/{wrong}/ HTTP/1.1\r\nHost: x\r\n\r\n").as_bytes()).await;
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
}
