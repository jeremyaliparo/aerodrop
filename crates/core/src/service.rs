use crate::identity::Identity;
use crate::io::{BlockSource, FileSource, LazyFileSource};
use crate::pairing::PairingQr;
use crate::paths::sanitize_rel_path;
use crate::protocol::{
    read_message_limited, write_message, BlockLayout, Entry, Message, MAX_OFFER_CONTROL,
    MAX_OFFER_ENTRIES, MAX_PRE_AUTH_CONTROL, MAX_TEXT_DROP_BYTES, PROTOCOL_V3, PROTOCOL_VERSION,
};
use crate::transfer::{
    connect_and_send, pair as pair_client, rand_bytes, receive_data_phase, HelloParams,
    PairedInfo, ProgressFn, SendOutcome, ServerStream, TransferControl, DEFAULT_BLOCK_SIZE,
    LAZY_OPEN_THRESHOLD,
};
use crate::trust::{TrustStore, TrustedDevice};
use anyhow::{Context, Result};
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::AsyncWriteExt as _;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot};
use tokio::task::AbortHandle;

const MDNS_TYPE: &str = "_aerodrop._tcp.local.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Incoming,
    Outgoing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OrganizeMode {
    #[default]
    Flat,
    ByDevice,
    ByDate,
}

/// Incoming visibility policy for unpaired devices discovered on the same LAN.
/// Unpaired senders always require explicit user acceptance regardless of mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReceiveMode {
    #[default]
    Everyone,
    EveryoneTenMin,
    PairedOnly,
}

impl ReceiveMode {
    pub fn next(self) -> Self {
        match self {
            Self::Everyone => Self::EveryoneTenMin,
            Self::EveryoneTenMin => Self::PairedOnly,
            Self::PairedOnly => Self::Everyone,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Everyone => "Everyone",
            Self::EveryoneTenMin => "10 min",
            Self::PairedOnly => "Paired only",
        }
    }

    /// Temporary 10-minute windows never silently re-open after a cold restart.
    pub fn persisted(self) -> Self {
        match self {
            Self::EveryoneTenMin => Self::PairedOnly,
            other => other,
        }
    }
}

/// Decision returned when responding to an incoming file or text offer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OfferDecision {
    pub accept: bool,
    pub trust_peer: bool,
    pub dest_override: Option<PathBuf>,
}

/// Deterministic symmetric 4-digit SAS verification code derived from two TLS fingerprints.
pub fn compute_verification_code(fp_a: &[u8; 32], fp_b: &[u8; 32]) -> String {
    let (lo, hi) = if fp_a <= fp_b {
        (fp_a, fp_b)
    } else {
        (fp_b, fp_a)
    };
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"aerodrop-sas-v1");
    hasher.update(lo);
    hasher.update(hi);
    let digest = hasher.finalize();
    let b = digest.as_bytes();
    let raw = u32::from_be_bytes([b[0], b[1], b[2], b[3]]);
    format!("{:04}", raw % 10_000)
}

#[derive(Debug, Clone)]
pub struct TrustedInfo {
    pub device_id: String,
    pub name: String,
    pub server_fp: [u8; 32],
    pub last_addr: Option<SocketAddr>,
    pub manual_addr: Option<SocketAddr>,
    pub added_at_secs: u64,
    pub auto_accept: bool,
    pub receive_dir: Option<PathBuf>,
    pub auto_copy_text: bool,
}

impl From<&TrustedDevice> for TrustedInfo {
    fn from(d: &TrustedDevice) -> Self {
        Self {
            device_id: d.device_id.clone(),
            name: d.name.clone(),
            server_fp: d.server_fp,
            last_addr: d.last_addr,
            manual_addr: d.manual_addr,
            added_at_secs: d.added_at_secs,
            auto_accept: d.auto_accept,
            receive_dir: d.receive_dir.clone(),
            auto_copy_text: d.auto_copy_text,
        }
    }
}

/// A local non-loopback network interface selectable for QR pairing / VPN advertising.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetInterfaceInfo {
    pub name: String,
    pub ip: IpAddr,
    pub is_vpn: bool,
}

#[derive(Debug, Clone)]
pub struct PeerInfo {
    pub device_id: String,
    pub name: String,
    pub addr: SocketAddr,
    pub addrs: Vec<SocketAddr>,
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
    PeersRefreshed,
    Trusted(Vec<TrustedInfo>),
    PairingQr(PairingQrInfo),
    Offer {
        transfer_id: u64,
        from_device_id: String,
        from_name: String,
        entries: Vec<Entry>,
        total_bytes: u64,
        is_paired: bool,
        verification_code: Option<String>,
    },
    TransferStarted {
        transfer_id: u64,
        direction: Direction,
        target: String,
        files: Vec<String>,
        total: u64,
        verification_code: Option<String>,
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
    Paired(TrustedInfo),
    ReceiveModeChanged {
        mode: ReceiveMode,
        expires_at_secs: Option<u64>,
    },
    DndChanged(bool),
    WebDropStarted(crate::webdrop::WebDropInfo),
    WebDropStopped {
        reason: String,
    },
    WebDropActivity {
        direction: Direction,
        name: String,
        bytes: u64,
        peer_ip: String,
    },
    Error(String),
}

/// Default TCP listening port used when a user supplies a bare IP address.
pub const DEFAULT_PORT: u16 = 47820;
/// Default limit for concurrent incoming transfers from distinct peers.
pub const DEFAULT_MAX_CONCURRENT_INCOMING: usize = 2;
/// Duration of the temporary "Everyone for 10 minutes" visibility window.
pub const DEFAULT_RECEIVE_MODE_TEN_MIN_SECS: u64 = 600;
const MAX_DEVICE_NAME_CHARS: usize = 48;
const MAX_EVENT_FILES: usize = 50;
const MAX_CONCURRENT_CONNS: usize = 128;
const DEVICE_NAME_FILE: &str = "device_name.txt";

fn ct_eq_32(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let mut diff = 0u8;
    for i in 0..32 {
        diff |= a[i] ^ b[i];
    }
    std::hint::black_box(diff) == 0
}

fn sanitize_peer_name(raw: &str) -> String {
    if let Ok(clean) = sanitize_device_name(raw) {
        return clean;
    }
    let filtered: String = raw
        .chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .chars()
        .take(MAX_DEVICE_NAME_CHARS)
        .collect();
    if filtered.is_empty() {
        "Device".to_string()
    } else {
        filtered
    }
}

struct ActiveTransferGuard {
    shared: Arc<Shared>,
    device_id: String,
}

impl Drop for ActiveTransferGuard {
    fn drop(&mut self) {
        self.shared
            .active_peers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.device_id);
    }
}

/// Parse a user-supplied manual peer address (`ip:port`, `[ipv6]:port`, or bare IP
/// which defaults to `DEFAULT_PORT`).
pub fn parse_manual_addr(raw: &str) -> Result<SocketAddr> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        anyhow::bail!("address is empty");
    }
    if let Ok(sa) = trimmed.parse::<SocketAddr>() {
        return Ok(sa);
    }
    let ip_str = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(trimmed);
    if let Ok(ip) = ip_str.parse::<IpAddr>() {
        return Ok(SocketAddr::new(ip, DEFAULT_PORT));
    }
    anyhow::bail!("invalid IP or IP:port address: {trimmed:?}")
}

fn is_vpn_iface(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    [
        "utun",
        "tun",
        "tap",
        "wg",
        "tailscale",
        "zt",
        "nordlynx",
        "proton",
        "mullvad",
    ]
    .iter()
    .any(|p| lower == *p || lower.starts_with(p) || lower.contains(p))
}

/// List selectable non-loopback network interfaces (LAN and VPN tunnels like Tailscale/WireGuard).
pub fn list_network_interfaces() -> Vec<NetInterfaceInfo> {
    let Ok(addrs) = if_addrs::get_if_addrs() else {
        return Vec::new();
    };
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for iface in addrs {
        let ip = iface.addr.ip();
        if ip.is_loopback() || ip.is_unspecified() {
            continue;
        }
        if let IpAddr::V6(v6) = ip {
            // Skip IPv6 link-local (fe80::/10) since it requires zone IDs.
            if (v6.segments()[0] & 0xffc0) == 0xfe80 {
                continue;
            }
        }
        if !seen.insert(ip) {
            continue;
        }
        out.push(NetInterfaceInfo {
            is_vpn: is_vpn_iface(&iface.name),
            name: iface.name,
            ip,
        });
    }
    out.sort_by(|a, b| {
        let a_v6 = a.ip.is_ipv6();
        let b_v6 = b.ip.is_ipv6();
        a_v6.cmp(&b_v6)
            .then_with(|| a.is_vpn.cmp(&b.is_vpn))
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.ip.to_string().cmp(&b.ip.to_string()))
    });
    out
}

/// Validate and normalize a user-chosen device display name.
pub fn sanitize_device_name(raw: &str) -> anyhow::Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        anyhow::bail!("device name cannot be empty");
    }
    if trimmed.chars().any(|c| c.is_control()) {
        anyhow::bail!("device name cannot contain control characters");
    }
    if trimmed.chars().count() > MAX_DEVICE_NAME_CHARS {
        anyhow::bail!("device name must be at most {MAX_DEVICE_NAME_CHARS} characters");
    }
    Ok(trimmed.to_string())
}

fn load_device_name(config_dir: &Path, fallback: &str) -> String {
    let p = config_dir.join(DEVICE_NAME_FILE);
    std::fs::read_to_string(p)
        .ok()
        .and_then(|s| sanitize_device_name(&s).ok())
        .unwrap_or_else(|| sanitize_device_name(fallback).unwrap_or_else(|_| "aerodrop".into()))
}

fn entry_file_names(entries: &[Entry]) -> Vec<String> {
    let mut files: Vec<String> = entries
        .iter()
        .filter(|e| !e.is_dir)
        .take(MAX_EVENT_FILES)
        .map(|e| {
            e.rel_path
                .rsplit('/')
                .next()
                .unwrap_or(&e.rel_path)
                .to_string()
        })
        .collect();
    if files.is_empty() {
        files = entries
            .iter()
            .take(MAX_EVENT_FILES)
            .map(|e| {
                e.rel_path
                    .rsplit('/')
                    .next()
                    .unwrap_or(&e.rel_path)
                    .to_string()
            })
            .collect();
    }
    files
}

pub fn sanitize_subfolder_name(name: &str) -> String {
    const RESERVED: &[&str] = &[
        "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
        "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
    ];
    let filtered: String = name
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*'))
        .collect();
    let mut trimmed = filtered.trim().trim_end_matches(['.', ' ']).to_string();
    if trimmed.chars().count() > 64 {
        trimmed = trimmed
            .chars()
            .take(64)
            .collect::<String>()
            .trim_end_matches(['.', ' '])
            .to_string();
    }
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        return "Device".to_string();
    }
    let base = trimmed
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end_matches(' ')
        .to_ascii_uppercase();
    if RESERVED.contains(&base.as_str()) {
        format!("_{trimmed}")
    } else {
        trimmed
    }
}

fn utc_ymd_today() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    // Howard Hinnant's civil_from_days algorithm (exact Gregorian UTC date, zero deps).
    let z = secs.div_euclid(86_400) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    let year = y + i64::from(m <= 2);
    format!("{year:04}-{m:02}-{d:02}")
}

pub fn organized_receive_dir(
    base: &Path,
    mode: OrganizeMode,
    peer_name: &str,
    date_ymd: &str,
) -> PathBuf {
    match mode {
        OrganizeMode::Flat => base.to_path_buf(),
        OrganizeMode::ByDevice => base.join(sanitize_subfolder_name(peer_name)),
        OrganizeMode::ByDate => base.join(sanitize_subfolder_name(date_ymd)),
    }
}

fn truncate_text_preview(text: &str, max_chars: usize) -> String {
    let single_line: String = text
        .chars()
        .map(|c| if c == '\r' || c == '\n' { ' ' } else { c })
        .take(max_chars + 1)
        .collect();
    if single_line.chars().count() > max_chars {
        let mut out: String = single_line.chars().take(max_chars).collect();
        out.push('…');
        out
    } else {
        single_line
    }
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
    pub organize_mode: OrganizeMode,
    pub receive_mode: ReceiveMode,
    pub resume_min_bytes: u64,
    pub max_concurrent_incoming: usize,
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
            organize_mode: OrganizeMode::Flat,
            receive_mode: ReceiveMode::Everyone,
            resume_min_bytes: crate::resume::DEFAULT_RESUME_MIN_BYTES,
            max_concurrent_incoming: DEFAULT_MAX_CONCURRENT_INCOMING,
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
    SendText {
        target: String,
        text: String,
    },
    RefreshPeers,
}

struct ReceiveModeState {
    mode: ReceiveMode,
    expires_at: Option<std::time::Instant>,
    expires_at_unix_secs: Option<u64>,
    timer_handle: Option<AbortHandle>,
}

struct Shared {
    config: ServiceConfig,
    device_name: Mutex<String>,
    downloads_dir: Mutex<PathBuf>,
    organize_mode: Mutex<OrganizeMode>,
    receive_mode: Mutex<ReceiveModeState>,
    advertise_ip_override: Mutex<Option<IpAddr>>,
    identity: Identity,
    device_id: String,
    store: Arc<TrustStore>,
    pair_token: Mutex<[u8; 32]>,
    addr: SocketAddr,
    events: mpsc::UnboundedSender<Event>,
    attach_map: Arc<Mutex<HashMap<[u8; 16], mpsc::Sender<ServerStream>>>>,
    offers: Mutex<HashMap<u64, oneshot::Sender<OfferDecision>>>,
    controls: Mutex<HashMap<u64, Arc<TransferControl>>>,
    active_peers: Mutex<std::collections::HashSet<String>>,
    next_transfer: AtomicU64,
    peers: Mutex<Vec<PeerInfo>>,
    dnd: AtomicBool,
    refreshing: AtomicBool,
    shutdown: AtomicBool,
    abort_handles: Mutex<Vec<AbortHandle>>,
    mdns: Mutex<Option<mdns_sd::ServiceDaemon>>,
    mdns_browse_handle: Mutex<Option<AbortHandle>>,
    rt: tokio::runtime::Handle,
    web_drop: Mutex<Option<crate::webdrop::WebDropServer>>,
}

fn is_virtual_iface(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    [
        "docker", "br-", "veth", "virbr", "vmnet", "vboxnet", "wsl", "hyper-v", "vethernet",
        "utun", "tun", "tap", "wg", "tailscale", "zt", "nordlynx", "rmnet", "ccmni", "pdp",
        "dummy", "loopback", "lo",
    ]
    .iter()
    .any(|p| lower == *p || lower.starts_with(p) || lower.contains(p))
}

fn is_lan_iface(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    [
        "wlan", "wi-fi", "wifi", "eth", "en", "wlp", "enp", "eno", "usb", "rndis",
    ]
    .iter()
    .any(|p| lower.starts_with(p) || lower.contains(p))
}

fn is_cgnat(ip: std::net::Ipv4Addr) -> bool {
    ip.octets()[0] == 100 && (ip.octets()[1] & 0xC0) == 64
}

fn is_link_local_v6(ip: std::net::Ipv6Addr) -> bool {
    (ip.segments()[0] & 0xffc0) == 0xfe80
}

fn pick_best_lan_ip(ifaces: &[(String, IpAddr)], default_route: Option<IpAddr>) -> Option<IpAddr> {
    ifaces
        .iter()
        .filter_map(|(name, ip)| {
            if ip.is_loopback() || ip.is_unspecified() {
                return None;
            }
            let virtual_if = is_virtual_iface(name);
            let lan_if = is_lan_iface(name);
            let matches_default = default_route == Some(*ip);
            let score = match ip {
                IpAddr::V4(v4) => {
                    if v4.is_link_local() {
                        return None;
                    }
                    if virtual_if {
                        100 + if matches_default { 50 } else { 0 }
                    } else if v4.is_private() {
                        let o = v4.octets();
                        1000 + if matches_default { 200 } else { 0 }
                            + if lan_if { 100 } else { 0 }
                            + if o[0] == 192 && o[1] == 168 || o[0] == 10 {
                                50
                            } else {
                                0
                            }
                    } else if is_cgnat(*v4) {
                        400 + if matches_default { 100 } else { 0 }
                    } else {
                        600 + if matches_default { 200 } else { 0 } + if lan_if { 100 } else { 0 }
                    }
                }
                IpAddr::V6(v6) => {
                    if is_link_local_v6(*v6) {
                        return None;
                    }
                    if virtual_if {
                        50
                    } else {
                        200 + if lan_if { 50 } else { 0 }
                    }
                }
            };
            Some((score, *ip))
        })
        .max_by_key(|(score, _)| *score)
        .map(|(_, ip)| ip)
}

fn udp_route_probe(target: &str) -> Option<IpAddr> {
    let sock = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect(target).ok()?;
    sock.local_addr()
        .ok()
        .map(|a| a.ip())
        .filter(|ip| !ip.is_loopback() && !ip.is_unspecified())
}

fn detect_lan_ip() -> Option<IpAddr> {
    let default_route = udp_route_probe("8.8.8.8:80");
    if let Ok(addrs) = if_addrs::get_if_addrs() {
        let pairs: Vec<(String, IpAddr)> = addrs
            .into_iter()
            .map(|iface| (iface.name, iface.addr.ip()))
            .collect();
        if let Some(ip) = pick_best_lan_ip(&pairs, default_route) {
            return Some(ip);
        }
    }
    default_route
        .or_else(|| udp_route_probe("192.168.1.1:80"))
        .or_else(|| udp_route_probe("10.0.0.1:80"))
}

impl Shared {
    fn emit(&self, ev: Event) {
        let _ = self.events.send(ev);
    }
    fn current_name(&self) -> String {
        self.device_name.lock().unwrap().clone()
    }
    fn emit_trusted(&self) {
        let list: Vec<TrustedInfo> = self.store.list().iter().map(TrustedInfo::from).collect();
        self.emit(Event::Trusted(list));
    }
    fn downloads_dir(&self) -> PathBuf {
        self.downloads_dir.lock().unwrap().clone()
    }
    fn resolve_receive_root(&self, peer_name: &str) -> PathBuf {
        let base = self.downloads_dir();
        let mode = *self.organize_mode.lock().unwrap();
        let date = utc_ymd_today();
        organized_receive_dir(&base, mode, peer_name, &date)
    }
    fn resolve_receive_root_for(
        &self,
        device_id: &str,
        peer_name: &str,
        dest_override: Option<&Path>,
    ) -> PathBuf {
        if let Some(p) = dest_override {
            return p.to_path_buf();
        }
        if let Some(custom) = self.store.find_by_id(device_id).and_then(|d| d.receive_dir) {
            let mode = *self.organize_mode.lock().unwrap();
            return if mode == OrganizeMode::ByDate {
                organized_receive_dir(&custom, OrganizeMode::ByDate, peer_name, &utc_ymd_today())
            } else {
                custom
            };
        }
        self.resolve_receive_root(peer_name)
    }
    fn advertise_ip(&self) -> IpAddr {
        if let Some(ip) = *self.advertise_ip_override.lock().unwrap() {
            return ip;
        }
        if !self.addr.ip().is_unspecified() {
            return self.addr.ip();
        }
        detect_lan_ip().unwrap_or_else(|| IpAddr::from([127, 0, 0, 1]))
    }
    fn peer_candidate_addrs(&self, dev: &TrustedDevice, live_peers: &[PeerInfo]) -> Vec<SocketAddr> {
        let mut candidates: Vec<SocketAddr> = Vec::new();
        if let Some(peer) = live_peers.iter().find(|p| p.device_id == dev.device_id) {
            for &a in &peer.addrs {
                if !candidates.contains(&a) {
                    candidates.push(a);
                }
            }
            if !candidates.contains(&peer.addr) {
                candidates.push(peer.addr);
            }
        }
        if let Some(manual) = dev.manual_addr {
            if !candidates.contains(&manual) {
                candidates.push(manual);
            }
        }
        if let Some(last) = dev.last_addr {
            if !candidates.contains(&last) {
                candidates.push(last);
            }
        }
        candidates
    }
    fn qr_info(&self) -> PairingQrInfo {
        let token = *self.pair_token.lock().unwrap();
        let ip = self.advertise_ip();
        let name = self.current_name();
        let qr = PairingQr {
            ip,
            port: self.addr.port(),
            fp: self.identity.fingerprint(),
            token,
            id: self.device_id.clone(),
            name: name.clone(),
        };
        PairingQrInfo {
            uri: qr.uri(),
            addr: SocketAddr::new(ip, self.addr.port()),
            fp: qr.fp,
            token,
            device_id: self.device_id.clone(),
            name,
        }
    }
    fn register_mdns_service(&self, daemon: &mdns_sd::ServiceDaemon) -> Result<()> {
        use mdns_sd::ServiceInfo;
        let advertise = self.advertise_ip();
        let instance = self.device_id[..8.min(self.device_id.len())].to_string();
        let hostname = format!("{instance}.local.");
        let name = self.current_name();
        let fp_hex = hex::encode(self.identity.fingerprint());
        let props: [(&str, &str); 4] = [
            ("id", &self.device_id),
            ("n", &name),
            ("fp", &fp_hex),
            ("ver", "4"),
        ];
        let info = ServiceInfo::new(
            MDNS_TYPE,
            &instance,
            &hostname,
            advertise,
            self.addr.port(),
            &props[..],
        )
        .context("mdns service info")?
        .enable_addr_auto();
        daemon.register(info).context("mdns register")?;
        Ok(())
    }
    fn rotate_pair_token(&self) {
        let mut guard = self.pair_token.lock().unwrap();
        let mut next: [u8; 32] = rand_bytes();
        if next == *guard {
            next = rand_bytes();
        }
        *guard = next;
    }
    fn current_receive_mode(&self) -> (ReceiveMode, Option<u64>) {
        let expired = {
            let mut state = self.receive_mode.lock().unwrap();
            if state.mode == ReceiveMode::EveryoneTenMin
                && state
                    .expires_at
                    .is_some_and(|deadline| std::time::Instant::now() >= deadline)
            {
                state.mode = ReceiveMode::PairedOnly;
                state.expires_at = None;
                state.expires_at_unix_secs = None;
                if let Some(h) = state.timer_handle.take() {
                    h.abort();
                }
                true
            } else {
                return (state.mode, state.expires_at_unix_secs);
            }
        };
        if expired {
            self.emit(Event::ReceiveModeChanged {
                mode: ReceiveMode::PairedOnly,
                expires_at_secs: None,
            });
        }
        (ReceiveMode::PairedOnly, None)
    }
    fn set_receive_mode_inner(self: &Arc<Self>, mode: ReceiveMode, ten_min_dur: Duration) {
        let expires_at_secs = {
            let mut state = self.receive_mode.lock().unwrap();
            if let Some(old) = state.timer_handle.take() {
                old.abort();
            }
            state.mode = mode;
            if mode == ReceiveMode::EveryoneTenMin {
                let deadline = std::time::Instant::now() + ten_min_dur;
                let now_unix = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs();
                let expires_unix = now_unix.saturating_add(ten_min_dur.as_secs().max(1));
                state.expires_at = Some(deadline);
                state.expires_at_unix_secs = Some(expires_unix);
                let sh = self.clone();
                let timer = self.rt.spawn(async move {
                    tokio::time::sleep(ten_min_dur).await;
                    let reverted = {
                        let mut st = sh.receive_mode.lock().unwrap();
                        if st.mode == ReceiveMode::EveryoneTenMin
                            && st.expires_at == Some(deadline)
                        {
                            st.mode = ReceiveMode::PairedOnly;
                            st.expires_at = None;
                            st.expires_at_unix_secs = None;
                            st.timer_handle = None;
                            true
                        } else {
                            false
                        }
                    };
                    if reverted {
                        sh.emit(Event::ReceiveModeChanged {
                            mode: ReceiveMode::PairedOnly,
                            expires_at_secs: None,
                        });
                    }
                });
                state.timer_handle = Some(timer.abort_handle());
                Some(expires_unix)
            } else {
                state.expires_at = None;
                state.expires_at_unix_secs = None;
                None
            }
        };
        self.emit(Event::ReceiveModeChanged {
            mode,
            expires_at_secs,
        });
    }
    fn mark_peer_trusted(&self, device_id: &str, name: &str) {
        let updated = {
            let mut peers = self.peers.lock().unwrap();
            let mut changed = false;
            for p in peers.iter_mut() {
                if p.device_id == device_id {
                    p.trusted = true;
                    p.name = name.to_string();
                    changed = true;
                }
            }
            if changed {
                Some(peers.clone())
            } else {
                None
            }
        };
        if let Some(snapshot) = updated {
            self.emit(Event::Peers(snapshot));
        }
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
    pub fn device_name(&self) -> String {
        self.shared.current_name()
    }
    pub fn set_device_name(&self, name: String) -> Result<String> {
        let clean = sanitize_device_name(&name)?;
        std::fs::create_dir_all(&self.shared.config.config_dir)?;
        std::fs::write(
            self.shared.config.config_dir.join(DEVICE_NAME_FILE),
            &clean,
        )?;
        *self.shared.device_name.lock().unwrap() = clean.clone();
        if let Some(daemon) = self.shared.mdns.lock().unwrap().as_ref() {
            let _ = self.shared.register_mdns_service(daemon);
        }
        self.shared.emit(Event::PairingQr(self.shared.qr_info()));
        Ok(clean)
    }
    pub fn cancel_transfer(&self, transfer_id: u64) -> bool {
        let mut handled = false;
        if let Some(tx) = self.shared.offers.lock().unwrap().remove(&transfer_id) {
            let _ = tx.send(OfferDecision {
                accept: false,
                trust_peer: false,
                dest_override: None,
            });
            handled = true;
        }
        let ctrl = self.shared.controls.lock().unwrap().get(&transfer_id).cloned();
        if let Some(c) = ctrl {
            c.cancel();
            handled = true;
        }
        handled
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
    pub fn receive_mode(&self) -> ReceiveMode {
        self.shared.current_receive_mode().0
    }
    pub fn receive_mode_expires_at(&self) -> Option<u64> {
        self.shared.current_receive_mode().1
    }
    pub fn set_receive_mode(&self, mode: ReceiveMode) {
        self.shared
            .set_receive_mode_inner(mode, Duration::from_secs(DEFAULT_RECEIVE_MODE_TEN_MIN_SECS));
    }
    #[cfg(test)]
    pub(crate) fn set_receive_mode_for_test(&self, mode: ReceiveMode, dur: Duration) {
        self.shared.set_receive_mode_inner(mode, dur);
    }
    #[cfg(test)]
    pub(crate) fn inject_peer_for_test(&self, peer: PeerInfo) {
        let snapshot = {
            let mut peers = self.shared.peers.lock().unwrap();
            peers.retain(|p| p.device_id != peer.device_id);
            peers.push(peer);
            peers.clone()
        };
        self.shared.emit(Event::Peers(snapshot));
    }
    pub fn is_dnd(&self) -> bool {
        self.shared.dnd.load(Ordering::Acquire)
    }
    pub fn set_dnd(&self, enabled: bool) {
        self.shared.dnd.store(enabled, Ordering::Release);
        self.shared.emit(Event::DndChanged(enabled));
    }
    pub fn respond_offer(&self, transfer_id: u64, accept: bool) {
        self.respond_offer_with_options(transfer_id, accept, false, None);
    }
    pub fn respond_offer_with_trust(&self, transfer_id: u64, accept: bool, trust_peer: bool) {
        self.respond_offer_with_options(transfer_id, accept, trust_peer, None);
    }
    pub fn respond_offer_with_options(
        &self,
        transfer_id: u64,
        accept: bool,
        trust_peer: bool,
        dest_override: Option<PathBuf>,
    ) {
        if let Some(tx) = self.shared.offers.lock().unwrap().remove(&transfer_id) {
            let _ = tx.send(OfferDecision {
                accept,
                trust_peer: accept && trust_peer,
                dest_override: if accept { dest_override } else { None },
            });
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
                    files: vec![item.rel_path.clone()],
                });
                return;
            }
        }
        let _ = self.cmd_tx.send(Command::SendItems {
            target: target_device_id,
            items,
        });
    }
    pub fn downloads_dir(&self) -> PathBuf {
        self.shared.downloads_dir()
    }
    pub fn set_downloads_dir(&self, dir: PathBuf) {
        if !self.shared.config.discard {
            let _ = std::fs::create_dir_all(&dir);
        }
        *self.shared.downloads_dir.lock().unwrap() = dir;
    }
    pub fn organize_mode(&self) -> OrganizeMode {
        *self.shared.organize_mode.lock().unwrap()
    }
    pub fn set_organize_mode(&self, mode: OrganizeMode) {
        *self.shared.organize_mode.lock().unwrap() = mode;
    }
    pub fn send_text(&self, target_device_id: String, text: String) {
        if text.trim().is_empty() || text.len() > MAX_TEXT_DROP_BYTES {
            let transfer_id = self.shared.next_transfer.fetch_add(1, Ordering::SeqCst);
            let msg = if text.trim().is_empty() {
                "text is empty".to_string()
            } else {
                format!("text exceeds maximum size of {MAX_TEXT_DROP_BYTES} bytes")
            };
            self.shared.emit(Event::TextSent {
                transfer_id,
                target: target_device_id,
                text,
                ok: false,
                message: msg,
            });
            return;
        }
        let _ = self.cmd_tx.send(Command::SendText {
            target: target_device_id,
            text,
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
    pub fn set_peer_receive_dir(&self, device_id: &str, dir: Option<PathBuf>) -> Result<()> {
        if self.shared.store.set_receive_dir(device_id, dir)? {
            self.shared.emit_trusted();
            Ok(())
        } else {
            Err(anyhow::anyhow!("unknown device"))
        }
    }
    pub fn set_peer_auto_copy_text(&self, device_id: &str, enabled: bool) -> Result<()> {
        if self.shared.store.set_auto_copy_text(device_id, enabled)? {
            self.shared.emit_trusted();
            Ok(())
        } else {
            Err(anyhow::anyhow!("unknown device"))
        }
    }
    /// Parse a `aerodrop://...` pairing URI and pair on the service's tokio runtime.
    pub fn pair_with_uri(&self, uri: &str) -> Result<()> {
        let parsed = PairingQr::parse(uri.trim())?;
        let info = PairingQrInfo {
            uri: parsed.uri(),
            addr: SocketAddr::new(parsed.ip, parsed.port),
            fp: parsed.fp,
            token: parsed.token,
            device_id: parsed.id,
            name: parsed.name,
        };
        let handle = self.clone();
        let events = self.shared.events.clone();
        self.shared.rt.spawn(async move {
            if let Err(e) = handle.pair_with(&info).await {
                let _ = events.send(Event::Error(format!("pairing failed: {e:#}")));
            }
        });
        Ok(())
    }
    /// Expand local file/directory paths into `SendItem` values so callers can
    /// combine disk paths with in-memory sources in a single `send_items` call.
    pub fn collect_send_items(paths: &[PathBuf]) -> Result<Vec<SendItem>> {
        let (entries, sources) = expand_paths(paths)?;
        let mut out = Vec::new();
        for (e, s) in entries.into_iter().zip(sources) {
            if !e.is_dir {
                if let Some(source) = s {
                    out.push(SendItem {
                        rel_path: e.rel_path,
                        size: e.size,
                        source,
                    });
                }
            }
        }
        Ok(out)
    }
    pub fn set_peer_manual_addr(
        &self,
        device_id: &str,
        manual_addr: Option<SocketAddr>,
    ) -> Result<()> {
        if self
            .shared
            .store
            .set_manual_addr(device_id, manual_addr)?
        {
            self.shared.emit_trusted();
            self.refresh_peers();
            Ok(())
        } else {
            Err(anyhow::anyhow!("unknown device"))
        }
    }
    pub fn set_advertise_ip(&self, ip: Option<IpAddr>) -> PairingQrInfo {
        *self.shared.advertise_ip_override.lock().unwrap() = ip;
        if self.shared.config.enable_mdns {
            if let Some(daemon) = self.shared.mdns.lock().unwrap().clone() {
                let _ = self.shared.register_mdns_service(&daemon);
            }
        }
        let info = self.shared.qr_info();
        self.shared.emit(Event::PairingQr(info.clone()));
        info
    }
    pub fn advertise_ip_override(&self) -> Option<IpAddr> {
        *self.shared.advertise_ip_override.lock().unwrap()
    }
    pub fn list_network_interfaces(&self) -> Vec<NetInterfaceInfo> {
        list_network_interfaces()
    }
    pub fn start_web_drop(
        &self,
        paths: Vec<PathBuf>,
        allow_upload: bool,
    ) -> Result<crate::webdrop::WebDropInfo> {
        let options = crate::webdrop::WebDropOptions {
            allow_upload,
            ..Default::default()
        };
        self.start_web_drop_with_options(paths, options)
    }
    pub fn start_web_drop_with_options(
        &self,
        paths: Vec<PathBuf>,
        options: crate::webdrop::WebDropOptions,
    ) -> Result<crate::webdrop::WebDropInfo> {
        let files = crate::webdrop::collect_web_drop_files(&paths);
        self.start_web_drop_files_with_options(files, options)
    }
    pub fn start_web_drop_files(
        &self,
        files: Vec<crate::webdrop::WebDropFile>,
        allow_upload: bool,
    ) -> Result<crate::webdrop::WebDropInfo> {
        let options = crate::webdrop::WebDropOptions {
            allow_upload,
            ..Default::default()
        };
        self.start_web_drop_files_with_options(files, options)
    }
    pub fn start_web_drop_files_with_options(
        &self,
        files: Vec<crate::webdrop::WebDropFile>,
        options: crate::webdrop::WebDropOptions,
    ) -> Result<crate::webdrop::WebDropInfo> {
        self.stop_web_drop();
        let cfg = crate::webdrop::WebDropConfig {
            bind: self.shared.config.bind,
            advertise_ip: self.shared.advertise_ip(),
            port: 0,
            device_name: self.shared.current_name(),
            files,
            allow_upload: options.allow_upload,
            allow_preview: options.allow_preview,
            one_time: options.one_time,
            pin: options.pin,
            downloads_dir: self.shared.resolve_receive_root("Web Guest"),
            receive_target: self.shared.config.receive_target.clone(),
            idle_timeout: options.idle_timeout,
        };
        let sh = self.shared.clone();
        let token_slot = Arc::new(Mutex::new(String::new()));
        let token_cb = token_slot.clone();
        let srv = crate::webdrop::WebDropServer::start_on(
            &self.shared.rt,
            cfg,
            Arc::new(move |ev| match ev {
                crate::webdrop::WebDropEvent::Downloaded {
                    file_name,
                    bytes,
                    peer_ip,
                } => sh.emit(Event::WebDropActivity {
                    direction: Direction::Outgoing,
                    name: file_name,
                    bytes,
                    peer_ip,
                }),
                crate::webdrop::WebDropEvent::Uploaded {
                    file_name,
                    bytes,
                    peer_ip,
                } => sh.emit(Event::WebDropActivity {
                    direction: Direction::Incoming,
                    name: file_name,
                    bytes,
                    peer_ip,
                }),
                crate::webdrop::WebDropEvent::TextUploaded { text, peer_ip } => {
                    let transfer_id = sh.next_transfer.fetch_add(1, Ordering::SeqCst);
                    sh.emit(Event::TextReceived {
                        transfer_id,
                        from_device_id: "web-guest".into(),
                        from_name: format!("Web Guest ({peer_ip})"),
                        text,
                    });
                }
                crate::webdrop::WebDropEvent::Burned => {
                    let my_tok = token_cb.lock().unwrap().clone();
                    let mut slot = sh.web_drop.lock().unwrap();
                    if slot.as_ref().is_some_and(|s| s.info().token == my_tok) {
                        slot.take();
                    }
                    drop(slot);
                    sh.emit(Event::WebDropStopped {
                        reason: "burned".into(),
                    });
                }
                crate::webdrop::WebDropEvent::Expired => {
                    let my_tok = token_cb.lock().unwrap().clone();
                    let mut slot = sh.web_drop.lock().unwrap();
                    if slot.as_ref().is_some_and(|s| s.info().token == my_tok) {
                        slot.take();
                    }
                    drop(slot);
                    sh.emit(Event::WebDropStopped {
                        reason: "expired".into(),
                    });
                }
                crate::webdrop::WebDropEvent::Stopped => {
                    sh.emit(Event::WebDropStopped {
                        reason: "stopped".into(),
                    });
                }
            }),
        )?;
        let info = srv.info();
        *token_slot.lock().unwrap() = info.token.clone();
        *self.shared.web_drop.lock().unwrap() = Some(srv);
        self.shared.emit(Event::WebDropStarted(info.clone()));
        Ok(info)
    }
    pub fn web_drop_push_text(&self, text: String) -> Result<()> {
        let guard = self.shared.web_drop.lock().unwrap();
        let Some(srv) = guard.as_ref() else {
            anyhow::bail!("Web Drop is not running");
        };
        srv.push_text(text)
    }
    pub fn stop_web_drop(&self) {
        if let Some(srv) = self.shared.web_drop.lock().unwrap().take() {
            srv.stop();
        }
    }
    pub fn web_drop_info(&self) -> Option<crate::webdrop::WebDropInfo> {
        self.shared
            .web_drop
            .lock()
            .unwrap()
            .as_ref()
            .map(|s| s.info())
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
    pub fn refresh_peers(&self) {
        let _ = self.cmd_tx.send(Command::RefreshPeers);
    }
    pub fn shutdown(&self) {
        self.shared.shutdown.store(true, Ordering::SeqCst);
        if let Some(h) = self
            .shared
            .receive_mode
            .lock()
            .unwrap()
            .timer_handle
            .take()
        {
            h.abort();
        }
        for (_, tx) in self.shared.offers.lock().unwrap().drain() {
            let _ = tx.send(OfferDecision {
                accept: false,
                trust_peer: false,
                dest_override: None,
            });
        }
        let controls: Vec<Arc<TransferControl>> = self
            .shared
            .controls
            .lock()
            .unwrap()
            .values()
            .cloned()
            .collect();
        for c in controls {
            c.cancel();
        }
        if let Some(h) = self.shared.mdns_browse_handle.lock().unwrap().take() {
            h.abort();
        }
        if let Some(srv) = self.shared.web_drop.lock().unwrap().take() {
            srv.stop();
        }
        // Stop the mDNS daemon thread so it doesn't outlive the service.
        if let Some(daemon) = self.shared.mdns.lock().unwrap().take() {
            let _ = daemon.shutdown();
        }
        for h in self.shared.abort_handles.lock().unwrap().drain(..) {
            h.abort();
        }
    }
    /// Shut down the service and wait briefly for active transfers to abort and
    /// delete partial files before process exit.
    pub fn shutdown_and_wait(&self, timeout: Duration) {
        self.shutdown();
        let deadline = std::time::Instant::now() + timeout;
        while std::time::Instant::now() < deadline {
            if self.shared.controls.lock().unwrap().is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }
    /// Pair this device with a server described by its QR info; stores the result.
    pub async fn pair_with(&self, qr: &PairingQrInfo) -> Result<TrustedInfo> {
        let hello = HelloParams {
            name: self.shared.current_name(),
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
        let initial_dl = config
            .downloads_dir
            .clone()
            .unwrap_or_else(|| config.config_dir.join("downloads"));
        let initial_organize = config.organize_mode;
        let initial_receive_mode = config.receive_mode;
        if !config.discard {
            std::fs::create_dir_all(&initial_dl)?;
            if config.receive_target.is_none() {
                crate::resume::prune_resume_dir(&initial_dl, crate::resume::RESUME_TTL_SECS);
            }
        }
        let initial_name = load_device_name(&config.config_dir, &config.name);
        let initial_advertise_ip = config.advertise_ip;
        let shared = Arc::new(Shared {
            config,
            device_name: Mutex::new(initial_name),
            downloads_dir: Mutex::new(initial_dl),
            organize_mode: Mutex::new(initial_organize),
            receive_mode: Mutex::new(ReceiveModeState {
                mode: if initial_receive_mode == ReceiveMode::EveryoneTenMin {
                    ReceiveMode::PairedOnly
                } else {
                    initial_receive_mode
                },
                expires_at: None,
                expires_at_unix_secs: None,
                timer_handle: None,
            }),
            advertise_ip_override: Mutex::new(initial_advertise_ip),
            identity,
            device_id,
            store,
            pair_token: Mutex::new(rand_bytes()),
            addr,
            events,
            attach_map: Arc::new(Mutex::new(HashMap::new())),
            offers: Mutex::new(HashMap::new()),
            controls: Mutex::new(HashMap::new()),
            active_peers: Mutex::new(std::collections::HashSet::new()),
            next_transfer: AtomicU64::new(1),
            peers: Mutex::new(Vec::new()),
            dnd: AtomicBool::new(false),
            refreshing: AtomicBool::new(false),
            shutdown: AtomicBool::new(false),
            abort_handles: Mutex::new(Vec::new()),
            mdns: Mutex::new(None),
            mdns_browse_handle: Mutex::new(None),
            rt: tokio::runtime::Handle::current(),
            web_drop: Mutex::new(None),
        });
        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<Command>();
        let handle = ServiceHandle {
            shared: shared.clone(),
            cmd_tx,
        };
        if initial_receive_mode == ReceiveMode::EveryoneTenMin {
            shared.set_receive_mode_inner(
                ReceiveMode::EveryoneTenMin,
                Duration::from_secs(DEFAULT_RECEIVE_MODE_TEN_MIN_SECS),
            );
        }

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
                        Command::SendText { target, text } => {
                            let sh = shared.clone();
                            tokio::spawn(async move {
                                outbound_text(sh, target, text).await;
                            });
                        }
                        Command::RefreshPeers => {
                            let sh = shared.clone();
                            tokio::spawn(async move {
                                refresh_peers_task(sh).await;
                            });
                        }
                    }
                }
            })
            .abort_handle(),
        );

        if shared.config.enable_mdns {
            match mdns_task(shared.clone()) {
                Ok((browse_handle, daemon)) => {
                    *shared.mdns_browse_handle.lock().unwrap() = Some(browse_handle);
                    *shared.mdns.lock().unwrap() = Some(daemon);
                }
                Err(e) => shared.emit(Event::Error(format!("mdns unavailable: {e:#}"))),
            }
        }
        Ok(handle)
    }
}

async fn accept_loop(listener: TcpListener, shared: Arc<Shared>, cfg: Arc<rustls::ServerConfig>) {
    let acceptor = tokio_rustls::TlsAcceptor::from(cfg);
    let conn_sem = Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_CONNS));
    while !shared.shutdown.load(Ordering::SeqCst) {
        match listener.accept().await {
            Ok((tcp, _)) => {
                let Ok(permit) = conn_sem.clone().try_acquire_owned() else {
                    drop(tcp);
                    continue;
                };
                crate::transfer::tune_tcp(&tcp);
                let sh = shared.clone();
                let acc = acceptor.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    handle_conn(tcp, acc, sh).await;
                });
            }
            Err(_) => {
                if shared.shutdown.load(Ordering::SeqCst) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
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
    let first = match tokio::time::timeout(
        Duration::from_secs(5),
        read_message_limited(&mut stream, MAX_PRE_AUTH_CONTROL),
    )
    .await
    {
        Ok(Ok(m)) => m,
        _ => return,
    };
    match first {
        Message::Attach { token } => {
            let tx = shared.attach_map.lock().unwrap().get(&token).cloned();
            if let Some(tx) = tx {
                let _ = tx.try_send(stream);
            }
            // unknown token or full attach queue: drop stream (close)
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
    if version != PROTOCOL_V3 && version != PROTOCOL_VERSION {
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
    let negotiated_ver = version.min(PROTOCOL_VERSION);
    let peer_ip = peer.map(|a| a.ip());
    // Pairing path.
    let is_pair_token =
        matches!(auth, Some(a) if ct_eq_32(&a, &shared.pair_token.lock().unwrap()));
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
        if device_id != hex::encode(server_fp) {
            let _ = write_message(
                &mut stream,
                &Message::Done {
                    ok: false,
                    message: Some("unauthorized".into()),
                },
            )
            .await;
            return;
        }
        // Check + rotate under one lock so a second concurrent Hello with the
        // same token cannot also pair.
        let new_auth = {
            let mut guard = shared.pair_token.lock().unwrap();
            if !matches!(auth, Some(a) if ct_eq_32(&a, &guard)) {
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
        let clean_name = sanitize_peer_name(&name);
        let device =
            TrustedDevice::new(device_id.clone(), clean_name, server_fp, new_auth, last);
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
                name: shared.current_name(),
                auth: new_auth,
            },
        )
        .await;
        shared.emit_trusted();
        shared.emit(Event::PairingQr(shared.qr_info()));
        shared.emit(Event::Paired(info));
        return;
    }
    // Established paired path or zero-pairing nearby path.
    let (from_name, from_id, auto_accept, is_paired, peer_fp, peer_last_addr, verification_code) =
        match auth {
            Some(a) => {
                let Some(mut dev) = shared.store.find_by_auth(&a) else {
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
                if device_id != dev.device_id {
                    let _ = write_message(
                        &mut stream,
                        &Message::Done {
                            ok: false,
                            message: Some("unauthorized".into()),
                        },
                    )
                    .await;
                    return;
                }
                let new_name = sanitize_device_name(&name).ok();
                let new_addr = if listen_port > 0 {
                    peer_ip.map(|ip| SocketAddr::new(ip, listen_port))
                } else {
                    None
                };
                if let Some(clean_peer_name) = &new_name {
                    dev.name = clean_peer_name.clone();
                }
                match shared
                    .store
                    .update_peer_metadata(&dev.device_id, new_name, new_addr)
                {
                    Ok(true) => shared.emit_trusted(),
                    Ok(false) => {}
                    Err(e) => shared.emit(Event::Error(format!("trusted store failed: {e:#}"))),
                }
                (
                    dev.name,
                    dev.device_id,
                    dev.auto_accept,
                    true,
                    Some(dev.server_fp),
                    new_addr,
                    None,
                )
            }
            None => {
                let (mode, _) = shared.current_receive_mode();
                if mode == ReceiveMode::PairedOnly {
                    let _ = write_message(
                        &mut stream,
                        &Message::Done {
                            ok: false,
                            message: Some("paired_only".into()),
                        },
                    )
                    .await;
                    return;
                }
                let Some(sender_fp) = server_fp else {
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
                if device_id != hex::encode(sender_fp) {
                    let _ = write_message(
                        &mut stream,
                        &Message::Done {
                            ok: false,
                            message: Some("unauthorized".into()),
                        },
                    )
                    .await;
                    return;
                }
                // Anti-spoofing: reject if a trusted device with this ID has a different key.
                if let Some(existing) = shared.store.find_by_id(&device_id) {
                    if existing.server_fp != sender_fp {
                        let _ = write_message(
                            &mut stream,
                            &Message::Done {
                                ok: false,
                                message: Some("unauthorized".into()),
                            },
                        )
                        .await;
                        return;
                    }
                }
                let clean_name = sanitize_peer_name(&name);
                let code = compute_verification_code(&shared.identity.fingerprint(), &sender_fp);
                let last_addr = if listen_port > 0 {
                    peer_ip.map(|ip| SocketAddr::new(ip, listen_port))
                } else {
                    None
                };
                // Never auto-accept unpaired senders.
                (
                    clean_name,
                    device_id,
                    false,
                    false,
                    Some(sender_fp),
                    last_addr,
                    Some(code),
                )
            }
        };
    // Do Not Disturb gate rejects incoming offers before prompting or opening sockets.
    if shared.dnd.load(Ordering::Acquire) {
        let _ = write_message(
            &mut stream,
            &Message::Done {
                ok: false,
                message: Some("dnd".into()),
            },
        )
        .await;
        return;
    }
    // Busy gate (keyed on verified device_id and released by RAII guard).
    // Allows up to `max_concurrent_incoming` distinct peers simultaneously while
    // rejecting duplicate concurrent sends from the same peer.
    let max_inc = shared.config.max_concurrent_incoming.max(1);
    let is_busy = {
        let mut active = shared.active_peers.lock().unwrap();
        if active.contains(&from_id) || active.len() >= max_inc {
            true
        } else {
            active.insert(from_id.clone());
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
    let _active_guard = ActiveTransferGuard {
        shared: shared.clone(),
        device_id: from_id.clone(),
    };
    session(
        stream,
        shared.clone(),
        from_name,
        from_id,
        auto_accept,
        negotiated_ver,
        is_paired,
        peer_fp,
        peer_last_addr,
        verification_code,
    )
    .await;
}

#[allow(clippy::too_many_arguments)]
async fn maybe_trust_on_accept<S>(
    stream: &mut S,
    shared: &Arc<Shared>,
    is_paired: bool,
    trust_peer: bool,
    from_id: &str,
    from_name: &str,
    peer_fp: Option<[u8; 32]>,
    peer_last_addr: Option<SocketAddr>,
) where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send,
{
    if is_paired || !trust_peer {
        return;
    }
    let Some(fp) = peer_fp else {
        return;
    };
    if from_id != hex::encode(fp) {
        return;
    }
    let new_auth: [u8; 32] = rand_bytes();
    let clean_name = sanitize_peer_name(from_name);
    let device = TrustedDevice::new(
        from_id.to_string(),
        clean_name.clone(),
        fp,
        new_auth,
        peer_last_addr,
    );
    if let Err(e) = shared.store.upsert(device.clone()) {
        shared.emit(Event::Error(format!("pairing store failed: {e:#}")));
        return;
    }
    let info = TrustedInfo::from(&device);
    let _ = write_message(
        stream,
        &Message::Paired {
            device_id: shared.device_id.clone(),
            name: shared.current_name(),
            auth: new_auth,
        },
    )
    .await;
    shared.emit_trusted();
    shared.mark_peer_trusted(from_id, &clean_name);
    shared.emit(Event::Paired(info));
}

#[allow(clippy::too_many_arguments)]
async fn session<S>(
    mut stream: S,
    shared: Arc<Shared>,
    from_name: String,
    from_id: String,
    auto_accept: bool,
    negotiated_ver: u16,
    is_paired: bool,
    peer_fp: Option<[u8; 32]>,
    peer_last_addr: Option<SocketAddr>,
    verification_code: Option<String>,
) where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let effective_auto_accept = is_paired && auto_accept;
    let (entries, block_size) = match tokio::time::timeout(
        Duration::from_secs(30),
        read_message_limited(&mut stream, MAX_OFFER_CONTROL),
    )
    .await
    {
        Ok(Ok(Message::Offer {
            entries,
            block_size,
        })) => (entries, block_size),
        Ok(Ok(Message::TextDrop { text })) => {
            handle_text_drop(
                &mut stream,
                shared,
                from_name,
                from_id,
                effective_auto_accept,
                is_paired,
                peer_fp,
                peer_last_addr,
                verification_code,
                text,
            )
            .await;
            return;
        }
        _ => return,
    };
    if entries.len() > MAX_OFFER_ENTRIES {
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
    let total_bytes = match entries
        .iter()
        .filter(|e| !e.is_dir)
        .try_fold(0u64, |acc, e| acc.checked_add(e.size))
    {
        Some(total) if BlockLayout::new(entries.clone(), block_size).is_ok() => total,
        _ => {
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
    };
    let transfer_id = shared.next_transfer.fetch_add(1, Ordering::SeqCst);
    let decision = if effective_auto_accept {
        OfferDecision {
            accept: true,
            trust_peer: false,
            dest_override: None,
        }
    } else {
        let (tx, rx) = oneshot::channel::<OfferDecision>();
        shared.offers.lock().unwrap().insert(transfer_id, tx);
        shared.emit(Event::Offer {
            transfer_id,
            from_device_id: from_id.clone(),
            from_name: from_name.clone(),
            entries: entries.clone(),
            total_bytes,
            is_paired,
            verification_code,
        });
        let decision = tokio::time::timeout(Duration::from_secs(60), rx)
            .await
            .ok()
            .and_then(|r| r.ok())
            .unwrap_or(OfferDecision {
                accept: false,
                trust_peer: false,
                dest_override: None,
            });
        // Drop the pending entry on timeout (respond_offer removes it on response).
        shared.offers.lock().unwrap().remove(&transfer_id);
        decision
    };
    if !decision.accept {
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
    maybe_trust_on_accept(
        &mut stream,
        &shared,
        is_paired,
        decision.trust_peer,
        &from_id,
        &from_name,
        peer_fp,
        peer_last_addr,
    )
    .await;
    let files = entry_file_names(&entries);
    let token: [u8; 16] = rand_bytes();
    let (attach_tx, attach_rx) =
        mpsc::channel::<ServerStream>(crate::transfer::MAX_ATTACH_STREAMS);
    shared.attach_map.lock().unwrap().insert(token, attach_tx);
    let ctrl = Arc::new(TransferControl::new());
    shared.controls.lock().unwrap().insert(transfer_id, ctrl.clone());
    shared.emit(Event::TransferStarted {
        transfer_id,
        direction: Direction::Incoming,
        target: from_name.clone(),
        files: files.clone(),
        total: total_bytes,
        verification_code: None,
    });
    let progress = make_progress_coalescer(
        shared.clone(),
        transfer_id,
        Direction::Incoming,
        from_name.clone(),
        total_bytes,
    );
    let resume_key = crate::resume::compute_transfer_key(&from_id, block_size, &entries);
    let result = receive_data_phase(
        stream,
        &entries,
        &sanitized,
        block_size,
        token,
        attach_rx,
        crate::transfer::DataPhaseOpts {
            dest_root: shared.resolve_receive_root_for(
                &from_id,
                &from_name,
                decision.dest_override.as_deref(),
            ),
            discard: shared.config.discard,
            progress: Some(progress),
            on_accepted: shared.config.on_accepted.clone(),
            target: shared.config.receive_target.clone(),
            protocol_version: negotiated_ver,
            control: Some(ctrl),
            resume_key: Some(resume_key),
            resume_min_bytes: shared.config.resume_min_bytes,
            file_id_base: transfer_id.saturating_sub(1) << 32,
        },
    )
    .await;
    shared.controls.lock().unwrap().remove(&transfer_id);
    shared.attach_map.lock().unwrap().remove(&token);
    match result {
        Ok(_) => shared.emit(Event::Finished {
            transfer_id,
            direction: Direction::Incoming,
            target: from_name,
            ok: true,
            message: String::new(),
            files,
        }),
        Err(e) => shared.emit(Event::Finished {
            transfer_id,
            direction: Direction::Incoming,
            target: from_name,
            ok: false,
            message: format!("{e:#}"),
            files,
        }),
    }
}

struct ResolvedTarget {
    label: String,
    server_fp: [u8; 32],
    auth: Option<[u8; 32]>,
    candidates: Vec<SocketAddr>,
    is_paired: bool,
}

fn resolve_outbound_target(shared: &Shared, target_id: &str) -> Option<ResolvedTarget> {
    let live_peers = shared.peers.lock().unwrap().clone();
    if let Some(trusted) = shared.store.find_by_id(target_id) {
        let candidates = shared.peer_candidate_addrs(&trusted, &live_peers);
        return Some(ResolvedTarget {
            label: trusted.name,
            server_fp: trusted.server_fp,
            auth: Some(trusted.auth),
            candidates,
            is_paired: true,
        });
    }
    let peer = live_peers.into_iter().find(|p| p.device_id == target_id)?;
    let fp = peer.server_fp?;
    if hex::encode(fp) != peer.device_id {
        return None;
    }
    let candidates = if !peer.addrs.is_empty() {
        peer.addrs
    } else {
        vec![peer.addr]
    };
    Some(ResolvedTarget {
        label: peer.name,
        server_fp: fp,
        auth: None,
        candidates,
        is_paired: false,
    })
}

fn friendly_outbound_error(err_msg: &str, is_paired: bool) -> String {
    if err_msg.contains("dnd") {
        "Peer has Do Not Disturb enabled".to_string()
    } else if err_msg.contains("paired_only") {
        "Peer only accepts paired devices (switch visibility or pair via QR)".to_string()
    } else if !is_paired && err_msg.contains("unauthorized") {
        "Peer requires pairing or an aerodrop update".to_string()
    } else {
        err_msg.to_string()
    }
}

fn save_trust_on_accept_sender(
    shared: &Shared,
    pinned_fp: [u8; 32],
    addr: SocketAddr,
    paired: PairedInfo,
) {
    if paired.device_id != hex::encode(pinned_fp) {
        return;
    }
    let clean_name = sanitize_peer_name(&paired.name);
    let device = TrustedDevice::new(
        paired.device_id.clone(),
        clean_name.clone(),
        pinned_fp,
        paired.auth,
        Some(addr),
    );
    if let Err(e) = shared.store.upsert(device.clone()) {
        shared.emit(Event::Error(format!("pairing store failed: {e:#}")));
        return;
    }
    let info = TrustedInfo::from(&device);
    shared.emit_trusted();
    shared.mark_peer_trusted(&paired.device_id, &clean_name);
    shared.emit(Event::Paired(info));
}

#[allow(clippy::too_many_arguments)]
async fn handle_text_drop<S>(
    stream: &mut S,
    shared: Arc<Shared>,
    from_name: String,
    from_id: String,
    auto_accept: bool,
    is_paired: bool,
    peer_fp: Option<[u8; 32]>,
    peer_last_addr: Option<SocketAddr>,
    verification_code: Option<String>,
    text: String,
) where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send,
{
    if text.trim().is_empty() || text.len() > MAX_TEXT_DROP_BYTES {
        let _ = write_message(
            stream,
            &Message::Done {
                ok: false,
                message: Some("invalid text".into()),
            },
        )
        .await;
        return;
    }
    let transfer_id = shared.next_transfer.fetch_add(1, Ordering::SeqCst);
    let decision = if is_paired && auto_accept {
        OfferDecision {
            accept: true,
            trust_peer: false,
            dest_override: None,
        }
    } else {
        let (tx, rx) = oneshot::channel::<OfferDecision>();
        shared.offers.lock().unwrap().insert(transfer_id, tx);
        shared.emit(Event::TextOffer {
            transfer_id,
            from_device_id: from_id.clone(),
            from_name: from_name.clone(),
            preview: truncate_text_preview(&text, 240),
            byte_len: text.len() as u64,
            is_paired,
            verification_code,
        });
        let decision = tokio::time::timeout(Duration::from_secs(60), rx)
            .await
            .ok()
            .and_then(|r| r.ok())
            .unwrap_or(OfferDecision {
                accept: false,
                trust_peer: false,
                dest_override: None,
            });
        shared.offers.lock().unwrap().remove(&transfer_id);
        decision
    };
    if decision.accept {
        maybe_trust_on_accept(
            stream,
            &shared,
            is_paired,
            decision.trust_peer,
            &from_id,
            &from_name,
            peer_fp,
            peer_last_addr,
        )
        .await;
        let _ = write_message(
            stream,
            &Message::Done {
                ok: true,
                message: None,
            },
        )
        .await;
        shared.emit(Event::TextReceived {
            transfer_id,
            from_device_id: from_id,
            from_name,
            text,
        });
    } else {
        let _ = write_message(
            stream,
            &Message::Done {
                ok: false,
                message: Some("declined".into()),
            },
        )
        .await;
    }
}

async fn outbound_text(shared: Arc<Shared>, target_id: String, text: String) {
    let transfer_id = shared.next_transfer.fetch_add(1, Ordering::SeqCst);
    let resolved = resolve_outbound_target(&shared, &target_id);
    let target_label = resolved
        .as_ref()
        .map(|t| t.label.clone())
        .unwrap_or_else(|| target_id.clone());
    let finish = |ok: bool, message: String| Event::TextSent {
        transfer_id,
        target: target_label.clone(),
        text: text.clone(),
        ok,
        message,
    };
    let Some(target) = resolved else {
        shared.emit(finish(false, "unknown target".into()));
        return;
    };
    let Some(addr) = select_fastest_addr(&target.candidates).await else {
        shared.emit(finish(false, "target address unknown".into()));
        return;
    };
    let hello = HelloParams {
        name: shared.current_name(),
        device_id: shared.device_id.clone(),
        auth: target.auth,
        server_fp: Some(shared.identity.fingerprint()),
        listen_port: shared.addr.port(),
    };
    let mut control = match crate::transfer::tls_client(addr, target.server_fp).await {
        Ok(s) => s,
        Err(e) => {
            shared.emit(finish(false, format!("{e:#}")));
            return;
        }
    };
    if let Err(e) = tokio::time::timeout(
        Duration::from_secs(15),
        write_message(&mut control, &hello.message(target.auth)),
    )
    .await
    .map_err(|_| anyhow::anyhow!("hello timed out"))
    .and_then(|r| r)
    {
        shared.emit(finish(false, format!("{e:#}")));
        return;
    }
    if let Err(e) = tokio::time::timeout(
        Duration::from_secs(15),
        write_message(&mut control, &Message::TextDrop { text: text.clone() }),
    )
    .await
    .map_err(|_| anyhow::anyhow!("send text timed out"))
    .and_then(|r| r)
    {
        shared.emit(finish(false, format!("{e:#}")));
        return;
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(70);
    let mut paired_seen = false;
    loop {
        match tokio::time::timeout_at(
            deadline,
            read_message_limited(&mut control, crate::protocol::MAX_SMALL_CONTROL),
        )
        .await
        {
            Ok(Ok(Message::Paired {
                device_id,
                name,
                auth,
            })) if !target.is_paired && !paired_seen => {
                paired_seen = true;
                save_trust_on_accept_sender(
                    &shared,
                    target.server_fp,
                    addr,
                    PairedInfo {
                        device_id,
                        name,
                        auth,
                    },
                );
            }
            Ok(Ok(Message::Done { ok, message })) => {
                let msg = if ok {
                    message.unwrap_or_default()
                } else {
                    friendly_outbound_error(&message.unwrap_or_default(), target.is_paired)
                };
                shared.emit(finish(ok, msg));
                return;
            }
            Ok(Err(_)) => {
                shared.emit(finish(
                    false,
                    "peer does not support text drop (update aerodrop on that device)".into(),
                ));
                return;
            }
            Ok(Ok(other)) => {
                shared.emit(finish(false, format!("unexpected reply: {other:?}")));
                return;
            }
            Err(_) => {
                shared.emit(finish(false, "timed out waiting for peer".into()));
                return;
            }
        }
    }
}

// ---------------- outbound ----------------

type Expanded = (Vec<Entry>, Vec<Option<Arc<dyn BlockSource>>>);

fn expand_paths(paths: &[PathBuf]) -> Result<Expanded> {
    let mut collected: Vec<(String, bool, PathBuf)> = Vec::new();
    let mut file_count = 0usize;
    fn walk(
        root: &Path,
        rel: String,
        out: &mut Vec<(String, bool, PathBuf)>,
        file_count: &mut usize,
    ) -> Result<()> {
        let ft = std::fs::symlink_metadata(root)?.file_type();
        if ft.is_symlink() {
            return Ok(());
        }
        if ft.is_file() {
            *file_count += 1;
            out.push((rel, false, root.to_path_buf()));
            return Ok(());
        }
        if ft.is_dir() {
            out.push((rel.clone(), true, root.to_path_buf()));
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
                walk(&child, format!("{rel}/{name}"), out, file_count)?;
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
        walk(p, base, &mut collected, &mut file_count)?;
    }

    let use_lazy = file_count > LAZY_OPEN_THRESHOLD;
    let mut entries = Vec::with_capacity(collected.len());
    let mut sources: Vec<Option<Arc<dyn BlockSource>>> = Vec::with_capacity(collected.len());
    for (rel, is_dir, path) in collected {
        if is_dir {
            entries.push(Entry {
                rel_path: rel,
                is_dir: true,
                size: 0,
            });
            sources.push(None);
        } else if use_lazy {
            let src = LazyFileSource::open(&path)?;
            entries.push(Entry {
                rel_path: rel,
                is_dir: false,
                size: src.len(),
            });
            sources.push(Some(Arc::new(src)));
        } else {
            let src = FileSource::open(&path)?;
            entries.push(Entry {
                rel_path: rel,
                is_dir: false,
                size: src.len(),
            });
            sources.push(Some(Arc::new(src)));
        }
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
    let paths_clone = paths.clone();
    let expanded = tokio::task::spawn_blocking(move || expand_paths(&paths_clone)).await;
    match expanded {
        Ok(Ok((entries, sources))) => outbound_entries(shared, target_id, entries, sources).await,
        Ok(Err(e)) => {
            let transfer_id = shared.next_transfer.fetch_add(1, Ordering::SeqCst);
            let files: Vec<String> = paths
                .iter()
                .take(MAX_EVENT_FILES)
                .filter_map(|p| p.file_name().map(|s| s.to_string_lossy().into_owned()))
                .collect();
            shared.emit(Event::Finished {
                transfer_id,
                direction: Direction::Outgoing,
                target: target_id,
                ok: false,
                message: format!("expand failed: {e:#}"),
                files,
            });
        }
        Err(e) => {
            let transfer_id = shared.next_transfer.fetch_add(1, Ordering::SeqCst);
            let files: Vec<String> = paths
                .iter()
                .take(MAX_EVENT_FILES)
                .filter_map(|p| p.file_name().map(|s| s.to_string_lossy().into_owned()))
                .collect();
            shared.emit(Event::Finished {
                transfer_id,
                direction: Direction::Outgoing,
                target: target_id,
                ok: false,
                message: format!("expand task failed: {e}"),
                files,
            });
        }
    }
}

/// Coalesce high-frequency progress callbacks to ~30 Hz (33 ms interval) while
/// always emitting the first update and completion (>= total) immediately.
fn make_progress_coalescer(
    shared: Arc<Shared>,
    transfer_id: u64,
    direction: Direction,
    target: String,
    total: u64,
) -> ProgressFn {
    let origin = std::time::Instant::now();
    let last_emit_ms = AtomicU64::new(0);
    Arc::new(move |bytes: u64| {
        let now_ms = origin.elapsed().as_millis() as u64;
        let prev = last_emit_ms.load(Ordering::Relaxed);
        let is_edge = prev == 0 || bytes >= total;
        if !is_edge && now_ms.saturating_sub(prev) < 33 {
            return;
        }
        if !is_edge
            && last_emit_ms
                .compare_exchange(prev, now_ms, Ordering::Relaxed, Ordering::Relaxed)
                .is_err()
        {
            return;
        }
        if is_edge {
            last_emit_ms.store(now_ms.max(1), Ordering::Relaxed);
        }
        shared.emit(Event::Progress {
            transfer_id,
            direction,
            target: target.clone(),
            bytes,
            total,
        });
    })
}

/// Race TCP connect across up to 4 candidate addresses (e.g. USB/2.5GbE/Wi-Fi)
/// and return the fastest reachable endpoint.
async fn select_fastest_addr(candidates: &[SocketAddr]) -> Option<SocketAddr> {
    if candidates.is_empty() {
        return None;
    }
    if candidates.len() == 1 {
        return Some(candidates[0]);
    }
    let mut set = tokio::task::JoinSet::new();
    for &addr in candidates.iter().take(4) {
        set.spawn(async move {
            match tokio::time::timeout(Duration::from_millis(2500), TcpStream::connect(addr)).await {
                Ok(Ok(_)) => Some(addr),
                _ => None,
            }
        });
    }
    while let Some(res) = set.join_next().await {
        if let Ok(Some(winner)) = res {
            set.abort_all();
            return Some(winner);
        }
    }
    Some(candidates[0])
}

async fn outbound_entries(
    shared: Arc<Shared>,
    target_id: String,
    entries: Vec<Entry>,
    sources: Vec<Option<Arc<dyn BlockSource>>>,
) {
    let transfer_id = shared.next_transfer.fetch_add(1, Ordering::SeqCst);
    let files = entry_file_names(&entries);
    let resolved = resolve_outbound_target(&shared, &target_id);
    let target_label = resolved
        .as_ref()
        .map(|t| t.label.clone())
        .unwrap_or_else(|| target_id.clone());
    let finish = |ok: bool, message: String| Event::Finished {
        transfer_id,
        direction: Direction::Outgoing,
        target: target_label.clone(),
        ok,
        message,
        files: files.clone(),
    };
    let Some(target) = resolved else {
        shared.emit(finish(false, "unknown target".into()));
        return;
    };
    // Build deduplicated candidate list: live mDNS addresses first (multi-interface
    // happy-eyeballs prefers USB/2.5GbE when reachable), then manual_addr, then last_addr.
    let Some(addr) = select_fastest_addr(&target.candidates).await else {
        shared.emit(finish(false, "target address unknown".into()));
        return;
    };
    let total: u64 = entries.iter().filter(|e| !e.is_dir).map(|e| e.size).sum();
    let hello = HelloParams {
        name: shared.current_name(),
        device_id: shared.device_id.clone(),
        auth: target.auth,
        server_fp: Some(shared.identity.fingerprint()),
        listen_port: shared.addr.port(),
    };
    let verification_code = (!target.is_paired)
        .then(|| compute_verification_code(&shared.identity.fingerprint(), &target.server_fp));
    let ctrl = Arc::new(TransferControl::new());
    shared.controls.lock().unwrap().insert(transfer_id, ctrl.clone());
    shared.emit(Event::TransferStarted {
        transfer_id,
        direction: Direction::Outgoing,
        target: target_label.clone(),
        files: files.clone(),
        total,
        verification_code,
    });
    let progress = make_progress_coalescer(
        shared.clone(),
        transfer_id,
        Direction::Outgoing,
        target_label.clone(),
        total,
    );
    let on_paired = if !target.is_paired {
        let sh = shared.clone();
        let fp = target.server_fp;
        Some(Arc::new(move |paired: PairedInfo| {
            save_trust_on_accept_sender(&sh, fp, addr, paired);
        }) as Arc<dyn Fn(PairedInfo) + Send + Sync>)
    } else {
        None
    };
    let result = connect_and_send(
        addr,
        target.server_fp,
        &hello,
        entries,
        sources,
        crate::transfer::SendOpts {
            progress: Some(progress),
            streams: shared.config.streams.max(1),
            block_size: DEFAULT_BLOCK_SIZE,
            control: Some(ctrl),
            on_paired,
            ..Default::default()
        },
    )
    .await;
    shared.controls.lock().unwrap().remove(&transfer_id);
    match result {
        Ok(SendOutcome::Sent { .. }) => shared.emit(finish(true, String::new())),
        Ok(SendOutcome::Rejected) => shared.emit(finish(false, "declined".into())),
        Err(e) => shared.emit(finish(
            false,
            friendly_outbound_error(&format!("{e:#}"), target.is_paired),
        )),
    }
}

// ---------------- reachability probing & mDNS ----------------

const TRUSTED_PROBE_TIMEOUT: Duration = Duration::from_millis(1500);
const UNPAIRED_PROBE_TIMEOUT: Duration = Duration::from_millis(1000);

/// Probe candidate addresses concurrently using TLS 1.3 pinned to `server_fp`.
/// The remote `handle_conn` completes the handshake, reads EOF, and exits cleanly
/// without entering the busy gate or emitting any event/offer.
async fn probe_trusted_addrs(
    candidates: &[SocketAddr],
    server_fp: [u8; 32],
    timeout: Duration,
) -> Option<SocketAddr> {
    if candidates.is_empty() {
        return None;
    }
    let cfg = crate::tls::client_config(server_fp).ok()?;
    let mut set = tokio::task::JoinSet::new();
    for &addr in candidates.iter().take(4) {
        let cfg = cfg.clone();
        set.spawn(async move {
            match tokio::time::timeout(timeout, crate::transfer::tls_client_with_cfg(addr, cfg))
                .await
            {
                Ok(Ok(mut stream)) => {
                    let _ = stream.shutdown().await;
                    Some(addr)
                }
                _ => None,
            }
        });
    }
    while let Some(res) = set.join_next().await {
        if let Ok(Some(winner)) = res {
            set.abort_all();
            return Some(winner);
        }
    }
    None
}

async fn probe_tcp_addrs(candidates: &[SocketAddr], timeout: Duration) -> Option<SocketAddr> {
    if candidates.is_empty() {
        return None;
    }
    let mut set = tokio::task::JoinSet::new();
    for &addr in candidates.iter().take(4) {
        set.spawn(async move {
            match tokio::time::timeout(timeout, TcpStream::connect(addr)).await {
                Ok(Ok(_)) => Some(addr),
                _ => None,
            }
        });
    }
    while let Some(res) = set.join_next().await {
        if let Ok(Some(winner)) = res {
            set.abort_all();
            return Some(winner);
        }
    }
    None
}

struct ResetBoolOnDrop<'a>(&'a AtomicBool);
impl Drop for ResetBoolOnDrop<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

async fn refresh_peers_task(shared: Arc<Shared>) {
    if shared.refreshing.swap(true, Ordering::AcqRel) {
        return;
    }
    let _reset = ResetBoolOnDrop(&shared.refreshing);

    // Step 1: Ask mDNS to re-announce us and issue a fresh PTR browse query.
    if shared.config.enable_mdns {
        let daemon = shared.mdns.lock().unwrap().clone();
        if let Some(daemon) = daemon {
            let _ = shared.register_mdns_service(&daemon);
            if let Some(prev) = shared.mdns_browse_handle.lock().unwrap().take() {
                prev.abort();
            }
            let _ = daemon.stop_browse(MDNS_TYPE);
            if let Ok(new_handle) = spawn_mdns_browse(shared.clone(), &daemon) {
                *shared.mdns_browse_handle.lock().unwrap() = Some(new_handle);
            }
        }
    }

    // Step 2: Snapshot trusted devices & current peers, then probe in parallel.
    let trusted_list = shared.store.list();
    let prev_peers = shared.peers.lock().unwrap().clone();
    let started = std::time::Instant::now();

    let mut trusted_set = tokio::task::JoinSet::new();
    for dev in trusted_list {
        let candidates = shared.peer_candidate_addrs(&dev, &prev_peers);
        trusted_set.spawn(async move {
            let reachable =
                probe_trusted_addrs(&candidates, dev.server_fp, TRUSTED_PROBE_TIMEOUT).await;
            (dev, candidates, reachable)
        });
    }

    let trusted_ids: std::collections::HashSet<String> = shared
        .store
        .list()
        .into_iter()
        .map(|d| d.device_id)
        .collect();
    let mut unpaired_set = tokio::task::JoinSet::new();
    for p in &prev_peers {
        if trusted_ids.contains(&p.device_id) {
            continue;
        }
        let id = p.device_id.clone();
        let mut addrs = p.addrs.clone();
        if !addrs.contains(&p.addr) {
            addrs.push(p.addr);
        }
        unpaired_set.spawn(async move {
            let reachable = probe_tcp_addrs(&addrs, UNPAIRED_PROBE_TIMEOUT).await;
            (id, addrs, reachable)
        });
    }

    let mut trusted_results = Vec::new();
    let mut any_trusted_unreachable = false;
    while let Some(res) = trusted_set.join_next().await {
        if let Ok(item) = res {
            if item.2.is_none() {
                any_trusted_unreachable = true;
            }
            trusted_results.push(item);
        }
    }

    let mut unpaired_results = Vec::new();
    while let Some(res) = unpaired_set.join_next().await {
        if let Ok(item) = res {
            unpaired_results.push(item);
        }
    }

    // Give fresh mDNS PTR replies a brief window when any trusted device wasn't directly reachable.
    if shared.config.enable_mdns && any_trusted_unreachable {
        let elapsed = started.elapsed();
        let wait_window = Duration::from_millis(500);
        if elapsed < wait_window {
            tokio::time::sleep(wait_window - elapsed).await;
        }
    }

    if shared.shutdown.load(Ordering::SeqCst) {
        return;
    }

    // Step 3: Reconcile `shared.peers` without clobbering any newer verified mDNS entry
    // or resurrecting devices forgotten during the probe.
    let mut to_update: Vec<(String, SocketAddr)> = Vec::new();
    let snapshot = {
        let mut peers = shared.peers.lock().unwrap();
        for (dev, candidates, reachable_opt) in trusted_results {
            if let Some(reachable) = reachable_opt {
                let Some(fresh) = shared.store.find_by_id(&dev.device_id) else {
                    peers.retain(|p| p.device_id != dev.device_id);
                    continue;
                };
                let mut addrs = Vec::with_capacity(candidates.len().max(1));
                addrs.push(reachable);
                for a in candidates {
                    if a != reachable {
                        addrs.push(a);
                    }
                }
                peers.retain(|p| p.device_id != fresh.device_id);
                peers.push(PeerInfo {
                    device_id: fresh.device_id.clone(),
                    name: fresh.name.clone(),
                    addr: reachable,
                    addrs,
                    server_fp: Some(fresh.server_fp),
                    trusted: true,
                });
                if fresh.last_addr != Some(reachable) {
                    to_update.push((fresh.device_id, reachable));
                }
            } else {
                peers.retain(|p| !(p.device_id == dev.device_id && candidates.contains(&p.addr)));
            }
        }
        for (id, probed_addrs, reachable_opt) in unpaired_results {
            if reachable_opt.is_none() {
                peers.retain(|p| !(p.device_id == id && probed_addrs.contains(&p.addr)));
            }
        }
        peers.clone()
    };

    let mut trust_dirty = false;
    for (id, addr) in to_update {
        if matches!(
            shared.store.update_peer_metadata(&id, None, Some(addr)),
            Ok(true)
        ) {
            trust_dirty = true;
        }
    }
    if trust_dirty {
        shared.emit_trusted();
    }
    shared.emit(Event::Peers(snapshot));
    shared.emit(Event::PairingQr(shared.qr_info()));
    shared.emit(Event::PeersRefreshed);
}

fn spawn_mdns_browse(shared: Arc<Shared>, daemon: &mdns_sd::ServiceDaemon) -> Result<AbortHandle> {
    use mdns_sd::ServiceEvent;
    let receiver = daemon.browse(MDNS_TYPE).context("mdns browse")?;
    let task = tokio::spawn(async move {
        while let Ok(ev) = receiver.recv_async().await {
            if let ServiceEvent::ServiceRemoved(_, fullname) = &ev {
                // fullname starts with the instance name (first 8 hex chars of device_id).
                let instance = fullname.split('.').next().unwrap_or("");
                let mut peers = shared.peers.lock().unwrap();
                let before = peers.len();
                peers.retain(|p| !p.device_id.starts_with(instance) || instance.is_empty());
                if peers.len() != before {
                    let snapshot = peers.clone();
                    drop(peers);
                    shared.emit(Event::Peers(snapshot));
                }
                continue;
            }
            if let ServiceEvent::ServiceResolved(info) = ev {
                let id = info.get_property_val_str("id").unwrap_or("").to_string();
                if id.is_empty() || id == shared.device_id {
                    continue;
                }
                let name = info.get_property_val_str("n").unwrap_or("").to_string();
                let fp: Option<[u8; 32]> = info
                    .get_property_val_str("fp")
                    .and_then(|h| hex::decode(h).ok())
                    .and_then(|v| v.try_into().ok());
                let mut addrs: Vec<SocketAddr> = info
                    .get_addresses()
                    .iter()
                    .filter(|a| !a.is_loopback())
                    .map(|ip| SocketAddr::new(*ip, info.get_port()))
                    .collect();
                // Sort IPv4 before IPv6 for reliable LAN/USB-tether racing.
                addrs.sort_by_key(|a| if a.is_ipv4() { 0 } else { 1 });
                let Some(primary) = addrs.first().copied().or_else(|| {
                    info.get_addresses()
                        .iter()
                        .next()
                        .map(|ip| SocketAddr::new(*ip, info.get_port()))
                }) else {
                    continue;
                };
                if addrs.is_empty() {
                    addrs.push(primary);
                }

                // Verify reachability off the mDNS receive loop so stale cached
                // entries replayed on re-browse cannot resurrect offline devices.
                let sh = shared.clone();
                tokio::spawn(async move {
                    if sh.shutdown.load(Ordering::SeqCst) {
                        return;
                    }
                    if let Some(dev) = sh.store.find_by_id(&id) {
                        let Some(reachable) =
                            probe_trusted_addrs(&addrs, dev.server_fp, TRUSTED_PROBE_TIMEOUT).await
                        else {
                            return;
                        };
                        let mut sorted_addrs = Vec::with_capacity(addrs.len().max(1));
                        sorted_addrs.push(reachable);
                        for a in addrs {
                            if a != reachable {
                                sorted_addrs.push(a);
                            }
                        }
                        if matches!(
                            sh.store.update_peer_metadata(
                                &id,
                                sanitize_device_name(&name).ok(),
                                Some(reachable),
                            ),
                            Ok(true)
                        ) {
                            sh.emit_trusted();
                        }
                        let Some(fresh_dev) = sh.store.find_by_id(&id) else {
                            return;
                        };
                        let peer = PeerInfo {
                            device_id: id,
                            name: fresh_dev.name,
                            addr: reachable,
                            addrs: sorted_addrs,
                            server_fp: Some(fresh_dev.server_fp),
                            trusted: true,
                        };
                        let snapshot = {
                            let mut peers = sh.peers.lock().unwrap();
                            peers.retain(|p| p.device_id != peer.device_id);
                            peers.push(peer);
                            peers.clone()
                        };
                        sh.emit(Event::Peers(snapshot));
                    } else {
                        let reachable = match fp {
                            Some(server_fp) if hex::encode(server_fp) == id => {
                                probe_trusted_addrs(&addrs, server_fp, UNPAIRED_PROBE_TIMEOUT).await
                            }
                            None => probe_tcp_addrs(&addrs, UNPAIRED_PROBE_TIMEOUT).await,
                            Some(_) => return,
                        };
                        let Some(reachable) = reachable else {
                            return;
                        };
                        let mut sorted_addrs = Vec::with_capacity(addrs.len().max(1));
                        sorted_addrs.push(reachable);
                        for a in addrs {
                            if a != reachable {
                                sorted_addrs.push(a);
                            }
                        }
                        let is_trusted = sh.store.find_by_id(&id).is_some();
                        let peer = PeerInfo {
                            device_id: id,
                            name,
                            addr: reachable,
                            addrs: sorted_addrs,
                            server_fp: fp,
                            trusted: is_trusted,
                        };
                        let snapshot = {
                            let mut peers = sh.peers.lock().unwrap();
                            peers.retain(|p| p.device_id != peer.device_id);
                            peers.push(peer);
                            peers.clone()
                        };
                        sh.emit(Event::Peers(snapshot));
                    }
                });
            }
        }
    });
    Ok(task.abort_handle())
}

fn mdns_task(shared: Arc<Shared>) -> Result<(AbortHandle, mdns_sd::ServiceDaemon)> {
    use mdns_sd::ServiceDaemon;
    let daemon = ServiceDaemon::new().context("mdns daemon")?;
    shared.register_mdns_service(&daemon)?;
    let browse_handle = spawn_mdns_browse(shared, &daemon)?;
    Ok((browse_handle, daemon))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::Identity;
    use crate::io::{BlockSource, FileSource, MemorySource};
    use crate::protocol::{read_message, Entry, MAX_TOTAL_BLOCKS, TAG_CONTROL};
    use crate::transfer::{pair, tls_client, HelloParams};
    use std::fs;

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
            let dir = tempfile::tempdir().unwrap();
            let (etx, mut erx) = mpsc::unbounded_channel::<Event>();
            let (ftx, frx) = mpsc::unbounded_channel::<Event>();
            let mut cfg = ServiceConfig::new("Alice", dir.path().to_path_buf());
            cfg.bind = IpAddr::from([127, 0, 0, 1]);
            cfg.advertise_ip = Some(IpAddr::from([127, 0, 0, 1]));
            cfg.enable_mdns = false;
            cfg.max_concurrent_incoming = 1;
            let handle = Service::start(cfg, etx).await.unwrap();
            let accept = Arc::new(std::sync::atomic::AtomicU8::new(2)); // hold B's offer
            {
                let h = handle.clone();
                let flag = accept.clone();
                tokio::spawn(async move {
                    while let Some(ev) = erx.recv().await {
                        if let Event::Offer { transfer_id, .. } = &ev {
                            if flag.load(Ordering::SeqCst) == 1 {
                                h.respond_offer(*transfer_id, true);
                            }
                        }
                        let _ = ftx.send(ev);
                    }
                });
            }
            let mut a = Node {
                handle,
                rx: frx,
                accept,
                dir,
            };
            let mut b = start_node("Bob", false).await;
            let c = start_node("Carol", false).await;
            b.handle.pair_with(&a.handle.pairing_qr()).await.unwrap();
            c.handle.pair_with(&a.handle.pairing_qr()).await.unwrap();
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
                    ..Default::default()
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
            }
            | Message::AcceptV4 {
                accept: true,
                token,
                ..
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
                    ..Default::default()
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
                    ..Default::default()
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
                    ..Default::default()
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
                    ..Default::default()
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
                    ..Default::default()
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

    struct CommitDirCollisionTarget {
        inner: crate::target::DirTarget,
        collide_path: PathBuf,
    }

    impl crate::target::ReceiveTarget for CommitDirCollisionTarget {
        fn open(
            &self,
            file_id: u64,
            rel_path: &str,
            size: u64,
        ) -> std::result::Result<Arc<dyn crate::io::BlockSink>, String> {
            self.inner.open(file_id, rel_path, size)
        }
        fn commit(&self, file_id: u64) -> std::result::Result<(), String> {
            fs::create_dir_all(&self.collide_path).map_err(|e| e.to_string())?;
            fs::write(self.collide_path.join("child.txt"), b"x").map_err(|e| e.to_string())?;
            self.inner.commit(file_id)
        }
        fn abort(&self, file_id: u64) {
            self.inner.abort(file_id);
        }
    }

    #[tokio::test]
    async fn rename_failure_cleans_up_parts() {
        tokio::time::timeout(Duration::from_secs(15), async {
            let dir = tempfile::tempdir().unwrap();
            let dl = dir.path().join("downloads");
            let (etx, mut erx) = mpsc::unbounded_channel::<Event>();
            let mut cfg = ServiceConfig::new("Alice", dir.path().to_path_buf());
            cfg.bind = IpAddr::from([127, 0, 0, 1]);
            cfg.port = 0;
            cfg.advertise_ip = Some(IpAddr::from([127, 0, 0, 1]));
            cfg.enable_mdns = false;
            cfg.receive_target = Some(Arc::new(CommitDirCollisionTarget {
                inner: crate::target::DirTarget::new(dl.clone()),
                collide_path: dl.join("b.txt"),
            }));
            let handle = Service::start(cfg, etx).await.unwrap();
            let h2 = handle.clone();
            tokio::spawn(async move {
                while let Some(ev) = erx.recv().await {
                    if let Event::Offer { transfer_id, .. } = ev {
                        h2.respond_offer(transfer_id, true);
                    }
                }
            });

            let (_td, mut hello) = ephemeral_hello("sender").await;
            let qr = handle.pairing_qr();
            let paired = pair(qr.addr, qr.fp, qr.token, &hello).await.unwrap();
            hello.auth = Some(paired.auth);

            let entries = vec![Entry {
                rel_path: "b.txt".into(),
                is_dir: false,
                size: 4,
            }];
            let sources: Vec<Option<Arc<dyn BlockSource>>> =
                vec![Some(Arc::new(MemorySource::new(4)))];
            let err = connect_and_send(
                handle.local_addr(),
                handle.fingerprint(),
                &hello,
                entries,
                sources,
                crate::transfer::SendOpts {
                    progress: None,
                    streams: 1,
                    block_size: crate::transfer::DEFAULT_BLOCK_SIZE,
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
            assert!(format!("{err:#}").contains("receiver rejected"), "{err:#}");
            assert!(walk_parts(dir.path()).is_empty(), "no .part leftovers");
            assert!(dl.join("b.txt").is_dir());
            handle.shutdown();
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn existing_dir_collision_bumps_to_unique_filename() {
        tokio::time::timeout(Duration::from_secs(15), async {
            let a = start_node("Alice", false).await;
            let dir_path = a.downloads().join("b.txt");
            fs::create_dir_all(&dir_path).unwrap();
            fs::write(dir_path.join("child.txt"), b"keep").unwrap();
            let (_td, hello, _auth) = paired_client(&a, "sender").await;
            let out = connect_and_send(
                a.handle.local_addr(),
                a.handle.fingerprint(),
                &hello,
                vec![Entry {
                    rel_path: "b.txt".into(),
                    is_dir: false,
                    size: 4,
                }],
                vec![Some(Arc::new(MemorySource::new(4)))],
                crate::transfer::SendOpts {
                    progress: None,
                    streams: 1,
                    block_size: DEFAULT_BLOCK_SIZE,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
            assert!(matches!(out, SendOutcome::Sent { bytes: 4 }));
            assert!(dir_path.is_dir());
            assert_eq!(fs::read(dir_path.join("child.txt")).unwrap(), b"keep");
            assert_eq!(fs::read(a.downloads().join("b (1).txt")).unwrap(), vec![0u8; 4]);
            assert!(walk_parts(&a.downloads()).is_empty());
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn v4_lazy_striped_multi_block_files_open_once() {
        tokio::time::timeout(Duration::from_secs(30), async {
            let calls = Arc::new(Mutex::new(Vec::new()));
            let mut a = start_node_recording("Alice", calls.clone()).await;
            let (_td, hello, _auth) = paired_client(&a, "sender").await;

            let file_count = 70usize;
            let big_size = 3 * 1024 * 1024u64;
            let mut entries = Vec::with_capacity(file_count);
            let mut sources: Vec<Option<Arc<dyn BlockSource>>> = Vec::with_capacity(file_count);
            for i in 0..file_count {
                let sz = if i < 8 { big_size } else { 1024u64 };
                entries.push(Entry {
                    rel_path: format!("batch/f_{i:03}.bin"),
                    is_dir: false,
                    size: sz,
                });
                let src: Arc<dyn BlockSource> = if i < 8 {
                    Arc::new(MemorySource::with_incompressible(sz))
                } else {
                    Arc::new(MemorySource::with_pattern(sz))
                };
                sources.push(Some(src));
            }
            let out = connect_and_send(
                a.handle.local_addr(),
                a.handle.fingerprint(),
                &hello,
                entries,
                sources,
                crate::transfer::SendOpts {
                    progress: None,
                    streams: 16,
                    block_size: DEFAULT_BLOCK_SIZE,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
            assert!(matches!(out, SendOutcome::Sent { .. }));
            let (ok, msg) = wait_finished(&mut a.rx, Direction::Incoming).await;
            assert!(ok, "{msg}");

            let calls_snap = calls.lock().unwrap().clone();
            let mut opens: HashMap<u64, usize> = HashMap::new();
            let mut commits: HashMap<u64, usize> = HashMap::new();
            for c in &calls_snap {
                if let Some(rest) = c.strip_prefix("open:") {
                    let id: u64 = rest.split(':').next().unwrap().parse().unwrap();
                    *opens.entry(id).or_default() += 1;
                } else if let Some(rest) = c.strip_prefix("commit:") {
                    let id: u64 = rest.parse().unwrap();
                    *commits.entry(id).or_default() += 1;
                }
            }
            assert_eq!(opens.len(), file_count);
            assert_eq!(commits.len(), file_count);
            for i in 0..file_count as u64 {
                assert_eq!(opens.get(&i).copied(), Some(1), "file_id {i} opened multiple times");
                assert_eq!(commits.get(&i).copied(), Some(1), "file_id {i} committed multiple times");
            }
            let mut expect_big = vec![0u8; big_size as usize];
            MemorySource::with_incompressible(big_size)
                .read_at(0, &mut expect_big)
                .unwrap();
            for i in 0..8usize {
                let got = fs::read(a.downloads().join(format!("batch/f_{i:03}.bin"))).unwrap();
                assert_eq!(got, expect_big, "big file {i} corrupted");
            }
            let mut expect_small = vec![0u8; 1024];
            MemorySource::with_pattern(1024)
                .read_at(0, &mut expect_small)
                .unwrap();
            for i in 8..file_count {
                let got = fs::read(a.downloads().join(format!("batch/f_{i:03}.bin"))).unwrap();
                assert_eq!(got, expect_small, "small file {i} corrupted");
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn mismatched_device_id_does_not_lock_busy_gate() {
        tokio::time::timeout(Duration::from_secs(15), async {
            let a = start_node("Alice", false).await;
            let mut b = start_node("Bob", false).await;
            b.handle.pair_with(&a.handle.pairing_qr()).await.unwrap();
            let auth = crate::trust::TrustStore::load_or_empty(b.dir.path())
                .unwrap()
                .find_by_id(&a.handle.device_id())
                .unwrap()
                .auth;
            let bad_hello = HelloParams {
                name: "Bob".into(),
                device_id: "deadbeef".into(),
                auth: Some(auth),
                server_fp: Some(b.handle.fingerprint()),
                listen_port: b.handle.local_addr().port(),
            };
            let mut s = tls_client(a.handle.local_addr(), a.handle.fingerprint())
                .await
                .unwrap();
            write_message(&mut s, &bad_hello.message(bad_hello.auth))
                .await
                .unwrap();
            match read_message(&mut s).await.unwrap() {
                Message::Done { ok: false, message } => {
                    assert_eq!(message.as_deref(), Some("unauthorized"));
                }
                other => panic!("expected unauthorized Done, got {other:?}"),
            }
            drop(s);

            // Subsequent legitimate transfer from Bob must succeed (busy gate not leaked).
            let src = b.dir.path().join("ok.txt");
            fs::write(&src, b"still works").unwrap();
            b.handle.send_files(a.handle.device_id(), vec![src]);
            let (ok, msg) = wait_finished(&mut b.rx, Direction::Outgoing).await;
            assert!(ok, "{msg}");
            assert_eq!(fs::read(a.downloads().join("ok.txt")).unwrap(), b"still works");
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn pairing_spoofed_device_id_rejected_without_overwriting_trusted() {
        tokio::time::timeout(Duration::from_secs(15), async {
            let a = start_node("Alice", false).await;
            let b = start_node("Bob", false).await;
            let c = start_node("Carol", false).await;
            b.handle.pair_with(&a.handle.pairing_qr()).await.unwrap();
            let bob_before = a
                .handle
                .trusted()
                .into_iter()
                .find(|t| t.device_id == b.handle.device_id())
                .unwrap();

            let qr = a.handle.pairing_qr();
            let spoof = HelloParams {
                name: "Spoof".into(),
                device_id: b.handle.device_id(),
                auth: None,
                server_fp: Some(c.handle.fingerprint()),
                listen_port: c.handle.local_addr().port(),
            };
            let err = pair(qr.addr, qr.fp, qr.token, &spoof).await.unwrap_err();
            assert!(format!("{err:#}").contains("unauthorized"), "{err:#}");

            let bob_after = a
                .handle
                .trusted()
                .into_iter()
                .find(|t| t.device_id == b.handle.device_id())
                .unwrap();
            assert_eq!(bob_after.server_fp, bob_before.server_fp);
            assert_eq!(bob_after.name, bob_before.name);
            // Current QR token must not have been rotated by rejected spoof.
            c.handle.pair_with(&qr).await.unwrap();
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn pre_auth_oversized_frame_rejected() {
        tokio::time::timeout(Duration::from_secs(15), async {
            let a = start_node("Alice", false).await;
            let mut b = start_node("Bob", false).await;
            b.handle.pair_with(&a.handle.pairing_qr()).await.unwrap();

            let mut s = tls_client(a.handle.local_addr(), a.handle.fingerprint())
                .await
                .unwrap();
            s.write_all(&[TAG_CONTROL]).await.unwrap();
            s.write_all(&(MAX_PRE_AUTH_CONTROL + 1).to_be_bytes())
                .await
                .unwrap();
            s.flush().await.unwrap();
            assert!(read_message(&mut s).await.is_err());

            let src = b.dir.path().join("after_dos.txt");
            fs::write(&src, b"healthy").unwrap();
            b.handle.send_files(a.handle.device_id(), vec![src]);
            let (ok, msg) = wait_finished(&mut b.rx, Direction::Outgoing).await;
            assert!(ok, "{msg}");
            assert_eq!(
                fs::read(a.downloads().join("after_dos.txt")).unwrap(),
                b"healthy"
            );
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn malformed_offer_rejected_before_prompt() {
        tokio::time::timeout(Duration::from_secs(15), async {
            let mut a = start_node("Alice", false).await;
            a.accept.store(2, Ordering::SeqCst);
            let (_td, hello, _auth) = paired_client(&a, "bad-offer").await;

            // Overflowing total_bytes
            let out1 = connect_and_send(
                a.handle.local_addr(),
                a.handle.fingerprint(),
                &hello,
                vec![
                    Entry {
                        rel_path: "a.bin".into(),
                        is_dir: false,
                        size: u64::MAX,
                    },
                    Entry {
                        rel_path: "b.bin".into(),
                        is_dir: false,
                        size: u64::MAX,
                    },
                ],
                vec![],
                crate::transfer::SendOpts {
                    progress: None,
                    streams: 1,
                    block_size: DEFAULT_BLOCK_SIZE,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
            assert!(matches!(out1, SendOutcome::Rejected));

            // Excessive block count with block_size = 1
            let out2 = connect_and_send(
                a.handle.local_addr(),
                a.handle.fingerprint(),
                &hello,
                vec![Entry {
                    rel_path: "huge.bin".into(),
                    is_dir: false,
                    size: MAX_TOTAL_BLOCKS as u64 + 1,
                }],
                vec![],
                crate::transfer::SendOpts {
                    progress: None,
                    streams: 1,
                    block_size: 1,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
            assert!(matches!(out2, SendOutcome::Rejected));

            assert_no_offer(&mut a.rx, Duration::from_millis(300)).await;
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

    #[tokio::test]
    async fn v4_inline_small_file_and_v3_compat() {
        tokio::time::timeout(Duration::from_secs(15), async {
            let mut a = start_node("Alice", false).await;
            let (_td, hello, _) = paired_client(&a, "RawClient").await;
            let qr = a.handle.pairing_qr();

            // v4 inline fast-path (<= 2 MiB, compressible text -> TAG_DATA_LZ4 inline)
            let text_payload = "aerodrop-hyper-drop-inline-json-payload,".repeat(8000);
            let entries = vec![Entry {
                rel_path: "inline.json".into(),
                is_dir: false,
                size: text_payload.len() as u64,
            }];
            let sources: Vec<Option<Arc<dyn BlockSource>>> =
                vec![Some(Arc::new(crate::io::MemorySource::with_pattern(0)))];
            let _ = sources;
            let src_file = a.dir.path().join("src_inline.json");
            fs::write(&src_file, text_payload.as_bytes()).unwrap();
            let src: Vec<Option<Arc<dyn BlockSource>>> =
                vec![Some(Arc::new(FileSource::open(&src_file).unwrap()))];
            let res = connect_and_send(
                qr.addr,
                qr.fp,
                &hello,
                entries,
                src,
                crate::transfer::SendOpts {
                    progress: None,
                    streams: 8,
                    block_size: DEFAULT_BLOCK_SIZE,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
            assert!(matches!(res, SendOutcome::Sent { .. }));
            let (ok, msg) = wait_finished(&mut a.rx, Direction::Incoming).await;
            assert!(ok, "{msg}");
            assert_eq!(
                fs::read(a.downloads().join("inline.json")).unwrap(),
                text_payload.as_bytes()
            );

            // v3 backward-compatibility: force_v3 sender talks to v4 receiver cleanly
            let v3_payload = patterned(1_500_000, 77);
            let v3_src = a.dir.path().join("src_v3.bin");
            fs::write(&v3_src, &v3_payload).unwrap();
            let v3_res = connect_and_send(
                qr.addr,
                qr.fp,
                &hello,
                vec![Entry {
                    rel_path: "compat_v3.bin".into(),
                    is_dir: false,
                    size: v3_payload.len() as u64,
                }],
                vec![Some(Arc::new(FileSource::open(&v3_src).unwrap()))],
                crate::transfer::SendOpts {
                    progress: None,
                    streams: 4,
                    block_size: DEFAULT_BLOCK_SIZE,
                    disable_compression: false,
                    force_v3: true,
                    control: None,
                    on_paired: None,
                },
            )
            .await
            .unwrap();
            assert!(matches!(v3_res, SendOutcome::Sent { .. }));
            let (ok, msg) = wait_finished(&mut a.rx, Direction::Incoming).await;
            assert!(ok, "{msg}");
            assert_eq!(
                fs::read(a.downloads().join("compat_v3.bin")).unwrap(),
                v3_payload
            );
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn v4_lz4_striped_large_compressible() {
        tokio::time::timeout(Duration::from_secs(15), async {
            let mut a = start_node("Alice", false).await;
            let mut b = start_node("Bob", false).await;
            b.handle.pair_with(&a.handle.pairing_qr()).await.unwrap();
            let payload = "SELECT * FROM aerodrop_blocks WHERE verified = true;\n"
                .repeat(100_000)
                .into_bytes();
            let src = b.dir.path().join("dump.sql");
            fs::write(&src, &payload).unwrap();
            b.handle.send_files(a.handle.device_id(), vec![src]);
            let (ok, msg) = wait_finished(&mut b.rx, Direction::Outgoing).await;
            assert!(ok, "{msg}");
            let (ok_in, msg_in) = wait_finished(&mut a.rx, Direction::Incoming).await;
            assert!(ok_in, "{msg_in}");
            assert_eq!(fs::read(a.downloads().join("dump.sql")).unwrap(), payload);
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn interrupted_transfer_cleans_up_partials() {
        use crate::protocol::write_data_block;
        tokio::time::timeout(Duration::from_secs(15), async {
            let mut a = start_node("Alice", false).await;
            let (_td, hello, _) = paired_client(&a, "Dropper").await;
            let qr = a.handle.pairing_qr();
            let block_size = DEFAULT_BLOCK_SIZE;
            let payload = patterned(3 * block_size as usize + 12_345, 19);
            let entries = vec![Entry {
                rel_path: "big_drop.bin".into(),
                is_dir: false,
                size: payload.len() as u64,
            }];

            // Send blocks 0 and 1, then abruptly drop data + control (simulate Wi-Fi drop).
            {
                let mut control = tls_client(qr.addr, qr.fp).await.unwrap();
                write_message(&mut control, &hello.message(hello.auth))
                    .await
                    .unwrap();
                write_message(
                    &mut control,
                    &Message::Offer {
                        entries: entries.clone(),
                        block_size,
                    },
                )
                .await
                .unwrap();
                let token = match read_message(&mut control).await.unwrap() {
                    Message::AcceptV4 {
                        accept: true,
                        token,
                        have_blocks,
                    } => {
                        assert!(have_blocks.is_empty());
                        token
                    }
                    other => panic!("expected AcceptV4, got {other:?}"),
                };
                let mut data = tls_client(qr.addr, qr.fp).await.unwrap();
                write_message(&mut data, &Message::Attach { token })
                    .await
                    .unwrap();
                write_data_block(&mut data, 0, &payload[..block_size as usize])
                    .await
                    .unwrap();
                write_data_block(
                    &mut data,
                    1,
                    &payload[block_size as usize..2 * block_size as usize],
                )
                .await
                .unwrap();
                data.flush().await.unwrap();
                tokio::time::sleep(Duration::from_millis(80)).await;
                drop(data);
                drop(control);
            }
            let (ok, _) = wait_finished(&mut a.rx, Direction::Incoming).await;
            assert!(!ok, "interrupted transfer must report failure");
            assert!(!a.downloads().join("big_drop.bin").exists());
            assert!(
                walk_parts(&a.downloads()).is_empty(),
                "no .aerodrop-part left after disconnect"
            );
            assert!(
                !a.downloads().join(".aerodrop-resume").exists(),
                "must never create .aerodrop-resume directory"
            );
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn resumable_transfer_skips_verified_blocks_after_disconnect() {
        use crate::protocol::{bitset_has, write_data_block};
        tokio::time::timeout(Duration::from_secs(20), async {
            let dir = tempfile::tempdir().unwrap();
            let (etx, mut erx) = mpsc::unbounded_channel::<Event>();
            let (ftx, rx) = mpsc::unbounded_channel::<Event>();
            let mut cfg = ServiceConfig::new("Alice", dir.path().to_path_buf());
            cfg.bind = IpAddr::from([127, 0, 0, 1]);
            cfg.advertise_ip = Some(IpAddr::from([127, 0, 0, 1]));
            cfg.enable_mdns = false;
            cfg.resume_min_bytes = 1024;
            let handle = Service::start(cfg, etx).await.unwrap();
            let node_dl = dir.path().join("downloads");
            {
                let h = handle.clone();
                tokio::spawn(async move {
                    while let Some(ev) = erx.recv().await {
                        if let Event::Offer { transfer_id, .. } = &ev {
                            h.respond_offer(*transfer_id, true);
                        }
                        let _ = ftx.send(ev);
                    }
                });
            }
            let a = Node {
                handle,
                rx,
                accept: Arc::new(std::sync::atomic::AtomicU8::new(1)),
                dir,
            };
            let (_td, hello, _) = paired_client(&a, "Resumer").await;
            let qr = a.handle.pairing_qr();
            let block_size = DEFAULT_BLOCK_SIZE;
            let payload = patterned(3 * block_size as usize + 12_345, 73);
            let entries = vec![Entry {
                rel_path: "movie.mkv".into(),
                is_dir: false,
                size: payload.len() as u64,
            }];

            // First attempt: send blocks 0 and 1, then drop abruptly.
            {
                let mut control = tls_client(qr.addr, qr.fp).await.unwrap();
                write_message(&mut control, &hello.message(hello.auth))
                    .await
                    .unwrap();
                write_message(
                    &mut control,
                    &Message::Offer {
                        entries: entries.clone(),
                        block_size,
                    },
                )
                .await
                .unwrap();
                let token = match read_message(&mut control).await.unwrap() {
                    Message::AcceptV4 {
                        accept: true,
                        token,
                        have_blocks,
                    } => {
                        assert!(have_blocks.is_empty());
                        token
                    }
                    other => panic!("expected AcceptV4, got {other:?}"),
                };
                let mut data = tls_client(qr.addr, qr.fp).await.unwrap();
                write_message(&mut data, &Message::Attach { token })
                    .await
                    .unwrap();
                write_data_block(&mut data, 0, &payload[..block_size as usize])
                    .await
                    .unwrap();
                write_data_block(
                    &mut data,
                    1,
                    &payload[block_size as usize..2 * block_size as usize],
                )
                .await
                .unwrap();
                data.flush().await.unwrap();
                tokio::time::sleep(Duration::from_millis(100)).await;
                drop(data);
                drop(control);
            }
            let mut rx = a.rx;
            let (ok, _) = wait_finished(&mut rx, Direction::Incoming).await;
            assert!(!ok, "first attempt should fail");
            assert!(node_dl.join(".aerodrop-resume").is_dir());

            // Second attempt: receiver must advertise blocks 0 and 1 in have_blocks.
            {
                let mut control = tls_client(qr.addr, qr.fp).await.unwrap();
                write_message(&mut control, &hello.message(hello.auth))
                    .await
                    .unwrap();
                write_message(
                    &mut control,
                    &Message::Offer {
                        entries: entries.clone(),
                        block_size,
                    },
                )
                .await
                .unwrap();
                let (token, have_blocks) = match read_message(&mut control).await.unwrap() {
                    Message::AcceptV4 {
                        accept: true,
                        token,
                        have_blocks,
                    } => (token, have_blocks),
                    other => panic!("expected AcceptV4, got {other:?}"),
                };
                assert!(bitset_has(&have_blocks, 0), "block 0 must be resumed");
                assert!(bitset_has(&have_blocks, 1), "block 1 must be resumed");
                assert!(!bitset_has(&have_blocks, 2), "block 2 not yet received");
                assert!(!bitset_has(&have_blocks, 3), "block 3 not yet received");

                let mut data = tls_client(qr.addr, qr.fp).await.unwrap();
                write_message(&mut data, &Message::Attach { token })
                    .await
                    .unwrap();
                write_data_block(
                    &mut data,
                    2,
                    &payload[2 * block_size as usize..3 * block_size as usize],
                )
                .await
                .unwrap();
                write_data_block(&mut data, 3, &payload[3 * block_size as usize..])
                    .await
                    .unwrap();
                data.flush().await.unwrap();
                let _ = data.shutdown().await;
                // Wait until both remaining blocks are ingested before sending Complete
                // so Complete does not race ahead of the Attach stream on loopback.
                loop {
                    match rx.recv().await {
                        Some(Event::Progress { bytes, .. }) if bytes >= payload.len() as u64 => break,
                        Some(_) => {}
                        None => panic!("event channel closed before progress completed"),
                    }
                }

                let mut block_hashes = Vec::new();
                for i in 0..4usize {
                    let s = i * block_size as usize;
                    let e = ((i + 1) * block_size as usize).min(payload.len());
                    block_hashes.push(*blake3::hash(&payload[s..e]).as_bytes());
                }
                write_message(&mut control, &Message::Complete { block_hashes })
                    .await
                    .unwrap();
                match read_message(&mut control).await.unwrap() {
                    Message::Done { ok: true, .. } => {}
                    other => panic!("expected Done ok, got {other:?}"),
                }
            }
            let (ok, _) = wait_finished(&mut rx, Direction::Incoming).await;
            assert!(ok, "resumed transfer must succeed");
            assert_eq!(fs::read(node_dl.join("movie.mkv")).unwrap(), payload);
            assert!(
                !node_dl.join(".aerodrop-resume").exists(),
                "staging dir cleaned after commit"
            );
            a.handle.shutdown();
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn concurrent_multi_peer_transfers_and_limit() {
        tokio::time::timeout(Duration::from_secs(15), async {
            let mut a = start_node("Alice", false).await;
            let mut b = start_node("Bob", false).await;
            let mut c = start_node("Carol", false).await;
            let d = start_node("Dave", false).await;
            b.handle.pair_with(&a.handle.pairing_qr()).await.unwrap();
            c.handle.pair_with(&a.handle.pairing_qr()).await.unwrap();
            d.handle.pair_with(&a.handle.pairing_qr()).await.unwrap();

            a.accept.store(2, Ordering::SeqCst); // hold offers from Bob and Carol
            let p_b = b.dir.path().join("from_bob.txt");
            let p_c = c.dir.path().join("from_carol.txt");
            fs::write(&p_b, b"bob-payload").unwrap();
            fs::write(&p_c, b"carol-payload").unwrap();
            b.handle.send_files(a.handle.device_id(), vec![p_b]);
            let (tid_b, _, _) = wait_offer(&mut a.rx).await;
            c.handle.send_files(a.handle.device_id(), vec![p_c]);
            let (tid_c, _, _) = wait_offer(&mut a.rx).await;
            assert_ne!(tid_b, tid_c);

            // Dave (3rd distinct peer) hits the default limit of 2 -> busy.
            let auth_d = crate::trust::TrustStore::load_or_empty(d.dir.path())
                .unwrap()
                .find_by_id(&a.handle.device_id())
                .unwrap()
                .auth;
            let hello_d = HelloParams {
                name: "Dave".into(),
                device_id: d.handle.device_id(),
                auth: Some(auth_d),
                server_fp: Some(d.handle.fingerprint()),
                listen_port: d.handle.local_addr().port(),
            };
            let err = connect_and_send(
                a.handle.local_addr(),
                a.handle.fingerprint(),
                &hello_d,
                vec![],
                vec![],
                crate::transfer::SendOpts {
                    progress: None,
                    streams: 1,
                    block_size: crate::transfer::DEFAULT_BLOCK_SIZE,
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
            assert!(format!("{err:#}").contains("busy"), "{err:#}");

            // Accept both Bob and Carol; both transfers must succeed concurrently.
            a.handle.respond_offer(tid_b, true);
            a.handle.respond_offer(tid_c, true);
            let (ok_b, msg_b) = wait_finished(&mut b.rx, Direction::Outgoing).await;
            let (ok_c, msg_c) = wait_finished(&mut c.rx, Direction::Outgoing).await;
            assert!(ok_b, "{msg_b}");
            assert!(ok_c, "{msg_c}");
            assert_eq!(fs::read(a.downloads().join("from_bob.txt")).unwrap(), b"bob-payload");
            assert_eq!(fs::read(a.downloads().join("from_carol.txt")).unwrap(), b"carol-payload");
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn manual_addr_used_for_reachability_and_send() {
        tokio::time::timeout(Duration::from_secs(15), async {
            let dir_a = tempfile::tempdir().unwrap();
            let dir_a_path = dir_a.path().to_path_buf();
            let start_alice = |path: PathBuf| async move {
                let (etx, mut erx) = mpsc::unbounded_channel::<Event>();
                let mut cfg = ServiceConfig::new("Alice", path);
                cfg.bind = IpAddr::from([127, 0, 0, 1]);
                cfg.port = 0;
                cfg.advertise_ip = Some(IpAddr::from([127, 0, 0, 1]));
                cfg.enable_mdns = false;
                let handle = Service::start(cfg, etx).await.unwrap();
                let h = handle.clone();
                tokio::spawn(async move {
                    while let Some(ev) = erx.recv().await {
                        if let Event::Offer { transfer_id, .. } = ev {
                            h.respond_offer(transfer_id, true);
                        }
                    }
                });
                handle
            };

            let a1 = start_alice(dir_a_path.clone()).await;
            let mut b = start_node("Bob", false).await;
            b.handle.pair_with(&a1.pairing_qr()).await.unwrap();
            let alice_id = a1.device_id();
            let old_addr = a1.local_addr();
            // Shut down Alice and restart on the same config_dir with a fresh port
            // so Bob's stored last_addr points at a closed port.
            a1.shutdown();
            let a2 = start_alice(dir_a_path.clone()).await;
            let a2_addr = a2.local_addr();
            assert_ne!(old_addr, a2_addr, "restarted Alice must bind a fresh port");

            b.handle
                .set_peer_manual_addr(&alice_id, Some(a2_addr))
                .unwrap();
            let trusted = b.handle.trusted();
            assert_eq!(
                trusted.iter().find(|t| t.device_id == alice_id).unwrap().manual_addr,
                Some(a2_addr)
            );
            // Wait for PeersRefreshed after set_peer_manual_addr triggered refresh.
            loop {
                match b.rx.recv().await {
                    Some(Event::PeersRefreshed) => break,
                    Some(_) => {}
                    None => panic!("channel closed"),
                }
            }
            assert!(b.handle.peers().iter().any(|p| p.device_id == alice_id && p.trusted));

            let src = b.dir.path().join("vpn_drop.txt");
            fs::write(&src, b"over-tailscale").unwrap();
            b.handle.send_files(alice_id.clone(), vec![src]);
            let (ok, msg) = wait_finished(&mut b.rx, Direction::Outgoing).await;
            assert!(ok, "{msg}");
            assert_eq!(
                fs::read(dir_a_path.join("downloads").join("vpn_drop.txt")).unwrap(),
                b"over-tailscale"
            );

            // Clearing manual_addr persists.
            b.handle.set_peer_manual_addr(&alice_id, None).unwrap();
            assert!(b
                .handle
                .trusted()
                .iter()
                .find(|t| t.device_id == alice_id)
                .unwrap()
                .manual_addr
                .is_none());
            a2.shutdown();
        })
        .await
        .unwrap();
    }

    #[test]
    fn parse_manual_addr_variants() {
        assert_eq!(
            parse_manual_addr("100.64.0.5:48000").unwrap(),
            "100.64.0.5:48000".parse::<SocketAddr>().unwrap()
        );
        assert_eq!(
            parse_manual_addr("100.64.0.5").unwrap(),
            format!("100.64.0.5:{DEFAULT_PORT}").parse::<SocketAddr>().unwrap()
        );
        assert_eq!(
            parse_manual_addr("[fd7a:115c:a1e0::1]:49000").unwrap(),
            "[fd7a:115c:a1e0::1]:49000".parse::<SocketAddr>().unwrap()
        );
        assert_eq!(
            parse_manual_addr("fd7a:115c:a1e0::1").unwrap(),
            format!("[fd7a:115c:a1e0::1]:{DEFAULT_PORT}")
                .parse::<SocketAddr>()
                .unwrap()
        );
        assert!(parse_manual_addr("   ").is_err());
        assert!(parse_manual_addr("not-an-ip").is_err());
    }

    #[tokio::test]
    async fn v4_rolling_fd_window_150_files() {
        tokio::time::timeout(Duration::from_secs(20), async {
            let mut a = start_node("Alice", false).await;
            let mut b = start_node("Bob", false).await;
            b.handle.pair_with(&a.handle.pairing_qr()).await.unwrap();
            let batch_dir = b.dir.path().join("many_files");
            fs::create_dir_all(&batch_dir).unwrap();
            for i in 0..150usize {
                fs::write(
                    batch_dir.join(format!("f_{i:03}.txt")),
                    format!("hello aerodrop hyper-drop file #{i}\n").repeat(20),
                )
                .unwrap();
            }
            b.handle.send_files(a.handle.device_id(), vec![batch_dir]);
            let (ok, msg) = wait_finished(&mut b.rx, Direction::Outgoing).await;
            assert!(ok, "{msg}");
            let (ok_in, msg_in) = wait_finished(&mut a.rx, Direction::Incoming).await;
            assert!(ok_in, "{msg_in}");
            for i in 0..150usize {
                let p = a.downloads().join("many_files").join(format!("f_{i:03}.txt"));
                assert_eq!(
                    fs::read_to_string(&p).unwrap(),
                    format!("hello aerodrop hyper-drop file #{i}\n").repeat(20)
                );
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn cancel_transfer_cleans_up_partials() {
        use crate::transfer::TransferControl;

        struct BlockingSource {
            len: u64,
            gate: Arc<(Mutex<bool>, std::sync::Condvar)>,
        }
        impl BlockSource for BlockingSource {
            fn len(&self) -> u64 {
                self.len
            }
            fn read_at(&self, _offset: u64, buf: &mut [u8]) -> std::io::Result<usize> {
                let (lock, cv) = &*self.gate;
                let mut open = lock.lock().unwrap();
                while !*open {
                    open = cv.wait(open).unwrap();
                }
                buf.fill(0x55);
                Ok(buf.len())
            }
        }

        tokio::time::timeout(Duration::from_secs(15), async {
            let mut a = start_node("Alice", false).await;
            let qr = a.handle.pairing_qr();

            // 1. Sender-side TransferControl::cancel().
            let (_, hello, _) = paired_client(&a, "SenderCancel").await;
            let ctrl = Arc::new(TransferControl::new());
            ctrl.cancel();
            let err = connect_and_send(
                qr.addr,
                qr.fp,
                &hello,
                vec![Entry {
                    rel_path: "sender_cancelled.bin".into(),
                    is_dir: false,
                    size: 2 * 1024 * 1024,
                }],
                vec![Some(Arc::new(MemorySource::with_incompressible(2 * 1024 * 1024)))],
                crate::transfer::SendOpts {
                    progress: None,
                    streams: 1,
                    block_size: DEFAULT_BLOCK_SIZE,
                    control: Some(ctrl),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
            assert!(format!("{err:#}").contains("cancelled"), "{err:#}");
            let (ok_sc, msg_sc) = wait_finished(&mut a.rx, Direction::Incoming).await;
            assert!(!ok_sc, "expected failure on cancelled sender, got {msg_sc}");
            assert!(!a.downloads().join("sender_cancelled.bin").exists());
            assert!(walk_parts(&a.downloads()).is_empty());

            // 2. End-to-end cancel via receiver ServiceHandle while transfer is in flight.
            let gate = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
            let src = Arc::new(BlockingSource {
                len: 3 * 1024 * 1024,
                gate: gate.clone(),
            });
            let (_, mut hello2, _) = paired_client(&a, "Canceller").await;
            hello2.listen_port = 47820;
            let cancel_task = tokio::spawn(async move {
                connect_and_send(
                    qr.addr,
                    qr.fp,
                    &hello2,
                    vec![Entry {
                        rel_path: "cancelled.bin".into(),
                        is_dir: false,
                        size: 3 * 1024 * 1024,
                    }],
                    vec![Some(src as Arc<dyn BlockSource>)],
                    crate::transfer::SendOpts {
                        progress: None,
                        streams: 2,
                        block_size: DEFAULT_BLOCK_SIZE,
                        ..Default::default()
                    },
                )
                .await
            });
            let tid = loop {
                if let Event::TransferStarted {
                    transfer_id,
                    direction: Direction::Incoming,
                    ..
                } = a.rx.recv().await.expect("event channel open")
                {
                    break transfer_id;
                }
            };
            assert!(a.handle.cancel_transfer(tid));
            let (ok_c, msg_c) = wait_finished(&mut a.rx, Direction::Incoming).await;
            assert!(
                !ok_c && msg_c.contains("cancelled"),
                "expected cancelled finish, got ok={ok_c} msg={msg_c}"
            );
            {
                let (lock, cv) = &*gate;
                *lock.lock().unwrap() = true;
                cv.notify_all();
            }
            assert!(
                cancel_task.await.unwrap().is_err(),
                "sender must fail after receiver cancel"
            );
            assert!(!a.downloads().join("cancelled.bin").exists());
            assert!(
                walk_parts(&a.downloads()).is_empty(),
                "no .part left after cancel"
            );
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn startup_cleans_legacy_resume_dir() {
        let dir = tempfile::tempdir().unwrap();
        let dl = dir.path().join("downloads");
        let legacy = dl.join(".aerodrop-resume").join("deadbeef");
        fs::create_dir_all(&legacy).unwrap();
        fs::write(legacy.join("0.part"), b"stale-bytes").unwrap();
        fs::write(legacy.join("0.json"), b"{}").unwrap();
        let keep = dl.join("keep.txt");
        fs::write(&keep, b"real-file").unwrap();

        let (etx, _erx) = mpsc::unbounded_channel::<Event>();
        let mut cfg = ServiceConfig::new("Cleaner", dir.path().to_path_buf());
        cfg.bind = IpAddr::from([127, 0, 0, 1]);
        cfg.enable_mdns = false;
        let h = Service::start(cfg, etx).await.unwrap();
        assert!(!dl.join(".aerodrop-resume").exists(), "legacy dir removed");
        assert_eq!(fs::read(&keep).unwrap(), b"real-file");
        h.shutdown();
    }

    #[tokio::test]
    async fn finished_event_carries_transferred_filenames() {
        tokio::time::timeout(Duration::from_secs(15), async {
            let mut a = start_node("Alice", false).await;
            let mut b = start_node("Bob", false).await;
            b.handle.pair_with(&a.handle.pairing_qr()).await.unwrap();
            let p1 = b.dir.path().join("vacation_4k.mov");
            let p2 = b.dir.path().join("notes.md");
            fs::write(&p1, b"video-data").unwrap();
            fs::write(&p2, b"markdown-notes").unwrap();
            b.handle.send_files(a.handle.device_id(), vec![p1, p2]);

            let mut out_started_files = None;
            let mut out_finished_files = None;
            while let Some(ev) = b.rx.recv().await {
                match ev {
                    Event::TransferStarted {
                        direction: Direction::Outgoing,
                        files,
                        ..
                    } => out_started_files = Some(files),
                    Event::Finished {
                        direction: Direction::Outgoing,
                        ok,
                        files,
                        message,
                        ..
                    } => {
                        assert!(ok, "{message}");
                        out_finished_files = Some(files);
                        break;
                    }
                    _ => {}
                }
            }
            assert_eq!(
                out_started_files.unwrap(),
                vec!["vacation_4k.mov".to_string(), "notes.md".to_string()]
            );
            assert_eq!(
                out_finished_files.unwrap(),
                vec!["vacation_4k.mov".to_string(), "notes.md".to_string()]
            );

            let mut in_finished_files = None;
            while let Some(ev) = a.rx.recv().await {
                if let Event::Finished {
                    direction: Direction::Incoming,
                    ok,
                    files,
                    message,
                    ..
                } = ev
                {
                    assert!(ok, "{message}");
                    in_finished_files = Some(files);
                    break;
                }
            }
            assert_eq!(
                in_finished_files.unwrap(),
                vec!["vacation_4k.mov".to_string(), "notes.md".to_string()]
            );
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn rename_device_persists_and_updates_qr() {
        let dir = tempfile::tempdir().unwrap();
        let (etx, mut erx) = mpsc::unbounded_channel::<Event>();
        let mut cfg = ServiceConfig::new("OldName", dir.path().to_path_buf());
        cfg.bind = IpAddr::from([127, 0, 0, 1]);
        cfg.enable_mdns = false;
        let h = Service::start(cfg, etx).await.unwrap();
        assert_eq!(h.device_name(), "OldName");
        assert!(h.set_device_name("   ".into()).is_err());
        assert!(h.set_device_name("a".repeat(60)).is_err());
        let saved = h.set_device_name("  Studio Rig  ".into()).unwrap();
        assert_eq!(saved, "Studio Rig");
        assert_eq!(h.device_name(), "Studio Rig");
        assert_eq!(h.pairing_qr().name, "Studio Rig");

        let mut saw_qr = false;
        while let Ok(ev) = erx.try_recv() {
            if let Event::PairingQr(qr) = ev {
                if qr.name == "Studio Rig" {
                    saw_qr = true;
                }
            }
        }
        assert!(saw_qr, "rename must emit updated PairingQr");
        h.shutdown();

        // Reloading service from the same config_dir keeps the custom name.
        let (etx2, _erx2) = mpsc::unbounded_channel::<Event>();
        let mut cfg2 = ServiceConfig::new("FallbackOSName", dir.path().to_path_buf());
        cfg2.bind = IpAddr::from([127, 0, 0, 1]);
        cfg2.enable_mdns = false;
        let h2 = Service::start(cfg2, etx2).await.unwrap();
        assert_eq!(h2.device_name(), "Studio Rig");
        assert_eq!(h2.pairing_qr().name, "Studio Rig");
        h2.shutdown();
    }

    async fn wait_peers_refreshed(rx: &mut mpsc::UnboundedReceiver<Event>) {
        while let Some(ev) = rx.recv().await {
            if matches!(ev, Event::PeersRefreshed) {
                return;
            }
        }
        panic!("event channel closed before PeersRefreshed");
    }

    #[tokio::test]
    async fn refresh_peers_detects_online_offline_and_wrong_fingerprint() {
        tokio::time::timeout(Duration::from_secs(15), async {
            let mut a = start_node("Alice", false).await;
            let b = start_node("Bob", false).await;
            let c = start_node("Carol", false).await;
            b.handle.pair_with(&a.handle.pairing_qr()).await.unwrap();

            // Initially peers is empty because mDNS is disabled.
            assert!(a.handle.peers().is_empty());

            // Refresh discovers Bob via TLS-pinned probe to last_addr.
            a.handle.refresh_peers();
            wait_peers_refreshed(&mut a.rx).await;
            let peers = a.handle.peers();
            assert_eq!(peers.len(), 1);
            assert_eq!(peers[0].device_id, b.handle.device_id());
            assert!(peers[0].trusted);
            assert_eq!(peers[0].addr.port(), b.handle.local_addr().port());

            // Wrong fingerprint must fail TLS-pinned reachability check, matching fp succeeds.
            let carol_addr = c.handle.local_addr();
            let wrong_fp = [0xAAu8; 32];
            assert_eq!(
                probe_trusted_addrs(&[carol_addr], wrong_fp, Duration::from_secs(1)).await,
                None
            );
            assert_eq!(
                probe_trusted_addrs(&[carol_addr], c.handle.fingerprint(), Duration::from_secs(1))
                    .await,
                Some(carol_addr)
            );

            // Shut down Bob; refresh must mark Bob offline immediately.
            b.handle.shutdown();
            tokio::time::sleep(Duration::from_millis(50)).await;
            a.handle.refresh_peers();
            wait_peers_refreshed(&mut a.rx).await;
            assert!(
                a.handle.peers().is_empty(),
                "shut-down peer must be removed after refresh"
            );

            c.handle.shutdown();
            a.handle.shutdown();
        })
        .await
        .unwrap();
    }

    #[test]
    fn pick_best_lan_ip_prefers_physical_lan_over_vpn_and_virtual() {
        let wifi: IpAddr = "192.168.1.42".parse().unwrap();
        let eth: IpAddr = "192.168.1.50".parse().unwrap();
        let tailscale: IpAddr = "100.64.10.2".parse().unwrap();
        let docker: IpAddr = "172.17.0.1".parse().unwrap();
        let wsl: IpAddr = "172.24.16.1".parse().unwrap();
        let link_local_v4: IpAddr = "169.254.1.5".parse().unwrap();
        let link_local_v6: IpAddr = "fe80::1".parse().unwrap();

        let ifaces = vec![
            ("lo".into(), "127.0.0.1".parse().unwrap()),
            ("docker0".into(), docker),
            ("vEthernet (WSL)".into(), wsl),
            ("tailscale0".into(), tailscale),
            ("wlan0".into(), wifi),
            ("eth0".into(), link_local_v4),
            ("wlan0".into(), link_local_v6),
        ];
        // Even if default route goes through VPN/tunnel, prefer physical LAN.
        assert_eq!(pick_best_lan_ip(&ifaces, Some(tailscale)), Some(wifi));
        // Air-gapped / no default route still selects the physical LAN IP.
        assert_eq!(pick_best_lan_ip(&ifaces, None), Some(wifi));
        // Default route breaks ties between two physical LAN interfaces.
        let dual = vec![("wlan0".into(), wifi), ("eth0".into(), eth)];
        assert_eq!(pick_best_lan_ip(&dual, Some(eth)), Some(eth));
    }

    #[tokio::test]
    async fn shutdown_cancels_active_transfer_and_cleans_partials() {
        struct GateSource {
            len: u64,
            gate: Arc<(Mutex<bool>, std::sync::Condvar)>,
        }
        impl BlockSource for GateSource {
            fn len(&self) -> u64 {
                self.len
            }
            fn read_at(&self, _offset: u64, buf: &mut [u8]) -> std::io::Result<usize> {
                let (lock, cv) = &*self.gate;
                let mut open = lock.lock().unwrap();
                while !*open {
                    open = cv.wait(open).unwrap();
                }
                buf.fill(0x33);
                Ok(buf.len())
            }
        }

        tokio::time::timeout(Duration::from_secs(15), async {
            let mut a = start_node("Alice", false).await;
            let (_td, hello, _auth) = paired_client(&a, "sender").await;
            let qr = a.handle.pairing_qr();
            let gate = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
            let src = Arc::new(GateSource {
                len: 3 * 1024 * 1024,
                gate: gate.clone(),
            });
            let task = tokio::spawn(async move {
                connect_and_send(
                    qr.addr,
                    qr.fp,
                    &hello,
                    vec![Entry {
                        rel_path: "shutdown_part.bin".into(),
                        is_dir: false,
                        size: 3 * 1024 * 1024,
                    }],
                    vec![Some(src as Arc<dyn BlockSource>)],
                    crate::transfer::SendOpts {
                        progress: None,
                        streams: 2,
                        block_size: DEFAULT_BLOCK_SIZE,
                        ..Default::default()
                    },
                )
                .await
            });
            loop {
                if let Event::TransferStarted {
                    direction: Direction::Incoming,
                    ..
                } = a.rx.recv().await.expect("event channel open")
                {
                    break;
                }
            }
            let h = a.handle.clone();
            tokio::task::spawn_blocking(move || h.shutdown_and_wait(Duration::from_secs(2)))
                .await
                .unwrap();
            {
                let (lock, cv) = &*gate;
                *lock.lock().unwrap() = true;
                cv.notify_all();
            }
            assert!(task.await.unwrap().is_err());
            assert!(!a.downloads().join("shutdown_part.bin").exists());
            assert!(walk_parts(&a.downloads()).is_empty());
        })
        .await
        .unwrap();
    }

    #[test]
    fn organized_receive_dir_handles_flat_device_and_date() {
        let base = Path::new("/tmp/downloads");
        assert_eq!(
            organized_receive_dir(base, OrganizeMode::Flat, "Alice:PC?", "2027-01-02"),
            base
        );
        assert_eq!(
            organized_receive_dir(base, OrganizeMode::ByDevice, "Alice:PC?", "2027-01-02"),
            base.join("AlicePC")
        );
        assert_eq!(
            organized_receive_dir(base, OrganizeMode::ByDevice, "CON", "2027-01-02"),
            base.join("_CON")
        );
        assert_eq!(
            organized_receive_dir(base, OrganizeMode::ByDate, "Alice", "2027-01-02"),
            base.join("2027-01-02")
        );
    }

    #[tokio::test]
    async fn text_drop_auto_accept_manual_and_decline() {
        let mut a = start_node("Alice", false).await;
        let mut b = start_node("Bob", false).await;
        b.handle.pair_with(&a.handle.pairing_qr()).await.unwrap();

        // Manual accept
        b.handle.send_text(a.handle.device_id(), "hello world".into());
        let offer_id = loop {
            if let Event::TextOffer {
                transfer_id,
                preview,
                byte_len,
                ..
            } = a.rx.recv().await.unwrap()
            {
                assert_eq!(preview, "hello world");
                assert_eq!(byte_len, 11);
                break transfer_id;
            }
        };
        a.handle.respond_offer(offer_id, true);
        loop {
            if let Event::TextReceived { text, .. } = a.rx.recv().await.unwrap() {
                assert_eq!(text, "hello world");
                break;
            }
        }
        loop {
            if let Event::TextSent { ok, .. } = b.rx.recv().await.unwrap() {
                assert!(ok);
                break;
            }
        }

        // Manual decline
        b.handle.send_text(a.handle.device_id(), "nope".into());
        let decline_id = loop {
            if let Event::TextOffer { transfer_id, .. } = a.rx.recv().await.unwrap() {
                break transfer_id;
            }
        };
        a.handle.respond_offer(decline_id, false);
        loop {
            if let Event::TextSent { ok, message, .. } = b.rx.recv().await.unwrap() {
                assert!(!ok);
                assert_eq!(message, "declined");
                break;
            }
        }

        // Auto-accept skips TextOffer
        a.handle.set_auto_accept(&b.handle.device_id(), true).unwrap();
        b.handle.send_text(a.handle.device_id(), "https://example.com".into());
        loop {
            match a.rx.recv().await.unwrap() {
                Event::TextOffer { .. } => panic!("unexpected TextOffer with auto_accept"),
                Event::TextReceived { text, .. } => {
                    assert_eq!(text, "https://example.com");
                    break;
                }
                _ => {}
            }
        }
        loop {
            if let Event::TextSent { ok, .. } = b.rx.recv().await.unwrap() {
                assert!(ok);
                break;
            }
        }

        // Reject empty and oversized locally
        b.handle.send_text(a.handle.device_id(), "   ".into());
        loop {
            if let Event::TextSent { ok, .. } = b.rx.recv().await.unwrap() {
                assert!(!ok);
                break;
            }
        }
        b.handle
            .send_text(a.handle.device_id(), "x".repeat(MAX_TEXT_DROP_BYTES + 1));
        loop {
            if let Event::TextSent { ok, .. } = b.rx.recv().await.unwrap() {
                assert!(!ok);
                break;
            }
        }

        a.handle.shutdown();
        b.handle.shutdown();
    }

    #[tokio::test]
    async fn runtime_downloads_dir_and_organize_mode_route_files() {
        let mut a = start_node("Alice", false).await;
        let b = start_node("Bob", false).await;
        b.handle.pair_with(&a.handle.pairing_qr()).await.unwrap();
        a.handle.set_auto_accept(&b.handle.device_id(), true).unwrap();

        let custom_dir = tempfile::tempdir().unwrap();
        a.handle.set_downloads_dir(custom_dir.path().to_path_buf());
        a.handle.set_organize_mode(OrganizeMode::ByDevice);

        let src_dir = tempfile::tempdir().unwrap();
        let src_file = src_dir.path().join("note.txt");
        std::fs::write(&src_file, b"routed payload").unwrap();

        b.handle.send_files(a.handle.device_id(), vec![src_file]);
        loop {
            if let Event::Finished {
                direction: Direction::Incoming,
                ok,
                ..
            } = a.rx.recv().await.unwrap()
            {
                assert!(ok);
                break;
            }
        }
        let landed = custom_dir.path().join("Bob").join("note.txt");
        assert_eq!(std::fs::read(landed).unwrap(), b"routed payload");

        a.handle.shutdown();
        b.handle.shutdown();
    }

    #[tokio::test]
    async fn service_web_drop_start_download_upload_and_stop() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut a = start_node("Alice", false).await;
        let src_dir = tempfile::tempdir().unwrap();
        let shared = src_dir.path().join("notes.txt");
        std::fs::write(&shared, b"guest-download-data").unwrap();

        let info = a.handle.start_web_drop(vec![shared], true).unwrap();
        assert_eq!(info.files_count, 1);
        assert!(a.handle.web_drop_info().is_some());
        loop {
            if matches!(a.rx.recv().await, Some(Event::WebDropStarted(_))) {
                break;
            }
        }

        // Download file 0 over loopback.
        let mut s = tokio::net::TcpStream::connect(info.addr).await.unwrap();
        let req = format!(
            "GET /s/{}/file/0 HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
            info.token
        );
        s.write_all(req.as_bytes()).await.unwrap();
        let mut dl = Vec::new();
        s.read_to_end(&mut dl).await.unwrap();
        assert!(String::from_utf8_lossy(&dl).ends_with("guest-download-data"));
        loop {
            if matches!(
                a.rx.recv().await,
                Some(Event::WebDropActivity {
                    direction: Direction::Outgoing,
                    bytes: 19,
                    ..
                })
            ) {
                break;
            }
        }

        // Upload a file back.
        let mut u = tokio::net::TcpStream::connect(info.addr).await.unwrap();
        let body = b"from-browser";
        let ureq = format!(
            "POST /s/{}/upload HTTP/1.1\r\nHost: x\r\nX-File-Name: browser.txt\r\nContent-Length: {}\r\n\r\n",
            info.token,
            body.len()
        );
        u.write_all(ureq.as_bytes()).await.unwrap();
        u.write_all(body).await.unwrap();
        u.flush().await.unwrap();
        let mut uresp = Vec::new();
        u.read_to_end(&mut uresp).await.unwrap();
        assert!(String::from_utf8_lossy(&uresp).starts_with("HTTP/1.1 200 OK"));
        assert_eq!(
            std::fs::read(a.downloads().join("browser.txt")).unwrap(),
            b"from-browser"
        );
        loop {
            if matches!(
                a.rx.recv().await,
                Some(Event::WebDropActivity {
                    direction: Direction::Incoming,
                    bytes: 12,
                    ..
                })
            ) {
                break;
            }
        }

        a.handle.stop_web_drop();
        assert!(a.handle.web_drop_info().is_none());
        loop {
            if matches!(
                a.rx.recv().await,
                Some(Event::WebDropStopped { ref reason }) if reason == "stopped"
            ) {
                break;
            }
        }
        a.handle.shutdown();
    }

    fn nearby_peer_for(node: &Node) -> PeerInfo {
        PeerInfo {
            device_id: node.handle.device_id(),
            name: node.handle.device_name(),
            addr: node.handle.local_addr(),
            addrs: vec![node.handle.local_addr()],
            server_fp: Some(node.handle.fingerprint()),
            trusted: false,
        }
    }

    #[test]
    fn verification_code_is_symmetric_and_four_digits() {
        let a = [1u8; 32];
        let b = [2u8; 32];
        let c = [3u8; 32];
        let ab = compute_verification_code(&a, &b);
        let ba = compute_verification_code(&b, &a);
        let ac = compute_verification_code(&a, &c);
        assert_eq!(ab, ba);
        assert_eq!(ab.len(), 4);
        assert!(ab.chars().all(|ch| ch.is_ascii_digit()));
        assert_ne!(ab, ac);
    }

    #[tokio::test]
    async fn unpaired_nearby_file_and_text_accept_once_does_not_trust() {
        tokio::time::timeout(Duration::from_secs(15), async {
            let mut a = start_node("Alice", false).await;
            let mut b = start_node("Bob", false).await;
            a.accept.store(2, Ordering::SeqCst);
            b.handle.inject_peer_for_test(nearby_peer_for(&a));

            let expected_code =
                compute_verification_code(&a.handle.fingerprint(), &b.handle.fingerprint());

            let src = b.dir.path().join("nearby.txt");
            fs::write(&src, b"zero-pair payload").unwrap();
            b.handle.send_files(a.handle.device_id(), vec![src]);

            let (tid, is_paired, code) = loop {
                if let Event::Offer {
                    transfer_id,
                    is_paired,
                    verification_code,
                    ..
                } = a.rx.recv().await.unwrap()
                {
                    break (transfer_id, is_paired, verification_code);
                }
            };
            assert!(!is_paired);
            assert_eq!(code.as_deref(), Some(expected_code.as_str()));

            a.handle.respond_offer_with_trust(tid, true, false);
            let (ok, msg) = wait_finished(&mut b.rx, Direction::Outgoing).await;
            assert!(ok, "{msg}");
            assert_eq!(
                fs::read(a.downloads().join("nearby.txt")).unwrap(),
                b"zero-pair payload"
            );

            // Text drop without pairing.
            b.handle.send_text(a.handle.device_id(), "hi nearby".into());
            let (ttid, t_paired, t_code) = loop {
                if let Event::TextOffer {
                    transfer_id,
                    is_paired,
                    verification_code,
                    ..
                } = a.rx.recv().await.unwrap()
                {
                    break (transfer_id, is_paired, verification_code);
                }
            };
            assert!(!t_paired);
            assert_eq!(t_code.as_deref(), Some(expected_code.as_str()));
            a.handle.respond_offer_with_trust(ttid, true, false);

            loop {
                if let Event::TextSent { ok, message, .. } = b.rx.recv().await.unwrap() {
                    assert!(ok, "{message}");
                    break;
                }
            }
            assert!(a.handle.trusted().is_empty());
            assert!(b.handle.trusted().is_empty());
            a.handle.shutdown();
            b.handle.shutdown();
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn unpaired_nearby_accept_and_trust_pairs_both_sides() {
        tokio::time::timeout(Duration::from_secs(15), async {
            let mut a = start_node("Alice", false).await;
            let mut b = start_node("Bob", false).await;
            a.accept.store(2, Ordering::SeqCst);
            b.handle.inject_peer_for_test(nearby_peer_for(&a));

            let src1 = b.dir.path().join("first.txt");
            fs::write(&src1, b"first").unwrap();
            b.handle.send_files(a.handle.device_id(), vec![src1]);

            let tid = wait_offer(&mut a.rx).await.0;
            a.handle.respond_offer_with_trust(tid, true, true);

            let (ok, msg) = wait_finished(&mut b.rx, Direction::Outgoing).await;
            assert!(ok, "{msg}");

            assert_eq!(a.handle.trusted().len(), 1);
            assert_eq!(b.handle.trusted().len(), 1);

            // Switch Alice to PairedOnly and verify Bob can still send files and text.
            a.handle.set_receive_mode(ReceiveMode::PairedOnly);
            a.accept.store(1, Ordering::SeqCst);

            let src2 = b.dir.path().join("second.txt");
            fs::write(&src2, b"second").unwrap();
            b.handle.send_files(a.handle.device_id(), vec![src2]);
            let (ok2, msg2) = wait_finished(&mut b.rx, Direction::Outgoing).await;
            assert!(ok2, "{msg2}");
            assert_eq!(fs::read(a.downloads().join("second.txt")).unwrap(), b"second");

            a.handle.set_auto_accept(&b.handle.device_id(), true).unwrap();
            b.handle.send_text(a.handle.device_id(), "paired now".into());
            loop {
                if let Event::TextSent { ok, message, .. } = b.rx.recv().await.unwrap() {
                    assert!(ok, "{message}");
                    break;
                }
            }
            a.handle.shutdown();
            b.handle.shutdown();
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn unpaired_text_accept_and_trust_pairs_both_sides() {
        tokio::time::timeout(Duration::from_secs(15), async {
            let mut a = start_node("Alice", false).await;
            let mut b = start_node("Bob", false).await;
            b.handle.inject_peer_for_test(nearby_peer_for(&a));

            b.handle.send_text(a.handle.device_id(), "pair me".into());
            let tid = loop {
                if let Event::TextOffer {
                    transfer_id,
                    is_paired,
                    ..
                } = a.rx.recv().await.unwrap()
                {
                    assert!(!is_paired);
                    break transfer_id;
                }
            };
            a.handle.respond_offer_with_trust(tid, true, true);
            loop {
                if let Event::TextSent { ok, message, .. } = b.rx.recv().await.unwrap() {
                    assert!(ok, "{message}");
                    break;
                }
            }
            assert_eq!(a.handle.trusted().len(), 1);
            assert_eq!(b.handle.trusted().len(), 1);
            a.handle.shutdown();
            b.handle.shutdown();
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn receive_mode_paired_only_rejects_unpaired_no_offer() {
        tokio::time::timeout(Duration::from_secs(15), async {
            let mut a = start_node("Alice", false).await;
            let mut b = start_node("Bob", false).await;
            a.handle.set_receive_mode(ReceiveMode::PairedOnly);
            b.handle.inject_peer_for_test(nearby_peer_for(&a));

            let src = b.dir.path().join("blocked.txt");
            fs::write(&src, b"nope").unwrap();
            b.handle.send_files(a.handle.device_id(), vec![src]);
            let (ok, msg) = wait_finished(&mut b.rx, Direction::Outgoing).await;
            assert!(!ok);
            assert!(msg.contains("paired devices"), "unexpected msg: {msg}");

            b.handle.send_text(a.handle.device_id(), "blocked".into());
            loop {
                if let Event::TextSent { ok, message, .. } = b.rx.recv().await.unwrap() {
                    assert!(!ok);
                    assert!(
                        message.contains("paired devices"),
                        "unexpected msg: {message}"
                    );
                    break;
                }
            }
            assert_no_offer(&mut a.rx, Duration::from_millis(250)).await;
            a.handle.shutdown();
            b.handle.shutdown();
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn receive_mode_ten_min_auto_reverts_to_paired_only() {
        tokio::time::timeout(Duration::from_secs(15), async {
            let mut a = start_node("Alice", false).await;
            let mut b = start_node("Bob", false).await;
            b.handle.inject_peer_for_test(nearby_peer_for(&a));

            a.handle
                .set_receive_mode_for_test(ReceiveMode::EveryoneTenMin, Duration::from_millis(120));
            loop {
                if matches!(
                    a.rx.recv().await,
                    Some(Event::ReceiveModeChanged {
                        mode: ReceiveMode::EveryoneTenMin,
                        expires_at_secs: Some(_),
                    })
                ) {
                    break;
                }
            }
            loop {
                if matches!(
                    a.rx.recv().await,
                    Some(Event::ReceiveModeChanged {
                        mode: ReceiveMode::PairedOnly,
                        expires_at_secs: None,
                    })
                ) {
                    break;
                }
            }
            assert_eq!(a.handle.receive_mode(), ReceiveMode::PairedOnly);

            let src = b.dir.path().join("late.txt");
            fs::write(&src, b"too late").unwrap();
            b.handle.send_files(a.handle.device_id(), vec![src]);
            let (ok, msg) = wait_finished(&mut b.rx, Direction::Outgoing).await;
            assert!(!ok);
            assert!(msg.contains("paired devices"), "unexpected msg: {msg}");
            a.handle.shutdown();
            b.handle.shutdown();
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn unpaired_spoofed_trusted_device_id_rejected() {
        tokio::time::timeout(Duration::from_secs(15), async {
            let mut a = start_node("Alice", false).await;
            let b = start_node("Bob", false).await;
            let c = start_node("Carol", false).await;
            b.handle.pair_with(&a.handle.pairing_qr()).await.unwrap();
            a.handle.set_auto_accept(&b.handle.device_id(), true).unwrap();

            // Mallory impersonates Bob's device_id with her own fingerprint and auth: None.
            let spoof = HelloParams {
                name: "Mallory".into(),
                device_id: b.handle.device_id(),
                auth: None,
                server_fp: Some(c.handle.fingerprint()),
                listen_port: c.handle.local_addr().port(),
            };
            let mut s = tls_client(a.handle.local_addr(), a.handle.fingerprint())
                .await
                .unwrap();
            write_message(&mut s, &spoof.message(None)).await.unwrap();
            match read_message(&mut s).await.unwrap() {
                Message::Done { ok: false, message } => {
                    assert_eq!(message.as_deref(), Some("unauthorized"));
                }
                other => panic!("expected unauthorized Done, got {other:?}"),
            }
            assert_no_offer(&mut a.rx, Duration::from_millis(200)).await;

            // Even with Bob's real fingerprint and auto_accept = true, auth: None MUST prompt.
            a.accept.store(2, Ordering::SeqCst);
            let bob_unauth = HelloParams {
                name: "Bob".into(),
                device_id: b.handle.device_id(),
                auth: None,
                server_fp: Some(b.handle.fingerprint()),
                listen_port: b.handle.local_addr().port(),
            };
            let mut s2 = tls_client(a.handle.local_addr(), a.handle.fingerprint())
                .await
                .unwrap();
            write_message(&mut s2, &bob_unauth.message(None))
                .await
                .unwrap();
            write_message(
                &mut s2,
                &Message::Offer {
                    entries: vec![Entry {
                        rel_path: "check.txt".into(),
                        is_dir: false,
                        size: 5,
                    }],
                    block_size: DEFAULT_BLOCK_SIZE,
                },
            )
            .await
            .unwrap();
            let (tid, is_paired) = loop {
                if let Event::Offer {
                    transfer_id,
                    is_paired,
                    ..
                } = a.rx.recv().await.unwrap()
                {
                    break (transfer_id, is_paired);
                }
            };
            assert!(!is_paired);
            a.handle.respond_offer(tid, false);
            a.handle.shutdown();
            b.handle.shutdown();
            c.handle.shutdown();
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn accept_dest_override_and_peer_receive_dir() {
        tokio::time::timeout(Duration::from_secs(15), async {
            let mut a = start_node("Alice", false).await;
            let b = start_node("Bob", false).await;
            b.handle.pair_with(&a.handle.pairing_qr()).await.unwrap();
            let bob_id = b.handle.device_id();

            let custom_dir = a.dir.path().join("from_bob");
            a.handle
                .set_peer_receive_dir(&bob_id, Some(custom_dir.clone()))
                .unwrap();
            a.accept.store(2, Ordering::SeqCst);

            let f1 = b.dir.path().join("one.txt");
            fs::write(&f1, b"custom-dest").unwrap();
            b.handle.send_files(a.handle.device_id(), vec![f1]);
            let (tid1, _, _) = wait_offer(&mut a.rx).await;
            a.handle.respond_offer(tid1, true);
            let (ok1, msg1) = wait_finished(&mut a.rx, Direction::Incoming).await;
            assert!(ok1, "{msg1}");
            assert_eq!(fs::read(custom_dir.join("one.txt")).unwrap(), b"custom-dest");

            let override_dir = a.dir.path().join("one_off");
            let f2 = b.dir.path().join("two.txt");
            fs::write(&f2, b"override-dest").unwrap();
            b.handle.send_files(a.handle.device_id(), vec![f2]);
            let (tid2, _, _) = wait_offer(&mut a.rx).await;
            a.handle
                .respond_offer_with_options(tid2, true, false, Some(override_dir.clone()));
            let (ok2, msg2) = wait_finished(&mut a.rx, Direction::Incoming).await;
            assert!(ok2, "{msg2}");
            assert_eq!(
                fs::read(override_dir.join("two.txt")).unwrap(),
                b"override-dest"
            );

            a.handle.shutdown();
            b.handle.shutdown();
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn dnd_rejects_offers_and_pair_with_uri_roundtrips() {
        tokio::time::timeout(Duration::from_secs(15), async {
            let mut a = start_node("Alice", false).await;
            let mut b = start_node("Bob", false).await;

            let uri = a.handle.pairing_qr().uri;
            b.handle.pair_with_uri(&uri).unwrap();
            loop {
                if let Event::Paired(info) = b.rx.recv().await.unwrap() {
                    assert_eq!(info.device_id, a.handle.device_id());
                    break;
                }
            }

            a.handle.set_dnd(true);
            assert!(a.handle.is_dnd());
            let src = b.dir.path().join("quiet.txt");
            fs::write(&src, b"shh").unwrap();
            b.handle.send_files(a.handle.device_id(), vec![src]);
            let (ok, msg) = wait_finished(&mut b.rx, Direction::Outgoing).await;
            assert!(!ok);
            assert!(msg.contains("Do Not Disturb"), "unexpected msg: {msg}");
            assert_no_offer(&mut a.rx, Duration::from_millis(150)).await;

            a.handle.set_dnd(false);
            let src2 = b.dir.path().join("awake.txt");
            fs::write(&src2, b"hi").unwrap();
            b.handle.send_files(a.handle.device_id(), vec![src2]);
            let (ok2, msg2) = wait_finished(&mut b.rx, Direction::Outgoing).await;
            assert!(ok2, "{msg2}");

            a.handle.shutdown();
            b.handle.shutdown();
        })
        .await
        .unwrap();
    }
}
