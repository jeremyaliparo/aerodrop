use aerodrop_core::protocol::Entry;
use aerodrop_core::service::{Direction, Event, PairingQrInfo, PeerInfo, TrustedInfo};
use std::collections::VecDeque;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct QueuedItem {
    pub path: PathBuf,
    pub name: String,
    pub size: u64,
}

#[derive(Debug, Clone)]
pub struct TransferRow {
    pub id: u64,
    pub direction: Direction,
    pub target: String,
    pub bytes: u64,
    pub total: u64,
    pub finished: Option<(bool, String, Instant)>,
    pub started: Option<Instant>,
    samples: VecDeque<(Instant, u64)>,
}

impl TransferRow {
    fn new(id: u64, direction: Direction, target: String) -> Self {
        Self {
            id,
            direction,
            target,
            bytes: 0,
            total: 0,
            finished: None,
            started: None,
            samples: VecDeque::new(),
        }
    }
    /// Recent throughput in decimal MB/s over a ~1 s window ending at `now`.
    pub fn speed_mbps(&self, now: Instant) -> f64 {
        let Some(&(t0, b0)) = self.samples.front() else {
            return 0.0;
        };
        let dt = now.duration_since(t0).as_secs_f64();
        if dt <= 0.01 || self.bytes <= b0 {
            return 0.0;
        }
        (self.bytes - b0) as f64 / 1e6 / dt
    }
    /// Average throughput over [started, finished] in decimal MB/s.
    /// None unless finished (with a Progress-created start), dt >= 0.05s, bytes > 0.
    pub fn avg_mbps(&self) -> Option<f64> {
        let (ok, _, end) = self.finished.as_ref()?;
        let start = self.started.as_ref()?;
        let dt = end.duration_since(*start).as_secs_f64();
        if dt < 0.05 {
            return None;
        }
        let bytes_eff = if *ok {
            self.bytes.max(self.total)
        } else {
            self.bytes
        };
        if bytes_eff == 0 {
            return None;
        }
        Some(bytes_eff as f64 / 1e6 / dt)
    }
    pub fn percent(&self) -> f64 {
        if self.total == 0 {
            if self.finished.is_some() {
                100.0
            } else {
                0.0
            }
        } else {
            (self.bytes as f64 / self.total as f64 * 100.0).min(100.0)
        }
    }
}

#[derive(Debug, Clone)]
pub struct OfferInfo {
    pub transfer_id: u64,
    pub from_name: String,
    pub entries: Vec<Entry>,
    pub total_bytes: u64,
}

#[derive(Debug, Default)]
pub struct AppState {
    pub trusted: Vec<TrustedInfo>,
    pub peers: Vec<PeerInfo>,
    pub qr: Option<PairingQrInfo>,
    pub offer: Option<OfferInfo>,
    pub transfers: Vec<TransferRow>,
    pub queue: Vec<QueuedItem>,
    pub toast: Option<(String, Instant)>,
    pub listening: Option<SocketAddr>,
}

fn dir_size(path: &Path) -> u64 {
    let mut total = 0u64;
    if let Ok(rd) = std::fs::read_dir(path) {
        for entry in rd.flatten() {
            let p = entry.path();
            let Ok(ft) = entry.file_type() else { continue };
            if ft.is_symlink() {
                continue;
            } else if ft.is_file() {
                total += entry.metadata().map(|m| m.len()).unwrap_or(0);
            } else if ft.is_dir() {
                total += dir_size(&p);
            }
        }
    }
    total
}

fn path_size(path: &Path) -> u64 {
    match std::fs::symlink_metadata(path) {
        Ok(md) if md.file_type().is_dir() => dir_size(path),
        Ok(md) if md.is_file() => md.len(),
        _ => 0,
    }
}

impl AppState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add_paths(&mut self, paths: Vec<PathBuf>) {
        for p in paths {
            let name = p
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| p.display().to_string());
            let size = path_size(&p);
            self.queue.push(QueuedItem {
                path: p,
                name,
                size,
            });
        }
    }

    pub fn remove_queue(&mut self, idx: usize) {
        if idx < self.queue.len() {
            self.queue.remove(idx);
        }
    }

    pub fn clear_queue(&mut self) {
        self.queue.clear();
    }

    pub fn queue_total(&self) -> u64 {
        self.queue.iter().map(|q| q.size).sum()
    }

    pub fn take_queue(&mut self) -> Vec<PathBuf> {
        self.queue.drain(..).map(|q| q.path).collect()
    }

    pub fn is_online(&self, device_id: &str) -> bool {
        self.peers.iter().any(|p| p.device_id == device_id)
    }

    pub(crate) fn toast(&mut self, text: String, now: Instant) {
        self.toast = Some((text, now + Duration::from_secs(6)));
    }

    pub fn apply_event(&mut self, ev: Event, now: Instant) {
        match ev {
            Event::Peers(peers) => self.peers = peers,
            Event::Trusted(trusted) => self.trusted = trusted,
            Event::PairingQr(qr) => self.qr = Some(qr),
            Event::Paired(info) => {
                if let Some(slot) = self
                    .trusted
                    .iter_mut()
                    .find(|t| t.device_id == info.device_id)
                {
                    *slot = info.clone();
                } else {
                    self.trusted.push(info.clone());
                }
                self.toast(format!("{} paired", info.name), now);
            }
            Event::Offer {
                transfer_id,
                from_name,
                entries,
                total_bytes,
                ..
            } => {
                self.offer = Some(OfferInfo {
                    transfer_id,
                    from_name,
                    entries,
                    total_bytes,
                });
            }
            Event::Progress {
                transfer_id,
                direction,
                target,
                bytes,
                total,
            } => {
                let idx = match self
                    .transfers
                    .iter()
                    .position(|t| t.id == transfer_id && t.direction == direction)
                {
                    Some(i) => i,
                    None => {
                        let mut row = TransferRow::new(transfer_id, direction, target);
                        row.started = Some(now);
                        self.transfers.push(row);
                        self.transfers.len() - 1
                    }
                };
                let Some(row) = self.transfers.get_mut(idx) else {
                    return;
                };
                row.bytes = bytes;
                row.total = total;
                row.samples.push_back((now, bytes));
                // Keep roughly the last second (plus one boundary sample).
                let window_start = now.checked_sub(Duration::from_secs(1)).unwrap_or(now);
                while row.samples.len() > 2 {
                    let second = row.samples[1].0;
                    if second < window_start {
                        row.samples.pop_front();
                    } else {
                        break;
                    }
                }
            }
            Event::Finished {
                transfer_id,
                direction,
                target,
                ok,
                message,
            } => {
                let idx = match self
                    .transfers
                    .iter()
                    .position(|t| t.id == transfer_id && t.direction == direction)
                {
                    Some(i) => i,
                    None => {
                        self.transfers
                            .push(TransferRow::new(transfer_id, direction, target));
                        self.transfers.len() - 1
                    }
                };
                let Some(row) = self.transfers.get_mut(idx) else {
                    return;
                };
                if ok && row.total > 0 {
                    row.bytes = row.total;
                }
                row.finished = Some((ok, message, now));
                // Cap the list at 8, dropping the oldest rows first.
                while self.transfers.len() > 8 {
                    self.transfers.remove(0);
                }
            }
            Event::Error(msg) => self.toast(msg, now),
        }
    }

    pub fn clear_offer(&mut self) {
        self.offer = None;
    }

    /// Expire toasts and prune long-finished transfers.
    pub fn tick(&mut self, now: Instant) {
        if let Some((_, expiry)) = &self.toast {
            if now >= *expiry {
                self.toast = None;
            }
        }
        self.transfers.retain(|t| match &t.finished {
            Some((_, _, at)) => now.duration_since(*at) <= Duration::from_secs(30),
            None => true,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aerodrop_core::service::TrustedInfo;
    use std::fs;

    fn progress(id: u64, bytes: u64, total: u64) -> Event {
        Event::Progress {
            transfer_id: id,
            direction: Direction::Outgoing,
            target: "Peer".into(),
            bytes,
            total,
        }
    }

    #[test]
    fn progress_speed_and_finished() {
        let mut s = AppState::new();
        let t0 = Instant::now();
        s.apply_event(progress(1, 0, 100_000_000), t0);
        s.apply_event(
            progress(1, 5_000_000, 100_000_000),
            t0 + Duration::from_millis(500),
        );
        s.apply_event(
            progress(1, 10_000_000, 100_000_000),
            t0 + Duration::from_secs(1),
        );
        assert_eq!(s.transfers.len(), 1);
        let speed = s.transfers[0].speed_mbps(t0 + Duration::from_secs(1));
        assert!((speed - 10.0).abs() < 0.01, "speed {speed}");
        assert!((s.transfers[0].percent() - 10.0).abs() < 0.01);
        s.apply_event(
            Event::Finished {
                transfer_id: 1,
                direction: Direction::Outgoing,
                target: "Peer".into(),
                ok: true,
                message: String::new(),
            },
            t0 + Duration::from_secs(1),
        );
        assert!(s.transfers[0].finished.as_ref().unwrap().0);
        assert_eq!(s.transfers[0].percent(), 100.0);
        // pruned after 30s idle
        s.tick(t0 + Duration::from_secs(32));
        assert!(s.transfers.is_empty());
    }

    #[test]
    fn avg_mbps_finished_and_tiny_dt_and_finished_only() {
        let mut s = AppState::new();
        let t0 = Instant::now();
        s.apply_event(progress(1, 50_000_000, 100_000_000), t0);
        s.apply_event(
            progress(1, 100_000_000, 100_000_000),
            t0 + Duration::from_secs(1),
        );
        assert_eq!(s.transfers[0].started, Some(t0));
        assert!(s.transfers[0].avg_mbps().is_none(), "not finished yet");
        s.apply_event(
            Event::Finished {
                transfer_id: 1,
                direction: Direction::Outgoing,
                target: "Peer".into(),
                ok: true,
                message: String::new(),
            },
            t0 + Duration::from_secs(2),
        );
        let avg = s.transfers[0].avg_mbps().expect("avg after finish");
        assert!((avg - 50.0).abs() < 0.01, "avg {avg}");
        assert_eq!(s.transfers[0].started, Some(t0), "start kept on update");

        // dt < 0.05 s -> None
        let mut s2 = AppState::new();
        s2.apply_event(progress(2, 10_000_000, 10_000_000), t0);
        s2.apply_event(
            Event::Finished {
                transfer_id: 2,
                direction: Direction::Outgoing,
                target: "Peer".into(),
                ok: true,
                message: String::new(),
            },
            t0 + Duration::from_millis(10),
        );
        assert!(s2.transfers[0].avg_mbps().is_none());

        // Finished-only row (no Progress) -> started None -> avg None
        let mut s3 = AppState::new();
        s3.apply_event(
            Event::Finished {
                transfer_id: 3,
                direction: Direction::Outgoing,
                target: "Peer".into(),
                ok: true,
                message: String::new(),
            },
            t0 + Duration::from_secs(1),
        );
        assert_eq!(s3.transfers[0].started, None);
        assert!(s3.transfers[0].avg_mbps().is_none());
    }

    #[test]
    fn offer_set_clear_and_toast_expiry() {
        let mut s = AppState::new();
        let t0 = Instant::now();
        s.apply_event(
            Event::Offer {
                transfer_id: 7,
                from_device_id: "dev1".into(),
                from_name: "Alice".into(),
                entries: vec![],
                total_bytes: 42,
            },
            t0,
        );
        assert_eq!(s.offer.as_ref().unwrap().from_name, "Alice");
        s.clear_offer();
        assert!(s.offer.is_none());
        s.apply_event(Event::Error("boom".into()), t0);
        assert_eq!(s.toast.as_ref().unwrap().0, "boom");
        s.tick(t0 + Duration::from_secs(5));
        assert!(s.toast.is_some());
        s.tick(t0 + Duration::from_secs(7));
        assert!(s.toast.is_none());
    }

    #[test]
    fn paired_toast_and_trusted_upsert() {
        let mut s = AppState::new();
        let info = TrustedInfo {
            device_id: "dev9".into(),
            name: "Phone".into(),
            server_fp: [1u8; 32],
            last_addr: None,
            added_at_secs: 0,
            auto_accept: false,
        };
        s.apply_event(Event::Paired(info.clone()), Instant::now());
        assert_eq!(s.trusted.len(), 1);
        assert!(s.toast.as_ref().unwrap().0.contains("Phone"));
        s.apply_event(Event::Paired(info), Instant::now());
        assert_eq!(s.trusted.len(), 1);
    }

    #[test]
    fn queue_add_remove_clear_total() {
        let td = tempfile::tempdir().unwrap();
        let f = td.path().join("a.txt");
        fs::write(&f, b"12345").unwrap();
        let sub = td.path().join("folder");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("b.txt"), b"123").unwrap();
        let mut s = AppState::new();
        s.add_paths(vec![f.clone(), sub.clone()]);
        assert_eq!(s.queue.len(), 2);
        assert_eq!(s.queue_total(), 8);
        assert_eq!(s.queue[0].name, "a.txt");
        s.remove_queue(0);
        assert_eq!(s.queue_total(), 3);
        s.clear_queue();
        assert!(s.queue.is_empty());
        s.add_paths(vec![f]);
        assert_eq!(s.take_queue().len(), 1);
        assert!(s.queue.is_empty());
    }
}
