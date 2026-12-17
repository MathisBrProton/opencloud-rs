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

fn is_builtin_ignored_segment(seg: &str) -> bool {
    let lower = seg.to_ascii_lowercase();
    lower.starts_with(".sync_journal.db")
        || lower.starts_with(".opencloudsync.log")
        || lower.starts_with(".owncloudsync.log")
        || lower.starts_with("._sync_")
        || lower.starts_with(".sync_")
        || lower.starts_with(".oc-rs-tmp.")
        || lower.starts_with("~$")
        || lower.ends_with(".tmp")
        || lower.ends_with(".crdownload")
        || lower.ends_with(".part")
        || lower == "thumbs.db"
        || lower == "desktop.ini"
        || lower == ".ds_store"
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
    }
}
