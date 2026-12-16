use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use notify::{Config, Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use tokio::sync::mpsc;

use crate::ignore::IgnoreRules;
use crate::Result;

/// Suppresses filesystem watcher echoes caused by the sync engine's own local writes/deletes.
#[derive(Clone, Default)]
pub struct EchoSuppressor {
    entries: Arc<Mutex<HashMap<PathBuf, Instant>>>,
}

impl EchoSuppressor {
    const TTL: Duration = Duration::from_secs(3);

    pub fn suppress(&self, path: &Path) {
        let norm = normalize_key(path);
        let mut guard = self.entries.lock().expect("echo mutex poisoned");
        let now = Instant::now();
        guard.retain(|_, exp| *exp > now);
        guard.insert(norm, now + Self::TTL);
    }

    pub fn is_suppressed(&self, path: &Path) -> bool {
        let norm = normalize_key(path);
        let mut guard = self.entries.lock().expect("echo mutex poisoned");
        let now = Instant::now();
        if let Some(exp) = guard.get(&norm) {
            if *exp > now {
                return true;
            }
            guard.remove(&norm);
        }
        false
    }
}

fn normalize_key(path: &Path) -> PathBuf {
    let s = path.to_string_lossy().replace('\\', "/");
    #[cfg(windows)]
    {
        PathBuf::from(s.to_ascii_lowercase())
    }
    #[cfg(not(windows))]
    {
        PathBuf::from(s)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoalescedKind {
    Upsert,
    Delete,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettledEvent {
    pub rel_path: String,
    pub kind: CoalescedKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RawOp {
    Create,
    Modify,
    Delete,
}

#[derive(Debug, Clone)]
struct PendingEntry {
    op: RawOp,
    was_created: bool,
    deadline: Instant,
    retries: u32,
}

/// Coalesces rapid filesystem event bursts per path:
/// - `Create + Modify*` -> `Upsert`
/// - `Create + Delete` -> dropped (no-op for temp files!)
/// - `Modify + Delete` -> `Delete`
/// - Locked files on Windows -> re-queued with backoff without stalling other paths.
pub struct BurstCoalescer {
    debounce: Duration,
    pending: HashMap<String, PendingEntry>,
}

impl BurstCoalescer {
    pub fn new(debounce: Duration) -> Self {
        Self {
            debounce,
            pending: HashMap::new(),
        }
    }

    pub fn push(&mut self, rel_path: impl Into<String>, op: RawOp, now: Instant) {
        let rel = rel_path.into().replace('\\', "/").trim_matches('/').to_string();
        if rel.is_empty() {
            return;
        }
        let deadline = now + self.debounce;
        match self.pending.get_mut(&rel) {
            Some(entry) => {
                entry.deadline = deadline;
                match (entry.was_created, op) {
                    (true, RawOp::Delete) => {
                        // File was created and deleted within the debounce window -> no-op!
                        self.pending.remove(&rel);
                    }
                    (_, RawOp::Delete) => {
                        entry.op = RawOp::Delete;
                    }
                    (true, _) => {
                        entry.op = RawOp::Create;
                    }
                    (false, RawOp::Create) => {
                        entry.op = RawOp::Modify;
                    }
                    (false, RawOp::Modify) => {
                        entry.op = RawOp::Modify;
                    }
                }
            }
            None => {
                self.pending.insert(
                    rel,
                    PendingEntry {
                        op,
                        was_created: op == RawOp::Create,
                        deadline,
                        retries: 0,
                    },
                );
            }
        }
    }

    /// Drains events whose debounce deadline has elapsed.
    pub fn drain_ready(&mut self, now: Instant) -> Vec<SettledEvent> {
        let ready_keys: Vec<String> = self
            .pending
            .iter()
            .filter(|(_, e)| e.deadline <= now)
            .map(|(k, _)| k.clone())
            .collect();

        let mut out = Vec::with_capacity(ready_keys.len());
        for k in ready_keys {
            if let Some(entry) = self.pending.remove(&k) {
                let kind = match entry.op {
                    RawOp::Create | RawOp::Modify => CoalescedKind::Upsert,
                    RawOp::Delete => CoalescedKind::Delete,
                };
                out.push(SettledEvent { rel_path: k, kind });
            }
        }
        out
    }

    /// Re-queues a path that was locked (e.g. `ERROR_SHARING_VIOLATION` on Windows) with bounded backoff.
    pub fn requeue_locked(&mut self, rel_path: &str, now: Instant) -> bool {
        let key = rel_path.replace('\\', "/").trim_matches('/').to_string();
        let retries = self.pending.get(&key).map(|e| e.retries + 1).unwrap_or(1);
        if retries > 8 {
            return false;
        }
        let delay_ms = (200u64 * (1u64 << (retries - 1).min(5))).min(5000);
        self.pending.insert(
            key,
            PendingEntry {
                op: RawOp::Modify,
                was_created: false,
                deadline: now + Duration::from_millis(delay_ms),
                retries,
            },
        );
        true
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        self.pending.values().map(|e| e.deadline).min()
    }
}

/// Checks whether a local file is readable (not exclusively locked by another Windows process).
pub fn is_file_unlocked(path: &Path) -> bool {
    if !path.exists() || path.is_dir() {
        return true;
    }
    std::fs::File::open(path).is_ok()
}

/// Spawns a native OS recursive watcher that feeds debounced, echo-filtered `SettledEvent`s.
pub fn spawn_space_watcher(
    root: PathBuf,
    ignore: IgnoreRules,
    echo: EchoSuppressor,
    debounce: Duration,
    out_tx: mpsc::Sender<Vec<SettledEvent>>,
) -> Result<RecommendedWatcher> {
    let (raw_tx, mut raw_rx) = mpsc::channel::<notify::Result<Event>>(1024);

    let mut watcher = RecommendedWatcher::new(
        move |res| {
            let _ = raw_tx.blocking_send(res);
        },
        Config::default(),
    )?;
    watcher.watch(&root, RecursiveMode::Recursive)?;

    tokio::spawn(async move {
        let mut coalescer = BurstCoalescer::new(debounce);
        loop {
            let sleep_dur = coalescer
                .next_deadline()
                .map(|d| d.saturating_duration_since(Instant::now()))
                .unwrap_or(Duration::from_secs(60));

            tokio::select! {
                maybe_ev = raw_rx.recv() => {
                    let Some(ev_res) = maybe_ev else { break; };
                    if let Ok(ev) = ev_res {
                        let op = match ev.kind {
                            EventKind::Create(_) => Some(RawOp::Create),
                            EventKind::Modify(_) => Some(RawOp::Modify),
                            EventKind::Remove(_) => Some(RawOp::Delete),
                            _ => None,
                        };
                        if let Some(op) = op {
                            let now = Instant::now();
                            for path in ev.paths {
                                if echo.is_suppressed(&path) {
                                    continue;
                                }
                                if let Ok(rel) = path.strip_prefix(&root) {
                                    let rel_str = rel.to_string_lossy().replace('\\', "/");
                                    if !rel_str.is_empty() && !ignore.is_ignored(&rel_str) {
                                        coalescer.push(rel_str, op, now);
                                    }
                                }
                            }
                        }
                    }
                }
                _ = tokio::time::sleep(sleep_dur) => {}
            }

            let now = Instant::now();
            let ready = coalescer.drain_ready(now);
            if !ready.is_empty() {
                let mut unlocked = Vec::with_capacity(ready.len());
                for ev in ready {
                    if ev.kind == CoalescedKind::Upsert {
                        let full = root.join(ev.rel_path.replace('/', std::path::MAIN_SEPARATOR_STR));
                        if !is_file_unlocked(&full) {
                            coalescer.requeue_locked(&ev.rel_path, now);
                            continue;
                        }
                    }
                    unlocked.push(ev);
                }
                if !unlocked.is_empty() && out_tx.send(unlocked).await.is_err() {
                    break;
                }
            }
        }
    });

    Ok(watcher)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coalescer_drops_create_then_delete_temp_files() {
        let mut c = BurstCoalescer::new(Duration::from_millis(150));
        let t0 = Instant::now();
        c.push("temp.dat", RawOp::Create, t0);
        c.push("temp.dat", RawOp::Modify, t0 + Duration::from_millis(20));
        c.push("temp.dat", RawOp::Delete, t0 + Duration::from_millis(40));
        assert!(c.drain_ready(t0 + Duration::from_secs(1)).is_empty());
    }

    #[test]
    fn coalescer_merges_rapid_burst_into_single_upsert() {
        let mut c = BurstCoalescer::new(Duration::from_millis(100));
        let t0 = Instant::now();
        for i in 0..50 {
            c.push("burst.txt", RawOp::Modify, t0 + Duration::from_millis(i));
        }
        assert!(c.drain_ready(t0 + Duration::from_millis(80)).is_empty());
        let ready = c.drain_ready(t0 + Duration::from_millis(200));
        assert_eq!(
            ready,
            vec![SettledEvent {
                rel_path: "burst.txt".into(),
                kind: CoalescedKind::Upsert
            }]
        );
    }

    #[test]
    fn echo_suppressor_works() {
        let sup = EchoSuppressor::default();
        let p = PathBuf::from(r"C:\Temp\Hello.txt");
        assert!(!sup.is_suppressed(&p));
        sup.suppress(&p);
        assert!(sup.is_suppressed(&p));
    }
}
