use std::path::Path;

use globset::{Glob, GlobSet, GlobSetBuilder};

/// Matches built-in temp/OS junk files plus optional `.syncignore` glob patterns.
#[derive(Clone)]
pub struct IgnoreRules {
    custom: Option<GlobSet>,
}

impl IgnoreRules {
    pub fn load_for_root(root: &Path) -> Self {
        let ignore_file = root.join(".syncignore");
        if !ignore_file.exists() {
            return Self { custom: None };
        }
        let Ok(content) = std::fs::read_to_string(ignore_file) else {
            return Self { custom: None };
        };
        Self::from_lines(content.lines())
    }

    pub fn from_lines<'a, I: IntoIterator<Item = &'a str>>(lines: I) -> Self {
        let mut builder = GlobSetBuilder::new();
        let mut has_any = false;
        for raw in lines {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if let Ok(glob) = Glob::new(line) {
                builder.add(glob);
                has_any = true;
            }
            // Also match directory/subpath variants like `node_modules` -> `**/node_modules/**`.
            if !line.contains('/') && !line.contains('\\') {
                if let Ok(glob_sub) = Glob::new(&format!("**/{line}")) {
                    builder.add(glob_sub);
                    has_any = true;
                }
                if let Ok(glob_tree) = Glob::new(&format!("**/{line}/**")) {
                    builder.add(glob_tree);
                    has_any = true;
                }
            }
        }
        let custom = if has_any {
            builder.build().ok()
        } else {
            None
        };
        Self { custom }
    }

    /// Returns true if a relative path (using `/` separators) should be excluded from sync.
    pub fn is_ignored(&self, rel_path: &str) -> bool {
        let norm = rel_path.replace('\\', "/");
        let clean = norm.trim_matches('/');
        if clean.is_empty() {
            return false;
        }

        for seg in clean.split('/') {
            if is_builtin_ignored_segment(seg) {
                return true;
            }
        }

        if let Some(set) = &self.custom {
            if set.is_match(clean) {
                return true;
            }
        }

        false
    }
}

/// Built-in exclusions: our own files, plus the fixed list of OpenCloud Desktop
/// (`sync-exclude.lst`): temporary, lock and swap files of editors, and system files.
fn is_builtin_ignored_segment(seg: &str) -> bool {
    let lower = seg.to_ascii_lowercase();
    let l = lower.as_str();
    // `.*.*sw?` (vim swap files, `.*.sw?` included): a hidden name, then a dot, then
    // anything ending with "sw" plus one character.
    let vim_swap = l.strip_prefix('.').and_then(|r| r.split_once('.')).is_some_and(|(_, after)| {
        let mut c = after.chars().rev();
        c.next().is_some() && c.next() == Some('w') && c.next() == Some('s')
    });
    l.starts_with(".sync_journal.db")
        || l.starts_with(".opencloudsync.log")
        || l.starts_with(".owncloudsync.log")
        || l.starts_with(".sync_")
        || l.starts_with(".oc-rs-tmp.")
        || l.starts_with("~$")
        || l.starts_with(".~lock.")
        || l.starts_with("._")
        || l.ends_with('~')
        || l.contains(".~")
        || l.ends_with(".tmp")
        || l.ends_with(".crdownload")
        || l.ends_with(".part")
        || l.ends_with(".filepart")
        || l.ends_with(".kate-swp")
        || l.ends_with(".unison")
        || l.contains(".gnucash.tmp-")
        || l.starts_with(".synkron.")
        || l.starts_with(".symform")
        || l.starts_with(".fuse_hidden")
        || l.starts_with(".nfs")
        || l.starts_with(".trash-") && l.ends_with(|c: char| c.is_ascii_digit())
        || l.starts_with("icon\r")
        || seg == "Icon\r"
        || vim_swap
        || matches!(
            l,
            "thumbs.db"
                | "desktop.ini"
                | ".ds_store"
                | ".temporaryitems"
                | ".trashes"
                | ".documentrevisions-v100"
                | ".trash"
                | ".fseventd"
                | ".apdisk"
                | ".directory"
                | ".sync.ffs_db"
                | "my saved places."
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ignores_builtin_and_syncignore_patterns() {
        let rules = IgnoreRules::from_lines(["node_modules", "*.log", "target/**"]);
        assert!(rules.is_ignored("foo/.oc-rs-tmp.123"));
        assert!(rules.is_ignored("~$report.docx"));
        assert!(rules.is_ignored("app/node_modules/pkg/index.js"));
        assert!(rules.is_ignored("debug.log"));
        assert!(rules.is_ignored("target/debug/app.exe"));
        assert!(!rules.is_ignored("docs/notes.md"));
        // OpenCloud Desktop's fixed exclude list.
        for name in [
            "doc.txt~", ".~lock.rapport.odt#", "._photo.jpg", "~WRL0001.tmp", "a.filepart",
            ".rapport.txt.swp", ".x.swo", "f.kate-swp", ".Trash-1000", ".Trashes", ".directory",
            "copie.~1~", "My Saved Places.", ".nfs0001", ".fuse_hidden0001",
        ] {
            assert!(rules.is_ignored(name), "{name} must be ignored");
        }
        for name in ["swap.txt", "notes.sw", ".config", "Trash", "rapport final.docx", ".gitignore", "a.sw.txt"] {
            assert!(!rules.is_ignored(name), "{name} must be synced");
        }
    }
}
