use std::sync::Arc;

use crate::runtime::DaemonRuntime;

pub const THUMB_PIPE_NAME: &str = r"\\.\pipe\OpenCloudRS_Thumb";

#[cfg(windows)]
pub async fn run_thumbnail_pipe_server(runtime: Arc<DaemonRuntime>) {
    use std::ffi::c_void;
    use std::path::{Path, PathBuf};

    use oc_core::config::AppConfig;
    use oc_protocol::auth::TokenManager;
    use oc_protocol::webdav::{fetch_thumbnail, is_thumbnail_supported_ext};
    use sha1::{Digest, Sha1};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::windows::named_pipe::ServerOptions;
    use windows::core::w;
    use windows::Win32::Foundation::{LocalFree, HLOCAL};
    use windows::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
    };
    use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};

    let cache_dir = AppConfig::default_db_path()
        .parent()
        .map(|p| p.join("thumb_cache"))
        .unwrap_or_else(|| PathBuf::from("thumb_cache"));
    let _ = std::fs::create_dir_all(&cache_dir);

    fn create_pipe_instance() -> std::io::Result<tokio::net::windows::named_pipe::NamedPipeServer> {
        let mut sd = PSECURITY_DESCRIPTOR::default();
        // Grant Everyone (WD) and All Application Packages (AC) generic read/write so
        // Explorer's sandboxed dllhost.exe thumbnail surrogate can connect to the daemon pipe.
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                w!("D:(A;;GRGW;;;WD)(A;;GRGW;;;AC)"),
                SDDL_REVISION_1,
                &mut sd,
                None,
            )
            .is_ok()
        };
        if ok {
            let mut sa = SECURITY_ATTRIBUTES {
                nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: sd.0,
                bInheritHandle: false.into(),
            };
            let res = unsafe {
                ServerOptions::new().create_with_security_attributes_raw(
                    THUMB_PIPE_NAME,
                    &mut sa as *mut _ as *mut c_void,
                )
            };
            unsafe {
                let _ = LocalFree(HLOCAL(sd.0));
            }
            res
        } else {
            ServerOptions::new().create(THUMB_PIPE_NAME)
        }
    }

    let mut server = match create_pipe_instance() {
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
                server = match create_pipe_instance() {
                    Ok(s) => s,
                    Err(err) => {
                        tracing::warn!("could not recreate thumbnail pipe: {err}");
                        return;
                    }
                };

                let rt = runtime.clone();
                let cdir = cache_dir.clone();
                tokio::spawn(async move {
                    handle_thumb_client(connected, rt, cdir).await;
                });
            }
        }
    }

    async fn handle_thumb_client(
        mut pipe: tokio::net::windows::named_pipe::NamedPipeServer,
        rt: Arc<DaemonRuntime>,
        cache_dir: PathBuf,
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

        match resolve_and_fetch(&rt, &cache_dir, &local_path, cx).await {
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
                if !rel.is_empty() {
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

        let http = rt.data_http.read().await.clone();
        let tokens = TokenManager::from_keyring(rt.http.clone(), &account.server_url).ok()?;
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

        let _ = tokio::fs::write(&cache_file, &bytes).await;
        prune_thumb_cache(cache_dir, 500);
        Some(bytes)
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
