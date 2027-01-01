use crate::io::{BlockSink, FileSink};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::Read as _;
use std::io::Seek as _;
use std::io::SeekFrom;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

/// Destination for received files, keyed by a core-assigned unique `file_id`
/// per opened file (stable across open/commit/abort within one offer).
/// Core sanitizes paths before calling these; implementations own naming/storage.
pub trait ReceiveTarget: Send + Sync {
    fn open(
        &self,
        file_id: u64,
        rel_path: &str,
        size: u64,
    ) -> std::result::Result<Arc<dyn BlockSink>, String>;
    fn commit(&self, file_id: u64) -> std::result::Result<(), String>;
    fn abort(&self, file_id: u64);

    /// Optional v4 resume hook: open an existing partial file if a valid
    /// checkpoint matches `(transfer_key, rel_path, size, block_size)`.
    /// Returns `(sink, verified_local_blocks)` where each tuple is `(local_block_idx, blake3_hash)`.
    fn open_resumable(
        &self,
        _transfer_key: &[u8; 32],
        file_id: u64,
        rel_path: &str,
        size: u64,
        _block_size: u32,
    ) -> std::result::Result<(Arc<dyn BlockSink>, Vec<(u32, [u8; 32])>), String> {
        Ok((self.open(file_id, rel_path, size)?, Vec::new()))
    }

    /// Optional v4 resume hook: persist verified local block hashes on a clean
    /// mid-transfer disconnect instead of deleting the `.part` file. Returns
    /// `false` if this target does not support resuming (caller falls back to `abort`).
    fn save_resume(
        &self,
        _transfer_key: &[u8; 32],
        _file_id: u64,
        _verified_local: &[(u32, [u8; 32])],
    ) -> bool {
        false
    }
}

#[derive(Serialize, Deserialize)]
struct ResumeMeta {
    rel_path: String,
    size: u64,
    block_size: u32,
    verified: Vec<(u32, String)>,
}

struct OpenEntry {
    part: PathBuf,
    fin: PathBuf,
    meta: Option<PathBuf>,
    rel_path: String,
    size: u64,
    block_size: u32,
}

fn part_path(final_path: &Path) -> PathBuf {
    let mut s = final_path.as_os_str().to_os_string();
    s.push(".aerodrop-part");
    PathBuf::from(s)
}

fn bump(path: &Path) -> PathBuf {
    let parent = path.parent().unwrap_or_else(|| Path::new(""));
    let name = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i..]),
        _ => (&name[..], ""),
    };
    if stem.ends_with(')') {
        if let Some(open) = stem.rfind(" (") {
            if let Ok(cur) = stem[open + 2..stem.len() - 1].parse::<u64>() {
                return parent.join(format!("{} ({}){}", &stem[..open], cur + 1, ext));
            }
        }
    }
    parent.join(format!("{stem} (1){ext}"))
}

fn verify_local_block(path: &Path, local_idx: u32, block_size: u32, size: u64, want: &[u8; 32]) -> bool {
    let offset = local_idx as u64 * block_size as u64;
    if offset >= size {
        return false;
    }
    let len = (block_size as u64).min(size - offset) as usize;
    let Ok(mut f) = std::fs::File::open(path) else {
        return false;
    };
    if f.seek(SeekFrom::Start(offset)).is_err() {
        return false;
    }
    let mut buf = vec![0u8; len];
    if f.read_exact(&mut buf).is_err() {
        return false;
    }
    blake3::hash(&buf).as_bytes() == want
}

/// Default target: files under `dest_root`, written to `<final>.aerodrop-part`
/// (or `.aerodrop-resume/<key>/<file_id>.part` when resumable in v4) and
/// renamed to a unique final path on commit.
pub struct DirTarget {
    dest_root: PathBuf,
    open_files: Mutex<HashMap<u64, OpenEntry>>,
}

impl DirTarget {
    pub fn new(dest_root: PathBuf) -> Self {
        Self {
            dest_root,
            open_files: Mutex::new(HashMap::new()),
        }
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<u64, OpenEntry>> {
        self.open_files.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn resume_dir(&self, transfer_key: &[u8; 32]) -> PathBuf {
        self.dest_root
            .join(".aerodrop-resume")
            .join(hex::encode(&transfer_key[..12]))
    }

    fn unique_final(&self, rel_path: &str) -> PathBuf {
        let reserved: Vec<PathBuf> = self.lock().values().map(|e| e.fin.clone()).collect();
        let mut candidate = self.dest_root.clone();
        for comp in rel_path.split('/').filter(|c| !c.is_empty()) {
            candidate.push(comp);
        }
        loop {
            if candidate.is_dir() {
                return candidate;
            }
            if candidate.exists() || part_path(&candidate).exists() || reserved.contains(&candidate)
            {
                candidate = bump(&candidate);
            } else {
                return candidate;
            }
        }
    }
}

impl ReceiveTarget for DirTarget {
    fn open(
        &self,
        file_id: u64,
        rel_path: &str,
        size: u64,
    ) -> std::result::Result<Arc<dyn BlockSink>, String> {
        let fin = self.unique_final(rel_path);
        if let Some(parent) = fin.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let part = part_path(&fin);
        let sink = FileSink::create(&part, size).map_err(|e| e.to_string())?;
        self.lock().insert(
            file_id,
            OpenEntry {
                part,
                fin,
                meta: None,
                rel_path: rel_path.to_string(),
                size,
                block_size: 0,
            },
        );
        Ok(Arc::new(sink))
    }

    fn open_resumable(
        &self,
        transfer_key: &[u8; 32],
        file_id: u64,
        rel_path: &str,
        size: u64,
        block_size: u32,
    ) -> std::result::Result<(Arc<dyn BlockSink>, Vec<(u32, [u8; 32])>), String> {
        // Skip staging dir for tiny/empty files — use normal atomic .part directly.
        if size <= block_size as u64 {
            return Ok((self.open(file_id, rel_path, size)?, Vec::new()));
        }

        let rdir = self.resume_dir(transfer_key);
        let part = rdir.join(format!("{file_id}.part"));
        let meta_path = rdir.join(format!("{file_id}.json"));
        let fin = self.unique_final(rel_path);
        if let Some(parent) = fin.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        std::fs::create_dir_all(&rdir).map_err(|e| e.to_string())?;

        // Check existing checkpoint and cryptographically re-verify every claimed block.
        let mut verified = Vec::new();
        let can_resume = part.exists()
            && meta_path.exists()
            && std::fs::metadata(&part).map(|m| m.len() == size).unwrap_or(false);
        if can_resume {
            if let Ok(raw) = std::fs::read_to_string(&meta_path) {
                if let Ok(meta) = serde_json::from_str::<ResumeMeta>(&raw) {
                    if meta.rel_path == rel_path && meta.size == size && meta.block_size == block_size
                    {
                        for (local_idx, hash_hex) in meta.verified {
                            if let Ok(bytes) = hex::decode(&hash_hex) {
                                if let Ok(h) = <[u8; 32]>::try_from(bytes) {
                                    if verify_local_block(&part, local_idx, block_size, size, &h) {
                                        verified.push((local_idx, h));
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        let sink = if !verified.is_empty() {
            FileSink::open_existing(&part).map_err(|e| e.to_string())?
        } else {
            let _ = std::fs::remove_file(&meta_path);
            FileSink::create(&part, size).map_err(|e| e.to_string())?
        };

        self.lock().insert(
            file_id,
            OpenEntry {
                part,
                fin,
                meta: Some(meta_path),
                rel_path: rel_path.to_string(),
                size,
                block_size,
            },
        );
        Ok((Arc::new(sink), verified))
    }

    fn save_resume(
        &self,
        _transfer_key: &[u8; 32],
        file_id: u64,
        verified_local: &[(u32, [u8; 32])],
    ) -> bool {
        let Some(entry) = self.lock().remove(&file_id) else {
            return false;
        };
        let Some(meta_path) = entry.meta else {
            let _ = std::fs::remove_file(&entry.part);
            return false;
        };
        if verified_local.is_empty() || entry.block_size == 0 {
            let _ = std::fs::remove_file(&entry.part);
            let _ = std::fs::remove_file(&meta_path);
            if let Some(p) = meta_path.parent() {
                let _ = std::fs::remove_dir(p);
            }
            return false;
        }
        let meta = ResumeMeta {
            rel_path: entry.rel_path,
            size: entry.size,
            block_size: entry.block_size,
            verified: verified_local
                .iter()
                .map(|(i, h)| (*i, hex::encode(h)))
                .collect(),
        };
        match serde_json::to_string(&meta)
            .ok()
            .and_then(|s| std::fs::write(&meta_path, s).ok())
        {
            Some(()) => true,
            None => {
                let _ = std::fs::remove_file(&entry.part);
                let _ = std::fs::remove_file(&meta_path);
                false
            }
        }
    }

    fn commit(&self, file_id: u64) -> std::result::Result<(), String> {
        let entry = {
            let guard = self.lock();
            let e = guard
                .get(&file_id)
                .ok_or_else(|| format!("no open file for id {file_id}"))?;
            (e.part.clone(), e.fin.clone(), e.meta.clone())
        };
        let (part, fin, meta) = entry;
        let res = std::fs::rename(&part, &fin);
        if let Some(mp) = meta {
            let _ = std::fs::remove_file(&mp);
            if let Some(p) = mp.parent() {
                let _ = std::fs::remove_dir(p);
                if let Some(root) = p.parent() {
                    let _ = std::fs::remove_dir(root);
                }
            }
        }
        match res {
            Ok(()) => {
                self.lock().remove(&file_id);
                Ok(())
            }
            Err(e) => {
                let _ = std::fs::remove_file(&part);
                self.lock().remove(&file_id);
                Err(e.to_string())
            }
        }
    }

    fn abort(&self, file_id: u64) {
        if let Some(entry) = self.lock().remove(&file_id) {
            let _ = std::fs::remove_file(&entry.part);
            if let Some(mp) = entry.meta {
                let _ = std::fs::remove_file(&mp);
                if let Some(p) = mp.parent() {
                    let _ = std::fs::remove_dir(p);
                    if let Some(root) = p.parent() {
                        let _ = std::fs::remove_dir(root);
                    }
                }
            }
        }
    }
}
