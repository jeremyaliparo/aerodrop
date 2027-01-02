use crate::io::{BlockSink, FileSink};
use crate::protocol::{bitset_has, bitset_set, BlockLayout, Entry};
use crate::target::{move_to_unique_dest, ReceiveTarget};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

/// Minimum total transfer size (16 MiB) before resumable `.aerodrop-resume`
/// staging is enabled. Smaller transfers clean up partials immediately on error.
pub const DEFAULT_RESUME_MIN_BYTES: u64 = 16 * 1024 * 1024;
/// Maximum age (24 hours) for incomplete resumable transfer state.
pub const RESUME_TTL_SECS: u64 = 24 * 3600;
/// Hidden directory under the receive root that holds resumable staging state.
pub const RESUME_DIR_NAME: &str = ".aerodrop-resume";
const RESUME_VERSION: u32 = 2;

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResumeState {
    pub version: u32,
    pub updated_at_secs: u64,
    pub block_size: u32,
    pub total_blocks: u32,
    pub entries: Vec<Entry>,
    pub have_blocks_hex: String,
    pub block_hashes: Vec<(u32, String)>,
}

/// Deterministic 64-hex BLAKE3 key identifying one sender + transfer manifest.
pub fn compute_transfer_key(from_device_id: &str, block_size: u32, entries: &[Entry]) -> String {
    let mut h = blake3::Hasher::new();
    h.update(b"aerodrop-resume-v2");
    let id_bytes = from_device_id.as_bytes();
    h.update(&(id_bytes.len() as u64).to_le_bytes());
    h.update(id_bytes);
    h.update(&block_size.to_le_bytes());
    h.update(&(entries.len() as u64).to_le_bytes());
    for e in entries {
        h.update(&[e.is_dir as u8]);
        h.update(&e.size.to_le_bytes());
        let p = e.rel_path.as_bytes();
        h.update(&(p.len() as u64).to_le_bytes());
        h.update(p);
    }
    hex::encode(h.finalize().as_bytes())
}

/// Remove legacy, corrupt, or expired entries under `dest_root/.aerodrop-resume`,
/// and remove `.aerodrop-resume` itself if it ends up empty.
pub fn prune_resume_dir(dest_root: &Path, ttl_secs: u64) {
    let root = dest_root.join(RESUME_DIR_NAME);
    if !root.is_dir() {
        return;
    }
    let now = now_unix_secs();
    if let Ok(read_dir) = fs::read_dir(&root) {
        for item in read_dir.flatten() {
            let path = item.path();
            if !path.is_dir() {
                let _ = fs::remove_file(&path);
                continue;
            }
            let valid = fs::read_to_string(path.join("state.json"))
                .ok()
                .and_then(|s| serde_json::from_str::<ResumeState>(&s).ok())
                .is_some_and(|st| {
                    st.version == RESUME_VERSION && now.saturating_sub(st.updated_at_secs) <= ttl_secs
                });
            if !valid {
                let _ = fs::remove_dir_all(&path);
            }
        }
    }
    // Only succeeds if the directory is empty.
    let _ = fs::remove_dir(&root);
}

struct OpenResumeEntry {
    part: PathBuf,
    rel_path: String,
}

/// Staging `ReceiveTarget` that stores partial files in
/// `<dest_root>/.aerodrop-resume/<key>/<file_id>.part` so interrupted multi-GB
/// transfers can resume with `AcceptV4.have_blocks` after re-verifying BLAKE3 hashes.
pub struct ResumeSession {
    session_dir: PathBuf,
    dest_root: PathBuf,
    block_size: u32,
    total_blocks: u32,
    entries: Vec<Entry>,
    open_files: Mutex<HashMap<u64, OpenResumeEntry>>,
}

impl ResumeSession {
    pub fn new(
        dest_root: PathBuf,
        key: &str,
        entries: Vec<Entry>,
        block_size: u32,
        total_blocks: u32,
    ) -> Self {
        let session_dir = dest_root.join(RESUME_DIR_NAME).join(key);
        Self {
            session_dir,
            dest_root,
            block_size,
            total_blocks,
            entries,
            open_files: Mutex::new(HashMap::new()),
        }
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<u64, OpenResumeEntry>> {
        self.open_files.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn part_path(&self, file_id: u64) -> PathBuf {
        self.session_dir.join(format!("{file_id}.part"))
    }

    fn state_path(&self) -> PathBuf {
        self.session_dir.join("state.json")
    }

    /// Re-verify previously saved blocks on disk by BLAKE3 hash.
    /// Returns `(have_blocks_bitset, verified_block_hashes, verified_bytes)`.
    pub fn prepare(&self, layout: &BlockLayout) -> (Vec<u8>, Vec<(u32, [u8; 32])>, u64) {
        let Ok(raw) = fs::read_to_string(self.state_path()) else {
            return (Vec::new(), Vec::new(), 0);
        };
        let Ok(state) = serde_json::from_str::<ResumeState>(&raw) else {
            self.wipe();
            return (Vec::new(), Vec::new(), 0);
        };
        let now = now_unix_secs();
        if state.version != RESUME_VERSION
            || state.block_size != self.block_size
            || state.total_blocks != self.total_blocks
            || state.entries != self.entries
            || now.saturating_sub(state.updated_at_secs) > RESUME_TTL_SECS
        {
            self.wipe();
            return (Vec::new(), Vec::new(), 0);
        }
        let Ok(saved_mask) = hex::decode(&state.have_blocks_hex) else {
            self.wipe();
            return (Vec::new(), Vec::new(), 0);
        };
        let mut expected_hashes: HashMap<u32, [u8; 32]> = HashMap::with_capacity(state.block_hashes.len());
        for (idx, h_hex) in state.block_hashes {
            if let Ok(bytes) = hex::decode(&h_hex) {
                if bytes.len() == 32 {
                    let mut arr = [0u8; 32];
                    arr.copy_from_slice(&bytes);
                    expected_hashes.insert(idx, arr);
                }
            }
        }

        let mut verified_mask = Vec::new();
        let mut verified_hashes = Vec::new();
        let mut verified_bytes = 0u64;
        let mut file_cache: HashMap<usize, Option<(File, u64)>> = HashMap::new();
        let mut buf = vec![0u8; self.block_size as usize];

        for idx in 0..self.total_blocks {
            if !bitset_has(&saved_mask, idx) {
                continue;
            }
            let Some(&expected_hash) = expected_hashes.get(&idx) else {
                continue;
            };
            let Some((file_index, offset, len)) = layout.block_location(idx) else {
                continue;
            };
            let entry = file_cache.entry(file_index).or_insert_with(|| {
                let f = File::open(self.part_path(file_index as u64)).ok()?;
                let f_len = f.metadata().ok()?.len();
                Some((f, f_len))
            });
            let Some((file, f_len)) = entry.as_mut() else {
                continue;
            };
            let end = match offset.checked_add(len as u64) {
                Some(e) if e <= *f_len => e,
                _ => continue,
            };
            let _ = end;
            if file.seek(SeekFrom::Start(offset)).is_err() {
                continue;
            }
            let slice = &mut buf[..len as usize];
            if file.read_exact(slice).is_err() {
                continue;
            }
            let actual: [u8; 32] = *blake3::hash(slice).as_bytes();
            if actual == expected_hash {
                bitset_set(&mut verified_mask, idx);
                verified_hashes.push((idx, actual));
                verified_bytes += len as u64;
            }
        }

        drop(file_cache);
        if verified_hashes.is_empty() {
            self.wipe();
            return (Vec::new(), Vec::new(), 0);
        }
        (verified_mask, verified_hashes, verified_bytes)
    }

    /// Record a file whose `.part` already exists in the staging directory
    /// without opening an OS file descriptor (used when all its blocks were
    /// already verified from disk during `prepare`).
    pub fn register_existing(&self, file_id: u64, rel_path: &str) {
        let part = self.part_path(file_id);
        self.lock().insert(
            file_id,
            OpenResumeEntry {
                part,
                rel_path: rel_path.to_string(),
            },
        );
    }

    /// Atomically persist verified block progress to `state.json`.
    pub fn save_progress(
        &self,
        have_blocks: &[u8],
        block_hashes: &[(u32, [u8; 32])],
    ) -> anyhow::Result<()> {
        fs::create_dir_all(&self.session_dir)?;
        let state = ResumeState {
            version: RESUME_VERSION,
            updated_at_secs: now_unix_secs(),
            block_size: self.block_size,
            total_blocks: self.total_blocks,
            entries: self.entries.clone(),
            have_blocks_hex: hex::encode(have_blocks),
            block_hashes: block_hashes
                .iter()
                .map(|(i, h)| (*i, hex::encode(h)))
                .collect(),
        };
        let json = serde_json::to_vec(&state)?;
        let tmp = self.session_dir.join("state.json.tmp");
        let dst = self.state_path();
        {
            let mut f = File::create(&tmp)?;
            f.write_all(&json)?;
            f.sync_all()?;
        }
        if let Err(e) = fs::rename(&tmp, &dst) {
            let _ = fs::remove_file(&tmp);
            return Err(e.into());
        }
        Ok(())
    }

    /// Delete this session's staging directory and prune `.aerodrop-resume` if empty.
    pub fn wipe(&self) {
        let _ = fs::remove_dir_all(&self.session_dir);
        let root = self.dest_root.join(RESUME_DIR_NAME);
        let _ = fs::remove_dir(&root);
    }

    /// Remove the empty staging directory after all files have been committed.
    pub fn cleanup_dir(&self) {
        self.wipe();
    }
}

impl ReceiveTarget for ResumeSession {
    fn open(
        &self,
        file_id: u64,
        rel_path: &str,
        size: u64,
    ) -> std::result::Result<Arc<dyn BlockSink>, String> {
        fs::create_dir_all(&self.session_dir).map_err(|e| e.to_string())?;
        let part = self.part_path(file_id);
        let sink = FileSink::open_or_create(&part, size).map_err(|e| e.to_string())?;
        self.lock().insert(
            file_id,
            OpenResumeEntry {
                part,
                rel_path: rel_path.to_string(),
            },
        );
        Ok(Arc::new(sink))
    }

    fn commit(&self, file_id: u64) -> std::result::Result<(), String> {
        let entry = self
            .lock()
            .remove(&file_id)
            .ok_or_else(|| format!("no open resume file for id {file_id}"))?;
        move_to_unique_dest(&entry.part, &self.dest_root, &entry.rel_path)?;
        Ok(())
    }

    fn abort(&self, _file_id: u64) {
        // Intentionally a no-op so partial files survive disconnects for resume.
        // Callers invoke `wipe()` explicitly when aborting permanently.
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prune_removes_legacy_and_expired_keeps_valid() {
        let td = tempfile::tempdir().unwrap();
        let root = td.path().join(RESUME_DIR_NAME);

        // Legacy/corrupt entry
        let legacy = root.join("legacy");
        fs::create_dir_all(&legacy).unwrap();
        fs::write(legacy.join("state.json"), b"{}").unwrap();

        // Expired entry
        let expired = root.join("expired");
        fs::create_dir_all(&expired).unwrap();
        let old = ResumeState {
            version: RESUME_VERSION,
            updated_at_secs: now_unix_secs().saturating_sub(RESUME_TTL_SECS + 60),
            block_size: 1024,
            total_blocks: 1,
            entries: vec![],
            have_blocks_hex: String::new(),
            block_hashes: vec![],
        };
        fs::write(expired.join("state.json"), serde_json::to_vec(&old).unwrap()).unwrap();

        // Valid entry
        let valid = root.join("valid");
        fs::create_dir_all(&valid).unwrap();
        let cur = ResumeState {
            version: RESUME_VERSION,
            updated_at_secs: now_unix_secs(),
            block_size: 1024,
            total_blocks: 1,
            entries: vec![],
            have_blocks_hex: String::new(),
            block_hashes: vec![],
        };
        fs::write(valid.join("state.json"), serde_json::to_vec(&cur).unwrap()).unwrap();

        prune_resume_dir(td.path(), RESUME_TTL_SECS);
        assert!(!legacy.exists());
        assert!(!expired.exists());
        assert!(valid.exists());

        // Removing the last valid entry lets a subsequent prune delete the root dir.
        fs::remove_dir_all(&valid).unwrap();
        prune_resume_dir(td.path(), RESUME_TTL_SECS);
        assert!(!root.exists());
    }

    #[test]
    fn prepare_revalidates_disk_blocks_and_drops_corrupted_block() {
        let td = tempfile::tempdir().unwrap();
        let block_size = 64u32;
        let data0 = vec![0xAAu8; 64];
        let data1 = vec![0xBBu8; 64];
        let data2 = vec![0xCCu8; 20];
        let total_size = (data0.len() + data1.len() + data2.len()) as u64;
        let entries = vec![Entry {
            rel_path: "video.mkv".into(),
            is_dir: false,
            size: total_size,
        }];
        let layout = BlockLayout::new(entries.clone(), block_size).unwrap();
        let key = compute_transfer_key("peer-1", block_size, &entries);
        let rs = ResumeSession::new(td.path().to_path_buf(), &key, entries, block_size, 3);

        let sink = rs.open(0, "video.mkv", total_size).unwrap();
        sink.write_at(0, &data0).unwrap();
        // Corrupt block 1 on disk after computing its expected hash.
        sink.write_at(64, &vec![0xFFu8; 64]).unwrap();
        sink.write_at(128, &data2).unwrap();
        drop(sink);

        let h0: [u8; 32] = *blake3::hash(&data0).as_bytes();
        let h1: [u8; 32] = *blake3::hash(&data1).as_bytes();
        let h2: [u8; 32] = *blake3::hash(&data2).as_bytes();
        let mut mask = Vec::new();
        bitset_set(&mut mask, 0);
        bitset_set(&mut mask, 1);
        bitset_set(&mut mask, 2);
        rs.save_progress(&mask, &[(0, h0), (1, h1), (2, h2)])
            .unwrap();

        let (verified_mask, verified_hashes, verified_bytes) = rs.prepare(&layout);
        assert!(bitset_has(&verified_mask, 0));
        assert!(!bitset_has(&verified_mask, 1));
        assert!(bitset_has(&verified_mask, 2));
        assert_eq!(verified_hashes.len(), 2);
        assert_eq!(verified_bytes, (data0.len() + data2.len()) as u64);
    }
}
