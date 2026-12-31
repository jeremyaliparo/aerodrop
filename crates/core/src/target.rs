use crate::io::{BlockSink, FileSink};
use crate::paths::unique_path;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// Destination for received files. Core sanitizes paths before calling these;
/// implementations own naming/storage (see `DirTarget` for the default).
pub trait ReceiveTarget: Send + Sync {
    fn open(&self, rel_path: &str, size: u64) -> std::result::Result<Arc<dyn BlockSink>, String>;
    fn commit(&self, rel_path: &str) -> std::result::Result<(), String>;
    fn abort(&self, rel_path: &str);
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
/// and renamed to a unique final path on commit; removed on abort.
pub struct DirTarget {
    dest_root: PathBuf,
    open_files: Mutex<HashMap<String, (PathBuf, PathBuf)>>, // rel -> (part, final)
}

impl DirTarget {
    pub fn new(dest_root: PathBuf) -> Self {
        Self {
            dest_root,
            open_files: Mutex::new(HashMap::new()),
        }
    }

    fn unique_final(&self, rel_path: &str) -> PathBuf {
        let reserved: Vec<PathBuf> = self
            .open_files
            .lock()
            .unwrap()
            .values()
            .map(|(_, fin)| fin.clone())
            .collect();
        let mut candidate = unique_path(&self.dest_root, rel_path);
        while candidate.exists() || part_path(&candidate).exists() || reserved.contains(&candidate)
        {
            candidate = bump(&candidate);
        }
        candidate
    }
}

impl ReceiveTarget for DirTarget {
    fn open(&self, rel_path: &str, size: u64) -> std::result::Result<Arc<dyn BlockSink>, String> {
        let fin = self.unique_final(rel_path);
        if let Some(parent) = fin.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let part = part_path(&fin);
        let sink = FileSink::create(&part, size).map_err(|e| e.to_string())?;
        self.open_files
            .lock()
            .unwrap()
            .insert(rel_path.to_string(), (part, fin));
        Ok(Arc::new(sink))
    }

    fn commit(&self, rel_path: &str) -> std::result::Result<(), String> {
        let entry = self
            .open_files
            .lock()
            .unwrap()
            .remove(rel_path)
            .ok_or_else(|| format!("no open file for {rel_path}"))?;
        std::fs::rename(&entry.0, &entry.1).map_err(|e| e.to_string())
    }

    fn abort(&self, rel_path: &str) {
        if let Some((part, _)) = self.open_files.lock().unwrap().remove(rel_path) {
            let _ = std::fs::remove_file(part);
        }
    }
}
