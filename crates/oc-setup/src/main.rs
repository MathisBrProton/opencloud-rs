//! OpenCloudRS-Setup.exe: the one file people download. It carries the app, unpacks it in a
//! temporary folder and runs its installer script (the one also used for updates), then opens
//! the app.
//!
//! `/S` (or `--silent`): no question and no message, for scripted installs.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::io::Read;
use std::path::{Path, PathBuf};

const PAYLOAD: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/payload.bin"));
const VERSION: &str = env!("CARGO_PKG_VERSION");
const TITLE: &str = "OpenCloud RS";

/// The packed files (see build.rs): name and content.
fn unpack(payload: &[u8]) -> Result<Vec<(String, Vec<u8>)>, String> {
    if payload.is_empty() {
        return Err("Ce programme d'installation a été construit sans l'application.".into());
    }
    let mut data = Vec::new();
    flate2::read::DeflateDecoder::new(payload).read_to_end(&mut data).map_err(|e| format!("Programme d'installation abîmé : {e}"))?;
    let bad = || "Programme d'installation abîmé : contenu illisible.".to_string();
    let mut rest = data.strip_prefix(b"OCRS1").ok_or_else(bad)?;
    fn take<'a>(rest: &mut &'a [u8], n: usize) -> Option<&'a [u8]> {
        if rest.len() < n {
            return None;
        }
        let (a, b) = rest.split_at(n);
        *rest = b;
        Some(a)
    }
    let mut files = Vec::new();
    // Every file is complete: a cut anywhere, even inside a length, is refused.
    while !rest.is_empty() {
        let len = u32::from_le_bytes(take(&mut rest, 4).ok_or_else(bad)?.try_into().unwrap()) as usize;
        let name = String::from_utf8(take(&mut rest, len).ok_or_else(bad)?.to_vec()).map_err(|_| bad())?;
        // Flat list of plain names only: nothing may be written outside the folder.
        if name.is_empty() || name.contains(['/', '\\', ':']) || name.starts_with('.') {
            return Err(bad());
        }
        let size = u64::from_le_bytes(take(&mut rest, 8).ok_or_else(bad)?.try_into().unwrap()) as usize;
        files.push((name, take(&mut rest, size).ok_or_else(bad)?.to_vec()));
    }
    if files.is_empty() {
        return Err(bad());
    }
    Ok(files)
}

/// Version already installed for this user, if any.
fn installed_version() -> Option<String> {
    #[cfg(windows)]
    {
        use windows::core::HSTRING;
        use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_SZ};
        let mut buf = [0u16; 128];
        let mut len = std::mem::size_of_val(&buf) as u32;
        // SAFETY: the buffer is `len` bytes long.
        let res = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                &HSTRING::from(r"Software\Microsoft\Windows\CurrentVersion\Uninstall\OpenCloudRS"),
                &HSTRING::from("DisplayVersion"),
                RRF_RT_REG_SZ,
                None,
                Some(buf.as_mut_ptr() as _),
                Some(&mut len),
            )
        };
        if res.is_err() {
            return None;
        }
        let chars = (len as usize / 2).saturating_sub(1).min(buf.len());
        Some(String::from_utf16_lossy(&buf[..chars]))
    }
    #[cfg(not(windows))]
    None
}

/// Modern dialogs (the manifest in resource 2) and sharp text on high-resolution screens.
fn modern_dialogs() {
    #[cfg(windows)]
    {
        use windows::core::PCWSTR;
        use windows::Win32::System::ApplicationInstallationAndServicing::{ActivateActCtx, CreateActCtxW, ACTCTXW};
        use windows::Win32::System::LibraryLoader::GetModuleHandleW;
        use windows::Win32::UI::HiDpi::{SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2};
        // SAFETY: plain calls; the context stays active for the life of the process.
        unsafe {
            let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let Ok(module) = GetModuleHandleW(None) else { return };
            let ctx = ACTCTXW {
                cbSize: std::mem::size_of::<ACTCTXW>() as u32,
                // ACTCTX_FLAG_HMODULE_VALID | ACTCTX_FLAG_RESOURCE_NAME_VALID
                dwFlags: 0x80 | 0x08,
                hModule: module,
                lpResourceName: PCWSTR(std::ptr::without_provenance(2)), // MAKEINTRESOURCE(2)
                ..Default::default()
            };
            if let Ok(handle) = CreateActCtxW(&ctx) {
                let mut cookie = 0;
                let _ = ActivateActCtx(handle, &mut cookie);
            }
        }
    }
}

fn ask(text: &str) -> bool {
    #[cfg(windows)]
    {
        use windows::core::HSTRING;
        use windows::Win32::UI::WindowsAndMessaging::{MessageBoxW, IDOK, MB_ICONQUESTION, MB_OKCANCEL, MB_SETFOREGROUND};
        // SAFETY: plain strings, no owner window.
        unsafe { MessageBoxW(None, &HSTRING::from(text), &HSTRING::from(TITLE), MB_OKCANCEL | MB_ICONQUESTION | MB_SETFOREGROUND) == IDOK }
    }
    #[cfg(not(windows))]
    {
        let _ = text;
        true
    }
}

fn tell_error(text: &str) {
    #[cfg(windows)]
    {
        use windows::core::HSTRING;
        use windows::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK, MB_SETFOREGROUND};
        // SAFETY: plain strings, no owner window.
        unsafe {
            MessageBoxW(None, &HSTRING::from(text), &HSTRING::from(TITLE), MB_OK | MB_ICONERROR | MB_SETFOREGROUND);
        }
    }
    #[cfg(not(windows))]
    eprintln!("{text}");
}

fn hidden(cmd: &mut std::process::Command) -> &mut std::process::Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    cmd
}

fn powershell() -> PathBuf {
    std::env::var_os("SystemRoot")
        .map(|r| PathBuf::from(r).join(r"System32\WindowsPowerShell\v1.0\powershell.exe"))
        .unwrap_or_else(|| PathBuf::from("powershell.exe"))
}

/// Unpacks and installs; the script's output is kept in `log` for a failure report.
fn install(dir: &Path, update: bool, log: &Path) -> Result<(), String> {
    let files = unpack(PAYLOAD)?;
    let _ = std::fs::remove_dir_all(dir);
    std::fs::create_dir_all(dir).map_err(|e| format!("Impossible de créer {} : {e}", dir.display()))?;
    for (name, data) in &files {
        std::fs::write(dir.join(name), data).map_err(|e| format!("Impossible d'écrire {name} : {e}"))?;
    }
    let script = dir.join("install-windows.ps1");
    if !script.exists() {
        return Err("Programme d'installation incomplet (script absent).".into());
    }
    let mut cmd = std::process::Command::new(powershell());
    cmd.args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-File"]).arg(&script).arg("-SourceDir").arg(dir).arg("-Launch");
    if update {
        cmd.arg("-Update");
    }
    let out = hidden(&mut cmd).output().map_err(|e| format!("PowerShell n'a pas pu être lancé : {e}"))?;
    let text = format!("{}\n{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    let _ = std::fs::write(log, &text);
    if !out.status.success() {
        let tail: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
        let tail = tail[tail.len().saturating_sub(6)..].join("\n");
        return Err(format!("L'installation a échoué.\n\n{tail}\n\nJournal complet : {}", log.display()));
    }
    Ok(())
}

fn main() {
    let silent = std::env::args().skip(1).any(|a| a.eq_ignore_ascii_case("/S") || a == "--silent");
    let previous = installed_version();
    if !silent {
        modern_dialogs();
        let question = match previous.as_deref() {
            Some(v) if v == VERSION => format!("OpenCloud RS {VERSION} est déjà installé.\n\nLe réinstaller ? Vos réglages et vos fichiers synchronisés sont conservés."),
            Some(v) => format!("Mettre à jour OpenCloud RS {v} vers la version {VERSION} ?\n\nVos réglages et vos fichiers synchronisés sont conservés."),
            None => format!(
                "Installer OpenCloud RS {VERSION} ?\n\nL'application s'installe pour votre compte Windows, sans droits administrateur, puis s'ouvre pour que vous vous connectiez à votre serveur OpenCloud."
            ),
        };
        if !ask(&question) {
            return;
        }
    }
    let temp = std::env::temp_dir();
    let dir = temp.join(format!("opencloud-rs-setup-{}", std::process::id()));
    let log = temp.join("opencloud-rs-setup.log");
    let res = install(&dir, previous.is_some(), &log);
    let _ = std::fs::remove_dir_all(&dir);
    match res {
        Ok(()) => {
            if !silent {
                // Shows the window: sign-in for a new install, the app otherwise.
                if let Some(ui) = std::env::var_os("LOCALAPPDATA").map(|d| PathBuf::from(d).join(r"Programs\OpenCloudRS\opencloud-rs-ui.exe")) {
                    let _ = std::process::Command::new(ui).spawn();
                }
            }
        }
        Err(e) => {
            if !silent {
                tell_error(&e);
            }
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn packed(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut z = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::fast());
        z.write_all(b"OCRS1").unwrap();
        for (n, d) in entries {
            z.write_all(&(n.len() as u32).to_le_bytes()).unwrap();
            z.write_all(n.as_bytes()).unwrap();
            z.write_all(&(d.len() as u64).to_le_bytes()).unwrap();
            z.write_all(d).unwrap();
        }
        z.finish().unwrap()
    }

    #[test]
    fn packed_files_come_back_and_bad_names_are_refused() {
        let files = unpack(&packed(&[("a.exe", b"MZ123"), ("install-windows.ps1", b"")])).unwrap();
        assert_eq!(files, vec![("a.exe".to_string(), b"MZ123".to_vec()), ("install-windows.ps1".to_string(), Vec::new())]);
        assert!(unpack(&packed(&[("..\\evil.exe", b"x")])).is_err());
        assert!(unpack(&packed(&[("sub/a.exe", b"x")])).is_err());
        assert!(unpack(&[]).is_err());
        // A file cut short, before compression: refused, not half-installed.
        let mut raw = Vec::new();
        flate2::read::DeflateDecoder::new(&packed(&[("a.exe", b"MZ123")])[..]).read_to_end(&mut raw).unwrap();
        raw.truncate(raw.len() - 2);
        let mut z = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::fast());
        z.write_all(&raw).unwrap();
        assert!(unpack(&z.finish().unwrap()).is_err());
    }
}
