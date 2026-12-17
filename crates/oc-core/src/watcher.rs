use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use notify::event::{ModifyKind, RenameMode};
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CoalescedKind {
    Upsert,
    Delete,
    /// Renamed or moved from `from_rel_path` -> `SettledEvent.rel_path`.
    Rename { from_rel_path: String },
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
    rename_from: Option<String>,
    deadline: Instant,
    retries: u32,
}

/// Coalesces rapid filesystem event bursts per path:
/// - `Create + Modify*` -> `Upsert`
/// - `Create + Delete` -> dropped (no-op for temp files!)
/// - `Modify + Delete` -> `Delete`
/// - `Rename(From) + Rename(To)` -> `Rename { from_rel_path }` (preserving chains `A->B->C`)
/// - Locked files on Windows -> re-queued with backoff without stalling other paths.
pub struct BurstCoalescer {
    debounce: Duration,
    pending: HashMap<String, PendingEntry>,
    pending_rename_from: Option<(String, Instant)>,
}

impl BurstCoalescer {
    pub fn new(debounce: Duration) -> Self {
        Self {
            debounce,
            pending: HashMap::new(),
            pending_rename_from: None,
        }
    }

    fn normalize_rel(rel_path: impl Into<String>) -> String {
        rel_path.into().replace('\\', "/").trim_matches('/').to_string()
    }

    pub fn push(&mut self, rel_path: impl Into<String>, op: RawOp, now: Instant) {
        let rel = Self::normalize_rel(rel_path);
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
                        if let Some(orig_from) = entry.rename_from.take() {
                            self.pending.remove(&rel);
                            self.push(orig_from, RawOp::Delete, now);
                        } else {
                            entry.op = RawOp::Delete;
                        }
                    }
                    (true, _) => {
                        entry.op = RawOp::Create;
                    }
                    (false, RawOp::Create) | (false, RawOp::Modify) => {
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
                        rename_from: None,
                        deadline,
                        retries: 0,
                    },
                );
            }
        }
    }

    /// Records the source side of an OS rename event (`RenameMode::From`).
    pub fn push_rename_from(&mut self, rel_path: impl Into<String>, now: Instant) {
        let rel = Self::normalize_rel(rel_path);
        if rel.is_empty() {
            return;
        }
        if let Some((prev_from, _)) = self.pending_rename_from.take() {
            if prev_from != rel {
                self.push(prev_from, RawOp::Delete, now);
            }
        }
        self.pending_rename_from = Some((rel, now));
    }

    /// Records the destination side of an OS rename event (`RenameMode::To`), pairing with `pending_rename_from` if present.
    pub fn push_rename_to(&mut self, rel_path: impl Into<String>, now: Instant) {
        let to = Self::normalize_rel(rel_path);
        if to.is_empty() {
            self.flush_stale_rename_from(now);
            return;
        }
        let deadline = now + self.debounce;
        if let Some((from, _)) = self.pending_rename_from.take() {
            if from == to {
                return;
            }
            if let Some(prev) = self.pending.remove(&from) {
                if prev.was_created {
                    // Created and renamed before ever syncing -> upload directly at destination.
                    self.pending.insert(
                        to,
                        PendingEntry {
                            op: RawOp::Create,
                            was_created: true,
                            rename_from: None,
                            deadline,
                            retries: 0,
                        },
                    );
                    return;
                }
                if let Some(orig_from) = prev.rename_from {
                    // Chained rename A -> B -> C: collapse to A -> C (or no-op if C == A).
                    if orig_from != to {
                        self.pending.insert(
                            to,
                            PendingEntry {
                                op: RawOp::Modify,
                                was_created: false,
                                rename_from: Some(orig_from),
                                deadline,
                                retries: 0,
                            },
                        );
                    }
                    return;
                }
            }
            self.pending.insert(
                to,
                PendingEntry {
                    op: RawOp::Modify,
                    was_created: false,
                    rename_from: Some(from),
                    deadline,
                    retries: 0,
                },
            );
        } else {
            // Moved into the sync root from outside (or from an ignored temp file).
            self.push(to, RawOp::Create, now);
        }
    }

    /// Records an atomic two-path rename event (`RenameMode::Both`).
    pub fn push_rename_both(
        &mut self,
        from_rel: impl Into<String>,
        to_rel: impl Into<String>,
        now: Instant,
    ) {
        self.push_rename_from(from_rel, now);
        self.push_rename_to(to_rel, now);
    }

    /// Flushes any unpaired `pending_rename_from` as a `Delete` (e.g. moved to an ignored path or outside root).
    pub fn flush_stale_rename_from(&mut self, now: Instant) {
        if let Some((from, _)) = self.pending_rename_from.take() {
            self.push(from, RawOp::Delete, now);
        }
    }

    /// Drains events whose debounce deadline has elapsed.
    pub fn drain_ready(&mut self, now: Instant) -> Vec<SettledEvent> {
        if let Some((_, ts)) = self.pending_rename_from {
            if ts + self.debounce <= now {
                if let Some((from, _)) = self.pending_rename_from.take() {
                    self.push(from, RawOp::Delete, ts);
                }
            }
        }

        let ready_keys: Vec<String> = self
            .pending
            .iter()
            .filter(|(_, e)| e.deadline <= now)
            .map(|(k, _)| k.clone())
            .collect();

        let mut out = Vec::with_capacity(ready_keys.len());
        for k in ready_keys {
            if let Some(entry) = self.pending.remove(&k) {
                let kind = if let Some(from_rel_path) = entry.rename_from {
                    CoalescedKind::Rename { from_rel_path }
                } else {
                    match entry.op {
                        RawOp::Create | RawOp::Modify => CoalescedKind::Upsert,
                        RawOp::Delete => CoalescedKind::Delete,
                    }
                };
                out.push(SettledEvent { rel_path: k, kind });
            }
        }
        out
    }

    /// Re-queues a path that was locked (e.g. `ERROR_SHARING_VIOLATION` on Windows) with bounded backoff.
    pub fn requeue_locked(&mut self, rel_path: &str, now: Instant) -> bool {
        let key = Self::normalize_rel(rel_path);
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
                rename_from: None,
                deadline: now + Duration::from_millis(delay_ms),
                retries,
            },
        );
        true
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        let pending_min = self.pending.values().map(|e| e.deadline).min();
        let rename_min = self.pending_rename_from.as_ref().map(|(_, ts)| *ts + self.debounce);
        match (pending_min, rename_min) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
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
                        let now = Instant::now();
                        match ev.kind {
                            EventKind::Modify(ModifyKind::Name(RenameMode::Both))
                                if ev.paths.len() >= 2 =>
                            {
                                let from_p = &ev.paths[0];
                                let to_p = &ev.paths[1];
                                if !echo.is_suppressed(from_p) && !echo.is_suppressed(to_p) {
                                    let from_rel = rel_if_valid(&root, from_p);
                                    let to_rel = rel_if_valid(&root, to_p);
                                    match (from_rel, to_rel) {
                                        (Some(f), Some(t)) => {
                                            let f_ign = ignore.is_ignored(&f);
                                            let t_ign = ignore.is_ignored(&t);
                                            match (f_ign, t_ign) {
                                                (false, false) => coalescer.push_rename_both(f, t, now),
                                                (true, false) => coalescer.push(t, RawOp::Create, now),
                                                (false, true) => coalescer.push(f, RawOp::Delete, now),
                                                (true, true) => {}
                                            }
                                        }
                                        (None, Some(t)) if !ignore.is_ignored(&t) => {
                                            coalescer.push(t, RawOp::Create, now);
                                        }
                                        (Some(f), None) if !ignore.is_ignored(&f) => {
                                            coalescer.push(f, RawOp::Delete, now);
                                        }
                                        _ => {}
                                    }
                                }
                            }
                            EventKind::Modify(ModifyKind::Name(RenameMode::From)) => {
                                for path in ev.paths {
                                    if echo.is_suppressed(&path) {
                                        continue;
                                    }
                                    if let Some(rel) = rel_if_valid(&root, &path) {
                                        if !ignore.is_ignored(&rel) {
                                            coalescer.push_rename_from(rel, now);
                                        }
                                    }
                                }
                            }
                            EventKind::Modify(ModifyKind::Name(RenameMode::To)) => {
                                for path in ev.paths {
                                    if echo.is_suppressed(&path) {
                                        continue;
                                    }
                                    if let Some(rel) = rel_if_valid(&root, &path) {
                                        if ignore.is_ignored(&rel) {
                                            coalescer.flush_stale_rename_from(now);
                                        } else {
                                            coalescer.push_rename_to(rel, now);
                                        }
                                    } else {
                                        coalescer.flush_stale_rename_from(now);
                                    }
                                }
                            }
                            EventKind::Modify(ModifyKind::Name(_)) => {
                                for path in ev.paths {
                                    if echo.is_suppressed(&path) {
                                        continue;
                                    }
                                    if let Some(rel) = rel_if_valid(&root, &path) {
                                        if !ignore.is_ignored(&rel) {
                                            let op = if path.exists() {
                                                RawOp::Modify
                                            } else {
                                                RawOp::Delete
                                            };
                                            coalescer.push(rel, op, now);
                                        }
                                    }
                                }
                            }
                            EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_) => {
                                let op = match ev.kind {
                                    EventKind::Create(_) => RawOp::Create,
                                    EventKind::Modify(_) => RawOp::Modify,
                                    EventKind::Remove(_) => RawOp::Delete,
                                    _ => continue,
                                };
                                for path in ev.paths {
                                    if echo.is_suppressed(&path) {
                                        continue;
                                    }
                                    if let Some(rel) = rel_if_valid(&root, &path) {
                                        if !ignore.is_ignored(&rel) {
                                            coalescer.push(rel, op, now);
                                        }
                                    }
                                }
                            }
                            _ => {}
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

fn rel_if_valid(root: &Path, path: &Path) -> Option<String> {
    let rel = path.strip_prefix(root).ok()?;
    let rel_str = rel.to_string_lossy().replace('\\', "/");
    if rel_str.is_empty() {
        None
    } else {
        Some(rel_str)
    }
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

    #[test]
    fn coalescer_pairs_rename_from_and_to() {
        let mut c = BurstCoalescer::new(Duration::from_millis(100));
        let t0 = Instant::now();
        c.push_rename_from("docs/old.txt", t0);
        c.push_rename_to("docs/new.txt", t0 + Duration::from_millis(5));
        let ready = c.drain_ready(t0 + Duration::from_millis(150));
        assert_eq!(
            ready,
            vec![SettledEvent {
                rel_path: "docs/new.txt".into(),
                kind: CoalescedKind::Rename {
                    from_rel_path: "docs/old.txt".into(),
                },
            }]
        );
    }

    #[test]
    fn coalescer_chains_multiple_renames() {
        let mut c = BurstCoalescer::new(Duration::from_millis(100));
        let t0 = Instant::now();
        c.push_rename_both("a.txt", "b.txt", t0);
        c.push_rename_both("b.txt", "c.txt", t0 + Duration::from_millis(10));
        let ready = c.drain_ready(t0 + Duration::from_millis(200));
        assert_eq!(
            ready,
            vec![SettledEvent {
                rel_path: "c.txt".into(),
                kind: CoalescedKind::Rename {
                    from_rel_path: "a.txt".into(),
                },
            }]
        );
    }

    #[test]
    fn coalescer_unpaired_rename_from_becomes_delete() {
        let mut c = BurstCoalescer::new(Duration::from_millis(100));
        let t0 = Instant::now();
        c.push_rename_from("moved_out.txt", t0);
        assert!(c.drain_ready(t0 + Duration::from_millis(50)).is_empty());
        let ready = c.drain_ready(t0 + Duration::from_millis(150));
        assert_eq!(
            ready,
            vec![SettledEvent {
                rel_path: "moved_out.txt".into(),
                kind: CoalescedKind::Delete,
            }]
        );
    }

    #[test]
    fn coalescer_create_then_rename_becomes_upsert() {
        let mut c = BurstCoalescer::new(Duration::from_millis(100));
        let t0 = Instant::now();
        c.push("new_tmp.txt", RawOp::Create, t0);
        c.push_rename_both("new_tmp.txt", "final.txt", t0 + Duration::from_millis(10));
        let ready = c.drain_ready(t0 + Duration::from_millis(200));
        assert_eq!(
            ready,
            vec![SettledEvent {
                rel_path: "final.txt".into(),
                kind: CoalescedKind::Upsert,
            }]
        );
    }
}
