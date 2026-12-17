#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod conflicts;
mod kit;
mod theme;

use eframe::egui;

#[cfg(windows)]
struct SingleInstanceGuard(windows::Win32::Foundation::HANDLE);

#[cfg(windows)]
impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = windows::Win32::Foundation::CloseHandle(self.0);
        }
    }
}

#[cfg(windows)]
fn acquire_single_instance_or_focus() -> Option<SingleInstanceGuard> {
    use windows::core::{HSTRING, PCWSTR};
    use windows::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS};
    use windows::Win32::System::Threading::CreateMutexW;
    use windows::Win32::UI::WindowsAndMessaging::{
        FindWindowW, SetForegroundWindow, ShowWindow, SW_RESTORE,
    };

    let name = HSTRING::from("Local\\OpenCloudRS_UI_SingleInstance");
    // SAFETY: valid null-terminated UTF-16 mutex name.
    let handle = unsafe { CreateMutexW(None, false, &name) }.ok()?;
    let already = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
    if already {
        let title = HSTRING::from("OpenCloud RS");
        if let Ok(hwnd) = unsafe { FindWindowW(PCWSTR::null(), &title) } {
            if !hwnd.is_invalid() {
                unsafe {
                    let _ = ShowWindow(hwnd, SW_RESTORE);
                    let _ = SetForegroundWindow(hwnd);
                }
            }
        }
        unsafe {
            let _ = windows::Win32::Foundation::CloseHandle(handle);
        }
        return None;
    }
    Some(SingleInstanceGuard(handle))
}

fn main() -> eframe::Result<()> {
    #[cfg(windows)]
    let _guard = match acquire_single_instance_or_focus() {
        Some(g) => g,
        None => {
            // Already open: it takes the request (screen to show) from this file.
            let args: Vec<String> = std::env::args().skip(1).collect();
            if !args.is_empty() {
                let _ = std::fs::write(app::ui_request_path(), args.join("\n"));
            }
            return Ok(());
        }
    };

    let icon = build_window_icon();
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1040.0, 700.0])
            .with_min_inner_size([820.0, 560.0])
            .with_title("OpenCloud RS")
            .with_icon(icon),
        ..Default::default()
    };

    eframe::run_native(
        "OpenCloud RS",
        options,
        Box::new(|cc| Ok(Box::new(app::OpenCloudApp::new(cc)))),
    )
}

/// The app logo (assets/, built by scripts/make-icons.py).
fn build_window_icon() -> egui::IconData {
    egui::IconData {
        rgba: include_bytes!("../../../assets/window-64.rgba").to_vec(),
        width: 64,
        height: 64,
    }
}
