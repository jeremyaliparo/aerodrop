use crate::io::{BlockSink, FileSink};
use std::collections::HashMap;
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
}

struct OpenEntry {
    part: PathBuf,
    fin: PathBuf,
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

/// Default target: files under `dest_root`, written to `<final>.aerodrop-part`
/// and renamed to a unique final path on commit.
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
        self.lock().insert(file_id, OpenEntry { part, fin });
        Ok(Arc::new(sink))
    }

    fn commit(&self, file_id: u64) -> std::result::Result<(), String> {
        let entry = {
            let guard = self.lock();
            let e = guard
                .get(&file_id)
                .ok_or_else(|| format!("no open file for id {file_id}"))?;
            (e.part.clone(), e.fin.clone())
        };
        let (part, fin) = entry;
        match std::fs::rename(&part, &fin) {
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
        }
    }
}
