use std::path::Path;

use crate::{CoreError, Result};

pub fn format_autostart_command(app_exe: &Path) -> String {
    format!("\"{}\"", app_exe.display())
}

pub fn format_context_menu_command(cli_exe: &Path) -> String {
    format!("\"{}\" share \"%1\" --copy", cli_exe.display())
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
        RegCloseKey, RegCreateKeyExW, RegDeleteTreeW, RegDeleteValueW, RegOpenKeyExW,
        RegQueryValueExW, RegSetValueExW, HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_WRITE,
        REG_OPTION_NON_VOLATILE, REG_SZ,
    };

    const RUN_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
    const RUN_VALUE: &str = "OpenCloudRS";
    const CTX_KEY: &str = "Software\\Classes\\*\\shell\\OpenCloudRSShare";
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

    pub fn set_context_menu(enabled: bool, cli_exe: &Path) -> Result<()> {
        if !enabled {
            let subkey = HSTRING::from(CTX_KEY);
            let res = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, &subkey) };
            if res.0 == 2 {
                return Ok(());
            }
            return res
                .ok()
                .map_err(|e| CoreError::Io(std::io::Error::other(e.to_string())));
        }

        set_hkcu_default_sz(CTX_KEY, "Copier le lien OpenCloud RS")?;
        let icon_val = format!("\"{}\",0", cli_exe.display());
        set_hkcu_named_sz(CTX_KEY, "Icon", &icon_val)?;
        let cmd = format_context_menu_command(cli_exe);
        set_hkcu_default_sz(CTX_CMD_KEY, &cmd)?;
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

    pub fn copy_to_clipboard(text: &str) -> Result<()> {
        let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
        let byte_len = wide.len() * 2;
        unsafe {
            OpenClipboard(None).map_err(|e| CoreError::Io(std::io::Error::other(e.to_string())))?;
            let _ = EmptyClipboard();
            let hmem = GlobalAlloc(GMEM_MOVEABLE, byte_len)
                .map_err(|e| CoreError::Io(std::io::Error::other(e.to_string())))?;
            let ptr = GlobalLock(hmem);
            if ptr.is_null() {
                let _ = CloseClipboard();
                return Err(CoreError::Io(std::io::Error::other("GlobalLock failed")));
            }
            std::ptr::copy_nonoverlapping(wide.as_ptr() as *const u8, ptr as *mut u8, byte_len);
            let _ = GlobalUnlock(hmem);
            let res = SetClipboardData(CF_UNICODETEXT_ID, HANDLE(hmem.0));
            let _ = CloseClipboard();
            res.map_err(|e| CoreError::Io(std::io::Error::other(e.to_string())))?;
        }
        Ok(())
    }
}

#[cfg(windows)]
pub use win::{
    copy_to_clipboard, is_autostart_enabled, is_context_menu_installed, set_autostart,
    set_context_menu,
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
pub fn set_context_menu(_enabled: bool, _cli_exe: &Path) -> Result<()> {
    Ok(())
}

#[cfg(not(windows))]
pub fn copy_to_clipboard(_text: &str) -> Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
