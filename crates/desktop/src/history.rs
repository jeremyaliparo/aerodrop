use aerodrop_core::Direction;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub const MAX_HISTORY_ENTRIES: usize = 100;
const HISTORY_FILE: &str = "history.json";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HistoryDirection {
    Incoming,
    Outgoing,
}

impl From<Direction> for HistoryDirection {
    fn from(d: Direction) -> Self {
        match d {
            Direction::Incoming => Self::Incoming,
            Direction::Outgoing => Self::Outgoing,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HistoryKind {
    #[default]
    Files,
    Text,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PersistedHistoryEntry {
    pub direction: HistoryDirection,
    #[serde(default)]
    pub kind: HistoryKind,
    pub target: String,
    #[serde(default)]
    pub target_device_id: Option<String>,
    #[serde(default)]
    pub files: Vec<String>,
    #[serde(default)]
    pub source_paths: Vec<PathBuf>,
    #[serde(default)]
    pub text: Option<String>,
    pub bytes: u64,
    #[serde(default)]
    pub avg_mbps: Option<f64>,
    pub ok: bool,
    #[serde(default)]
    pub message: String,
    #[serde(default)]
    pub timestamp_secs: u64,
}

pub fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn history_path(config_dir: &Path) -> PathBuf {
    config_dir.join(HISTORY_FILE)
}

pub fn load_history(config_dir: &Path) -> VecDeque<PersistedHistoryEntry> {
    let path = history_path(config_dir);
    let Ok(raw) = fs::read_to_string(&path) else {
        return VecDeque::new();
    };
    let Ok(mut vec) = serde_json::from_str::<Vec<PersistedHistoryEntry>>(&raw) else {
        return VecDeque::new();
    };
    vec.truncate(MAX_HISTORY_ENTRIES);
    VecDeque::from(vec)
}

pub fn save_history(config_dir: &Path, entries: &VecDeque<PersistedHistoryEntry>) {
    if fs::create_dir_all(config_dir).is_err() {
        return;
    }
    let slice: Vec<&PersistedHistoryEntry> = entries.iter().take(MAX_HISTORY_ENTRIES).collect();
    let Ok(json) = serde_json::to_vec(&slice) else {
        return;
    };
    let path = history_path(config_dir);
    let tmp = config_dir.join(format!("{HISTORY_FILE}.{}.tmp", std::process::id()));
    let mut opts = OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    if let Ok(mut f) = opts.open(&tmp) {
        if f.write_all(&json).is_ok() && f.sync_all().is_ok() {
            drop(f);
            if fs::rename(&tmp, &path).is_err() {
                let _ = fs::remove_file(&tmp);
            }
            return;
        }
    }
    let _ = fs::remove_file(&tmp);
}

/// Extracts the first `http://` or `https://` URL from free-form text, stripping
/// trailing sentence punctuation.
pub fn extract_first_http_url(text: &str) -> Option<String> {
    for raw in text.split_whitespace() {
        let lower = raw.to_ascii_lowercase();
        let start = if let Some(idx) = lower.find("https://") {
            idx
        } else if let Some(idx) = lower.find("http://") {
            idx
        } else {
            continue;
        };
        let candidate = &raw[start..];
        let trimmed = candidate.trim_end_matches(|c: char| {
            matches!(c, '.' | ',' | ';' | ':' | '!' | '?' | ')' | ']' | '}' | '>' | '"' | '\'')
        });
        if trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
            continue;
        }
        let after_scheme = trimmed
            .strip_prefix("https://")
            .or_else(|| trimmed.strip_prefix("HTTPS://"))
            .or_else(|| trimmed.strip_prefix("http://"))
            .or_else(|| trimmed.strip_prefix("HTTP://"));
        let rest = if let Some(r) = after_scheme {
            r
        } else {
            // Preserve case-insensitive scheme check safely.
            let pos = trimmed.find("://")?;
            &trimmed[pos + 3..]
        };
        if !rest.is_empty() && !rest.starts_with('/') {
            return Some(trimmed.to_string());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_entry(idx: usize) -> PersistedHistoryEntry {
        PersistedHistoryEntry {
            direction: HistoryDirection::Outgoing,
            kind: HistoryKind::Files,
            target: format!("Peer {idx}"),
            target_device_id: Some("abc".into()),
            files: vec![format!("file-{idx}.bin")],
            source_paths: vec![PathBuf::from(format!("C:/tmp/file-{idx}.bin"))],
            text: None,
            bytes: idx as u64,
            avg_mbps: Some(100.0),
            ok: true,
            message: String::new(),
            timestamp_secs: 1_700_000_000 + idx as u64,
        }
    }

    #[test]
    fn history_roundtrip_cap_and_corrupt_recovery() {
        let td = tempfile::tempdir().unwrap();
        assert!(load_history(td.path()).is_empty());

        let mut q = VecDeque::new();
        for i in 0..(MAX_HISTORY_ENTRIES + 15) {
            q.push_back(sample_entry(i));
        }
        save_history(td.path(), &q);

        let loaded = load_history(td.path());
        assert_eq!(loaded.len(), MAX_HISTORY_ENTRIES);
        assert_eq!(loaded[0].target, "Peer 0");
        assert_eq!(loaded[0].source_paths, vec![PathBuf::from("C:/tmp/file-0.bin")]);

        fs::write(history_path(td.path()), b"{not valid json").unwrap();
        assert!(load_history(td.path()).is_empty());
    }

    #[test]
    fn extract_http_urls() {
        assert_eq!(
            extract_first_http_url("Check https://example.com/a/b?x=1."),
            Some("https://example.com/a/b?x=1".into())
        );
        assert_eq!(
            extract_first_http_url("(http://localhost:8080/test), thanks!"),
            Some("http://localhost:8080/test".into())
        );
        assert_eq!(extract_first_http_url("no links here"), None);
        assert_eq!(extract_first_http_url("ftp://example.com/file"), None);
        assert_eq!(extract_first_http_url("file:///etc/passwd"), None);
    }
}
