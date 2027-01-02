use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, PartialEq)]
pub struct TrustedDevice {
    pub device_id: String,
    pub name: String,
    pub server_fp: [u8; 32],
    pub auth: [u8; 32],
    pub last_addr: Option<SocketAddr>,
    pub manual_addr: Option<SocketAddr>,
    pub added_at_secs: u64,
    pub auto_accept: bool,
    pub receive_dir: Option<PathBuf>,
    pub auto_copy_text: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredAddr {
    ip: String,
    port: u16,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredDevice {
    device_id: String,
    name: String,
    server_fp: String,
    auth: String,
    last_addr: Option<StoredAddr>,
    #[serde(default)]
    manual_addr: Option<StoredAddr>,
    added_at_secs: u64,
    #[serde(default)]
    auto_accept: bool,
    #[serde(default)]
    receive_dir: Option<String>,
    #[serde(default)]
    auto_copy_text: bool,
}

fn ct_eq_32(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let mut diff = 0u8;
    for i in 0..32 {
        diff |= a[i] ^ b[i];
    }
    std::hint::black_box(diff) == 0
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

impl TrustedDevice {
    pub fn new(
        device_id: String,
        name: String,
        server_fp: [u8; 32],
        auth: [u8; 32],
        last_addr: Option<SocketAddr>,
    ) -> Self {
        Self {
            device_id,
            name,
            server_fp,
            auth,
            last_addr,
            manual_addr: None,
            added_at_secs: now_secs(),
            auto_accept: false,
            receive_dir: None,
            auto_copy_text: false,
        }
    }
    fn to_stored(&self) -> StoredDevice {
        StoredDevice {
            device_id: self.device_id.clone(),
            name: self.name.clone(),
            server_fp: hex::encode(self.server_fp),
            auth: hex::encode(self.auth),
            last_addr: self.last_addr.map(|a| StoredAddr {
                ip: a.ip().to_string(),
                port: a.port(),
            }),
            manual_addr: self.manual_addr.map(|a| StoredAddr {
                ip: a.ip().to_string(),
                port: a.port(),
            }),
            added_at_secs: self.added_at_secs,
            auto_accept: self.auto_accept,
            receive_dir: self
                .receive_dir
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned()),
            auto_copy_text: self.auto_copy_text,
        }
    }
    fn from_stored(s: StoredDevice) -> Option<Self> {
        let fp: Vec<u8> = hex::decode(&s.server_fp).ok()?;
        let auth: Vec<u8> = hex::decode(&s.auth).ok()?;
        Some(Self {
            device_id: s.device_id,
            name: s.name,
            server_fp: fp.try_into().ok()?,
            auth: auth.try_into().ok()?,
            last_addr: s
                .last_addr
                .and_then(|a| a.ip.parse::<std::net::IpAddr>().ok().map(|ip| SocketAddr::new(ip, a.port))),
            manual_addr: s
                .manual_addr
                .and_then(|a| a.ip.parse::<std::net::IpAddr>().ok().map(|ip| SocketAddr::new(ip, a.port))),
            added_at_secs: s.added_at_secs,
            auto_accept: s.auto_accept,
            receive_dir: s
                .receive_dir
                .map(|r| r.trim().to_string())
                .filter(|r| !r.is_empty())
                .map(PathBuf::from),
            auto_copy_text: s.auto_copy_text,
        })
    }
}

pub struct TrustStore {
    path: PathBuf,
    devices: Mutex<Vec<TrustedDevice>>,
}

impl TrustStore {
    pub fn load_or_empty(config_dir: &Path) -> Result<Self> {
        std::fs::create_dir_all(config_dir)?;
        let path = config_dir.join("trusted.json");
        let devices = if path.exists() {
            let text = std::fs::read_to_string(&path)?;
            if text.trim().is_empty() {
                Vec::new()
            } else {
                let stored: Vec<StoredDevice> = match serde_json::from_str(&text) {
                    Ok(v) => v,
                    Err(_) => {
                        let backup = config_dir.join(format!("trusted.json.corrupt.{}", now_secs()));
                        let _ = std::fs::copy(&path, &backup);
                        Vec::new()
                    }
                };
                stored
                    .into_iter()
                    .filter_map(Self::from_stored_helper)
                    .collect()
            }
        } else {
            Vec::new()
        };
        Ok(Self {
            path,
            devices: Mutex::new(devices),
        })
    }

    fn from_stored_helper(s: StoredDevice) -> Option<TrustedDevice> {
        TrustedDevice::from_stored(s)
    }

    fn save_locked(&self, devices: &[TrustedDevice]) -> Result<()> {
        let stored: Vec<StoredDevice> = devices.iter().map(|d| d.to_stored()).collect();
        let text = serde_json::to_string_pretty(&stored)?;
        crate::identity::write_secret_file(&self.path, text.as_bytes())
    }

    pub fn save(&self) -> Result<()> {
        let guard = self.devices.lock().unwrap();
        self.save_locked(&guard)
    }

    pub fn upsert(&self, mut device: TrustedDevice) -> Result<()> {
        let mut guard = self.devices.lock().unwrap();
        if let Some(existing) = guard.iter_mut().find(|d| d.device_id == device.device_id) {
            device.added_at_secs = existing.added_at_secs;
            *existing = device;
        } else {
            guard.push(device);
        }
        self.save_locked(&guard)
    }

    /// Update only `name` and/or `last_addr` for an existing trusted device
    /// without overwriting `auto_accept` or resurrecting a removed device.
    pub fn update_peer_metadata(
        &self,
        device_id: &str,
        new_name: Option<String>,
        new_last_addr: Option<SocketAddr>,
    ) -> Result<bool> {
        let mut guard = self.devices.lock().unwrap();
        let Some(existing) = guard.iter_mut().find(|d| d.device_id == device_id) else {
            return Ok(false);
        };
        let mut dirty = false;
        if let Some(name) = new_name {
            if existing.name != name {
                existing.name = name;
                dirty = true;
            }
        }
        if let Some(addr) = new_last_addr {
            if existing.last_addr != Some(addr) {
                existing.last_addr = Some(addr);
                dirty = true;
            }
        }
        if dirty {
            self.save_locked(&guard)?;
        }
        Ok(dirty)
    }

    pub fn set_auto_accept(&self, device_id: &str, auto_accept: bool) -> Result<bool> {
        let mut guard = self.devices.lock().unwrap();
        let Some(d) = guard.iter_mut().find(|d| d.device_id == device_id) else {
            return Ok(false);
        };
        d.auto_accept = auto_accept;
        self.save_locked(&guard)?;
        Ok(true)
    }

    pub fn set_manual_addr(
        &self,
        device_id: &str,
        manual_addr: Option<SocketAddr>,
    ) -> Result<bool> {
        let mut guard = self.devices.lock().unwrap();
        let Some(d) = guard.iter_mut().find(|d| d.device_id == device_id) else {
            return Ok(false);
        };
        if d.manual_addr != manual_addr {
            d.manual_addr = manual_addr;
            self.save_locked(&guard)?;
        }
        Ok(true)
    }

    pub fn set_receive_dir(
        &self,
        device_id: &str,
        receive_dir: Option<PathBuf>,
    ) -> Result<bool> {
        let normalized = receive_dir.filter(|p| !p.as_os_str().is_empty());
        let mut guard = self.devices.lock().unwrap();
        let Some(d) = guard.iter_mut().find(|d| d.device_id == device_id) else {
            return Ok(false);
        };
        if d.receive_dir != normalized {
            d.receive_dir = normalized;
            self.save_locked(&guard)?;
        }
        Ok(true)
    }

    pub fn set_auto_copy_text(&self, device_id: &str, auto_copy_text: bool) -> Result<bool> {
        let mut guard = self.devices.lock().unwrap();
        let Some(d) = guard.iter_mut().find(|d| d.device_id == device_id) else {
            return Ok(false);
        };
        if d.auto_copy_text != auto_copy_text {
            d.auto_copy_text = auto_copy_text;
            self.save_locked(&guard)?;
        }
        Ok(true)
    }

    pub fn remove(&self, device_id: &str) -> Result<bool> {
        let mut guard = self.devices.lock().unwrap();
        let before = guard.len();
        guard.retain(|d| d.device_id != device_id);
        let removed = guard.len() != before;
        if removed {
            self.save_locked(&guard)?;
        }
        Ok(removed)
    }

    pub fn find_by_auth(&self, auth: &[u8; 32]) -> Option<TrustedDevice> {
        self.devices
            .lock()
            .unwrap()
            .iter()
            .find(|d| ct_eq_32(&d.auth, auth))
            .cloned()
    }

    pub fn find_by_id(&self, device_id: &str) -> Option<TrustedDevice> {
        self.devices
            .lock()
            .unwrap()
            .iter()
            .find(|d| d.device_id == device_id)
            .cloned()
    }

    pub fn list(&self) -> Vec<TrustedDevice> {
        self.devices.lock().unwrap().clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::SocketAddr;

    #[test]
    fn persistence_upsert_remove_find_by_auth() {
        let td = tempfile::tempdir().unwrap();
        let addr: SocketAddr = "192.168.1.5:47820".parse().unwrap();
        let d = TrustedDevice::new("id1".into(), "One".into(), [1u8; 32], [2u8; 32], Some(addr));
        {
            let store = TrustStore::load_or_empty(td.path()).unwrap();
            assert!(store.list().is_empty());
            store.upsert(d.clone()).unwrap();
            assert_eq!(store.find_by_auth(&[2u8; 32]).unwrap().device_id, "id1");
            assert!(store.find_by_auth(&[9u8; 32]).is_none());
        }
        // reload from disk
        let store = TrustStore::load_or_empty(td.path()).unwrap();
        let got = store.find_by_id("id1").unwrap();
        assert_eq!(got.name, "One");
        assert_eq!(got.server_fp, [1u8; 32]);
        assert_eq!(got.auth, [2u8; 32]);
        assert_eq!(got.last_addr, Some(addr));
        assert!(td.path().join("trusted.json").exists());
        // upsert replaces, keeps one entry
        let mut d2 = d.clone();
        d2.name = "Uno".into();
        store.upsert(d2).unwrap();
        assert_eq!(store.list().len(), 1);
        assert_eq!(store.list()[0].name, "Uno");
        assert!(store.remove("id1").unwrap());
        assert!(store.list().is_empty());
        assert!(!store.remove("id1").unwrap());
    }

    #[test]
    fn legacy_json_without_auto_accept_loads_false() {
        let td = tempfile::tempdir().unwrap();
        let legacy = r#"[{
            "device_id": "id1",
            "name": "One",
            "server_fp": "0101010101010101010101010101010101010101010101010101010101010101",
            "auth": "0202020202020202020202020202020202020202020202020202020202020202",
            "last_addr": null,
            "added_at_secs": 42
        }]"#;
        std::fs::write(td.path().join("trusted.json"), legacy).unwrap();
        let store = TrustStore::load_or_empty(td.path()).unwrap();
        let got = store.find_by_id("id1").unwrap();
        assert!(!got.auto_accept);
        assert!(got.receive_dir.is_none());
        assert!(!got.auto_copy_text);
        assert_eq!(got.added_at_secs, 42);
    }

    #[test]
    fn receive_dir_and_auto_copy_text_roundtrip() {
        let td = tempfile::tempdir().unwrap();
        let store = TrustStore::load_or_empty(td.path()).unwrap();
        store
            .upsert(TrustedDevice::new(
                "dev1".into(),
                "Laptop".into(),
                [5u8; 32],
                [6u8; 32],
                None,
            ))
            .unwrap();
        let custom = PathBuf::from("D:/PhonePhotos");
        assert!(store.set_receive_dir("dev1", Some(custom.clone())).unwrap());
        assert!(store.set_auto_copy_text("dev1", true).unwrap());
        assert!(!store.set_receive_dir("missing", Some(custom.clone())).unwrap());
        assert!(!store.set_auto_copy_text("missing", true).unwrap());

        let reloaded = TrustStore::load_or_empty(td.path()).unwrap();
        let d = reloaded.find_by_id("dev1").unwrap();
        assert_eq!(d.receive_dir.as_deref(), Some(custom.as_path()));
        assert!(d.auto_copy_text);

        assert!(reloaded.set_receive_dir("dev1", None).unwrap());
        assert!(reloaded.set_auto_copy_text("dev1", false).unwrap());
        let reloaded2 = TrustStore::load_or_empty(td.path()).unwrap();
        let d2 = reloaded2.find_by_id("dev1").unwrap();
        assert!(d2.receive_dir.is_none());
        assert!(!d2.auto_copy_text);
    }

    #[test]
    fn auto_accept_roundtrip_and_set_persists() {
        let td = tempfile::tempdir().unwrap();
        let d = TrustedDevice::new("id1".into(), "One".into(), [1u8; 32], [2u8; 32], None);
        assert!(!d.auto_accept);
        let store = TrustStore::load_or_empty(td.path()).unwrap();
        store.upsert(d).unwrap();
        assert!(store.set_auto_accept("id1", true).unwrap());
        assert!(store.find_by_id("id1").unwrap().auto_accept);
        // persisted to disk and survives reload
        let text = std::fs::read_to_string(td.path().join("trusted.json")).unwrap();
        assert!(text.contains("\"auto_accept\": true"), "{text}");
        let store2 = TrustStore::load_or_empty(td.path()).unwrap();
        assert!(store2.find_by_id("id1").unwrap().auto_accept);
        // toggling back off persists too
        assert!(store2.set_auto_accept("id1", false).unwrap());
        assert!(!store2.find_by_id("id1").unwrap().auto_accept);
        // unknown id -> false, no panic
        assert!(!store2.set_auto_accept("nope", true).unwrap());
    }

    #[test]
    fn update_peer_metadata_preserves_auto_accept_and_does_not_resurrect_removed() {
        let td = tempfile::tempdir().unwrap();
        let store = TrustStore::load_or_empty(td.path()).unwrap();
        store
            .upsert(TrustedDevice::new(
                "id1".into(),
                "Phone".into(),
                [1u8; 32],
                [2u8; 32],
                None,
            ))
            .unwrap();
        assert!(store.set_auto_accept("id1", true).unwrap());
        let addr: SocketAddr = "192.168.1.42:47820".parse().unwrap();
        assert!(store
            .update_peer_metadata("id1", Some("My Phone".into()), Some(addr))
            .unwrap());
        // Repeating identical values returns false (no redundant write).
        assert!(!store
            .update_peer_metadata("id1", Some("My Phone".into()), Some(addr))
            .unwrap());
        let got = store.find_by_id("id1").unwrap();
        assert_eq!(got.name, "My Phone");
        assert_eq!(got.last_addr, Some(addr));
        assert!(got.auto_accept);

        // Removing the device prevents update_peer_metadata from resurrecting it.
        assert!(store.remove("id1").unwrap());
        assert!(!store
            .update_peer_metadata("id1", Some("Ghost".into()), Some(addr))
            .unwrap());
        assert!(store.find_by_id("id1").is_none());
    }

    #[test]
    fn concurrent_saves_do_not_corrupt_or_lose_updates() {
        use std::sync::Arc;
        let td = tempfile::tempdir().unwrap();
        let store = Arc::new(TrustStore::load_or_empty(td.path()).unwrap());
        let handles: Vec<_> = (0u8..8)
            .map(|i| {
                let st = store.clone();
                std::thread::spawn(move || {
                    let id = format!("dev-{i}");
                    st.upsert(TrustedDevice::new(
                        id.clone(),
                        format!("Dev {i}"),
                        [i; 32],
                        [i + 1; 32],
                        None,
                    ))
                    .unwrap();
                    let addr: SocketAddr = format!("192.168.1.{}:47820", 10 + i).parse().unwrap();
                    st.update_peer_metadata(&id, Some(format!("Renamed {i}")), Some(addr))
                        .unwrap();
                    st.set_auto_accept(&id, i % 2 == 0).unwrap();
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        let reloaded = TrustStore::load_or_empty(td.path()).unwrap();
        assert_eq!(reloaded.list().len(), 8);
        for i in 0u8..8 {
            let d = reloaded.find_by_id(&format!("dev-{i}")).unwrap();
            assert_eq!(d.name, format!("Renamed {i}"));
            assert_eq!(d.auto_accept, i % 2 == 0);
        }
    }

    #[test]
    fn corrupt_json_is_backed_up_before_recovery() {
        let td = tempfile::tempdir().unwrap();
        std::fs::write(td.path().join("trusted.json"), "{not-valid-json").unwrap();
        let store = TrustStore::load_or_empty(td.path()).unwrap();
        assert!(store.list().is_empty());
        let backups: Vec<_> = std::fs::read_dir(td.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with("trusted.json.corrupt.")
            })
            .collect();
        assert_eq!(backups.len(), 1);
        assert_eq!(
            std::fs::read_to_string(backups[0].path()).unwrap(),
            "{not-valid-json"
        );
    }

    #[test]
    fn ipv6_last_addr_roundtrip() {
        let td = tempfile::tempdir().unwrap();
        let addr: SocketAddr = "[2001:db8::1]:47820".parse().unwrap();
        let store = TrustStore::load_or_empty(td.path()).unwrap();
        store
            .upsert(TrustedDevice::new(
                "v6".into(),
                "V6".into(),
                [3u8; 32],
                [4u8; 32],
                Some(addr),
            ))
            .unwrap();
        let reloaded = TrustStore::load_or_empty(td.path()).unwrap();
        assert_eq!(reloaded.find_by_id("v6").unwrap().last_addr, Some(addr));
    }

    #[test]
    fn manual_addr_roundtrip_and_clear_persists() {
        let td = tempfile::tempdir().unwrap();
        let store = TrustStore::load_or_empty(td.path()).unwrap();
        store
            .upsert(TrustedDevice::new(
                "vpn1".into(),
                "VPN Peer".into(),
                [7u8; 32],
                [8u8; 32],
                None,
            ))
            .unwrap();
        let manual: SocketAddr = "100.64.0.42:47820".parse().unwrap();
        assert!(store.set_manual_addr("vpn1", Some(manual)).unwrap());
        let reloaded = TrustStore::load_or_empty(td.path()).unwrap();
        assert_eq!(reloaded.find_by_id("vpn1").unwrap().manual_addr, Some(manual));
        assert!(reloaded.set_manual_addr("vpn1", None).unwrap());
        let reloaded2 = TrustStore::load_or_empty(td.path()).unwrap();
        assert_eq!(reloaded2.find_by_id("vpn1").unwrap().manual_addr, None);
        assert!(!reloaded2.set_manual_addr("missing", Some(manual)).unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn secret_files_have_0600_permissions() {
        use std::os::unix::fs::PermissionsExt as _;
        let td = tempfile::tempdir().unwrap();
        let _id = crate::identity::Identity::load_or_create(td.path()).unwrap();
        let key_mode = std::fs::metadata(td.path().join("key.der"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(key_mode, 0o600);

        let store = TrustStore::load_or_empty(td.path()).unwrap();
        store
            .upsert(TrustedDevice::new(
                "id1".into(),
                "One".into(),
                [1u8; 32],
                [2u8; 32],
                None,
            ))
            .unwrap();
        let trust_mode = std::fs::metadata(td.path().join("trusted.json"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(trust_mode, 0o600);
    }
}
