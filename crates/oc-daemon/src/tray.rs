use std::path::PathBuf;
use std::sync::Arc;

use oc_core::engine::SyncEngine;

/// Spawns a lightweight native system tray icon on a dedicated OS thread (Windows only).
#[cfg(windows)]
pub fn spawn_tray_thread(
    engine: Arc<SyncEngine>,
    default_folder: Option<PathBuf>,
    on_quit: impl FnOnce() + Send + 'static,
) {
    use tray_icon::menu::{Menu, MenuEvent, MenuItem};
    use tray_icon::TrayIconBuilder;
    use windows::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, GetMessageW, PostQuitMessage, TranslateMessage, MSG,
    };

    std::thread::Builder::new()
        .name("oc-tray".into())
        .spawn(move || {
            let icon = build_cloud_icon();
            let menu = Menu::new();
            let item_sync = MenuItem::new("Sync Now", true, None);
            let item_open = MenuItem::new("Open Sync Folder", default_folder.is_some(), None);
            let item_quit = MenuItem::new("Quit opencloud-rs", true, None);

            let id_sync = item_sync.id().clone();
            let id_open = item_open.id().clone();
            let id_quit = item_quit.id().clone();

            let _ = menu.append(&item_sync);
            let _ = menu.append(&item_open);
            let _ = menu.append(&item_quit);

            let _tray = match TrayIconBuilder::new()
                .with_menu(Box::new(menu))
                .with_tooltip("opencloud-rs — Real-time sync")
                .with_icon(icon)
                .build()
            {
                Ok(t) => t,
                Err(err) => {
                    tracing::warn!("failed to create tray icon: {err}");
                    return;
                }
            };

            let mut on_quit = Some(on_quit);
            let menu_rx = MenuEvent::receiver();

            // Win32 message pump on dedicated thread (never blocks Tokio workers).
            let mut msg = MSG::default();
            loop {
                while let Ok(ev) = menu_rx.try_recv() {
                    if ev.id == id_sync {
                        engine.trigger_sync();
                    } else if ev.id == id_open {
                        if let Some(dir) = &default_folder {
                            let _ = std::process::Command::new("explorer").arg(dir).spawn();
                        }
                    } else if ev.id == id_quit {
                        if let Some(cb) = on_quit.take() {
                            cb();
                        }
                        unsafe { PostQuitMessage(0) };
                        return;
                    }
                }

                // SAFETY: standard Win32 message loop for the current thread.
                let ret = unsafe { GetMessageW(&mut msg, None, 0, 0) };
                if ret.0 <= 0 {
                    break;
                }
                unsafe {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
        })
        .ok();
}

#[cfg(windows)]
fn build_cloud_icon() -> tray_icon::Icon {
    // 16x16 crisp rounded cloud-blue RGBA badge (1 KB, zero external assets).
    const W: u32 = 16;
    const H: u32 = 16;
    let mut rgba = vec![0u8; (W * H * 4) as usize];
    for y in 0..H {
        for x in 0..W {
            let idx = ((y * W + x) * 4) as usize;
            let dx = x as f32 - 7.5;
            let dy = y as f32 - 7.5;
            let dist = (dx * dx + dy * dy).sqrt();
            if dist <= 6.8 {
                // OpenCloud blue (#0D6EFD) with white inner ring
                if (dist - 3.6).abs() <= 1.0 {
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
    tray_icon::Icon::from_rgba(rgba, W, H).expect("valid 16x16 icon")
}

#[cfg(not(windows))]
pub fn spawn_tray_thread(
    _engine: Arc<SyncEngine>,
    _default_folder: Option<PathBuf>,
    _on_quit: impl FnOnce() + Send + 'static,
) {
}
