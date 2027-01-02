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

fn path_occupied(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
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

pub(crate) fn move_to_unique_dest(
    part: &Path,
    dest_root: &Path,
    rel_path: &str,
) -> std::result::Result<PathBuf, String> {
    let mut candidate = dest_root.to_path_buf();
    for comp in rel_path.split('/').filter(|c| !c.is_empty()) {
        candidate.push(comp);
    }
    if let Some(parent) = candidate.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    for _ in 0..1024 {
        while path_occupied(&candidate) {
            candidate = bump(&candidate);
        }
        match std::fs::rename(part, &candidate) {
            Ok(()) => return Ok(candidate),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                candidate = bump(&candidate);
            }
            Err(e) => return Err(e.to_string()),
        }
    }
    Err("could not allocate unique destination filename".into())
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
}

impl ReceiveTarget for DirTarget {
    fn open(
        &self,
        file_id: u64,
        rel_path: &str,
        size: u64,
    ) -> std::result::Result<Arc<dyn BlockSink>, String> {
        let mut candidate = self.dest_root.clone();
        for comp in rel_path.split('/').filter(|c| !c.is_empty()) {
            candidate.push(comp);
        }
        if let Some(parent) = candidate.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        loop {
            let (fin, part) = {
                let mut guard = self.lock();
                while path_occupied(&candidate)
                    || path_occupied(&part_path(&candidate))
                    || guard.values().any(|e| e.fin == candidate)
                {
                    candidate = bump(&candidate);
                }
                let fin = candidate.clone();
                let part = part_path(&fin);
                guard.insert(
                    file_id,
                    OpenEntry {
                        part: part.clone(),
                        fin: fin.clone(),
                    },
                );
                (fin, part)
            };
            match FileSink::create_new(&part, size) {
                Ok(sink) => return Ok(Arc::new(sink)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    self.lock().remove(&file_id);
                    candidate = bump(&fin);
                }
                Err(e) => {
                    self.lock().remove(&file_id);
                    return Err(e.to_string());
                }
            }
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dir_collision_bumps_to_unique_filename() {
        let td = tempfile::tempdir().unwrap();
        let dest = td.path().to_path_buf();
        let dir_path = dest.join("foo.txt");
        std::fs::create_dir_all(&dir_path).unwrap();
        std::fs::write(dir_path.join("child"), b"keep").unwrap();

        let target = DirTarget::new(dest.clone());
        let sink = target.open(1, "foo.txt", 4).unwrap();
        sink.write_at(0, b"data").unwrap();
        drop(sink);
        target.commit(1).unwrap();

        assert!(dir_path.is_dir());
        assert_eq!(std::fs::read(dir_path.join("child")).unwrap(), b"keep");
        assert_eq!(std::fs::read(dest.join("foo (1).txt")).unwrap(), b"data");
        let leftovers: Vec<_> = std::fs::read_dir(&dest)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".aerodrop-part"))
            .collect();
        assert!(leftovers.is_empty());
    }

    #[test]
    fn concurrent_opens_produce_distinct_files() {
        let td = tempfile::tempdir().unwrap();
        let dest = td.path().to_path_buf();
        let target = Arc::new(DirTarget::new(dest.clone()));

        let handles: Vec<_> = (0u64..8)
            .map(|id| {
                let t = target.clone();
                std::thread::spawn(move || {
                    let sink = t.open(id, "same.txt", 4).unwrap();
                    let bytes = (id as u32).to_le_bytes();
                    sink.write_at(0, &bytes).unwrap();
                    drop(sink);
                    id
                })
            })
            .collect();

        for h in handles {
            let id = h.join().unwrap();
            target.commit(id).unwrap();
        }

        let mut got = Vec::new();
        for entry in std::fs::read_dir(&dest).unwrap() {
            let entry = entry.unwrap();
            let name = entry.file_name().to_string_lossy().into_owned();
            assert!(!name.ends_with(".aerodrop-part"), "leftover part {name}");
            let data = std::fs::read(entry.path()).unwrap();
            got.push(u32::from_le_bytes(data.try_into().unwrap()));
        }
        got.sort();
        assert_eq!(got, (0u32..8).collect::<Vec<_>>());
    }
}
