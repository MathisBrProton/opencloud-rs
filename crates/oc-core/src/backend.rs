use std::path::{Path, PathBuf};

use async_trait::async_trait;
use oc_protocol::webdav::{download_to_writer, sha1_file, DavItem};

use crate::watcher::EchoSuppressor;
use crate::Result;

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
    ) -> Result<(Option<String>, i64)> {
        let target = Self::resolve(root, &item.rel_path);
        let parent = target.parent().unwrap_or(root);
        if !parent.exists() {
            self.echo.suppress(parent);
            tokio::fs::create_dir_all(parent).await?;
        }

        let tmp_name = format!(".oc-rs-tmp.{}", uuid::Uuid::new_v4());
        let tmp_path = parent.join(tmp_name);
        self.echo.suppress(&tmp_path);
        self.echo.suppress(&target);

        let mut file = tokio::fs::File::create(&tmp_path).await?;
        let download_res = download_to_writer(
            http,
            token,
            space_dav_url,
            &item.rel_path,
            &mut file,
            None,
        )
        .await;

        if let Err(err) = download_res {
            drop(file);
            let _ = tokio::fs::remove_file(&tmp_path).await;
            return Err(err.into());
        }
        drop(file);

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

        let sha1 = sha1_file(&tmp_path).await?;
        self.echo.suppress(&target);
        tokio::fs::rename(&tmp_path, &target).await?;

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
