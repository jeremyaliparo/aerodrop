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
    pub added_at_secs: u64,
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
    added_at_secs: u64,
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
            added_at_secs: now_secs(),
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
            added_at_secs: self.added_at_secs,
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
                .and_then(|a| format!("{}:{}", a.ip, a.port).parse().ok()),
            added_at_secs: s.added_at_secs,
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
                let stored: Vec<StoredDevice> = serde_json::from_str(&text).unwrap_or_default();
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

    pub fn save(&self) -> Result<()> {
        let stored: Vec<StoredDevice> = self
            .devices
            .lock()
            .unwrap()
            .iter()
            .map(|d| d.to_stored())
            .collect();
        let text = serde_json::to_string_pretty(&stored)?;
        let tmp = self.path.with_extension("json.tmp");
        std::fs::write(&tmp, text)?;
        std::fs::rename(&tmp, &self.path)?;
        Ok(())
    }

    pub fn upsert(&self, mut device: TrustedDevice) -> Result<()> {
        let mut guard = self.devices.lock().unwrap();
        if let Some(existing) = guard.iter_mut().find(|d| d.device_id == device.device_id) {
            device.added_at_secs = existing.added_at_secs;
            *existing = device;
        } else {
            guard.push(device);
        }
        drop(guard);
        self.save()
    }

    pub fn remove(&self, device_id: &str) -> Result<bool> {
        let mut guard = self.devices.lock().unwrap();
        let before = guard.len();
        guard.retain(|d| d.device_id != device_id);
        let removed = guard.len() != before;
        drop(guard);
        if removed {
            self.save()?;
        }
        Ok(removed)
    }

    pub fn find_by_auth(&self, auth: &[u8; 32]) -> Option<TrustedDevice> {
        self.devices
            .lock()
            .unwrap()
            .iter()
            .find(|d| &d.auth == auth)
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
}
