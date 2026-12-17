use std::sync::Arc;

use crate::runtime::DaemonRuntime;

pub const THUMB_PIPE_NAME: &str = r"\\.\pipe\OpenCloudRS_Thumb";

#[cfg(windows)]
pub async fn run_thumbnail_pipe_server(runtime: Arc<DaemonRuntime>) {
    use std::ffi::c_void;
    use std::path::{Path, PathBuf};

    use oc_core::config::AppConfig;
    use oc_protocol::webdav::{fetch_thumbnail, is_thumbnail_supported_ext};
    use sha1::{Digest, Sha1};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::windows::named_pipe::ServerOptions;
    use windows::core::{HSTRING, PWSTR};
    use windows::Win32::Foundation::{CloseHandle, LocalFree, HANDLE, HLOCAL};
    use windows::Win32::Security::Authorization::{
        ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
    };
    use windows::Win32::Security::{
        GetTokenInformation, TokenUser, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER,
    };
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    /// SID of the user running the daemon, e.g. `S-1-5-21-...`.
    fn current_user_sid() -> Option<String> {
        // SAFETY: plain Win32 calls on the current process token; the buffer is sized by the
        // first `GetTokenInformation` call and outlives every pointer taken into it, and the
        // string returned by `ConvertSidToStringSidW` is freed with `LocalFree`.
        unsafe {
            let mut token = HANDLE::default();
            OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).ok()?;
            let mut len = 0u32;
            let _ = GetTokenInformation(token, TokenUser, None, 0, &mut len);
            let mut buf = vec![0u64; (len as usize).div_ceil(8)];
            let got = GetTokenInformation(token, TokenUser, Some(buf.as_mut_ptr().cast()), len, &mut len);
            let _ = CloseHandle(token);
            got.ok()?;
            let user = &*(buf.as_ptr() as *const TOKEN_USER);
            let mut s = PWSTR::null();
            ConvertSidToStringSidW(user.User.Sid, &mut s).ok()?;
            let out = s.to_string().ok();
            let _ = LocalFree(HLOCAL(s.0.cast()));
            out
        }
    }

    let cache_dir = AppConfig::default_db_path()
        .parent()
        .map(|p| p.join("thumb_cache"))
        .unwrap_or_else(|| PathBuf::from("thumb_cache"));
    let _ = std::fs::create_dir_all(&cache_dir);

    // Only this user (and, for Explorer's sandboxed thumbnail surrogate, App Containers
    // running as this user) may ask for thumbnails of this user's files; never other users.
    let Some(user_sid) = current_user_sid() else {
        tracing::warn!("thumbnail pipe disabled: current user SID unavailable");
        return;
    };
    let sddl = HSTRING::from(format!("D:P(A;;GRGW;;;{user_sid})(A;;GRGW;;;AC)"));

    let create_pipe_instance = |first: bool| -> std::io::Result<tokio::net::windows::named_pipe::NamedPipeServer> {
        let mut sd = PSECURITY_DESCRIPTOR::default();
        // SAFETY: `sddl` is a valid NUL-terminated wide string; `sd` receives a LocalAlloc'ed
        // descriptor freed below.
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(&sddl, SDDL_REVISION_1, &mut sd, None).is_ok()
        };
        if !ok {
            return Err(std::io::Error::last_os_error());
        }
        {
            let mut sa = SECURITY_ATTRIBUTES {
                nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: sd.0,
                bInheritHandle: false.into(),
            };
            // SAFETY: `sa` points to a valid descriptor for the duration of the call.
            let res = unsafe {
                // `first_pipe_instance`: fail if another process already owns this pipe name
                // (it would receive the requests instead of us).
                ServerOptions::new()
                    .first_pipe_instance(first)
                    .reject_remote_clients(true)
                    .create_with_security_attributes_raw(THUMB_PIPE_NAME, &mut sa as *mut _ as *mut c_void)
            };
            // SAFETY: `sd` was allocated by `ConvertStringSecurityDescriptorToSecurityDescriptorW`.
            unsafe {
                let _ = LocalFree(HLOCAL(sd.0));
            }
            res
        }
    };
    // At most a few thumbnails fetched at once: scrolling a big folder must not open
    // hundreds of downloads.
    let fetch_slots = Arc::new(tokio::sync::Semaphore::new(4));

    let mut server = match create_pipe_instance(true) {
        Ok(s) => s,
        Err(err) => {
            tracing::warn!("could not create thumbnail pipe {THUMB_PIPE_NAME}: {err}");
            return;
        }
    };
    tracing::debug!("Thumbnail pipe listening on {THUMB_PIPE_NAME}");

    loop {
        tokio::select! {
            _ = runtime.app_cancel.cancelled() => return,
            res = server.connect() => {
                if let Err(err) = res {
                    tracing::debug!("thumbnail pipe connect error: {err}");
                    continue;
                }
                let connected = server;
                server = match create_pipe_instance(false) {
                    Ok(s) => s,
                    Err(err) => {
                        tracing::warn!("could not recreate thumbnail pipe: {err}");
                        return;
                    }
                };

                let rt = runtime.clone();
                let cdir = cache_dir.clone();
                let slots = fetch_slots.clone();
                tokio::spawn(async move {
                    // A client that stops talking must not hold a task forever.
                    let _ = tokio::time::timeout(
                        std::time::Duration::from_secs(30),
                        handle_thumb_client(connected, rt, cdir, slots),
                    )
                    .await;
                });
            }
        }
    }

    async fn handle_thumb_client(
        mut pipe: tokio::net::windows::named_pipe::NamedPipeServer,
        rt: Arc<DaemonRuntime>,
        cache_dir: PathBuf,
        slots: Arc<tokio::sync::Semaphore>,
    ) {
        let mut hdr = [0u8; 8];
        if pipe.read_exact(&mut hdr).await.is_err() {
            return;
        }
        let cx = u32::from_le_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
        let path_len = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]) as usize;
        if path_len == 0 || path_len > 4096 {
            let _ = send_err(&mut pipe).await;
            return;
        }
        let mut path_buf = vec![0u8; path_len];
        if pipe.read_exact(&mut path_buf).await.is_err() {
            return;
        }
        let Ok(local_path) = String::from_utf8(path_buf) else {
            let _ = send_err(&mut pipe).await;
            return;
        };

        match resolve_and_fetch(&rt, &cache_dir, &local_path, cx, &slots).await {
            Some(bytes) if !bytes.is_empty() && bytes.len() <= 4 * 1024 * 1024 => {
                let mut resp = Vec::with_capacity(8 + bytes.len());
                resp.extend_from_slice(&0u32.to_le_bytes());
                resp.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
                resp.extend_from_slice(&bytes);
                let _ = pipe.write_all(&resp).await;
                let _ = pipe.flush().await;
            }
            _ => {
                let _ = send_err(&mut pipe).await;
            }
        }
    }

    async fn send_err(pipe: &mut tokio::net::windows::named_pipe::NamedPipeServer) -> std::io::Result<()> {
        pipe.write_all(&[1, 0, 0, 0, 0, 0, 0, 0]).await?;
        pipe.flush().await
    }

    fn normalize_win_path(p: &Path) -> String {
        let s = p.to_string_lossy().replace('/', "\\");
        s.strip_prefix(r"\\?\")
            .unwrap_or(&s)
            .trim_end_matches('\\')
            .to_string()
    }

    async fn resolve_and_fetch(
        rt: &DaemonRuntime,
        cache_dir: &Path,
        local_path: &str,
        cx: u32,
        slots: &Arc<tokio::sync::Semaphore>,
    ) -> Option<Vec<u8>> {
        let cfg = rt.config.read().await.clone();
        let account = cfg.account.as_ref()?;
        let norm_file = normalize_win_path(Path::new(local_path));
        let norm_file_lower = norm_file.to_ascii_lowercase();

        let (space, rel_path) = cfg.spaces.iter().find_map(|sp| {
            let norm_root = normalize_win_path(&sp.local_path);
            let prefix = format!("{}\\", norm_root.to_ascii_lowercase());
            if norm_file_lower.starts_with(&prefix) {
                let rel = norm_file[prefix.len()..].replace('\\', "/");
                // `<root>\..\other space\x.jpg` must not reach another space's files.
                if oc_protocol::is_safe_rel_path(&rel) {
                    return Some((sp.clone(), rel));
                }
            }
            None
        })?;

        if !is_thumbnail_supported_ext(&rel_path) {
            return None;
        }

        let db_item = rt.db.get_item(&space.space_id, &rel_path).ok().flatten();
        let (remote_id, etag) = db_item
            .as_ref()
            .map(|it| (it.remote_id.as_str(), it.etag.as_str()))
            .unwrap_or(("", ""));

        let px = cx.clamp(32, 512);
        let cache_key = hex::encode(
            Sha1::digest(format!("{}|{}|{}|{}", space.space_id, rel_path, etag, px).as_bytes()),
        );
        let cache_file = cache_dir.join(format!("{cache_key}.img"));
        if let Ok(cached) = tokio::fs::read(&cache_file).await {
            if !cached.is_empty() {
                return Some(cached);
            }
        }

        // Only network fetches take a slot; cached thumbnails are served at once.
        let _slot = slots.clone().acquire_owned().await.ok()?;
        let http = rt.data_http.read().await.clone();
        let tokens = rt.token_manager(&account.server_url).await.ok()?;
        let tok = tokens.access_token().await.ok()?;
        let bytes = fetch_thumbnail(
            &http,
            &tok,
            &account.server_url,
            &space.dav_url,
            if remote_id.is_empty() { None } else { Some(remote_id) },
            &rel_path,
            px,
        )
        .await
        .ok()?;

        // Written aside then renamed: a concurrent reader never sees a half-written image.
        let tmp = cache_file.with_extension(format!("tmp{}", std::process::id() ^ rand_suffix()));
        if tokio::fs::write(&tmp, &bytes).await.is_ok() && tokio::fs::rename(&tmp, &cache_file).await.is_err() {
            let _ = tokio::fs::remove_file(&tmp).await;
        }
        // Directory scan off the async threads.
        let dir = cache_dir.to_path_buf();
        tokio::task::spawn_blocking(move || prune_thumb_cache(&dir, 500));
        Some(bytes)
    }

    fn rand_suffix() -> u32 {
        use std::sync::atomic::{AtomicU32, Ordering};
        static N: AtomicU32 = AtomicU32::new(0);
        N.fetch_add(1, Ordering::Relaxed)
    }

    fn prune_thumb_cache(cache_dir: &Path, max_files: usize) {
        let Ok(rd) = std::fs::read_dir(cache_dir) else {
            return;
        };
        let mut entries: Vec<(std::time::SystemTime, PathBuf)> = rd
            .flatten()
            .filter_map(|e| {
                let m = e.metadata().ok()?;
                let t = m.modified().ok().unwrap_or(std::time::UNIX_EPOCH);
                Some((t, e.path()))
            })
            .collect();
        if entries.len() <= max_files {
            return;
        }
        entries.sort_by_key(|(t, _)| *t);
        for (_, p) in entries.into_iter().take(100) {
            let _ = std::fs::remove_file(p);
        }
    }
}

#[cfg(not(windows))]
pub async fn run_thumbnail_pipe_server(_runtime: Arc<DaemonRuntime>) {}
