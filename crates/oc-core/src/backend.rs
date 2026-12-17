use std::path::{Path, PathBuf};

use async_trait::async_trait;
use oc_protocol::webdav::{download_to_writer, DavItem, Sha1Writer};

use crate::watcher::EchoSuppressor;
use crate::{CoreError, Result};

#[derive(Debug, Clone)]
pub struct LocalMeta {
    pub is_dir: bool,
    pub size: u64,
    pub mtime_unix: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalChangeDecision {
    Upload,
    SkipInSync,
}

/// Abstraction over local filesystem sync vs Windows CFAPI Virtual File System.
#[async_trait]
pub trait SyncBackend: Send + Sync {
    async fn ensure_dir(&self, root: &Path, rel_path: &str) -> Result<()>;

    async fn download_item(
        &self,
        http: &reqwest::Client,
        token: &str,
        space_dav_url: &str,
        root: &Path,
        item: &DavItem,
        local_baseline: Option<(u64, i64)>,
    ) -> Result<(Option<String>, i64)>;

    async fn delete_local(&self, root: &Path, rel_path: &str) -> Result<()>;

    async fn local_meta(&self, root: &Path, rel_path: &str) -> Result<Option<LocalMeta>>;

    fn is_vfs(&self) -> bool {
        false
    }

    async fn classify_local_event(&self, _root: &Path, _rel_path: &str) -> Result<LocalChangeDecision> {
        Ok(LocalChangeDecision::Upload)
    }

    async fn mark_in_sync(
        &self,
        _root: &Path,
        _space_id: &str,
        _remote_id: &str,
        _rel_path: &str,
    ) -> Result<()> {
        Ok(())
    }
}

/// Atomic local-disk sync backend (writes to `.oc-rs-tmp.<uuid>`, sets mtime, suppresses watcher echo, renames).
pub struct LocalSyncBackend {
    pub echo: EchoSuppressor,
}

impl LocalSyncBackend {
    pub fn new(echo: EchoSuppressor) -> Self {
        Self { echo }
    }

    pub fn resolve(root: &Path, rel_path: &str) -> PathBuf {
        if rel_path.is_empty() {
            root.to_path_buf()
        } else {
            root.join(rel_path.replace('/', std::path::MAIN_SEPARATOR_STR))
        }
    }
}

#[async_trait]
impl SyncBackend for LocalSyncBackend {
    async fn ensure_dir(&self, root: &Path, rel_path: &str) -> Result<()> {
        let target = Self::resolve(root, rel_path);
        if !target.exists() {
            self.echo.suppress(&target);
            tokio::fs::create_dir_all(&target).await?;
        }
        Ok(())
    }

    async fn download_item(
        &self,
        http: &reqwest::Client,
        token: &str,
        space_dav_url: &str,
        root: &Path,
        item: &DavItem,
        local_baseline: Option<(u64, i64)>,
    ) -> Result<(Option<String>, i64)> {
        let target = Self::resolve(root, &item.rel_path);
        let parent = target.parent().unwrap_or(root);
        if !parent.exists() {
            self.echo.suppress(parent);
            tokio::fs::create_dir_all(parent).await?;
        }
        ensure_free_space(parent, item.size)?;

        let tmp_name = format!(".oc-rs-tmp.{}", uuid::Uuid::new_v4());
        let tmp_path = parent.join(tmp_name);
        self.echo.suppress(&tmp_path);
        self.echo.suppress(&target);
        // Removed whatever happens (error, task cancelled mid-download).
        let mut tmp_guard = TmpFile(Some(tmp_path.clone()));

        let mut file = Sha1Writer::new(tokio::fs::File::create(&tmp_path).await?);
        let download_res = download_to_writer(
            http,
            token,
            space_dav_url,
            &item.rel_path,
            &mut file,
            None,
        )
        .await;

        let (sha1, file) = file.finish();
        drop(file);
        download_res?;

        let mtime = if item.mtime_unix > 0 {
            item.mtime_unix
        } else {
            chrono::Utc::now().timestamp()
        };
        let sys_time =
            std::time::UNIX_EPOCH + std::time::Duration::from_secs(mtime.max(0) as u64);
        if let Ok(f) = std::fs::File::options().write(true).open(&tmp_path) {
            let _ = f.set_modified(sys_time);
        }

        if let Some(expected) = item.sha1.as_deref().filter(|s| !s.is_empty()) {
            if !expected.eq_ignore_ascii_case(&sha1) {
                return Err(CoreError::Retry(format!(
                    "contenu reçu corrompu (somme de contrôle différente de celle du serveur) : {}",
                    item.rel_path
                )));
            }
        }
        ensure_local_unchanged(&target, local_baseline)?;
        self.echo.suppress(&target);
        // A read-only file cannot be replaced: lift the flag, put it back on the new version.
        let read_only = std::fs::metadata(&target).map(|m| m.permissions().readonly()).unwrap_or(false);
        if read_only {
            set_read_only(&target, false)?;
        }
        if let Err(e) = tokio::fs::rename(&tmp_path, &target).await {
            if read_only {
                let _ = set_read_only(&target, true);
            }
            return Err(e.into());
        }
        tmp_guard.0 = None;
        if read_only {
            set_read_only(&target, true)?;
        }

        Ok((Some(sha1), mtime))
    }

    async fn delete_local(&self, root: &Path, rel_path: &str) -> Result<()> {
        let target = Self::resolve(root, rel_path);
        if !target.exists() {
            return Ok(());
        }
        self.echo.suppress(&target);
        if target.is_dir() {
            tokio::fs::remove_dir_all(&target).await?;
        } else {
            tokio::fs::remove_file(&target).await?;
        }
        Ok(())
    }

    async fn local_meta(&self, root: &Path, rel_path: &str) -> Result<Option<LocalMeta>> {
        let target = Self::resolve(root, rel_path);
        // Links and junctions are not followed (same rule as the full scan): their target
        // lies outside the synced folder.
        let meta = match tokio::fs::symlink_metadata(&target).await {
            Ok(m) if m.file_type().is_symlink() => return Ok(None),
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let mtime_unix = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        Ok(Some(LocalMeta {
            is_dir: meta.is_dir(),
            size: if meta.is_dir() { 0 } else { meta.len() },
            mtime_unix,
        }))
    }
}

/// Temporary download file, deleted when dropped unless it was moved into place.
struct TmpFile(Option<PathBuf>);

impl Drop for TmpFile {
    fn drop(&mut self) {
        if let Some(p) = self.0.take() {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// The file about to be replaced must still be the one last synced (`baseline` = its size and
/// mtime then), or absent: an edit made during the download is never overwritten. The next
/// pass then sees both sides changed and keeps both versions.
pub fn ensure_local_unchanged(target: &Path, baseline: Option<(u64, i64)>) -> Result<()> {
    let Ok(meta) = std::fs::metadata(target) else {
        return Ok(());
    };
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    match baseline {
        Some((size, m)) if !meta.is_dir() && meta.len() == size && mtime == m => Ok(()),
        _ => Err(CoreError::Retry(format!(
            "modifié localement pendant le téléchargement, conservé : {}",
            target.display()
        ))),
    }
}

/// Space kept free on the local disk, as the official client does: a download never fills it.
const MIN_FREE_BYTES: u64 = 250 * 1024 * 1024;

pub fn ensure_free_space(dir: &Path, needed: u64) -> Result<()> {
    match crate::win_integration::free_disk_space(dir) {
        Some(free) if free < needed.saturating_add(MIN_FREE_BYTES) => Err(CoreError::Retry(format!(
            "espace disque insuffisant : {} Mo libres, {} Mo nécessaires (250 Mo gardés libres)",
            free / 1_048_576,
            needed / 1_048_576 + 250
        ))),
        _ => Ok(()),
    }
}

fn set_read_only(path: &Path, on: bool) -> std::io::Result<()> {
    let mut perm = std::fs::metadata(path)?.permissions();
    #[allow(clippy::permissions_set_readonly_false)] // Windows attribute, not Unix modes.
    perm.set_readonly(on);
    std::fs::set_permissions(path, perm)
}
