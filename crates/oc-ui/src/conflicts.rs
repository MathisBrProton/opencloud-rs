//! Conflicts screen: the two versions side by side (size, date, text differences) and the
//! three ways to settle them.

use std::path::{Path, PathBuf};

use oc_core::db::ConflictRecord;

/// One version of a conflicting file, as read from the disk.
#[derive(Debug, Clone)]
pub struct VersionView {
    pub path: PathBuf,
    pub size: Option<u64>,
    pub modified: Option<chrono::DateTime<chrono::Local>>,
    /// Online-only file (VFS): not read, it would be downloaded just for a preview.
    pub online_only: bool,
}

/// What the screen shows for one conflict.
#[derive(Debug, Clone)]
pub struct ConflictView {
    pub record: ConflictRecord,
    pub local: VersionView,
    pub server: VersionView,
    pub identical: bool,
    /// Lines only in the local version / only in the server version (text files only).
    pub diff: Option<(Vec<String>, Vec<String>)>,
}

const PREVIEW_MAX_BYTES: u64 = 512 * 1024;
const DIFF_MAX_LINES: usize = 12;

fn version(path: PathBuf) -> VersionView {
    let meta = std::fs::metadata(&path).ok();
    VersionView {
        size: meta.as_ref().map(|m| m.len()),
        modified: meta
            .as_ref()
            .and_then(|m| m.modified().ok())
            .map(chrono::DateTime::<chrono::Local>::from),
        online_only: meta.as_ref().is_some_and(is_online_only),
        path,
    }
}

#[cfg(windows)]
fn is_online_only(m: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    const RECALL_ON_DATA_ACCESS: u32 = 0x0040_0000;
    const OFFLINE: u32 = 0x1000;
    m.file_attributes() & (RECALL_ON_DATA_ACCESS | OFFLINE) != 0
}

#[cfg(not(windows))]
fn is_online_only(_m: &std::fs::Metadata) -> bool {
    false
}

fn readable(v: &VersionView) -> Option<Vec<u8>> {
    if v.online_only || v.size? > PREVIEW_MAX_BYTES {
        return None;
    }
    std::fs::read(&v.path).ok()
}

/// Lines of each text not found in the other, in order (a short summary, not a full diff).
pub fn line_differences(local: &str, server: &str) -> (Vec<String>, Vec<String>) {
    use std::collections::HashMap;
    fn counts(t: &str) -> HashMap<&str, usize> {
        let mut m = HashMap::new();
        for l in t.lines() {
            *m.entry(l).or_insert(0) += 1;
        }
        m
    }
    fn only_in(t: &str, other: &HashMap<&str, usize>) -> Vec<String> {
        let mut left = other.clone();
        t.lines()
            .filter(|l| match left.get_mut(l) {
                Some(n) if *n > 0 => {
                    *n -= 1;
                    false
                }
                _ => true,
            })
            .map(str::to_string)
            .collect()
    }
    (only_in(local, &counts(server)), only_in(server, &counts(local)))
}

pub fn build_view(record: &ConflictRecord, root: &Path) -> ConflictView {
    let resolve = |rel: &str| root.join(rel.replace('/', std::path::MAIN_SEPARATOR_STR));
    let local = version(resolve(&record.conflict_path));
    let server = version(resolve(&record.rel_path));
    let (a, b) = (readable(&local), readable(&server));
    let identical = matches!((&a, &b), (Some(x), Some(y)) if x == y);
    let diff = match (&a, &b) {
        (Some(x), Some(y)) if !identical => match (std::str::from_utf8(x), std::str::from_utf8(y)) {
            (Ok(x), Ok(y)) => {
                let (mut l, mut s) = line_differences(x, y);
                l.truncate(DIFF_MAX_LINES);
                s.truncate(DIFF_MAX_LINES);
                Some((l, s))
            }
            _ => None,
        },
        _ => None,
    };
    ConflictView {
        record: record.clone(),
        local,
        server,
        identical,
        diff,
    }
}

pub fn human_size(n: u64) -> String {
    match n {
        n if n >= 1 << 30 => format!("{:.1} Go", n as f64 / (1u64 << 30) as f64),
        n if n >= 1 << 20 => format!("{:.1} Mo", n as f64 / (1u64 << 20) as f64),
        n if n >= 1 << 10 => format!("{:.1} Ko", n as f64 / 1024.0),
        n => format!("{n} octets"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_differences_lists_what_each_side_adds() {
        let (local, server) = line_differences("a\nb\nc\nc\n", "a\nc\nd\n");
        assert_eq!(local, ["b", "c"]);
        assert_eq!(server, ["d"]);
    }

    #[test]
    fn view_compares_both_versions() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "commun\nserveur\n").unwrap();
        std::fs::write(dir.path().join("a (conflict PC 1).txt"), "commun\nlocal\n").unwrap();
        let rec = ConflictRecord {
            id: 1,
            space_id: "s".into(),
            rel_path: "a.txt".into(),
            conflict_path: "a (conflict PC 1).txt".into(),
            reason: "r".into(),
            created_at: 0,
            resolved: false,
        };
        let v = build_view(&rec, dir.path());
        assert!(!v.identical);
        assert_eq!(v.diff, Some((vec!["local".to_string()], vec!["serveur".to_string()])));
        std::fs::write(dir.path().join("a (conflict PC 1).txt"), "commun\nserveur\n").unwrap();
        assert!(build_view(&rec, dir.path()).identical);
    }
}
