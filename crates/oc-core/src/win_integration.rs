use std::path::{Path, PathBuf};

use crate::{CoreError, Result};

pub const THUMB_PROVIDER_CLSID: &str = "{8F4E2D1C-9B7A-4E6D-A5C3-2F1E8D7C6B5A}";

pub fn format_autostart_command(app_exe: &Path) -> String {
    format!("\"{}\"", app_exe.display())
}

pub fn format_context_menu_command(cli_exe: &Path) -> String {
    format!("\"{}\" share \"%1\" --copy", cli_exe.display())
}

/// One Explorer right-click entry: registry key (under HKCU\\Software\\Classes), label,
/// command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MenuEntry {
    pub key: &'static str,
    pub label: &'static str,
    pub command: String,
}

/// The Explorer entries: on files (copy link, share, versions), on folders (share, deleted
/// items) and on the background of a folder (deleted items).
pub fn context_menu_entries(cli_exe: &Path, ui_exe: &Path) -> Vec<MenuEntry> {
    let ui = |args: &str| format!("\"{}\" {args}", ui_exe.display());
    vec![
        MenuEntry { key: r"*\shell\OpenCloudRSShare", label: "Copier le lien OpenCloud RS", command: format_context_menu_command(cli_exe) },
        MenuEntry { key: r"*\shell\OpenCloudRS.Share", label: "Partager avec OpenCloud RS…", command: ui("--share \"%1\"") },
        MenuEntry { key: r"*\shell\OpenCloudRS.Versions", label: "Versions précédentes (OpenCloud RS)", command: ui("--versions \"%1\"") },
        MenuEntry { key: r"Directory\shell\OpenCloudRS.Share", label: "Partager avec OpenCloud RS…", command: ui("--share \"%1\"") },
        MenuEntry { key: r"Directory\shell\OpenCloudRS.Trash", label: "Restaurer des éléments supprimés (OpenCloud RS)", command: ui("--trash \"%1\"") },
        MenuEntry { key: r"Directory\Background\shell\OpenCloudRS.Trash", label: "Restaurer des éléments supprimés (OpenCloud RS)", command: ui("--trash \"%V\"") },
    ]
}

/// Explorer condition (`AppliesTo`) limiting the entries to the synced folders and their
/// content. `None` when there is no synced folder: the entries are not installed.
pub fn applies_to(roots: &[PathBuf]) -> Option<String> {
    let parts: Vec<String> = roots
        .iter()
        .map(|r| r.display().to_string().trim_end_matches('\\').replace('"', ""))
        .filter(|r| !r.is_empty())
        .flat_map(|r| [format!("System.ItemPathDisplay:=\"{r}\""), format!("System.ItemPathDisplay:~<\"{r}\\\"")])
        .collect();
    (!parts.is_empty()).then(|| parts.join(" OR "))
}

#[cfg(windows)]
mod win {
    use super::*;
    use windows::core::{HSTRING, PCWSTR};
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
    };
    use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
    use windows::Win32::System::Registry::{
        RegCloseKey, RegCreateKeyExW, RegDeleteTreeW, RegDeleteValueW, RegEnumKeyExW,
        RegEnumValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, HKEY, HKEY_CURRENT_USER,
        HKEY_LOCAL_MACHINE, KEY_READ, KEY_SET_VALUE, KEY_WRITE, REG_OPTION_NON_VOLATILE, REG_SZ,
    };
    use windows::Win32::UI::Shell::{SHChangeNotify, SHCNE_ASSOCCHANGED, SHCNF_IDLIST};

    const RUN_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
    const RUN_VALUE: &str = "OpenCloudRS";
    const CTX_CMD_KEY: &str = "Software\\Classes\\*\\shell\\OpenCloudRSShare\\command";
    const CF_UNICODETEXT_ID: u32 = 13;

    pub fn is_autostart_enabled() -> bool {
        let subkey = HSTRING::from(RUN_KEY);
        let val = HSTRING::from(RUN_VALUE);
        let mut hkey = HKEY::default();
        // SAFETY: `subkey` is null-terminated UTF-16; `hkey` receives the opened handle.
        let opened = unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, &subkey, 0, KEY_READ, &mut hkey) };
        if opened.is_err() {
            return false;
        }
        let mut size = 0u32;
        // SAFETY: queries existence/size of `OpenCloudRS` value.
        let res = unsafe {
            RegQueryValueExW(hkey, &val, None, None, None, Some(&mut size))
        };
        unsafe {
            let _ = RegCloseKey(hkey);
        }
        res.is_ok() && size > 0
    }

    pub fn set_autostart(enabled: bool, app_exe: &Path) -> Result<()> {
        let subkey = HSTRING::from(RUN_KEY);
        let val = HSTRING::from(RUN_VALUE);
        let mut hkey = HKEY::default();
        // SAFETY: opens/creates `HKCU\...\Run` with write access.
        unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                &subkey,
                0,
                None,
                REG_OPTION_NON_VOLATILE,
                KEY_WRITE,
                None,
                &mut hkey,
                None,
            )
            .ok()
            .map_err(|e| CoreError::Io(std::io::Error::other(e.to_string())))?;
        }

        let res = if enabled {
            let cmd = format_autostart_command(app_exe);
            let wide: Vec<u16> = cmd.encode_utf16().chain(std::iter::once(0)).collect();
            let bytes = unsafe {
                std::slice::from_raw_parts(wide.as_ptr() as *const u8, wide.len() * 2)
            };
            unsafe { RegSetValueExW(hkey, &val, 0, REG_SZ, Some(bytes)) }
        } else {
            unsafe { RegDeleteValueW(hkey, &val) }
        };

        unsafe {
            let _ = RegCloseKey(hkey);
        }

        if !enabled && res.0 == 2 {
            // ERROR_FILE_NOT_FOUND when already disabled
            return Ok(());
        }
        res.ok()
            .map_err(|e| CoreError::Io(std::io::Error::other(e.to_string())))
    }

    pub fn is_context_menu_installed() -> bool {
        let subkey = HSTRING::from(CTX_CMD_KEY);
        let mut hkey = HKEY::default();
        let opened = unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, &subkey, 0, KEY_READ, &mut hkey) };
        if opened.is_ok() {
            unsafe {
                let _ = RegCloseKey(hkey);
            }
            true
        } else {
            false
        }
    }

    /// Installs (for the synced folders `roots`, see [`applies_to`]) or removes the Explorer
    /// right-click entries. `cli_exe`'s folder also holds `opencloud-rs-ui.exe`.
    pub fn set_context_menu(enabled: bool, cli_exe: &Path, roots: &[PathBuf]) -> Result<()> {
        let ui_exe = cli_exe.with_file_name("opencloud-rs-ui.exe");
        let entries = context_menu_entries(cli_exe, &ui_exe);
        for e in &entries {
            let subkey = HSTRING::from(format!(r"Software\Classes\{}", e.key));
            let res = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, &subkey) };
            if res.is_err() && res.0 != 2 {
                return Err(CoreError::Io(std::io::Error::other(res.to_hresult().message())));
            }
        }
        let Some(condition) = applies_to(roots).filter(|_| enabled) else {
            unsafe {
                SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, None, None);
            }
            return Ok(());
        };
        let icon_val = format!("\"{}\",0", cli_exe.display());
        for e in &entries {
            let key = format!(r"Software\Classes\{}", e.key);
            set_hkcu_default_sz(&key, e.label)?;
            set_hkcu_named_sz(&key, "Icon", &icon_val)?;
            set_hkcu_named_sz(&key, "AppliesTo", &condition)?;
            set_hkcu_default_sz(&format!(r"{key}\command"), &e.command)?;
        }
        // Explorer keeps the menus it read: tell it they changed.
        unsafe {
            SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, None, None);
        }
        Ok(())
    }

    fn set_hkcu_default_sz(key_path: &str, value: &str) -> Result<()> {
        let subkey = HSTRING::from(key_path);
        let mut hkey = HKEY::default();
        unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                &subkey,
                0,
                None,
                REG_OPTION_NON_VOLATILE,
                KEY_WRITE,
                None,
                &mut hkey,
                None,
            )
            .ok()
            .map_err(|e| CoreError::Io(std::io::Error::other(e.to_string())))?;
        }
        let wide: Vec<u16> = value.encode_utf16().chain(std::iter::once(0)).collect();
        let bytes =
            unsafe { std::slice::from_raw_parts(wide.as_ptr() as *const u8, wide.len() * 2) };
        let res = unsafe { RegSetValueExW(hkey, PCWSTR::null(), 0, REG_SZ, Some(bytes)) };
        unsafe {
            let _ = RegCloseKey(hkey);
        }
        res.ok()
            .map_err(|e| CoreError::Io(std::io::Error::other(e.to_string())))
    }

    fn set_hkcu_named_sz(key_path: &str, name: &str, value: &str) -> Result<()> {
        let subkey = HSTRING::from(key_path);
        let name_h = HSTRING::from(name);
        let mut hkey = HKEY::default();
        unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                &subkey,
                0,
                None,
                REG_OPTION_NON_VOLATILE,
                KEY_WRITE,
                None,
                &mut hkey,
                None,
            )
            .ok()
            .map_err(|e| CoreError::Io(std::io::Error::other(e.to_string())))?;
        }
        let wide: Vec<u16> = value.encode_utf16().chain(std::iter::once(0)).collect();
        let bytes =
            unsafe { std::slice::from_raw_parts(wide.as_ptr() as *const u8, wide.len() * 2) };
        let res = unsafe { RegSetValueExW(hkey, &name_h, 0, REG_SZ, Some(bytes)) };
        unsafe {
            let _ = RegCloseKey(hkey);
        }
        res.ok()
            .map_err(|e| CoreError::Io(std::io::Error::other(e.to_string())))
    }

    fn normalize_reg_path(raw: &str) -> String {
        raw.replace('/', "\\")
            .strip_prefix(r"\\?\")
            .unwrap_or(&raw.replace('/', "\\"))
            .trim_end_matches('\\')
            .to_ascii_lowercase()
    }

    pub fn set_thumbnail_provider(
        enabled: bool,
        dll_path: &Path,
        sync_root_paths: &[PathBuf],
    ) -> Result<()> {
        let clsid_key = format!("Software\\Classes\\CLSID\\{THUMB_PROVIDER_CLSID}");
        let inproc_key = format!("{clsid_key}\\InprocServer32");

        if enabled {
            let dll_str = dll_path.to_string_lossy().to_string();
            set_hkcu_default_sz(&clsid_key, "OpenCloud RS Thumbnail Provider")?;
            set_hkcu_default_sz(&inproc_key, &dll_str)?;
            set_hkcu_named_sz(&inproc_key, "ThreadingModel", "Both")?;
        } else {
            let subkey = HSTRING::from(clsid_key.as_str());
            let _ = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, &subkey) };
        }

        // Link ThumbnailProvider CLSID onto matching SyncRootManager entries without touching UserSyncRoots.
        let targets: Vec<String> = sync_root_paths
            .iter()
            .map(|p| normalize_reg_path(&p.to_string_lossy()))
            .collect();
        let srm_root = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Explorer\SyncRootManager";
        let srm_h = HSTRING::from(srm_root);
        let mut h_srm = HKEY::default();
        if unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, &srm_h, 0, KEY_READ, &mut h_srm) }.is_ok() {
            let mut idx = 0u32;
            loop {
                let mut name_buf = [0u16; 512];
                let mut name_len = name_buf.len() as u32;
                let res = unsafe {
                    RegEnumKeyExW(
                        h_srm,
                        idx,
                        windows::core::PWSTR(name_buf.as_mut_ptr()),
                        &mut name_len,
                        None,
                        windows::core::PWSTR::null(),
                        None,
                        None,
                    )
                };
                if res.is_err() {
                    break;
                }
                idx += 1;
                let child_name = String::from_utf16_lossy(&name_buf[..name_len as usize]);
                let user_roots_key = format!("{srm_root}\\{child_name}\\UserSyncRoots");
                let mut matched = false;
                let mut h_ur = HKEY::default();
                if unsafe {
                    RegOpenKeyExW(
                        HKEY_LOCAL_MACHINE,
                        &HSTRING::from(user_roots_key.as_str()),
                        0,
                        KEY_READ,
                        &mut h_ur,
                    )
                }
                .is_ok()
                {
                    let mut v_idx = 0u32;
                    loop {
                        let mut vn = [0u16; 256];
                        let mut vn_len = vn.len() as u32;
                        let mut data = [0u8; 2048];
                        let mut data_len = data.len() as u32;
                        let v_res = unsafe {
                            RegEnumValueW(
                                h_ur,
                                v_idx,
                                windows::core::PWSTR(vn.as_mut_ptr()),
                                &mut vn_len,
                                None,
                                None,
                                Some(data.as_mut_ptr()),
                                Some(&mut data_len),
                            )
                        };
                        if v_res.is_err() {
                            break;
                        }
                        v_idx += 1;
                        // `data` is a byte buffer: rebuild the UTF-16 units instead of casting
                        // the pointer (a u16 read from an odd address is undefined behaviour).
                        let units: Vec<u16> = data[..(data_len as usize).min(data.len())]
                            .as_chunks::<2>()
                            .0
                            .iter()
                            .map(|b| u16::from_le_bytes(*b))
                            .collect();
                        let val_str = String::from_utf16_lossy(&units)
                            .trim_end_matches('\0')
                            .to_string();
                        let norm_val = normalize_reg_path(&val_str);
                        if targets.iter().any(|t| t == &norm_val) {
                            matched = true;
                            break;
                        }
                    }
                    unsafe {
                        let _ = RegCloseKey(h_ur);
                    }
                }

                if matched {
                    let sync_key = format!("{srm_root}\\{child_name}");
                    let mut h_sync = HKEY::default();
                    if unsafe {
                        RegOpenKeyExW(
                            HKEY_LOCAL_MACHINE,
                            &HSTRING::from(sync_key.as_str()),
                            0,
                            KEY_SET_VALUE,
                            &mut h_sync,
                        )
                    }
                    .is_ok()
                    {
                        let tp_name = HSTRING::from("ThumbnailProvider");
                        if enabled {
                            let wide: Vec<u16> = THUMB_PROVIDER_CLSID
                                .encode_utf16()
                                .chain(std::iter::once(0))
                                .collect();
                            let bytes = unsafe {
                                std::slice::from_raw_parts(
                                    wide.as_ptr() as *const u8,
                                    wide.len() * 2,
                                )
                            };
                            let set_res =
                                unsafe { RegSetValueExW(h_sync, &tp_name, 0, REG_SZ, Some(bytes)) };
                            if set_res.is_err() {
                                unsafe {
                                    let _ = RegCloseKey(h_sync);
                                    let _ = RegCloseKey(h_srm);
                                }
                                return set_res
                                    .ok()
                                    .map_err(|e| CoreError::Io(std::io::Error::other(e.to_string())));
                            }
                        } else {
                            let _ = unsafe { RegDeleteValueW(h_sync, &tp_name) };
                        }
                        unsafe {
                            let _ = RegCloseKey(h_sync);
                        }
                    }
                }
            }
            unsafe {
                let _ = RegCloseKey(h_srm);
            }
        }

        unsafe {
            SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, None, None);
        }
        Ok(())
    }

    pub fn copy_to_clipboard(text: &str) -> Result<()> {
        use windows::Win32::Foundation::{GlobalFree, HGLOBAL};
        /// Closes the clipboard on every path, early returns included.
        struct Opened;
        impl Drop for Opened {
            fn drop(&mut self) {
                // SAFETY: only built after a successful `OpenClipboard`.
                unsafe {
                    let _ = CloseClipboard();
                }
            }
        }
        let err = |e: windows::core::Error| CoreError::Io(std::io::Error::other(e.to_string()));
        let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
        let byte_len = wide.len() * 2;
        // SAFETY: standard clipboard protocol; the global memory is either handed over to the
        // clipboard (`SetClipboardData` success) or freed here.
        unsafe {
            OpenClipboard(None).map_err(err)?;
            let _open = Opened;
            EmptyClipboard().map_err(err)?;
            let hmem: HGLOBAL = GlobalAlloc(GMEM_MOVEABLE, byte_len).map_err(err)?;
            let ptr = GlobalLock(hmem);
            if ptr.is_null() {
                let _ = GlobalFree(hmem);
                return Err(CoreError::Io(std::io::Error::other("GlobalLock failed")));
            }
            std::ptr::copy_nonoverlapping(wide.as_ptr() as *const u8, ptr as *mut u8, byte_len);
            let _ = GlobalUnlock(hmem);
            if let Err(e) = SetClipboardData(CF_UNICODETEXT_ID, HANDLE(hmem.0)) {
                let _ = GlobalFree(hmem);
                return Err(err(e));
            }
        }
        Ok(())
    }

    /// Opens a web page in the default browser. Only `http(s)` URLs: the value comes from the
    /// configuration, and handing anything else to the shell could start a program.
    pub fn open_url(url: &str) -> Result<()> {
        use windows::Win32::UI::Shell::ShellExecuteW;
        use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
        let parsed = reqwest::Url::parse(url).map_err(|e| CoreError::Vfs(format!("URL invalide : {e}")))?;
        if !matches!(parsed.scheme(), "https" | "http") {
            return Err(CoreError::Vfs(format!("URL refusée (schéma {})", parsed.scheme())));
        }
        let target = HSTRING::from(parsed.as_str());
        // SAFETY: plain shell call with valid NUL-terminated strings.
        let h = unsafe { ShellExecuteW(None, &HSTRING::from("open"), &target, PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL) };
        if h.0 as isize <= 32 {
            return Err(CoreError::Vfs(format!("impossible d'ouvrir le navigateur ({})", h.0 as isize)));
        }
        Ok(())
    }
}

#[cfg(windows)]
pub use win::{
    copy_to_clipboard, is_autostart_enabled, is_context_menu_installed, open_url, set_autostart,
    set_context_menu, set_thumbnail_provider,
};

#[cfg(not(windows))]
pub fn is_autostart_enabled() -> bool {
    false
}

#[cfg(not(windows))]
pub fn set_autostart(_enabled: bool, _app_exe: &Path) -> Result<()> {
    Ok(())
}

#[cfg(not(windows))]
pub fn is_context_menu_installed() -> bool {
    false
}

#[cfg(not(windows))]
pub fn set_context_menu(_enabled: bool, _cli_exe: &Path, _roots: &[PathBuf]) -> Result<()> {
    Ok(())
}

#[cfg(not(windows))]
pub fn copy_to_clipboard(_text: &str) -> Result<()> {
    Ok(())
}

#[cfg(not(windows))]
pub fn open_url(_url: &str) -> Result<()> {
    Ok(())
}

#[cfg(not(windows))]
pub fn set_thumbnail_provider(
    _enabled: bool,
    _dll_path: &Path,
    _sync_root_paths: &[PathBuf],
) -> Result<()> {
    Ok(())
}

/// Free bytes available to the user on the volume holding `dir` (None if unknown).
#[cfg(windows)]
pub fn free_disk_space(dir: &Path) -> Option<u64> {
    use windows::core::HSTRING;
    use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let mut free = 0u64;
    // SAFETY: valid path string and out-pointer for the duration of the call.
    unsafe { GetDiskFreeSpaceExW(&HSTRING::from(dir.as_os_str()), Some(&mut free), None, None) }.ok()?;
    Some(free)
}

#[cfg(not(windows))]
pub fn free_disk_space(_dir: &Path) -> Option<u64> {
    None
}

/// Sends a file to the Recycle Bin (it can be restored from there), without any dialog.
#[cfg(windows)]
pub fn move_to_recycle_bin(path: &Path) -> std::io::Result<()> {
    use windows::Win32::UI::Shell::{SHFileOperationW, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_SILENT, FO_DELETE, SHFILEOPSTRUCTW};
    // Double-NUL terminated list of one path.
    let mut from: Vec<u16> = path.as_os_str().encode_wide_lossy();
    from.extend([0, 0]);
    let mut op = SHFILEOPSTRUCTW {
        wFunc: FO_DELETE,
        pFrom: windows::core::PCWSTR(from.as_ptr()),
        fFlags: (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_NOERRORUI | FOF_SILENT).0 as u16,
        ..Default::default()
    };
    // SAFETY: `from` outlives the synchronous call.
    let res = unsafe { SHFileOperationW(&mut op) };
    if res != 0 || op.fAnyOperationsAborted.as_bool() {
        return Err(std::io::Error::other(format!("mise à la Corbeille impossible ({res}) : {}", path.display())));
    }
    Ok(())
}

#[cfg(not(windows))]
pub fn move_to_recycle_bin(path: &Path) -> std::io::Result<()> {
    std::fs::remove_file(path)
}

#[cfg(windows)]
trait EncodeWideLossy {
    fn encode_wide_lossy(&self) -> Vec<u16>;
}

#[cfg(windows)]
impl EncodeWideLossy for std::ffi::OsStr {
    fn encode_wide_lossy(&self) -> Vec<u16> {
        use std::os::windows::ffi::OsStrExt;
        self.encode_wide().collect()
    }
}

/// Opens a local file with its default application.
#[cfg(windows)]
pub fn open_path(path: &Path) -> Result<()> {
    use windows::core::{HSTRING, PCWSTR};
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    let target = HSTRING::from(path.as_os_str());
    // SAFETY: plain shell call with valid NUL-terminated strings.
    let h = unsafe { ShellExecuteW(None, &HSTRING::from("open"), &target, PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL) };
    if h.0 as isize <= 32 {
        return Err(CoreError::Vfs(format!("impossible d'ouvrir {} ({})", path.display(), h.0 as isize)));
    }
    Ok(())
}

/// Shows a file selected in a new Explorer window.
#[cfg(windows)]
pub fn reveal_in_explorer(path: &Path) -> Result<()> {
    std::process::Command::new("explorer.exe")
        .arg(format!("/select,{}", path.display()))
        .spawn()?;
    Ok(())
}

#[cfg(not(windows))]
pub fn open_path(_path: &Path) -> Result<()> {
    Ok(())
}

#[cfg(not(windows))]
pub fn reveal_in_explorer(_path: &Path) -> Result<()> {
    Ok(())
}

/// Identity under which notifications are shown (registered by the installer under
/// HKCU\\Software\\Classes\\AppUserModelId: name and logo shown on each notification).
pub const APP_USER_MODEL_ID: &str = "OpenCloudRS";

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// Toast XML of a notification opening `launch_uri` (`opencloud-rs:...`) when clicked.
pub fn toast_xml(title: &str, body: &str, launch_uri: &str) -> String {
    format!(
        r#"<toast launch="{}" activationType="protocol"><visual><binding template="ToastGeneric"><text>{}</text><text>{}</text></binding></visual></toast>"#,
        xml_escape(launch_uri),
        xml_escape(title),
        xml_escape(body)
    )
}

/// Shows a Windows notification. Loads WinRT: called from a short-lived process
/// (`opencloud-rs notify`), never from the long-running app, which stays light.
#[cfg(windows)]
pub fn show_toast(title: &str, body: &str, launch_uri: &str) -> Result<()> {
    use windows::core::HSTRING;
    use windows::Data::Xml::Dom::XmlDocument;
    use windows::UI::Notifications::{ToastNotification, ToastNotificationManager};
    let err = |e: windows::core::Error| CoreError::Vfs(format!("notification : {e}"));
    let doc = XmlDocument::new().map_err(err)?;
    doc.LoadXml(&HSTRING::from(toast_xml(title, body, launch_uri))).map_err(err)?;
    let toast = ToastNotification::CreateToastNotification(&doc).map_err(err)?;
    ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(APP_USER_MODEL_ID))
        .map_err(err)?
        .Show(&toast)
        .map_err(err)
}

#[cfg(not(windows))]
pub fn show_toast(_title: &str, _body: &str, _launch_uri: &str) -> Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn context_menu_is_limited_to_the_synced_folders() {
        assert_eq!(applies_to(&[]), None);
        let c = applies_to(&[PathBuf::from(r"C:\Users\u\OpenCloud\Personnel\"), PathBuf::from(r"D:\Projets")]).unwrap();
        assert_eq!(
            c,
            r#"System.ItemPathDisplay:="C:\Users\u\OpenCloud\Personnel" OR System.ItemPathDisplay:~<"C:\Users\u\OpenCloud\Personnel\" OR System.ItemPathDisplay:="D:\Projets" OR System.ItemPathDisplay:~<"D:\Projets\""#
        );
        let e = context_menu_entries(Path::new(r"C:\p\opencloud-rs.exe"), Path::new(r"C:\p\opencloud-rs-ui.exe"));
        assert!(e.iter().any(|e| e.command == r#""C:\p\opencloud-rs-ui.exe" --versions "%1""#));
        assert!(e.iter().any(|e| e.key.starts_with(r"Directory\Background") && e.command.ends_with(r#"--trash "%V""#)));
    }

    #[test]
    fn toast_xml_escapes_text() {
        let x = toast_xml("2 < 3 & \"ok\"", "a>b", "opencloud-rs:conflicts");
        assert!(x.contains("<text>2 &lt; 3 &amp; &quot;ok&quot;</text><text>a&gt;b</text>"));
        assert!(x.contains(r#"launch="opencloud-rs:conflicts" activationType="protocol""#));
    }

    #[test]
    fn formats_registry_commands() {
        let p = Path::new(r"C:\Program Files\OpenCloudRS\opencloud-rs-app.exe");
        assert_eq!(
            format_autostart_command(p),
            r#""C:\Program Files\OpenCloudRS\opencloud-rs-app.exe""#
        );
        let cli = Path::new(r"C:\Program Files\OpenCloudRS\opencloud-rs.exe");
        assert_eq!(
            format_context_menu_command(cli),
            r#""C:\Program Files\OpenCloudRS\opencloud-rs.exe" share "%1" --copy"#
        );
    }
}
