pub mod identity;

use std::path::Path;

use async_trait::async_trait;
use oc_core::backend::{LocalChangeDecision, LocalMeta, SyncBackend};
use oc_core::watcher::EchoSuppressor;
use oc_core::{CoreError, Result};
use oc_protocol::webdav::DavItem;

#[cfg(windows)]
mod win_impl {
    use std::collections::HashMap;
    use std::ffi::c_void;
    use std::path::Path;
    use std::sync::{Arc, Mutex};

    use oc_core::backend::LocalChangeDecision;
    use oc_core::{CoreError, Result};
    use oc_protocol::auth::TokenManager;
    use oc_protocol::webdav::{download_to_writer, DavItem};
    use tokio::io::AsyncWrite;
    use tokio::runtime::Handle;
    use tokio_util::sync::CancellationToken;
    use windows::core::{Interface, HSTRING, PCWSTR};
    use windows::Security::Cryptography::{BinaryStringEncoding, CryptographicBuffer};
    use windows::Storage::Provider::{
        StorageProviderHardlinkPolicy, StorageProviderHydrationPolicy,
        StorageProviderHydrationPolicyModifier, StorageProviderInSyncPolicy,
        StorageProviderPopulationPolicy, StorageProviderSyncRootInfo,
        StorageProviderSyncRootManager,
    };
    use windows::Storage::StorageFolder;
    use windows::Win32::Foundation::{CloseHandle, HANDLE, STATUS_SUCCESS, STATUS_UNSUCCESSFUL};
    use windows::Win32::Storage::CloudFilters::{
        CfConnectSyncRoot, CfConvertToPlaceholder, CfCreatePlaceholders, CfDehydratePlaceholder,
        CfDisconnectSyncRoot, CfExecute, CfGetPlaceholderInfo, CfGetSyncRootInfoByPath,
        CfHydratePlaceholder, CfRegisterSyncRoot, CfReportProviderProgress, CfSetInSyncState,
        CfSetPinState, CfUnregisterSyncRoot, CF_CALLBACK_INFO, CF_CALLBACK_PARAMETERS,
        CF_CALLBACK_REGISTRATION, CF_CALLBACK_TYPE_CANCEL_FETCH_DATA, CF_CALLBACK_TYPE_FETCH_DATA,
        CF_CALLBACK_TYPE_NONE, CF_CALLBACK_TYPE_NOTIFY_DEHYDRATE, CF_CALLBACK_TYPE_NOTIFY_RENAME,
        CF_CONNECT_FLAG_BLOCK_SELF_IMPLICIT_HYDRATION, CF_CONNECT_FLAG_REQUIRE_FULL_FILE_PATH,
        CF_CONNECT_FLAG_REQUIRE_PROCESS_INFO, CF_CONNECTION_KEY, CF_CONVERT_FLAG_MARK_IN_SYNC,
        CF_CREATE_FLAG_NONE, CF_DEHYDRATE_FLAG_NONE, CF_HARDLINK_POLICY_NONE,
        CF_HYDRATE_FLAG_NONE, CF_HYDRATION_POLICY, CF_HYDRATION_POLICY_FULL,
        CF_HYDRATION_POLICY_MODIFIER_AUTO_DEHYDRATION_ALLOWED, CF_INSYNC_POLICY_TRACK_ALL,
        CF_IN_SYNC_STATE_IN_SYNC, CF_OPERATION_INFO, CF_OPERATION_PARAMETERS,
        CF_OPERATION_PARAMETERS_0, CF_OPERATION_PARAMETERS_0_1, CF_OPERATION_PARAMETERS_0_3,
        CF_OPERATION_PARAMETERS_0_6, CF_OPERATION_TYPE_ACK_DEHYDRATE,
        CF_OPERATION_TYPE_ACK_RENAME, CF_OPERATION_TYPE_TRANSFER_DATA, CF_PIN_STATE_PINNED,
        CF_PIN_STATE_UNPINNED, CF_PIN_STATE_UNSPECIFIED, CF_PLACEHOLDER_BASIC_INFO,
        CF_PLACEHOLDER_CREATE_FLAG_DISABLE_ON_DEMAND_POPULATION,
        CF_PLACEHOLDER_CREATE_FLAG_MARK_IN_SYNC, CF_PLACEHOLDER_CREATE_INFO,
        CF_PLACEHOLDER_INFO_BASIC, CF_POPULATION_POLICY, CF_POPULATION_POLICY_ALWAYS_FULL,
        CF_POPULATION_POLICY_MODIFIER_NONE, CF_REGISTER_FLAG_UPDATE, CF_SET_IN_SYNC_FLAG_NONE,
        CF_SET_PIN_FLAG_NONE, CF_SYNC_POLICIES, CF_SYNC_REGISTRATION, CF_SYNC_ROOT_BASIC_INFO,
        CF_SYNC_ROOT_INFO_BASIC,
    };
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, GetFileAttributesW, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL,
        FILE_FLAG_BACKUP_SEMANTICS, FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_SHARE_DELETE,
        FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_WRITE_ATTRIBUTES, INVALID_FILE_ATTRIBUTES, OPEN_EXISTING,
        SYNCHRONIZE,
    };
    use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};

    use crate::identity::FileIdentity;

    const CHUNK_SIZE: usize = 256 * 1024;
    const FILE_ATTRIBUTE_PINNED_FLAG: u32 = 0x0008_0000;
    const FILE_ATTRIBUTE_UNPINNED_FLAG: u32 = 0x0010_0000;
    const FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS_FLAG: u32 = 0x0040_0000;

    /// COM initialised for the current thread while alive, and released after (only if this
    /// call did initialise it).
    struct ComScope(bool);

    impl ComScope {
        fn new() -> Self {
            // SAFETY: plain COM initialisation of the calling thread.
            ComScope(unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).is_ok() })
        }
    }

    impl Drop for ComScope {
        fn drop(&mut self) {
            if self.0 {
                // SAFETY: balances the successful CoInitializeEx above, on the same thread.
                unsafe { CoUninitialize() };
            }
        }
    }

    /// Icon of the cloud folder in the Explorer: the logo embedded in the running executable.
    fn sync_root_icon() -> String {
        std::env::current_exe()
            .map(|p| format!("{},0", p.display()))
            .unwrap_or_else(|_| "shell32.dll,-16763".into())
    }

    /// A value of the registration Windows keeps for one of our cloud folders (None: unknown or
    /// not ours).
    fn registered_value(provider_id: &str, name: &str) -> Option<String> {
        use windows::Win32::System::Registry::{RegGetValueW, HKEY_LOCAL_MACHINE, RRF_NOEXPAND, RRF_RT_REG_EXPAND_SZ, RRF_RT_REG_SZ};
        let key = HSTRING::from(format!(
            r"SOFTWARE\Microsoft\Windows\CurrentVersion\Explorer\SyncRootManager\{}",
            sync_root_id(provider_id)
        ));
        let value = HSTRING::from(name);
        let mut buf = [0u16; 1024];
        let mut len = std::mem::size_of_val(&buf) as u32;
        // SAFETY: valid strings and a buffer of `len` bytes for the duration of the call.
        let res = unsafe {
            RegGetValueW(
                HKEY_LOCAL_MACHINE,
                &key,
                &value,
                RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ | RRF_NOEXPAND,
                None,
                Some(buf.as_mut_ptr() as *mut c_void),
                Some(&mut len),
            )
        };
        if res.is_err() {
            return None;
        }
        let chars = (len as usize / 2).saturating_sub(1).min(buf.len());
        Some(String::from_utf16_lossy(&buf[..chars]))
    }

    /// Name and icon Windows shows for one of our cloud folders (tests, diagnostics).
    pub fn registration_info(provider_id: &str) -> (Option<String>, Option<String>) {
        (
            registered_value(provider_id, "DisplayNameResource"),
            registered_value(provider_id, "IconResource"),
        )
    }

    /// Whether one of our cloud folders is registered without the current name and icon (older
    /// version, or registered by the CfRegisterSyncRoot fallback): it is then updated.
    fn registration_outdated(provider_id: &str, display_name: &str) -> bool {
        // Ours only: the registration key exists under our id.
        let Some(icon) = registered_value(provider_id, "IconResource").or_else(|| {
            registered_value(provider_id, "DisplayNameResource").map(|_| String::new())
        }) else {
            return false;
        };
        icon != sync_root_icon()
            || registered_value(provider_id, "DisplayNameResource").as_deref() != Some(display_name)
    }

    fn try_register_winrt(abs_root: &Path, provider_id: &str, display_name: &str) -> Result<()> {
        let _com = ComScope::new();
        let path_str = abs_root.to_string_lossy().to_string();
        let folder = StorageFolder::GetFolderFromPathAsync(&HSTRING::from(path_str))
            .map_err(|e| CoreError::Vfs(format!("GetFolderFromPathAsync: {e}")))?
            .get()
            .map_err(|e| CoreError::Vfs(format!("GetFolderFromPathAsync.get: {e}")))?;
        let ifolder: windows::Storage::IStorageFolder = folder
            .cast()
            .map_err(|e| CoreError::Vfs(format!("cast IStorageFolder: {e}")))?;

        // Never overwrite an existing SyncRoot (e.g. OpenCloud Desktop's own registration); ours
        // is registered again with the same id, which updates its name and icon in place.
        if let Ok(existing) = StorageProviderSyncRootManager::GetSyncRootInformationForFolder(&ifolder) {
            if let Ok(existing_id) = existing.Id() {
                if !existing_id.is_empty() && existing_id != sync_root_id(provider_id) {
                    tracing::info!("SyncRoot already registered ({}), reusing transparently", existing_id);
                    return Ok(());
                }
            }
        }

        let info = StorageProviderSyncRootInfo::new()
            .map_err(|e| CoreError::Vfs(format!("StorageProviderSyncRootInfo::new: {e}")))?;
        let id = sync_root_id(provider_id);
        info.SetId(&HSTRING::from(id))
            .map_err(|e| CoreError::Vfs(e.to_string()))?;
        info.SetPath(&ifolder)
            .map_err(|e| CoreError::Vfs(e.to_string()))?;
        info.SetDisplayNameResource(&HSTRING::from(display_name))
            .map_err(|e| CoreError::Vfs(e.to_string()))?;
        info.SetIconResource(&HSTRING::from(sync_root_icon()))
            .map_err(|e| CoreError::Vfs(e.to_string()))?;
        info.SetHydrationPolicy(StorageProviderHydrationPolicy::Full)
            .map_err(|e| CoreError::Vfs(e.to_string()))?;
        info.SetHydrationPolicyModifier(
            StorageProviderHydrationPolicyModifier::AutoDehydrationAllowed,
        )
        .map_err(|e| CoreError::Vfs(e.to_string()))?;
        info.SetPopulationPolicy(StorageProviderPopulationPolicy::AlwaysFull)
            .map_err(|e| CoreError::Vfs(e.to_string()))?;
        info.SetInSyncPolicy(
            StorageProviderInSyncPolicy::FileCreationTime
                | StorageProviderInSyncPolicy::DirectoryCreationTime,
        )
        .map_err(|e| CoreError::Vfs(e.to_string()))?;
        info.SetHardlinkPolicy(StorageProviderHardlinkPolicy::None)
            .map_err(|e| CoreError::Vfs(e.to_string()))?;
        info.SetAllowPinning(true)
            .map_err(|e| CoreError::Vfs(e.to_string()))?;
        info.SetShowSiblingsAsGroup(false)
            .map_err(|e| CoreError::Vfs(e.to_string()))?;
        info.SetVersion(&HSTRING::from(env!("CARGO_PKG_VERSION")))
            .map_err(|e| CoreError::Vfs(e.to_string()))?;

        let ctx_buf = CryptographicBuffer::ConvertStringToBinary(
            &HSTRING::from(provider_id),
            BinaryStringEncoding::Utf8,
        )
        .map_err(|e| CoreError::Vfs(e.to_string()))?;
        info.SetContext(&ctx_buf)
            .map_err(|e| CoreError::Vfs(e.to_string()))?;

        StorageProviderSyncRootManager::Register(&info)
            .map_err(|e| CoreError::Vfs(format!("StorageProviderSyncRootManager::Register: {e}")))?;
        Ok(())
    }

    fn is_already_sync_root_win32(path: &Path) -> bool {
        let path_h = HSTRING::from(path.as_os_str());
        let mut basic = CF_SYNC_ROOT_BASIC_INFO::default();
        let mut returned = 0u32;
        // SAFETY: `path_h` and `basic` are valid for the synchronous `CfGetSyncRootInfoByPath` call.
        unsafe {
            CfGetSyncRootInfoByPath(
                &path_h,
                CF_SYNC_ROOT_INFO_BASIC,
                &mut basic as *mut _ as *mut c_void,
                std::mem::size_of::<CF_SYNC_ROOT_BASIC_INFO>() as u32,
                Some(&mut returned),
            )
            .is_ok()
        }
    }

    pub fn register_sync_root(
        root_path: &Path,
        provider_id: &str,
        display_name: &str,
    ) -> Result<()> {
        if !root_path.exists() {
            std::fs::create_dir_all(root_path)?;
        }
        let abs_root = std::fs::canonicalize(root_path).unwrap_or_else(|_| root_path.to_path_buf());
        // Strip \\?\ prefix if canonicalize added it so WinRT StorageFolder accepts it cleanly.
        let clean_str = abs_root
            .to_string_lossy()
            .strip_prefix(r"\\?\")
            .map(std::path::PathBuf::from)
            .unwrap_or(abs_root);

        // Fast pure-Win32 check: avoids loading 30+ MB of WinRT DLLs when reusing an existing SyncRoot.
        if is_already_sync_root_win32(&clean_str) {
            if registration_outdated(provider_id, display_name) {
                match try_register_winrt(&clean_str, provider_id, display_name) {
                    Ok(()) => tracing::info!("cloud folder registration updated (name, icon): {}", clean_str.display()),
                    Err(e) => tracing::warn!("cloud folder registration not updated: {e}"),
                }
            }
            return Ok(());
        }

        if let Err(winrt_err) = try_register_winrt(&clean_str, provider_id, display_name) {
            tracing::warn!("WinRT StorageProviderSyncRootManager::Register fallback ({winrt_err}); using CfRegisterSyncRoot");
        } else {
            return Ok(());
        }

        let root_h = HSTRING::from(clean_str.as_os_str());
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
                Modifier: CF_HYDRATION_POLICY_MODIFIER_AUTO_DEHYDRATION_ALLOWED,
            },
            Population: CF_POPULATION_POLICY {
                Primary: CF_POPULATION_POLICY_ALWAYS_FULL,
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

    pub fn unregister_sync_root_by_id(id: &str) -> Result<()> {
        let _com = ComScope::new();
        StorageProviderSyncRootManager::Unregister(&HSTRING::from(id))
            .map_err(|e| CoreError::Vfs(format!("Unregister({id}) failed: {e}")))?;
        Ok(())
    }

    /// Id under which `register_sync_root` registers a folder for `provider_id` (the space id).
    pub fn sync_root_id(provider_id: &str) -> String {
        format!("OpenCloudRS!default!{provider_id}")
    }

    /// Unregisters a cloud folder. With the provider id, by its registration id (reliable even
    /// if the folder is gone); the lookup by path is only a fallback.
    pub fn unregister_sync_root(root_path: &Path, provider_id: Option<&str>) -> Result<()> {
        if let Some(pid) = provider_id {
            match unregister_sync_root_by_id(&sync_root_id(pid)) {
                Ok(()) => return Ok(()),
                Err(e) => tracing::warn!("unregister by id failed ({e}), trying by path"),
            }
        }
        let _com = ComScope::new();
        let abs_root = std::fs::canonicalize(root_path).unwrap_or_else(|_| root_path.to_path_buf());
        let clean_str = abs_root
            .to_string_lossy()
            .strip_prefix(r"\\?\")
            .map(ToString::to_string)
            .unwrap_or_else(|| abs_root.to_string_lossy().to_string());

        if let Ok(op) = StorageFolder::GetFolderFromPathAsync(&HSTRING::from(&clean_str)) {
            if let Ok(folder) = op.get() {
                if let Ok(ifolder) = folder.cast::<windows::Storage::IStorageFolder>() {
                    if let Ok(info) = StorageProviderSyncRootManager::GetSyncRootInformationForFolder(&ifolder) {
                        // Only ours: never another client's registration (OpenCloud Desktop's).
                        match info.Id() {
                            Ok(id) if id.to_string().starts_with("OpenCloudRS!") => {
                                let _ = StorageProviderSyncRootManager::Unregister(&id);
                            }
                            _ => return Ok(()),
                        }
                    }
                }
            }
        }

        let root_h = HSTRING::from(clean_str.as_str());
        // SAFETY: `root_h` is a valid null-terminated UTF-16 string.
        unsafe {
            let _ = CfUnregisterSyncRoot(&root_h);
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

        if full.exists() {
            if item.is_dir {
                let _ = convert_or_mark_in_sync(&full, space_id, &item.remote_id, &item.rel_path);
                return Ok(());
            }
            let attrs = unsafe { GetFileAttributesW(&HSTRING::from(full.as_os_str())) };
            if attrs != INVALID_FILE_ATTRIBUTES && (attrs & FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS_FLAG) != 0 {
                // Dehydrated placeholder updated remotely -> replace cleanly.
                let _ = std::fs::remove_file(&full);
            } else {
                // Hydrated/pinned file will be updated via streaming download by caller if needed.
                let _ = convert_or_mark_in_sync(&full, space_id, &item.remote_id, &item.rel_path);
                return Ok(());
            }
        }

        let Some(file_name) = full.file_name() else {
            return Ok(());
        };
        let parent_h = HSTRING::from(parent.as_os_str());
        let name_h = HSTRING::from(file_name);

        // Use OpenCloud Desktop's exact FileIdentity format (UTF-8 remote_id bytes).
        let identity = if item.remote_id.is_empty() {
            FileIdentity {
                space_id: space_id.to_string(),
                remote_id: item.remote_id.clone(),
                rel_path: item.rel_path.clone(),
            }
            .encode()
            .map_err(|e| CoreError::Vfs(e.to_string()))?
        } else {
            item.remote_id.as_bytes().to_vec()
        };

        let win_time = unix_to_windows_filetime(item.mtime_unix);
        let (attrs, flags) = if item.is_dir {
            (
                FILE_ATTRIBUTE_DIRECTORY.0,
                CF_PLACEHOLDER_CREATE_FLAG_MARK_IN_SYNC
                    | CF_PLACEHOLDER_CREATE_FLAG_DISABLE_ON_DEMAND_POPULATION,
            )
        } else {
            (
                FILE_ATTRIBUTE_NORMAL.0,
                CF_PLACEHOLDER_CREATE_FLAG_MARK_IN_SYNC,
            )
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
            Flags: flags,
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
        info.Result.ok().map_err(|e| {
            CoreError::Vfs(format!(
                "CfCreatePlaceholders entry failed for {}: {e}",
                item.rel_path
            ))
        })?;
        if !full.exists() {
            return Err(CoreError::Vfs(format!(
                "placeholder missing on disk after CfCreatePlaceholders: {}",
                full.display()
            )));
        }
        Ok(())
    }

    pub fn convert_or_mark_in_sync(
        path: &Path,
        space_id: &str,
        remote_id: &str,
        rel_path: &str,
    ) -> Result<()> {
        if !path.exists() {
            return Ok(());
        }
        let is_dir = path.is_dir();
        let h = open_cf_handle(path, is_dir)?;
        let identity = FileIdentity {
            space_id: space_id.to_string(),
            remote_id: remote_id.to_string(),
            rel_path: rel_path.to_string(),
        }
        .encode()
        .map_err(|e| CoreError::Vfs(e.to_string()))?;

        // SAFETY: `h` is a valid open handle and `identity` remains alive during the call.
        let conv_res = unsafe {
            CfConvertToPlaceholder(
                h.0,
                Some(identity.as_ptr() as *const c_void),
                identity.len() as u32,
                CF_CONVERT_FLAG_MARK_IN_SYNC,
                None,
                None,
            )
        };
        if conv_res.is_err() {
            // Already a placeholder (e.g. from OpenCloud Desktop): preserve PinState & FileIdentity, just mark IN_SYNC.
            let prev_pin = placeholder_basic_info(path, is_dir).map(|b| b.PinState);
            unsafe {
                let _ = CfSetInSyncState(h.0, CF_IN_SYNC_STATE_IN_SYNC, CF_SET_IN_SYNC_FLAG_NONE, None);
                if let Some(pin) = prev_pin {
                    let _ = CfSetPinState(h.0, pin, CF_SET_PIN_FLAG_NONE, None);
                }
            }
        }
        Ok(())
    }

    /// Placeholder state (in-sync, pin) read with a read-only handle. The buffer leaves room for
    /// the largest file identity (4 KiB): a short buffer makes the call fail.
    fn placeholder_basic_info(path: &Path, is_dir: bool) -> Option<CF_PLACEHOLDER_BASIC_INFO> {
        let h = open_cf_handle_access(path, is_dir, READ_ONLY).ok()?;
        let mut buf = vec![0u64; (std::mem::size_of::<CF_PLACEHOLDER_BASIC_INFO>() + 4096).div_ceil(8)];
        let mut returned = 0u32;
        // SAFETY: `h` is a valid handle; `buf` is 8-byte aligned and its byte length is passed.
        let ok = unsafe {
            CfGetPlaceholderInfo(
                h.0,
                CF_PLACEHOLDER_INFO_BASIC,
                buf.as_mut_ptr() as *mut c_void,
                (buf.len() * 8) as u32,
                Some(&mut returned),
            )
            .is_ok()
        };
        (ok && returned as usize >= std::mem::size_of::<CF_PLACEHOLDER_BASIC_INFO>())
            // SAFETY: the buffer holds at least one initialized, aligned struct.
            .then(|| unsafe { std::ptr::read(buf.as_ptr() as *const CF_PLACEHOLDER_BASIC_INFO) })
    }

    pub fn pin_state(path: &Path) -> Option<windows::Win32::Storage::CloudFilters::CF_PIN_STATE> {
        placeholder_basic_info(path, path.is_dir()).map(|b| b.PinState)
    }

    /// Paths with a background hydration/dehydration running: one job per tree, not one
    /// thread per watcher event.
    static JOBS: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<std::path::PathBuf>>> =
        std::sync::OnceLock::new();

    /// Runs `job` on one of two background threads, once per tree at a time: unpinning a
    /// folder of 1,000 files queues 1,000 jobs, not 1,000 threads.
    fn spawn_job(path: &Path, job: fn(&Path)) {
        type Job = (std::path::PathBuf, fn(&Path));
        static QUEUE: std::sync::OnceLock<std::sync::mpsc::Sender<Job>> = std::sync::OnceLock::new();
        if !begin_job(path) {
            return;
        }
        let tx = QUEUE.get_or_init(|| {
            let (tx, rx) = std::sync::mpsc::channel::<Job>();
            let rx = std::sync::Arc::new(std::sync::Mutex::new(rx));
            for _ in 0..2 {
                let rx = rx.clone();
                std::thread::spawn(move || loop {
                    let next = rx.lock().unwrap_or_else(|e| e.into_inner()).recv();
                    let Ok((p, job)) = next else { return };
                    // A panic in one job must neither kill the worker nor leave the path busy.
                    let _ = std::panic::catch_unwind(|| job(&p));
                    end_job(&p);
                });
            }
            tx
        });
        if tx.send((path.to_path_buf(), job)).is_err() {
            end_job(path);
        }
    }

    fn begin_job(path: &Path) -> bool {
        let mut jobs = JOBS.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
        if jobs.iter().any(|j| path.starts_with(j)) {
            return false;
        }
        jobs.insert(path.to_path_buf())
    }

    fn end_job(path: &Path) {
        if let Some(jobs) = JOBS.get() {
            jobs.lock().unwrap_or_else(|e| e.into_inner()).remove(path);
        }
    }

    pub fn hydrate_file(path: &Path) -> Result<()> {
        // Hydration needs no access right on the handle: works on read-only files too.
        let h = open_cf_handle_access(path, false, READ_ONLY)?;
        let res = unsafe { CfHydratePlaceholder(h.0, 0, -1, CF_HYDRATE_FLAG_NONE, None) };
        res.map_err(|e| CoreError::Vfs(format!("CfHydratePlaceholder failed: {e}")))
    }

    pub fn hydrate_tree(path: &Path) {
        if !path.exists() {
            return;
        }
        if !path.is_dir() {
            let _ = hydrate_file(path);
            return;
        }
        let mut stack = vec![path.to_path_buf()];
        while let Some(dir) = stack.pop() {
            if let Ok(rd) = std::fs::read_dir(&dir) {
                for entry in rd.flatten() {
                    let p = entry.path();
                    if p.is_dir() {
                        stack.push(p);
                    } else {
                        let attrs = unsafe { GetFileAttributesW(&HSTRING::from(p.as_os_str())) };
                        if attrs != INVALID_FILE_ATTRIBUTES
                            && (attrs & FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS_FLAG) != 0
                        {
                            let _ = hydrate_file(&p);
                        }
                    }
                }
            }
        }
    }

    pub fn dehydrate_file(path: &Path) -> Result<()> {
        let h = open_cf_handle(path, false)?;
        // SAFETY: `h` is a valid file handle opened with write permissions.
        let res = unsafe { CfDehydratePlaceholder(h.0, 0, -1, CF_DEHYDRATE_FLAG_NONE, None) };
        res.map_err(|e| CoreError::Vfs(format!("CfDehydratePlaceholder failed: {e}")))
    }

    pub fn set_pin_state_raw(path: &Path, state: windows::Win32::Storage::CloudFilters::CF_PIN_STATE) -> Result<()> {
        let h = open_cf_handle_access(path, path.is_dir(), WRITE_ATTRIBUTES)?;
        // SAFETY: `h` is a valid handle.
        let res = unsafe { CfSetPinState(h.0, state, CF_SET_PIN_FLAG_NONE, None) };
        res.map_err(|e| CoreError::Vfs(format!("CfSetPinState failed: {e}")))
    }

    pub fn set_pin_state(path: &Path, pinned: Option<bool>) -> Result<()> {
        let h = open_cf_handle_access(path, path.is_dir(), WRITE_ATTRIBUTES)?;
        let state = match pinned {
            Some(true) => CF_PIN_STATE_PINNED,
            Some(false) => CF_PIN_STATE_UNPINNED,
            None => CF_PIN_STATE_UNSPECIFIED,
        };
        // SAFETY: `h` is a valid handle.
        let res = unsafe { CfSetPinState(h.0, state, CF_SET_PIN_FLAG_NONE, None) };
        res.map_err(|e| CoreError::Vfs(format!("CfSetPinState failed: {e}")))
    }

    pub fn is_file_hydrated_on_disk(path: &Path) -> bool {
        let attrs = unsafe { GetFileAttributesW(&HSTRING::from(path.as_os_str())) };
        attrs != INVALID_FILE_ATTRIBUTES
            && (attrs & FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS_FLAG) == 0
    }

    pub fn classify_local_path(path: &Path) -> LocalChangeDecision {
        if !path.exists() {
            return LocalChangeDecision::Upload;
        }
        let attrs = unsafe { GetFileAttributesW(&HSTRING::from(path.as_os_str())) };
        if attrs == INVALID_FILE_ATTRIBUTES {
            return LocalChangeDecision::Upload;
        }
        let is_dir = (attrs & FILE_ATTRIBUTE_DIRECTORY.0) != 0;
        let is_dehydrated = (attrs & FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS_FLAG) != 0;
        let is_pinned = (attrs & FILE_ATTRIBUTE_PINNED_FLAG) != 0;
        let is_unpinned = (attrs & FILE_ATTRIBUTE_UNPINNED_FLAG) != 0;

        // Placeholder in sync: hydration completions must not trigger phantom uploads.
        let in_sync = placeholder_basic_info(path, is_dir)
            .is_some_and(|b| b.InSyncState == CF_IN_SYNC_STATE_IN_SYNC);

        // "Toujours conserver sur cet appareil" -> hydrate in background, do not re-upload.
        // A folder the user just created inside a pinned one inherits the pin but is not a
        // placeholder yet: it must be uploaded, not skipped.
        if is_pinned && (is_dehydrated || (is_dir && in_sync)) {
            spawn_job(path, hydrate_tree);
            return LocalChangeDecision::SkipInSync;
        }

        if is_dehydrated {
            return LocalChangeDecision::SkipInSync;
        }

        // "Libérer de l'espace" -> dehydrate in background, do not re-upload. Only an in-sync
        // file: dehydrating local changes not yet sent would lose them (they upload first).
        if is_unpinned && !is_dir && in_sync {
            spawn_job(path, |p| {
                let _ = dehydrate_file(p);
            });
            return LocalChangeDecision::SkipInSync;
        }

        if in_sync {
            LocalChangeDecision::SkipInSync
        } else {
            LocalChangeDecision::Upload
        }
    }

    /// A file handle closed when dropped (no leak on early returns).
    struct CfHandle(HANDLE);

    impl Drop for CfHandle {
        fn drop(&mut self) {
            // SAFETY: the handle was opened by `open_cf_handle_access` and is closed once.
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }

    /// Reads attributes only: works on read-only files and does not conflict with an
    /// application holding the file open for writing.
    const READ_ONLY: u32 = FILE_READ_ATTRIBUTES.0 | SYNCHRONIZE.0;
    /// Enough to change the pin state, without asking for write access to the data.
    const WRITE_ATTRIBUTES: u32 = FILE_READ_ATTRIBUTES.0 | FILE_WRITE_ATTRIBUTES.0 | SYNCHRONIZE.0;

    /// Data write access: converting, marking in sync and dehydrating need it.
    fn open_cf_handle(path: &Path, is_dir: bool) -> Result<CfHandle> {
        open_cf_handle_access(path, is_dir, (FILE_GENERIC_READ | FILE_GENERIC_WRITE).0)
    }

    fn open_cf_handle_access(path: &Path, is_dir: bool, access: u32) -> Result<CfHandle> {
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
                access,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                None,
                OPEN_EXISTING,
                flags,
                None,
            )
            .map_err(|e| CoreError::Vfs(format!("CreateFileW failed: {e}")))?
        };
        Ok(CfHandle(handle))
    }

    fn unix_to_windows_filetime(unix_secs: i64) -> i64 {
        // Windows FILETIME epoch starts 1601-01-01 (11644473600 seconds before 1970-01-01).
        (unix_secs.max(0) + 11_644_473_600) * 10_000_000
    }

    struct SessionContext {
        root_path: std::path::PathBuf,
        /// Space served by this sync root (one CFAPI session per space).
        space_id: String,
        runtime: Handle,
        http: reqwest::Client,
        tokens: TokenManager,
        space_dav_urls: HashMap<String, String>,
        /// In-flight fetches per TransferKey (several ranges of one file may share a key).
        in_flight: Mutex<HashMap<i64, Vec<InFlight>>>,
    }

    /// One fetch in progress: requested range [start, end) and its cancellation.
    type InFlight = (u64, u64, CancellationToken);

    /// Active Windows Cloud Filter connection handling `FETCH_DATA` and `NOTIFY_DEHYDRATE` callbacks.
    pub struct CfapiSession {
        connection_key: CF_CONNECTION_KEY,
        _ctx: Arc<SessionContext>,
    }

    impl CfapiSession {
        pub fn connect(
            root_path: &Path,
            space_id: &str,
            runtime: Handle,
            http: reqwest::Client,
            tokens: TokenManager,
            space_dav_urls: HashMap<String, String>,
        ) -> Result<Self> {
            let root_h = HSTRING::from(root_path.as_os_str());
            let clean_root = std::fs::canonicalize(root_path)
                .unwrap_or_else(|_| root_path.to_path_buf());
            let ctx = Arc::new(SessionContext {
                root_path: clean_root,
                space_id: space_id.to_string(),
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
                    Type: CF_CALLBACK_TYPE_NOTIFY_DEHYDRATE,
                    Callback: Some(on_notify_dehydrate),
                },
                CF_CALLBACK_REGISTRATION {
                    Type: CF_CALLBACK_TYPE_NOTIFY_RENAME,
                    Callback: Some(on_notify_rename),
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
                    CF_CONNECT_FLAG_REQUIRE_PROCESS_INFO
                        | CF_CONNECT_FLAG_REQUIRE_FULL_FILE_PATH
                        | CF_CONNECT_FLAG_BLOCK_SELF_IMPLICIT_HYDRATION,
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

    unsafe extern "system" fn on_notify_dehydrate(
        callback_info: *const CF_CALLBACK_INFO,
        _callback_params: *const CF_CALLBACK_PARAMETERS,
    ) {
        if callback_info.is_null() {
            return;
        }
        let info = &*callback_info;
        let op_info = CF_OPERATION_INFO {
            StructSize: std::mem::size_of::<CF_OPERATION_INFO>() as u32,
            Type: CF_OPERATION_TYPE_ACK_DEHYDRATE,
            ConnectionKey: info.ConnectionKey,
            TransferKey: info.TransferKey,
            CorrelationVector: info.CorrelationVector,
            SyncStatus: std::ptr::null(),
            RequestKey: info.RequestKey,
        };
        let mut op_params = CF_OPERATION_PARAMETERS {
            ParamSize: std::mem::size_of::<CF_OPERATION_PARAMETERS>() as u32,
            Anonymous: CF_OPERATION_PARAMETERS_0 {
                AckDehydrate: CF_OPERATION_PARAMETERS_0_1 {
                    Flags: Default::default(),
                    CompletionStatus: STATUS_SUCCESS,
                    FileIdentity: info.FileIdentity,
                    FileIdentityLength: info.FileIdentityLength,
                },
            },
        };
        let _ = CfExecute(&op_info, &mut op_params);
    }

    unsafe extern "system" fn on_notify_rename(
        callback_info: *const CF_CALLBACK_INFO,
        _callback_params: *const CF_CALLBACK_PARAMETERS,
    ) {
        if callback_info.is_null() {
            return;
        }
        let info = &*callback_info;
        let op_info = CF_OPERATION_INFO {
            StructSize: std::mem::size_of::<CF_OPERATION_INFO>() as u32,
            Type: CF_OPERATION_TYPE_ACK_RENAME,
            ConnectionKey: info.ConnectionKey,
            TransferKey: info.TransferKey,
            CorrelationVector: info.CorrelationVector,
            SyncStatus: std::ptr::null(),
            RequestKey: info.RequestKey,
        };
        let mut op_params = CF_OPERATION_PARAMETERS {
            ParamSize: std::mem::size_of::<CF_OPERATION_PARAMETERS>() as u32,
            Anonymous: CF_OPERATION_PARAMETERS_0 {
                AckRename: CF_OPERATION_PARAMETERS_0_3 {
                    Flags: Default::default(),
                    CompletionStatus: STATUS_SUCCESS,
                },
            },
        };
        let _ = CfExecute(&op_info, &mut op_params);
    }

    /// Fails a `FETCH_DATA` request so Windows returns an error to the reading app at once,
    /// instead of leaving it hanging until the platform timeout (60 s).
    unsafe fn fail_fetch(connection_key: CF_CONNECTION_KEY, transfer_key: i64, offset: u64, length: u64) {
        let op_info = CF_OPERATION_INFO {
            StructSize: std::mem::size_of::<CF_OPERATION_INFO>() as u32,
            Type: CF_OPERATION_TYPE_TRANSFER_DATA,
            ConnectionKey: connection_key,
            TransferKey: transfer_key,
            CorrelationVector: std::ptr::null(),
            SyncStatus: std::ptr::null(),
            RequestKey: Default::default(),
        };
        let op_params = CF_OPERATION_PARAMETERS {
            ParamSize: std::mem::size_of::<CF_OPERATION_PARAMETERS>() as u32,
            Anonymous: CF_OPERATION_PARAMETERS_0 {
                TransferData: CF_OPERATION_PARAMETERS_0_6 {
                    Flags: Default::default(),
                    CompletionStatus: STATUS_UNSUCCESSFUL,
                    Buffer: std::ptr::null(),
                    Offset: offset as i64,
                    Length: length as i64,
                },
            },
        };
        let _ = CfExecute(&op_info, &mut { op_params });
    }

    /// Strips the sync root from a CFAPI `NormalizedPath` (volume-relative, case-insensitive).
    fn rel_from_normalized(root_path: &Path, normalized: &str) -> Option<String> {
        let root_str = root_path.to_string_lossy();
        let root_str = root_str.strip_prefix(r"\\?\").unwrap_or(&root_str);
        let root_no_drive = root_str
            .split_once(':')
            .map(|(_, rest)| rest)
            .unwrap_or(root_str)
            .trim_matches('\\');
        let norm = normalized.trim_start_matches('\\');
        let n = root_no_drive.len();
        if norm.len() < n || !norm.is_char_boundary(n) || !norm[..n].eq_ignore_ascii_case(root_no_drive) {
            return None;
        }
        // `...\OpenCloud2\x` must not match the root `...\OpenCloud`.
        let rest = norm[n..].strip_prefix('\\')?;
        let rel = rest.trim_start_matches('\\').replace('\\', "/");
        (!rel.is_empty()).then_some(rel)
    }

    unsafe extern "system" fn on_fetch_data(
        callback_info: *const CF_CALLBACK_INFO,
        callback_params: *const CF_CALLBACK_PARAMETERS,
    ) {
        if callback_info.is_null() || callback_params.is_null() || (*callback_info).CallbackContext.is_null() {
            return; // Never sent by Windows; nothing can be answered without these.
        }
        let info = &*callback_info;
        let params = &*callback_params;
        let fetch = params.Anonymous.FetchData;
        let connection_key = info.ConnectionKey;
        let transfer_key = info.TransferKey;
        let file_size = info.FileSize.max(0) as u64;
        let req_offset = fetch.RequiredFileOffset.max(0) as u64;
        let req_end = req_offset
            .saturating_add(fetch.RequiredLength.max(0) as u64)
            .min(file_size);
        if req_end <= req_offset {
            fail_fetch(connection_key, transfer_key, req_offset, fetch.RequiredLength.max(0) as u64);
            return;
        }
        // No own-PID shortcut: implicit self-hydration is already blocked by
        // CF_CONNECT_FLAG_BLOCK_SELF_IMPLICIT_HYDRATION, and explicit hydration from the
        // daemon ("Always keep on this device") must be served.

        let ctx_ptr = info.CallbackContext as *const SessionContext;
        let ctx = &*ctx_ptr;

        let id_slice: &[u8] = if info.FileIdentity.is_null() || info.FileIdentityLength == 0 {
            &[]
        } else {
            std::slice::from_raw_parts(info.FileIdentity as *const u8, info.FileIdentityLength as usize)
        };
        let identity = FileIdentity::decode(id_slice).ok();
        // Server file id: from our identity, or the raw identity (OpenCloud Desktop format).
        let remote_id = match &identity {
            Some(i) => Some(i.remote_id.clone()),
            None => std::str::from_utf8(id_slice).ok().map(str::to_string),
        }
        .filter(|id| !id.is_empty() && oc_protocol::is_safe_rel_path(id));
        // The file's current path comes first: the identity keeps the path the placeholder had
        // when it was created, which a rename (here or on the server) makes stale. The
        // identity path is the fallback for a local rename not yet sent to the server.
        let current = if info.NormalizedPath.is_null() {
            None
        } else {
            info.NormalizedPath
                .to_string()
                .ok()
                .and_then(|n| rel_from_normalized(&ctx.root_path, &n))
        };
        let space_id = identity
            .as_ref()
            .map(|i| i.space_id.clone())
            .unwrap_or_else(|| ctx.space_id.clone());
        let Some(dav_url) = ctx.space_dav_urls.get(&space_id).cloned() else {
            tracing::error!("CFAPI hydration: unknown space {space_id}");
            fail_fetch(connection_key, transfer_key, req_offset, req_end - req_offset);
            return;
        };
        // (WebDAV base, path) to try in order. First by file id (`/dav/spaces/<file id>`, as the
        // official client does): right whatever renames happened on either side.
        let mut candidates: Vec<(String, String)> = Vec::new();
        if let (Some(id), Some(i)) = (&remote_id, dav_url.find("/dav/spaces/")) {
            candidates.push((dav_url[..i + "/dav/spaces".len()].to_string(), id.clone()));
        }
        if space_id == ctx.space_id {
            candidates.extend(current.map(|c| (dav_url.clone(), c)));
        }
        if let Some(i) = identity {
            if !candidates.iter().any(|(_, p)| *p == i.rel_path) {
                candidates.push((dav_url.clone(), i.rel_path));
            }
        }
        let target = Some((dav_url.clone(), candidates)).filter(|(_, c)| !c.is_empty());
        let Some((dav_url, candidates)) = target else {
            tracing::error!("CFAPI hydration: cannot resolve the requested file");
            fail_fetch(connection_key, transfer_key, req_offset, req_end - req_offset);
            return;
        };

        let cancel = CancellationToken::new();
        if let Ok(mut guard) = ctx.in_flight.lock() {
            guard.entry(transfer_key).or_default().push((req_offset, req_end, cancel.clone()));
        }
        // Owned handle on the context for the async task (the session keeps it alive too).
        Arc::increment_strong_count(ctx_ptr);
        let ctx_owned: Arc<SessionContext> = Arc::from_raw(ctx_ptr);

        let http = ctx.http.clone();
        let tokens = ctx.tokens.clone();
        ctx.runtime.spawn(async move {
            let mut writer = CfTransferWriter {
                connection_key,
                transfer_key,
                offset: req_offset,
                end: req_end,
                total_len: file_size,
                buf: Vec::with_capacity(CHUNK_SIZE),
            };
            let mut rel_path = String::new();
            let mut res = Err(oc_protocol::ProtocolError::NotFound(dav_url.clone()));
            if let Ok(tok) = tokens.access_token().await {
                for (base, candidate) in candidates {
                    rel_path = candidate;
                    res = tokio::select! {
                        _ = cancel.cancelled() => Ok((0, None)),
                        r = download_to_writer(
                            &http,
                            &tok,
                            &base,
                            &rel_path,
                            &mut writer,
                            Some((req_offset, req_end - 1)),
                        ) => r,
                    };
                    if !matches!(res, Err(oc_protocol::ProtocolError::NotFound(_))) {
                        break;
                    }
                }
            }

            if let Err(err) = res {
                tracing::error!("CFAPI hydration failed for {}: {err}", rel_path);
                writer.complete_with_status();
            } else if !cancel.is_cancelled() {
                // download_to_writer already flushed (and returned any CfExecute error).
                if writer.offset < writer.end {
                    tracing::error!("CFAPI hydration: server sent less data than requested for {rel_path}");
                    writer.complete_with_status();
                }
            }
            if let Ok(mut guard) = ctx_owned.in_flight.lock() {
                if let Some(list) = guard.get_mut(&transfer_key) {
                    list.retain(|(off, _, _)| *off != req_offset);
                    if list.is_empty() {
                        guard.remove(&transfer_key);
                    }
                }
            }
        });
    }

    unsafe extern "system" fn on_cancel_fetch_data(
        callback_info: *const CF_CALLBACK_INFO,
        callback_params: *const CF_CALLBACK_PARAMETERS,
    ) {
        if callback_info.is_null() || (*callback_info).CallbackContext.is_null() {
            return;
        }
        let info = &*callback_info;
        let ctx = &*(info.CallbackContext as *const SessionContext);
        // Only the ranges overlapping the cancelled one: other reads of the same file go on.
        let (c_off, c_len) = if callback_params.is_null() {
            (0, i64::MAX)
        } else {
            let c = (*callback_params).Anonymous.Cancel.Anonymous.FetchData;
            (c.FileOffset.max(0), c.Length.max(0))
        };
        let c_end = (c_off as u64).saturating_add(c_len as u64);
        if let Ok(mut guard) = ctx.in_flight.lock() {
            if let Some(list) = guard.get_mut(&info.TransferKey) {
                list.retain(|(off, end, tok)| {
                    let overlaps = *off < c_end && (c_off as u64) < *end;
                    if overlaps {
                        tok.cancel();
                    }
                    !overlaps
                });
                if list.is_empty() {
                    guard.remove(&info.TransferKey);
                }
            }
        }
    }

    struct CfTransferWriter {
        connection_key: CF_CONNECTION_KEY,
        transfer_key: i64,
        offset: u64,
        /// End (exclusive) of the range Windows asked for.
        end: u64,
        total_len: u64,
        buf: Vec<u8>,
    }

    impl CfTransferWriter {
        /// Sends the first `n` buffered bytes to Windows.
        fn flush_chunk(&mut self, n: usize) -> std::io::Result<()> {
            if n == 0 {
                return Ok(());
            }
            let len = n as i64;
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
                    TransferData: CF_OPERATION_PARAMETERS_0_6 {
                        Flags: Default::default(),
                        CompletionStatus: STATUS_SUCCESS,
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
                    (self.offset + n as u64) as i64,
                );
            }
            self.offset += n as u64;
            self.buf.drain(..n);
            Ok(())
        }

        /// Fails whatever part of the requested range was not delivered yet.
        fn complete_with_status(&mut self) {
            self.buf.clear();
            if self.offset < self.end {
                // SAFETY: plain CfExecute call on this transfer's keys.
                unsafe { fail_fetch(self.connection_key, self.transfer_key, self.offset, self.end - self.offset) };
                self.offset = self.end;
            }
        }
    }

    impl AsyncWrite for CfTransferWriter {
        fn poll_write(
            mut self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            data: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            // Windows asked for [offset, end): anything past it is dropped, never written.
            let room = self.end.saturating_sub(self.offset + self.buf.len() as u64) as usize;
            self.buf.extend_from_slice(&data[..data.len().min(room)]);
            let n = crate::ready_to_send(self.buf.len(), CHUNK_SIZE);
            if let Err(e) = self.flush_chunk(n) {
                return std::task::Poll::Ready(Err(e));
            }
            std::task::Poll::Ready(Ok(data.len()))
        }

        fn poll_flush(
            mut self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            // End of the stream: the tail ends the range (or the file), so it may be unaligned.
            let n = self.buf.len();
            std::task::Poll::Ready(self.flush_chunk(n))
        }

        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            self.poll_flush(cx)
        }
    }

    #[cfg(test)]
    mod tests {
        use super::rel_from_normalized;
        use std::path::Path;

        #[test]
        fn normalized_path_is_resolved_only_under_the_root() {
            let root = Path::new(r"C:\Users\me\OpenCloud");
            assert_eq!(
                rel_from_normalized(root, r"\Users\me\OpenCloud\Docs\a.txt").as_deref(),
                Some("Docs/a.txt")
            );
            assert_eq!(
                rel_from_normalized(root, r"\users\ME\opencloud\a.txt").as_deref(),
                Some("a.txt")
            );
            assert_eq!(rel_from_normalized(root, r"\Users\me\OpenCloud2\secret.txt"), None);
            assert_eq!(rel_from_normalized(root, r"\Users\me\OpenCloud"), None);
            assert_eq!(
                rel_from_normalized(Path::new(r"\\?\C:\Users\me\OpenCloud\"), r"\Users\me\OpenCloud\x").as_deref(),
                Some("x")
            );
        }
    }
}

/// CFAPI `TRANSFER_DATA` requires every chunk but the one ending the range/file to be a
/// multiple of 4 KiB. Returns how many buffered bytes can be sent now (0 below `threshold`).
fn ready_to_send(buffered: usize, threshold: usize) -> usize {
    const CF_ALIGN: usize = 4096;
    if buffered < threshold {
        0
    } else {
        buffered - buffered % CF_ALIGN
    }
}

#[cfg(windows)]
pub use win_impl::{
    classify_local_path, convert_or_mark_in_sync, create_placeholder_item, dehydrate_file,
    hydrate_file, is_file_hydrated_on_disk, register_sync_root, registration_info, set_pin_state,
    sync_root_id,
    unregister_sync_root, unregister_sync_root_by_id, CfapiSession,
};

#[cfg(not(windows))]
pub fn unregister_sync_root_by_id(_id: &str) -> Result<()> {
    Err(CoreError::Vfs("Windows CFAPI is only available on Windows".into()))
}

#[cfg(not(windows))]
pub fn register_sync_root(_root_path: &Path, _provider_id: &str, _display_name: &str) -> Result<()> {
    Err(CoreError::Vfs("Windows CFAPI is only available on Windows".into()))
}

#[cfg(not(windows))]
pub fn unregister_sync_root(_root_path: &Path, _provider_id: Option<&str>) -> Result<()> {
    Err(CoreError::Vfs("Windows CFAPI is only available on Windows".into()))
}

/// Windows Cloud Filter API `SyncBackend`: projects instant zero-byte placeholders in Explorer,
/// keeps pinned files updated, and marks uploaded items IN_SYNC.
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
        #[cfg(windows)]
        {
            let sp = self.space_id.clone();
            let rel = rel_path.to_string();
            let tgt = target.clone();
            let _ = tokio::task::spawn_blocking(move || {
                win_impl::convert_or_mark_in_sync(&tgt, &sp, "", &rel)
            })
            .await;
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
        let target = root.join(item.rel_path.replace('/', std::path::MAIN_SEPARATOR_STR));
        self.echo.suppress(&target);
        #[cfg(windows)]
        {
            if target.exists() && !item.is_dir && win_impl::is_file_hydrated_on_disk(&target) {
                // Hydrated/pinned file updated remotely -> stream new content & mark in-sync.
                let parent = target.parent().unwrap_or(root);
                oc_core::backend::ensure_free_space(parent, item.size)?;
                let tmp = parent.join(format!(".oc-rs-tmp.{}", uuid::Uuid::new_v4()));
                self.echo.suppress(&tmp);
                // Removes the temporary file even if this task is cancelled mid-download.
                struct TmpGuard(Option<std::path::PathBuf>);
                impl Drop for TmpGuard {
                    fn drop(&mut self) {
                        if let Some(p) = self.0.take() {
                            let _ = std::fs::remove_file(p);
                        }
                    }
                }
                let mut tmp_guard = TmpGuard(Some(tmp.clone()));
                let pin = win_impl::pin_state(&target);
                let fetched = async {
                    let mut f = oc_protocol::webdav::Sha1Writer::new(tokio::fs::File::create(&tmp).await?);
                    oc_protocol::webdav::download_to_writer(http, token, space_dav_url, &item.rel_path, &mut f, None)
                        .await?;
                    let (sha1, f) = f.finish();
                    // Server modification time, as recorded in the baseline: otherwise the
                    // next pass would take the file for a local edit and send it back.
                    let f = f.into_std().await;
                    let mtime = std::time::UNIX_EPOCH + std::time::Duration::from_secs(item.mtime_unix.max(0) as u64);
                    tokio::task::spawn_blocking(move || f.set_modified(mtime))
                        .await
                        .map_err(|e| CoreError::Vfs(e.to_string()))??;
                    // The download may outlast the echo window: suppress again just before.
                    self.echo.suppress(&target);
                    self.echo.suppress(&tmp);
                    if let Some(expected) = item.sha1.as_deref().filter(|s| !s.is_empty()) {
                        if !expected.eq_ignore_ascii_case(&sha1) {
                            return Err(CoreError::Retry(format!(
                                "contenu reçu corrompu (somme de contrôle) : {}",
                                item.rel_path
                            )));
                        }
                    }
                    // Never overwrite an edit made while the new version was downloading.
                    oc_core::backend::ensure_local_unchanged(&target, local_baseline)?;
                    // A read-only file cannot be replaced: lift the flag, put it back after.
                    let read_only = std::fs::metadata(&target).is_ok_and(|m| m.permissions().readonly());
                    if read_only {
                        set_read_only(&target, false)?;
                    }
                    tokio::fs::rename(&tmp, &target).await?;
                    if read_only {
                        set_read_only(&target, true)?;
                    }
                    Ok::<_, CoreError>(sha1)
                }
                .await;
                let sha1 = fetched?;
                tmp_guard.0 = None; // Renamed into place.
                let sp_id = self.space_id.clone();
                let rid = item.remote_id.clone();
                let rel = item.rel_path.clone();
                let tgt = target.clone();
                let marked = tokio::task::spawn_blocking(move || {
                    win_impl::convert_or_mark_in_sync(&tgt, &sp_id, &rid, &rel)?;
                    // Keep "Toujours conserver sur cet appareil" across the update.
                    if let Some(p) = pin {
                        win_impl::set_pin_state_raw(&tgt, p)?;
                    }
                    Ok::<_, CoreError>(())
                })
                .await
                .map_err(|e| CoreError::Vfs(e.to_string()))
                .and_then(|r| r);
                // The content is in place; only the Explorer status icon may be off.
                if let Err(err) = marked {
                    tracing::warn!("could not mark {} in sync: {err}", item.rel_path);
                }
                return Ok((Some(sha1), item.mtime_unix));
            }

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
            let _ = (http, token, space_dav_url, item);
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

    fn is_vfs(&self) -> bool {
        true
    }

    async fn classify_local_event(&self, root: &Path, rel_path: &str) -> Result<LocalChangeDecision> {
        #[cfg(windows)]
        {
            let target = root.join(rel_path.replace('/', std::path::MAIN_SEPARATOR_STR));
            Ok(tokio::task::spawn_blocking(move || win_impl::classify_local_path(&target))
                .await
                .unwrap_or(LocalChangeDecision::Upload))
        }
        #[cfg(not(windows))]
        {
            let _ = (root, rel_path);
            Ok(LocalChangeDecision::Upload)
        }
    }

    async fn mark_in_sync(
        &self,
        root: &Path,
        space_id: &str,
        remote_id: &str,
        rel_path: &str,
    ) -> Result<()> {
        #[cfg(windows)]
        {
            let target = root.join(rel_path.replace('/', std::path::MAIN_SEPARATOR_STR));
            self.echo.suppress(&target);
            let sp = space_id.to_string();
            let rid = remote_id.to_string();
            let rel = rel_path.to_string();
            let _ = tokio::task::spawn_blocking(move || {
                win_impl::convert_or_mark_in_sync(&target, &sp, &rid, &rel)
            })
            .await;
        }
        #[cfg(not(windows))]
        {
            let _ = (root, space_id, remote_id, rel_path);
        }
        Ok(())
    }
}

#[cfg(windows)]
fn set_read_only(path: &Path, on: bool) -> std::io::Result<()> {
    let mut perm = std::fs::metadata(path)?.permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    perm.set_readonly(on);
    std::fs::set_permissions(path, perm)
}

#[cfg(test)]
mod transfer_tests {
    use super::ready_to_send;

    #[test]
    fn intermediate_chunks_are_4k_aligned_and_nothing_is_lost() {
        let threshold = 256 * 1024;
        let mut buffered = 0usize;
        let mut sent = 0usize;
        let total: usize = [16_377usize, 8_190, 65_535, 1, 300_001].iter().cycle().take(40).sum();
        for size in [16_377usize, 8_190, 65_535, 1, 300_001].iter().cycle().take(40) {
            buffered += size;
            let n = ready_to_send(buffered, threshold);
            assert_eq!(n % 4096, 0, "unaligned intermediate chunk of {n} bytes");
            buffered -= n;
            sent += n;
        }
        sent += buffered; // final flush at end of range
        assert_eq!(sent, total);
        assert!(buffered < threshold + 4096);
    }
}
