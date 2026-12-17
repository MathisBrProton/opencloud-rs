#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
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
        None => return Ok(()),
    };

    let icon = build_window_icon();
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([920.0, 620.0])
            .with_min_inner_size([760.0, 500.0])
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

fn build_window_icon() -> egui::IconData {
    const W: u32 = 32;
    const H: u32 = 32;
    let mut rgba = vec![0u8; (W * H * 4) as usize];
    for y in 0..H {
        for x in 0..W {
            let idx = ((y * W + x) * 4) as usize;
            let dx = x as f32 - 15.5;
            let dy = y as f32 - 15.5;
            let dist = (dx * dx + dy * dy).sqrt();
            if dist <= 13.8 {
                if (dist - 7.2).abs() <= 1.8 {
                    rgba[idx] = 255;
                    rgba[idx + 1] = 255;
                    rgba[idx + 2] = 255;
                    rgba[idx + 3] = 255;
                } else {
                    rgba[idx] = 13;
                    rgba[idx + 1] = 110;
                    rgba[idx + 2] = 253;
                    rgba[idx + 3] = 255;
                }
            }
        }
    }
    egui::IconData {
        rgba,
        width: W,
        height: H,
    }
}
