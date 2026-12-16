pub mod identity;

use std::path::Path;

use async_trait::async_trait;
use oc_core::backend::{LocalMeta, SyncBackend};
use oc_core::watcher::EchoSuppressor;
use oc_core::{CoreError, Result};
use oc_protocol::webdav::DavItem;

#[cfg(windows)]
mod win_impl {
    use std::collections::HashMap;
    use std::ffi::c_void;
    use std::path::Path;
    use std::sync::{Arc, Mutex};

    use oc_core::{CoreError, Result};
    use oc_protocol::auth::TokenManager;
    use oc_protocol::webdav::{download_to_writer, DavItem};
    use tokio::io::{AsyncWrite, AsyncWriteExt};
    use tokio::runtime::Handle;
    use tokio_util::sync::CancellationToken;
    use windows::core::{HSTRING, PCWSTR};
    use windows::Win32::Foundation::{NTSTATUS, STATUS_SUCCESS, STATUS_UNSUCCESSFUL};
    use windows::Win32::Storage::CloudFilters::{
        CfConnectSyncRoot, CfCreatePlaceholders, CfDehydratePlaceholder, CfDisconnectSyncRoot,
        CfExecute, CfRegisterSyncRoot, CfReportProviderProgress, CfSetPinState,
        CfUnregisterSyncRoot, CF_CALLBACK_INFO, CF_CALLBACK_PARAMETERS, CF_CALLBACK_REGISTRATION,
        CF_CALLBACK_TYPE_CANCEL_FETCH_DATA, CF_CALLBACK_TYPE_FETCH_DATA, CF_CALLBACK_TYPE_NONE,
        CF_CONNECT_FLAG_REQUIRE_FULL_FILE_PATH, CF_CONNECT_FLAG_REQUIRE_PROCESS_INFO,
        CF_CONNECTION_KEY, CF_CREATE_FLAG_NONE, CF_DEHYDRATE_FLAG_NONE, CF_HARDLINK_POLICY_NONE,
        CF_HYDRATION_POLICY, CF_HYDRATION_POLICY_FULL, CF_HYDRATION_POLICY_MODIFIER_NONE,
        CF_INSYNC_POLICY_TRACK_ALL, CF_OPERATION_INFO, CF_OPERATION_PARAMETERS,
        CF_OPERATION_PARAMETERS_0, CF_OPERATION_TYPE_TRANSFER_DATA, CF_PIN_STATE_PINNED,
        CF_PIN_STATE_UNPINNED, CF_PIN_STATE_UNSPECIFIED, CF_PLACEHOLDER_CREATE_INFO,
        CF_PLACEHOLDER_CREATE_FLAG_MARK_IN_SYNC, CF_POPULATION_POLICY, CF_POPULATION_POLICY_FULL,
        CF_POPULATION_POLICY_MODIFIER_NONE, CF_REGISTER_FLAG_UPDATE, CF_SET_PIN_FLAG_NONE,
        CF_SYNC_POLICIES, CF_SYNC_REGISTRATION,
    };
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE, OPEN_EXISTING,
    };

    use crate::identity::FileIdentity;

    const CHUNK_SIZE: usize = 256 * 1024;

    pub fn register_sync_root(
        root_path: &Path,
        provider_id: &str,
        display_name: &str,
    ) -> Result<()> {
        if !root_path.exists() {
            std::fs::create_dir_all(root_path)?;
        }
        let root_h = HSTRING::from(root_path.as_os_str());
        let name_h = HSTRING::from(display_name);
        let version_h = HSTRING::from(env!("CARGO_PKG_VERSION"));
        let id_bytes = provider_id.as_bytes();

        let reg = CF_SYNC_REGISTRATION {
            StructSize: std::mem::size_of::<CF_SYNC_REGISTRATION>() as u32,
            ProviderName: PCWSTR(name_h.as_ptr()),
            ProviderVersion: PCWSTR(version_h.as_ptr()),
            SyncRootIdentity: id_bytes.as_ptr() as *const c_void,
            SyncRootIdentityLength: id_bytes.len() as u32,
            FileIdentity: std::ptr::null(),
            FileIdentityLength: 0,
            ProviderId: windows::core::GUID::new().unwrap_or_default(),
        };

        let policies = CF_SYNC_POLICIES {
            StructSize: std::mem::size_of::<CF_SYNC_POLICIES>() as u32,
            Hydration: CF_HYDRATION_POLICY {
                Primary: CF_HYDRATION_POLICY_FULL,
                Modifier: CF_HYDRATION_POLICY_MODIFIER_NONE,
            },
            Population: CF_POPULATION_POLICY {
                Primary: CF_POPULATION_POLICY_FULL,
                Modifier: CF_POPULATION_POLICY_MODIFIER_NONE,
            },
            InSync: CF_INSYNC_POLICY_TRACK_ALL,
            HardLink: CF_HARDLINK_POLICY_NONE,
            PlaceholderManagement: Default::default(),
        };

        // SAFETY: `reg` and `policies` point to stack-pinned HSTRINGs and byte slices valid for the duration of the call.
        unsafe {
            CfRegisterSyncRoot(&root_h, &reg, &policies, CF_REGISTER_FLAG_UPDATE)
                .map_err(|e| CoreError::Vfs(format!("CfRegisterSyncRoot failed: {e}")))?;
        }
        Ok(())
    }

    pub fn unregister_sync_root(root_path: &Path) -> Result<()> {
        let root_h = HSTRING::from(root_path.as_os_str());
        // SAFETY: `root_h` is a valid null-terminated UTF-16 string.
        unsafe {
            CfUnregisterSyncRoot(&root_h)
                .map_err(|e| CoreError::Vfs(format!("CfUnregisterSyncRoot failed: {e}")))?;
        }
        Ok(())
    }

    pub fn create_placeholder_item(
        root_path: &Path,
        space_id: &str,
        item: &DavItem,
    ) -> Result<()> {
        let full = root_path.join(item.rel_path.replace('/', std::path::MAIN_SEPARATOR_STR));
        let parent = full.parent().unwrap_or(root_path);
        if !parent.exists() {
            std::fs::create_dir_all(parent)?;
        }

        let Some(file_name) = full.file_name() else {
            return Ok(());
        };
        let parent_h = HSTRING::from(parent.as_os_str());
        let name_h = HSTRING::from(file_name);

        let identity = FileIdentity {
            space_id: space_id.to_string(),
            remote_id: item.remote_id.clone(),
            rel_path: item.rel_path.clone(),
        }
        .encode()
        .map_err(|e| CoreError::Vfs(e.to_string()))?;

        let win_time = unix_to_windows_filetime(item.mtime_unix);
        let attrs = if item.is_dir {
            FILE_ATTRIBUTE_DIRECTORY.0
        } else {
            FILE_ATTRIBUTE_NORMAL.0
        };

        let mut info = CF_PLACEHOLDER_CREATE_INFO {
            RelativeFileName: PCWSTR(name_h.as_ptr()),
            FsMetadata: windows::Win32::Storage::CloudFilters::CF_FS_METADATA {
                BasicInfo: windows::Win32::Storage::FileSystem::FILE_BASIC_INFO {
                    CreationTime: win_time,
                    LastAccessTime: win_time,
                    LastWriteTime: win_time,
                    ChangeTime: win_time,
                    FileAttributes: attrs,
                },
                FileSize: item.size as i64,
            },
            FileIdentity: identity.as_ptr() as *const c_void,
            FileIdentityLength: identity.len() as u32,
            Flags: CF_PLACEHOLDER_CREATE_FLAG_MARK_IN_SYNC,
            Result: windows::core::HRESULT(0),
            CreateUsn: 0,
        };

        let mut processed = 0u32;
        // SAFETY: `info` and `parent_h` remain valid for the synchronous `CfCreatePlaceholders` call.
        unsafe {
            CfCreatePlaceholders(
                &parent_h,
                std::slice::from_mut(&mut info),
                CF_CREATE_FLAG_NONE,
                Some(&mut processed as *mut u32),
            )
            .map_err(|e| CoreError::Vfs(format!("CfCreatePlaceholders failed: {e}")))?;
        }
        Ok(())
    }

    pub fn dehydrate_file(path: &Path) -> Result<()> {
        let h = open_cf_handle(path, false)?;
        // SAFETY: `h` is a valid file handle opened with write permissions.
        unsafe {
            CfDehydratePlaceholder(h, 0, -1, CF_DEHYDRATE_FLAG_NONE, None)
                .map_err(|e| CoreError::Vfs(format!("CfDehydratePlaceholder failed: {e}")))?;
            let _ = windows::Win32::Foundation::CloseHandle(h);
        }
        Ok(())
    }

    pub fn set_pin_state(path: &Path, pinned: Option<bool>) -> Result<()> {
        let h = open_cf_handle(path, path.is_dir())?;
        let state = match pinned {
            Some(true) => CF_PIN_STATE_PINNED,
            Some(false) => CF_PIN_STATE_UNPINNED,
            None => CF_PIN_STATE_UNSPECIFIED,
        };
        // SAFETY: `h` is a valid handle.
        unsafe {
            CfSetPinState(h, state, CF_SET_PIN_FLAG_NONE, None)
                .map_err(|e| CoreError::Vfs(format!("CfSetPinState failed: {e}")))?;
            let _ = windows::Win32::Foundation::CloseHandle(h);
        }
        Ok(())
    }

    fn open_cf_handle(
        path: &Path,
        is_dir: bool,
    ) -> Result<windows::Win32::Foundation::HANDLE> {
        let path_h = HSTRING::from(path.as_os_str());
        let flags = if is_dir {
            FILE_FLAG_BACKUP_SEMANTICS
        } else {
            FILE_ATTRIBUTE_NORMAL
        };
        // SAFETY: `path_h` is a valid null-terminated UTF-16 string.
        let handle = unsafe {
            CreateFileW(
                &path_h,
                (FILE_GENERIC_READ | FILE_GENERIC_WRITE).0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                None,
                OPEN_EXISTING,
                flags,
                None,
            )
            .map_err(|e| CoreError::Vfs(format!("CreateFileW failed: {e}")))?
        };
        Ok(handle)
    }

    fn unix_to_windows_filetime(unix_secs: i64) -> i64 {
        // Windows FILETIME epoch starts 1601-01-01 (11644473600 seconds before 1970-01-01).
        (unix_secs.max(0) + 11_644_473_600) * 10_000_000
    }

    struct SessionContext {
        runtime: Handle,
        http: reqwest::Client,
        tokens: TokenManager,
        space_dav_urls: HashMap<String, String>,
        in_flight: Mutex<HashMap<i64, CancellationToken>>,
    }

    /// Active Windows Cloud Filter connection handling `FETCH_DATA` hydration callbacks.
    pub struct CfapiSession {
        connection_key: CF_CONNECTION_KEY,
        _ctx: Arc<SessionContext>,
    }

    impl CfapiSession {
        pub fn connect(
            root_path: &Path,
            runtime: Handle,
            http: reqwest::Client,
            tokens: TokenManager,
            space_dav_urls: HashMap<String, String>,
        ) -> Result<Self> {
            let root_h = HSTRING::from(root_path.as_os_str());
            let ctx = Arc::new(SessionContext {
                runtime,
                http,
                tokens,
                space_dav_urls,
                in_flight: Mutex::new(HashMap::new()),
            });

            let callbacks = [
                CF_CALLBACK_REGISTRATION {
                    Type: CF_CALLBACK_TYPE_FETCH_DATA,
                    Callback: Some(on_fetch_data),
                },
                CF_CALLBACK_REGISTRATION {
                    Type: CF_CALLBACK_TYPE_CANCEL_FETCH_DATA,
                    Callback: Some(on_cancel_fetch_data),
                },
                CF_CALLBACK_REGISTRATION {
                    Type: CF_CALLBACK_TYPE_NONE,
                    Callback: None,
                },
            ];

            let ctx_ptr = Arc::as_ptr(&ctx) as *const c_void;

            // SAFETY: `ctx` is held inside `Self` for the entire lifetime of the connection (`Drop` disconnects first).
            let key = unsafe {
                CfConnectSyncRoot(
                    &root_h,
                    callbacks.as_ptr(),
                    Some(ctx_ptr),
                    CF_CONNECT_FLAG_REQUIRE_PROCESS_INFO | CF_CONNECT_FLAG_REQUIRE_FULL_FILE_PATH,
                )
                .map_err(|e| CoreError::Vfs(format!("CfConnectSyncRoot failed: {e}")))?
            };

            Ok(Self {
                connection_key: key,
                _ctx: ctx,
            })
        }
    }

    impl Drop for CfapiSession {
        fn drop(&mut self) {
            // SAFETY: disconnects before `_ctx` Arc is dropped.
            unsafe {
                let _ = CfDisconnectSyncRoot(self.connection_key);
            }
        }
    }

    unsafe extern "system" fn on_fetch_data(
        callback_info: *const CF_CALLBACK_INFO,
        callback_params: *const CF_CALLBACK_PARAMETERS,
    ) {
        let info = &*callback_info;
        let params = &*callback_params;
        let ctx = &*(info.CallbackContext as *const SessionContext);

        let id_slice = std::slice::from_raw_parts(
            info.FileIdentity as *const u8,
            info.FileIdentityLength as usize,
        );
        let Ok(identity) = FileIdentity::decode(id_slice) else {
            return;
        };
        let Some(dav_url) = ctx.space_dav_urls.get(&identity.space_id).cloned() else {
            return;
        };

        let fetch = params.Anonymous.FetchData;
        let req_offset = fetch.RequiredFileOffset as u64;
        let req_len = fetch.RequiredLength as u64;
        let file_size = info.FileSize as u64;
        let connection_key = info.ConnectionKey;
        let transfer_key = info.TransferKey;
        let key_id = transfer_key;

        let cancel = CancellationToken::new();
        if let Ok(mut guard) = ctx.in_flight.lock() {
            guard.insert(key_id, cancel.clone());
        }

        let http = ctx.http.clone();
        let tokens = ctx.tokens.clone();
        ctx.runtime.spawn(async move {
            let mut writer = CfTransferWriter {
                connection_key,
                transfer_key,
                offset: req_offset,
                total_len: file_size,
                buf: Vec::with_capacity(CHUNK_SIZE),
            };
            let range_end = req_offset.saturating_add(req_len).saturating_sub(1);
            let res = match tokens.access_token().await {
                Ok(tok) => {
                    tokio::select! {
                        _ = cancel.cancelled() => Ok((0, None)),
                        r = download_to_writer(
                            &http,
                            &tok,
                            &dav_url,
                            &identity.rel_path,
                            &mut writer,
                            Some((req_offset, range_end)),
                        ) => r,
                    }
                }
                Err(e) => Err(e),
            };

            if let Err(err) = res {
                tracing::error!("CFAPI hydration failed for {}: {err}", identity.rel_path);
                let _ = writer.complete_with_status(STATUS_UNSUCCESSFUL);
            } else {
                let _ = writer.flush().await;
            }
        });
    }

    unsafe extern "system" fn on_cancel_fetch_data(
        callback_info: *const CF_CALLBACK_INFO,
        _callback_params: *const CF_CALLBACK_PARAMETERS,
    ) {
        let info = &*callback_info;
        let ctx = &*(info.CallbackContext as *const SessionContext);
        let key_id = info.TransferKey;
        if let Ok(mut guard) = ctx.in_flight.lock() {
            if let Some(tok) = guard.remove(&key_id) {
                tok.cancel();
            }
        }
    }

    struct CfTransferWriter {
        connection_key: CF_CONNECTION_KEY,
        transfer_key: i64,
        offset: u64,
        total_len: u64,
        buf: Vec<u8>,
    }

    impl CfTransferWriter {
        fn flush_chunk(&mut self, status: NTSTATUS) -> std::io::Result<()> {
            if self.buf.is_empty() && status == STATUS_SUCCESS {
                return Ok(());
            }
            let len = self.buf.len() as i64;
            let op_info = CF_OPERATION_INFO {
                StructSize: std::mem::size_of::<CF_OPERATION_INFO>() as u32,
                Type: CF_OPERATION_TYPE_TRANSFER_DATA,
                ConnectionKey: self.connection_key,
                TransferKey: self.transfer_key,
                CorrelationVector: std::ptr::null(),
                SyncStatus: std::ptr::null(),
                RequestKey: Default::default(),
            };
            let op_params = CF_OPERATION_PARAMETERS {
                ParamSize: std::mem::size_of::<CF_OPERATION_PARAMETERS>() as u32,
                Anonymous: CF_OPERATION_PARAMETERS_0 {
                    TransferData: windows::Win32::Storage::CloudFilters::CF_OPERATION_PARAMETERS_0_6 {
                        Flags: Default::default(),
                        CompletionStatus: status,
                        Buffer: self.buf.as_ptr() as *const c_void,
                        Offset: self.offset as i64,
                        Length: len,
                    },
                },
            };

            // SAFETY: buffer pointer remains valid during synchronous `CfExecute` call.
            unsafe {
                CfExecute(&op_info, &mut { op_params })
                    .map_err(|e| std::io::Error::other(e.to_string()))?;
                let _ = CfReportProviderProgress(
                    self.connection_key,
                    self.transfer_key,
                    self.total_len as i64,
                    (self.offset + self.buf.len() as u64) as i64,
                );
            }
            self.offset += self.buf.len() as u64;
            self.buf.clear();
            Ok(())
        }

        fn complete_with_status(&mut self, status: NTSTATUS) -> std::io::Result<()> {
            self.buf.clear();
            self.flush_chunk(status)
        }
    }

    impl AsyncWrite for CfTransferWriter {
        fn poll_write(
            mut self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            data: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            self.buf.extend_from_slice(data);
            if self.buf.len() >= CHUNK_SIZE {
                if let Err(e) = self.flush_chunk(STATUS_SUCCESS) {
                    return std::task::Poll::Ready(Err(e));
                }
            }
            std::task::Poll::Ready(Ok(data.len()))
        }

        fn poll_flush(
            mut self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(self.flush_chunk(STATUS_SUCCESS))
        }

        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            self.poll_flush(cx)
        }
    }
}

#[cfg(windows)]
pub use win_impl::{
    create_placeholder_item, dehydrate_file, register_sync_root, set_pin_state,
    unregister_sync_root, CfapiSession,
};

#[cfg(not(windows))]
pub fn register_sync_root(_root_path: &Path, _provider_id: &str, _display_name: &str) -> Result<()> {
    Err(CoreError::Vfs("Windows CFAPI is only available on Windows".into()))
}

#[cfg(not(windows))]
pub fn unregister_sync_root(_root_path: &Path) -> Result<()> {
    Err(CoreError::Vfs("Windows CFAPI is only available on Windows".into()))
}

/// Windows Cloud Filter API `SyncBackend`: projects instant zero-byte placeholders in Explorer.
pub struct VfsSyncBackend {
    pub space_id: String,
    pub echo: EchoSuppressor,
}

impl VfsSyncBackend {
    pub fn new(space_id: impl Into<String>, echo: EchoSuppressor) -> Self {
        Self {
            space_id: space_id.into(),
            echo,
        }
    }
}

#[async_trait]
impl SyncBackend for VfsSyncBackend {
    async fn ensure_dir(&self, root: &Path, rel_path: &str) -> Result<()> {
        let target = root.join(rel_path.replace('/', std::path::MAIN_SEPARATOR_STR));
        if !target.exists() {
            self.echo.suppress(&target);
            tokio::fs::create_dir_all(&target).await?;
        }
        Ok(())
    }

    async fn download_item(
        &self,
        _http: &reqwest::Client,
        _token: &str,
        _space_dav_url: &str,
        root: &Path,
        item: &DavItem,
    ) -> Result<(Option<String>, i64)> {
        let target = root.join(item.rel_path.replace('/', std::path::MAIN_SEPARATOR_STR));
        self.echo.suppress(&target);
        #[cfg(windows)]
        {
            let root_owned = root.to_path_buf();
            let space_id = self.space_id.clone();
            let item_clone = item.clone();
            tokio::task::spawn_blocking(move || {
                create_placeholder_item(&root_owned, &space_id, &item_clone)
            })
            .await
            .map_err(|e| CoreError::Vfs(e.to_string()))??;
            Ok((item.sha1.clone(), item.mtime_unix))
        }
        #[cfg(not(windows))]
        {
            let _ = item;
            Err(CoreError::Vfs("Windows CFAPI is only available on Windows".into()))
        }
    }

    async fn delete_local(&self, root: &Path, rel_path: &str) -> Result<()> {
        let target = root.join(rel_path.replace('/', std::path::MAIN_SEPARATOR_STR));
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
        let target = root.join(rel_path.replace('/', std::path::MAIN_SEPARATOR_STR));
        let meta = match tokio::fs::metadata(&target).await {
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

    fn is_vfs(&self) -> bool {
        true
    }
}
