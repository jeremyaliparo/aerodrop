use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use ureq::tls::{RootCerts, TlsConfig, TlsProvider};
use ureq::Agent;

pub const GITHUB_OWNER: &str = "jeremyaliparo";
pub const GITHUB_REPO: &str = "aerodrop";
pub const LATEST_RELEASE_API_URL: &str =
    "https://api.github.com/repos/jeremyaliparo/aerodrop/releases/latest";
pub const RELEASES_PAGE_URL: &str = "https://github.com/jeremyaliparo/aerodrop/releases";
pub const AUTO_CHECK_INTERVAL_SECS: u64 = 12 * 3600;

const MAX_API_JSON_BYTES: u64 = 2 * 1024 * 1024;
const MAX_CHECKSUMS_BYTES: u64 = 64 * 1024;
const MAX_BINARY_BYTES: u64 = 256 * 1024 * 1024;
const MAX_REDIRECTS: usize = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateKind {
    Desktop,
    Bench,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct SemVer {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
}

impl fmt::Display for SemVer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

#[derive(Debug, Clone)]
pub struct UpdateInfo {
    pub version: SemVer,
    pub tag: String,
    pub release_url: String,
    pub notes: String,
    pub asset_name: String,
    pub asset_download_url: String,
    pub asset_api_url: Option<String>,
    pub asset_size: u64,
    pub checksums_download_url: String,
    pub checksums_api_url: Option<String>,
}

#[derive(Debug, Clone)]
pub enum UpdateCheck {
    UpToDate { current: SemVer, latest: SemVer },
    Available(UpdateInfo),
}

#[derive(Debug, Clone)]
pub struct StagedUpdate {
    pub version: SemVer,
    pub exe_path: PathBuf,
    pub staged_path: PathBuf,
    pub sha256_hex: String,
}

#[derive(Debug, Clone)]
pub struct InstalledUpdate {
    pub version: SemVer,
    pub exe_path: PathBuf,
    pub backup_path: Option<PathBuf>,
    pub sha256_hex: String,
}

#[derive(Debug, thiserror::Error)]
pub enum UpdateError {
    #[error("auto-update is not supported on this platform")]
    UnsupportedPlatform,
    #[error("install directory is not writable ({dir}); download manually from {release_url}")]
    NotWritable { dir: PathBuf, release_url: String },
    #[error("{message}")]
    HttpStatus { status: u16, message: String },
    #[error("network error: {0}")]
    Network(String),
    #[error("invalid update URL: {0}")]
    InvalidUrl(String),
    #[error("invalid release metadata: {0}")]
    InvalidRelease(String),
    #[error("release is missing expected asset: {0}")]
    MissingAsset(String),
    #[error("checksums file is missing entry for: {0}")]
    MissingChecksum(String),
    #[error("SHA-256 verification failed (expected {expected}, got {actual})")]
    ChecksumMismatch { expected: String, actual: String },
    #[error("update payload exceeded size limit of {0} bytes")]
    SizeLimitExceeded(u64),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Deserialize)]
struct GitHubRelease {
    tag_name: String,
    html_url: Option<String>,
    body: Option<String>,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    assets: Vec<GitHubAsset>,
}

#[derive(Debug, Deserialize)]
struct GitHubAsset {
    name: String,
    browser_download_url: String,
    url: Option<String>,
    #[serde(default)]
    size: u64,
}

pub fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Parses a strict `X.Y.Z` (with optional single leading `v`/`V`) version string.
/// Rejects prerelease (`-`) or build metadata (`+`) suffixes.
pub fn parse_semver(raw: &str) -> Option<SemVer> {
    let trimmed = raw.trim();
    let stripped = trimmed
        .strip_prefix('v')
        .or_else(|| trimmed.strip_prefix('V'))
        .unwrap_or(trimmed);
    let mut parts = stripped.split('.');
    let major_s = parts.next()?;
    let minor_s = parts.next()?;
    let patch_s = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    if major_s.is_empty() || minor_s.is_empty() || patch_s.is_empty() {
        return None;
    }
    if !major_s.bytes().all(|b| b.is_ascii_digit())
        || !minor_s.bytes().all(|b| b.is_ascii_digit())
        || !patch_s.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    Some(SemVer {
        major: major_s.parse().ok()?,
        minor: minor_s.parse().ok()?,
        patch: patch_s.parse().ok()?,
    })
}

pub fn asset_name_for(kind: UpdateKind, os: &str, arch: &str, tag: &str) -> Option<String> {
    if arch != "x86_64" {
        return None;
    }
    match (kind, os) {
        (UpdateKind::Desktop, "windows") => Some(format!("aerodrop-windows-portable-{tag}.exe")),
        (UpdateKind::Desktop, "linux") => Some(format!("aerodrop-linux-{tag}")),
        (UpdateKind::Bench, "windows") => Some(format!("aero-bench-windows-{tag}.exe")),
        (UpdateKind::Bench, "linux") => Some(format!("aero-bench-linux-{tag}")),
        _ => None,
    }
}

fn asset_name_candidates_for(kind: UpdateKind, os: &str, arch: &str, tag: &str) -> Vec<String> {
    if arch != "x86_64" {
        return Vec::new();
    }
    if matches!((kind, os), (UpdateKind::Desktop, "windows")) {
        vec![
            format!("aerodrop-windows-portable-{tag}.exe"),
            format!("aerodrop-windows-{tag}.exe"),
        ]
    } else {
        asset_name_for(kind, os, arch, tag).into_iter().collect()
    }
}

fn extract_https_host(raw: &str) -> Result<String, UpdateError> {
    if !raw.starts_with("https://") {
        return Err(UpdateError::InvalidUrl("URL must use https://".into()));
    }
    if raw.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(UpdateError::InvalidUrl(
            "URL contains whitespace or control characters".into(),
        ));
    }
    let rest = &raw["https://".len()..];
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if authority.is_empty() {
        return Err(UpdateError::InvalidUrl("URL is missing host".into()));
    }
    if authority.contains('@') {
        return Err(UpdateError::InvalidUrl(
            "URL must not contain userinfo".into(),
        ));
    }
    let host = if let Some((h, port)) = authority.rsplit_once(':') {
        if port != "443" {
            return Err(UpdateError::InvalidUrl(format!(
                "unexpected port :{port} in URL"
            )));
        }
        h
    } else {
        authority
    };
    Ok(host.to_ascii_lowercase())
}

fn is_allowed_host(host: &str) -> bool {
    if matches!(
        host,
        "api.github.com"
            | "github.com"
            | "objects.githubusercontent.com"
            | "release-assets.githubusercontent.com"
    ) {
        return true;
    }
    if let Some(sub) = host.strip_suffix(".githubusercontent.com") {
        return !sub.is_empty()
            && !sub.starts_with('.')
            && !sub.ends_with('.')
            && !sub.starts_with('-')
            && !sub.ends_with('-')
            && !sub.contains("..")
            && sub
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.' || b == b'-');
    }
    false
}

pub fn validate_github_url(raw: &str) -> Result<(), UpdateError> {
    let host = extract_https_host(raw)?;
    if !is_allowed_host(&host) {
        return Err(UpdateError::InvalidUrl(format!(
            "host is not an allowed GitHub host: {host}"
        )));
    }
    Ok(())
}

pub fn sanitize_release_page_url(raw: &str) -> String {
    if validate_github_url(raw).is_ok() && raw.starts_with("https://github.com/") {
        raw.to_string()
    } else {
        RELEASES_PAGE_URL.to_string()
    }
}

pub fn parse_sha256sums(content: &str) -> Result<HashMap<String, [u8; 32]>, UpdateError> {
    let mut map = HashMap::new();
    for (idx, raw_line) in content.lines().enumerate() {
        let line = raw_line.trim_end_matches('\r').trim();
        if line.is_empty() {
            continue;
        }
        let Some(ws_pos) = line.find(|c: char| c.is_ascii_whitespace()) else {
            return Err(UpdateError::InvalidRelease(format!(
                "malformed checksum line {}",
                idx + 1
            )));
        };
        let hash_hex = &line[..ws_pos];
        if hash_hex.len() != 64 || !hash_hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(UpdateError::InvalidRelease(format!(
                "invalid SHA-256 digest on line {}",
                idx + 1
            )));
        }
        let decoded = hex::decode(hash_hex).map_err(|_| {
            UpdateError::InvalidRelease(format!("invalid hex digest on line {}", idx + 1))
        })?;
        let digest: [u8; 32] = decoded
            .try_into()
            .map_err(|_| UpdateError::InvalidRelease("SHA-256 digest length mismatch".into()))?;
        let rest = line[ws_pos..].trim_start();
        let rest = rest.strip_prefix('*').unwrap_or(rest);
        let name = rest.strip_prefix("./").unwrap_or(rest);
        if name.is_empty() {
            return Err(UpdateError::InvalidRelease(format!(
                "missing filename on checksum line {}",
                idx + 1
            )));
        }
        map.insert(name.to_string(), digest);
    }
    Ok(map)
}

pub fn select_release_update(
    json: &str,
    kind: UpdateKind,
    os: &str,
    arch: &str,
    current_version: &str,
) -> Result<UpdateCheck, UpdateError> {
    let release: GitHubRelease = serde_json::from_str(json)
        .map_err(|e| UpdateError::InvalidRelease(format!("JSON parse error: {e}")))?;
    if release.draft || release.prerelease {
        return Err(UpdateError::InvalidRelease(
            "latest release is a draft or prerelease".into(),
        ));
    }
    let current = parse_semver(current_version)
        .ok_or_else(|| UpdateError::InvalidRelease(format!("invalid current version: {current_version}")))?;
    let latest = parse_semver(&release.tag_name)
        .ok_or_else(|| UpdateError::InvalidRelease(format!("invalid release tag: {}", release.tag_name)))?;

    if latest <= current {
        return Ok(UpdateCheck::UpToDate { current, latest });
    }

    let tag = if release.tag_name.starts_with('v') {
        release.tag_name.clone()
    } else {
        format!("v{}", release.tag_name.trim_start_matches('V'))
    };
    let candidates = asset_name_candidates_for(kind, os, arch, &tag);
    if candidates.is_empty() {
        return Err(UpdateError::UnsupportedPlatform);
    }
    let expected_sums = format!("SHA256SUMS-{tag}.txt");

    let asset = candidates
        .iter()
        .find_map(|name| release.assets.iter().find(|a| a.name == *name))
        .ok_or_else(|| UpdateError::MissingAsset(candidates[0].clone()))?;
    let sums = release
        .assets
        .iter()
        .find(|a| a.name == expected_sums)
        .ok_or_else(|| UpdateError::MissingAsset(expected_sums.clone()))?;

    validate_github_url(&asset.browser_download_url)?;
    validate_github_url(&sums.browser_download_url)?;

    let asset_api_url = asset.url.clone().filter(|u| validate_github_url(u).is_ok());
    let checksums_api_url = sums.url.clone().filter(|u| validate_github_url(u).is_ok());

    let release_url = release
        .html_url
        .as_deref()
        .map(sanitize_release_page_url)
        .unwrap_or_else(|| RELEASES_PAGE_URL.to_string());

    Ok(UpdateCheck::Available(UpdateInfo {
        version: latest,
        tag,
        release_url,
        notes: release.body.unwrap_or_default().trim().to_string(),
        asset_name: asset.name.clone(),
        asset_download_url: asset.browser_download_url.clone(),
        asset_api_url,
        asset_size: asset.size,
        checksums_download_url: sums.browser_download_url.clone(),
        checksums_api_url,
    }))
}

fn github_token() -> Option<String> {
    std::env::var("AERODROP_GITHUB_TOKEN")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn build_agent(for_download: bool) -> Agent {
    let tls_config = TlsConfig::builder()
        .provider(TlsProvider::Rustls)
        .root_certs(RootCerts::WebPki)
        .unversioned_rustls_crypto_provider(crate::tls::crypto_provider())
        .build();

    let mut builder = ureq::config::Config::builder()
        .https_only(true)
        .max_redirects(0)
        .http_status_as_error(false)
        .user_agent(format!("aerodrop/{}", env!("CARGO_PKG_VERSION")))
        .tls_config(tls_config)
        .timeout_connect(Some(Duration::from_secs(15)));

    if for_download {
        builder = builder.timeout_per_read(Some(Duration::from_secs(30)));
    } else {
        builder = builder.timeout_global(Some(Duration::from_secs(25)));
    }

    builder.build().into()
}

fn resolve_redirect(current_url: &str, location: &str) -> Result<String, UpdateError> {
    if location.starts_with("https://") {
        validate_github_url(location)?;
        return Ok(location.to_string());
    }
    if location.starts_with('/') {
        let host = extract_https_host(current_url)?;
        let resolved = format!("https://{host}{location}");
        validate_github_url(&resolved)?;
        return Ok(resolved);
    }
    Err(UpdateError::InvalidUrl(format!(
        "disallowed redirect location: {location}"
    )))
}

fn map_http_status(status: u16) -> UpdateError {
    let message = match status {
        401 => "GitHub authentication failed (401).".to_string(),
        403 | 429 => "GitHub API rate limit reached. Try again later.".to_string(),
        404 => "Release feed not found (404). If the repository is private, set AERODROP_GITHUB_TOKEN.".to_string(),
        _ => format!("GitHub returned HTTP {status}."),
    };
    UpdateError::HttpStatus { status, message }
}

fn get_following_validated_redirects(
    agent: &Agent,
    initial_url: &str,
    initial_accept: Option<&str>,
    token: Option<&str>,
) -> Result<ureq::http::Response<ureq::Body>, UpdateError> {
    validate_github_url(initial_url)?;
    let mut current_url = initial_url.to_string();
    let mut accept = initial_accept;
    let mut send_token = token;

    for hop in 0..=MAX_REDIRECTS {
        let host = extract_https_host(&current_url)?;
        let mut req = agent.get(&current_url);
        if let Some(a) = accept {
            req = req.header("Accept", a);
        }
        if hop == 0 && host == "api.github.com" {
            if let Some(tok) = send_token {
                req = req.header("Authorization", &format!("Bearer {tok}"));
            }
        }

        let resp = req
            .call()
            .map_err(|e| UpdateError::Network(e.to_string()))?;
        let status = resp.status().as_u16();
        if matches!(status, 301 | 302 | 303 | 307 | 308) {
            if hop == MAX_REDIRECTS {
                return Err(UpdateError::Network("too many redirects".into()));
            }
            let location = resp
                .headers()
                .get("location")
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| UpdateError::Network("redirect missing Location header".into()))?;
            current_url = resolve_redirect(&current_url, location)?;
            // Never forward Authorization or custom Accept across redirects.
            send_token = None;
            accept = None;
            continue;
        }
        if status != 200 {
            return Err(map_http_status(status));
        }
        return Ok(resp);
    }

    Err(UpdateError::Network("too many redirects".into()))
}

fn read_response_text_limited(
    resp: ureq::http::Response<ureq::Body>,
    max_bytes: u64,
) -> Result<String, UpdateError> {
    let mut reader = resp.into_body().into_with_config().limit(max_bytes + 1).reader();
    let mut buf = Vec::new();
    reader
        .read_to_end(&mut buf)
        .map_err(|e| UpdateError::Network(e.to_string()))?;
    if buf.len() as u64 > max_bytes {
        return Err(UpdateError::SizeLimitExceeded(max_bytes));
    }
    String::from_utf8(buf).map_err(|e| UpdateError::InvalidRelease(format!("invalid UTF-8: {e}")))
}

fn ct_eq_32(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    std::hint::black_box(diff) == 0
}

fn ensure_dir_writable(dir: &Path, release_url: &str) -> Result<(), UpdateError> {
    let probe = dir.join(format!(".aerodrop-write-probe-{}.tmp", std::process::id()));
    match OpenOptions::new().write(true).create_new(true).open(&probe) {
        Ok(f) => {
            drop(f);
            let _ = fs::remove_file(&probe);
            Ok(())
        }
        Err(e)
            if e.kind() == std::io::ErrorKind::PermissionDenied
                || e.raw_os_error() == Some(30) =>
        {
            Err(UpdateError::NotWritable {
                dir: dir.to_path_buf(),
                release_url: release_url.to_string(),
            })
        }
        Err(e) => Err(UpdateError::Io(e)),
    }
}

pub fn check_for_update(kind: UpdateKind, current_version: &str) -> Result<UpdateCheck, UpdateError> {
    if asset_name_for(kind, std::env::consts::OS, std::env::consts::ARCH, "v0.0.0").is_none() {
        return Err(UpdateError::UnsupportedPlatform);
    }
    let agent = build_agent(false);
    let token = github_token();
    let resp = get_following_validated_redirects(
        &agent,
        LATEST_RELEASE_API_URL,
        Some("application/vnd.github+json"),
        token.as_deref(),
    )?;
    let body = read_response_text_limited(resp, MAX_API_JSON_BYTES)?;
    select_release_update(
        &body,
        kind,
        std::env::consts::OS,
        std::env::consts::ARCH,
        current_version,
    )
}

pub fn download_and_verify_update<F>(
    info: &UpdateInfo,
    mut on_progress: F,
) -> Result<StagedUpdate, UpdateError>
where
    F: FnMut(u64, u64),
{
    let exe_path = std::env::current_exe()?;
    let parent = exe_path
        .parent()
        .ok_or_else(|| UpdateError::InvalidRelease("executable has no parent directory".into()))?;
    let exe_name = exe_path
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| UpdateError::InvalidRelease("executable has invalid filename".into()))?;

    ensure_dir_writable(parent, &info.release_url)?;

    let token = github_token();
    let meta_agent = build_agent(false);
    let (sums_url, sums_accept) = if token.is_some() {
        match info.checksums_api_url.as_deref() {
            Some(api) => (api, Some("application/octet-stream")),
            None => (info.checksums_download_url.as_str(), None),
        }
    } else {
        (info.checksums_download_url.as_str(), None)
    };
    let sums_resp =
        get_following_validated_redirects(&meta_agent, sums_url, sums_accept, token.as_deref())?;
    let sums_text = read_response_text_limited(sums_resp, MAX_CHECKSUMS_BYTES)?;
    let checksums = parse_sha256sums(&sums_text)?;
    let expected = *checksums
        .get(&info.asset_name)
        .ok_or_else(|| UpdateError::MissingChecksum(info.asset_name.clone()))?;

    let staged_path = parent.join(format!("{exe_name}.update-{}.tmp", std::process::id()));
    let _ = fs::remove_file(&staged_path);

    let dl_agent = build_agent(true);
    let (asset_url, asset_accept) = if token.is_some() {
        match info.asset_api_url.as_deref() {
            Some(api) => (api, Some("application/octet-stream")),
            None => (info.asset_download_url.as_str(), None),
        }
    } else {
        (info.asset_download_url.as_str(), None)
    };
    let resp =
        get_following_validated_redirects(&dl_agent, asset_url, asset_accept, token.as_deref())?;
    let total_bytes = resp
        .body()
        .content_length()
        .unwrap_or(info.asset_size);

    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&staged_path)?;

    let write_res = (|| -> Result<([u8; 32], u64), UpdateError> {
        let mut reader = resp
            .into_body()
            .into_with_config()
            .limit(MAX_BINARY_BYTES + 1)
            .reader();
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; 64 * 1024];
        let mut downloaded = 0u64;
        loop {
            let n = reader
                .read(&mut buf)
                .map_err(|e| UpdateError::Network(e.to_string()))?;
            if n == 0 {
                break;
            }
            downloaded += n as u64;
            if downloaded > MAX_BINARY_BYTES {
                return Err(UpdateError::SizeLimitExceeded(MAX_BINARY_BYTES));
            }
            file.write_all(&buf[..n])?;
            hasher.update(&buf[..n]);
            on_progress(downloaded, total_bytes);
        }
        file.sync_all()?;
        let actual: [u8; 32] = hasher.finalize().into();
        Ok((actual, downloaded))
    })();

    drop(file);

    let (actual, _downloaded) = match write_res {
        Ok(ok) => ok,
        Err(e) => {
            let _ = fs::remove_file(&staged_path);
            return Err(e);
        }
    };

    if !ct_eq_32(&expected, &actual) {
        let _ = fs::remove_file(&staged_path);
        return Err(UpdateError::ChecksumMismatch {
            expected: hex::encode(expected),
            actual: hex::encode(actual),
        });
    }

    Ok(StagedUpdate {
        version: info.version,
        exe_path,
        staged_path,
        sha256_hex: hex::encode(actual),
    })
}

fn apply_staged_binary_at(staged: &StagedUpdate, is_windows: bool) -> Result<InstalledUpdate, UpdateError> {
    let parent = staged
        .exe_path
        .parent()
        .ok_or_else(|| UpdateError::InvalidRelease("executable has no parent directory".into()))?;
    let exe_name = staged
        .exe_path
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| UpdateError::InvalidRelease("executable has invalid filename".into()))?;

    if is_windows {
        let default_backup = parent.join(format!("{exe_name}.old"));
        let backup_path = if default_backup.exists() {
            if fs::remove_file(&default_backup).is_ok() {
                default_backup
            } else {
                parent.join(format!("{exe_name}.old.{}", std::process::id()))
            }
        } else {
            default_backup
        };

        if let Err(e) = fs::rename(&staged.exe_path, &backup_path) {
            let _ = fs::remove_file(&staged.staged_path);
            return Err(UpdateError::Io(e));
        }
        if let Err(e) = fs::rename(&staged.staged_path, &staged.exe_path) {
            // Best-effort rollback so the user is never left without an executable.
            let _ = fs::rename(&backup_path, &staged.exe_path);
            let _ = fs::remove_file(&staged.staged_path);
            return Err(UpdateError::Io(e));
        }
        Ok(InstalledUpdate {
            version: staged.version,
            exe_path: staged.exe_path.clone(),
            backup_path: Some(backup_path),
            sha256_hex: staged.sha256_hex.clone(),
        })
    } else {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = fs::metadata(&staged.staged_path)?.permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&staged.staged_path, perms)?;
        }
        if let Err(e) = fs::rename(&staged.staged_path, &staged.exe_path) {
            let _ = fs::remove_file(&staged.staged_path);
            return Err(UpdateError::Io(e));
        }
        Ok(InstalledUpdate {
            version: staged.version,
            exe_path: staged.exe_path.clone(),
            backup_path: None,
            sha256_hex: staged.sha256_hex.clone(),
        })
    }
}

pub fn apply_staged_binary(staged: &StagedUpdate) -> Result<InstalledUpdate, UpdateError> {
    apply_staged_binary_at(staged, cfg!(windows))
}

pub fn spawn_relaunch(exe_path: &Path) -> Result<(), UpdateError> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    Command::new(exe_path).args(args).spawn()?;
    Ok(())
}

/// Removes leftover `.old`, `.update-*.tmp`, and write-probe files for `exe_path`.
/// Returns `true` if any matching leftover could not yet be removed.
fn cleanup_old_binary_for(exe_path: &Path) -> bool {
    let (Some(parent), Some(exe_name)) = (
        exe_path.parent(),
        exe_path.file_name().and_then(|s| s.to_str()),
    ) else {
        return false;
    };
    let old_exact = format!("{exe_name}.old");
    let old_prefix = format!("{exe_name}.old.");
    let tmp_prefix = format!("{exe_name}.update-");

    let Ok(rd) = fs::read_dir(parent) else {
        return false;
    };
    let mut remaining = false;
    for entry in rd.flatten() {
        let name = entry.file_name();
        let Some(name_s) = name.to_str() else {
            continue;
        };
        let is_match = name_s == old_exact
            || name_s.starts_with(&old_prefix)
            || (name_s.starts_with(&tmp_prefix) && name_s.ends_with(".tmp"))
            || (name_s.starts_with(".aerodrop-write-probe-") && name_s.ends_with(".tmp"));
        if is_match && fs::remove_file(entry.path()).is_err() {
            remaining = true;
        }
    }
    remaining
}

pub fn cleanup_old_binary() {
    if let Ok(exe_path) = std::env::current_exe() {
        let _ = cleanup_old_binary_for(&exe_path);
    }
}

pub fn cleanup_old_binary_async() {
    let Ok(exe_path) = std::env::current_exe() else {
        return;
    };
    if !cleanup_old_binary_for(&exe_path) {
        return;
    }
    std::thread::spawn(move || {
        for _ in 0..5 {
            std::thread::sleep(Duration::from_millis(500));
            if !cleanup_old_binary_for(&exe_path) {
                break;
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_parse_and_compare() {
        assert_eq!(
            parse_semver("0.4.4"),
            Some(SemVer {
                major: 0,
                minor: 4,
                patch: 4
            })
        );
        assert_eq!(
            parse_semver("  v1.2.10  "),
            Some(SemVer {
                major: 1,
                minor: 2,
                patch: 10
            })
        );
        assert_eq!(parse_semver("V0.5.0"), Some(SemVer { major: 0, minor: 5, patch: 0 }));
        assert!(parse_semver("0.5.0").unwrap() > parse_semver("0.4.9").unwrap());
        assert!(parse_semver("1.0.0").unwrap() > parse_semver("0.99.99").unwrap());
        assert_eq!(parse_semver("v0.5.0-beta.1"), None);
        assert_eq!(parse_semver("0.5.0+build1"), None);
        assert_eq!(parse_semver("0.5"), None);
        assert_eq!(parse_semver("0.5.0.1"), None);
        assert_eq!(parse_semver("vv0.5.0"), None);
        assert_eq!(parse_semver("a.b.c"), None);
    }

    #[test]
    fn asset_name_mapping() {
        assert_eq!(
            asset_name_for(UpdateKind::Desktop, "windows", "x86_64", "v0.7.0").as_deref(),
            Some("aerodrop-windows-portable-v0.7.0.exe")
        );
        assert_eq!(
            asset_name_for(UpdateKind::Desktop, "linux", "x86_64", "v0.5.0").as_deref(),
            Some("aerodrop-linux-v0.5.0")
        );
        assert_eq!(
            asset_name_for(UpdateKind::Bench, "windows", "x86_64", "v0.5.0").as_deref(),
            Some("aero-bench-windows-v0.5.0.exe")
        );
        assert_eq!(
            asset_name_for(UpdateKind::Bench, "linux", "x86_64", "v0.5.0").as_deref(),
            Some("aero-bench-linux-v0.5.0")
        );
        assert_eq!(asset_name_for(UpdateKind::Desktop, "macos", "aarch64", "v0.5.0"), None);
    }

    #[test]
    fn validate_github_url_rules() {
        assert!(validate_github_url("https://api.github.com/repos/jeremyaliparo/aerodrop/releases/latest").is_ok());
        assert!(validate_github_url("https://github.com/jeremyaliparo/aerodrop/releases/download/v0.5.0/a.exe").is_ok());
        assert!(validate_github_url("https://objects.githubusercontent.com/some/path").is_ok());
        assert!(validate_github_url("https://release-assets.githubusercontent.com/some/path").is_ok());
        assert!(validate_github_url("https://github.com:443/jeremyaliparo/aerodrop").is_ok());

        assert!(validate_github_url("http://github.com/jeremyaliparo/aerodrop").is_err());
        assert!(validate_github_url("https://evil.com/aerodrop").is_err());
        assert!(validate_github_url("https://github.com.evil.com/aerodrop").is_err());
        assert!(validate_github_url("https://user@github.com/aerodrop").is_err());
        assert!(validate_github_url("https://github.com:8443/aerodrop").is_err());
        assert!(validate_github_url("https://..githubusercontent.com/a").is_err());
        assert!(validate_github_url("https://github.com/a b").is_err());

        assert_eq!(
            sanitize_release_page_url("https://github.com/jeremyaliparo/aerodrop/releases/tag/v0.5.0"),
            "https://github.com/jeremyaliparo/aerodrop/releases/tag/v0.5.0"
        );
        assert_eq!(
            sanitize_release_page_url("https://evil.example/phish"),
            RELEASES_PAGE_URL
        );
    }

    #[test]
    fn parse_sha256sums_formats_and_errors() {
        let hex_a = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let hex_b = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";
        let text = format!("{hex_a}  aerodrop-windows-v0.5.0.exe\r\n\n{hex_b} *./aerodrop-linux-v0.5.0\n");
        let parsed = parse_sha256sums(&text).unwrap();
        assert_eq!(hex::encode(parsed["aerodrop-windows-v0.5.0.exe"]), hex_a);
        assert_eq!(hex::encode(parsed["aerodrop-linux-v0.5.0"]), hex_b);

        assert!(parse_sha256sums("not-a-valid-line").is_err());
        assert!(parse_sha256sums("1234  short.exe").is_err());
        assert!(parse_sha256sums(&format!("{}  ", hex_a)).is_err());
    }

    #[test]
    fn select_release_update_available_uptodate_and_skips_prerelease() {
        let portable_json = r#"{
            "tag_name": "v0.7.0",
            "html_url": "https://github.com/jeremyaliparo/aerodrop/releases/tag/v0.7.0",
            "body": "Nearby transfers",
            "draft": false,
            "prerelease": false,
            "assets": [
                {
                    "name": "aerodrop-windows-portable-v0.7.0.exe",
                    "browser_download_url": "https://github.com/jeremyaliparo/aerodrop/releases/download/v0.7.0/aerodrop-windows-portable-v0.7.0.exe",
                    "url": "https://api.github.com/repos/jeremyaliparo/aerodrop/releases/assets/201",
                    "size": 234567
                },
                {
                    "name": "aerodrop-windows-v0.7.0.exe",
                    "browser_download_url": "https://github.com/jeremyaliparo/aerodrop/releases/download/v0.7.0/aerodrop-windows-v0.7.0.exe",
                    "size": 234567
                },
                {
                    "name": "SHA256SUMS-v0.7.0.txt",
                    "browser_download_url": "https://github.com/jeremyaliparo/aerodrop/releases/download/v0.7.0/SHA256SUMS-v0.7.0.txt",
                    "url": "https://api.github.com/repos/jeremyaliparo/aerodrop/releases/assets/202",
                    "size": 462
                }
            ]
        }"#;
        match select_release_update(portable_json, UpdateKind::Desktop, "windows", "x86_64", "0.6.0").unwrap() {
            UpdateCheck::Available(info) => {
                assert_eq!(info.version.to_string(), "0.7.0");
                assert_eq!(info.asset_name, "aerodrop-windows-portable-v0.7.0.exe");
                assert_eq!(info.asset_size, 234567);
                assert_eq!(info.notes, "Nearby transfers");
            }
            other => panic!("expected Available, got {other:?}"),
        }

        let json = r#"{
            "tag_name": "v0.5.0",
            "html_url": "https://github.com/jeremyaliparo/aerodrop/releases/tag/v0.5.0",
            "body": "Faster updates",
            "draft": false,
            "prerelease": false,
            "assets": [
                {
                    "name": "aerodrop-windows-v0.5.0.exe",
                    "browser_download_url": "https://github.com/jeremyaliparo/aerodrop/releases/download/v0.5.0/aerodrop-windows-v0.5.0.exe",
                    "url": "https://api.github.com/repos/jeremyaliparo/aerodrop/releases/assets/101",
                    "size": 123456
                },
                {
                    "name": "SHA256SUMS-v0.5.0.txt",
                    "browser_download_url": "https://github.com/jeremyaliparo/aerodrop/releases/download/v0.5.0/SHA256SUMS-v0.5.0.txt",
                    "url": "https://api.github.com/repos/jeremyaliparo/aerodrop/releases/assets/102",
                    "size": 462
                }
            ]
        }"#;

        match select_release_update(json, UpdateKind::Desktop, "windows", "x86_64", "0.4.4").unwrap() {
            UpdateCheck::Available(info) => {
                assert_eq!(info.version.to_string(), "0.5.0");
                assert_eq!(info.asset_name, "aerodrop-windows-v0.5.0.exe");
                assert_eq!(info.asset_size, 123456);
                assert_eq!(info.notes, "Faster updates");
            }
            other => panic!("expected Available, got {other:?}"),
        }

        match select_release_update(json, UpdateKind::Desktop, "windows", "x86_64", "0.5.0").unwrap() {
            UpdateCheck::UpToDate { current, latest } => {
                assert_eq!(current.to_string(), "0.5.0");
                assert_eq!(latest.to_string(), "0.5.0");
            }
            other => panic!("expected UpToDate, got {other:?}"),
        }

        let prerelease_json = r#"{"tag_name":"v0.6.0","prerelease":true,"draft":false,"assets":[]}"#;
        assert!(select_release_update(prerelease_json, UpdateKind::Desktop, "windows", "x86_64", "0.4.4").is_err());

        let missing_sums = r#"{
            "tag_name": "v0.5.0",
            "draft": false,
            "prerelease": false,
            "assets": [
                {
                    "name": "aerodrop-windows-v0.5.0.exe",
                    "browser_download_url": "https://github.com/jeremyaliparo/aerodrop/releases/download/v0.5.0/aerodrop-windows-v0.5.0.exe",
                    "size": 100
                }
            ]
        }"#;
        assert!(matches!(
            select_release_update(missing_sums, UpdateKind::Desktop, "windows", "x86_64", "0.4.4"),
            Err(UpdateError::MissingAsset(_))
        ));
    }

    #[test]
    fn apply_staged_binary_and_cleanup_in_tempdir() {
        let td = tempfile::tempdir().unwrap();
        let exe = td.path().join("aerodrop.exe");
        let staged_path = td.path().join("aerodrop.exe.update-1.tmp");
        fs::write(&exe, b"old-binary").unwrap();
        fs::write(&staged_path, b"new-binary").unwrap();

        let staged = StagedUpdate {
            version: SemVer {
                major: 0,
                minor: 5,
                patch: 0,
            },
            exe_path: exe.clone(),
            staged_path: staged_path.clone(),
            sha256_hex: "00".repeat(32),
        };
        let installed = apply_staged_binary_at(&staged, true).unwrap();
        assert_eq!(fs::read(&exe).unwrap(), b"new-binary");
        assert!(installed.backup_path.is_some());
        assert_eq!(fs::read(installed.backup_path.unwrap()).unwrap(), b"old-binary");

        let probe = td.path().join(".aerodrop-write-probe-123.tmp");
        fs::write(&probe, b"").unwrap();
        let leftover_tmp = td.path().join("aerodrop.exe.update-99.tmp");
        fs::write(&leftover_tmp, b"").unwrap();

        assert!(!cleanup_old_binary_for(&exe));
        assert!(!td.path().join("aerodrop.exe.old").exists());
        assert!(!probe.exists());
        assert!(!leftover_tmp.exists());
        assert!(exe.exists());
    }
}
