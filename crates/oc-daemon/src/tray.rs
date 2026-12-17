use std::sync::Arc;

use crate::runtime::DaemonRuntime;

/// Spawns a native system tray icon on a dedicated OS thread with instant wakeup,
/// dynamic state icons/tooltips, left-click GUI launch, and a full French context menu.
#[cfg(windows)]
pub fn spawn_tray_thread(runtime: Arc<DaemonRuntime>) {
    use std::sync::atomic::{AtomicU32, Ordering};
    use oc_core::engine::EngineState;
    use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
    use tray_icon::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
    use windows::Win32::Foundation::{LPARAM, WPARAM};
    use windows::Win32::System::Threading::GetCurrentThreadId;
    use windows::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, GetMessageW, PostQuitMessage, PostThreadMessageW, TranslateMessage,
        MSG, WM_APP,
    };

    const WM_WAKEUP: u32 = WM_APP + 1;
    const WM_SHUTDOWN: u32 = WM_APP + 2;

    let tray_tid = Arc::new(AtomicU32::new(0));
    let tray_tid_clone = tray_tid.clone();
    let rt_watch = runtime.clone();

    // Forward status updates & cancellation to wake the Win32 message loop immediately.
    tokio::spawn(async move {
        let mut rx = rt_watch.status_rx.clone();
        loop {
            tokio::select! {
                _ = rt_watch.app_cancel.cancelled() => {
                    let tid = tray_tid_clone.load(Ordering::Relaxed);
                    if tid != 0 {
                        unsafe { let _ = PostThreadMessageW(tid, WM_SHUTDOWN, WPARAM(0), LPARAM(0)); }
                    }
                    break;
                }
                res = rx.changed() => {
                    if res.is_err() { break; }
                    let tid = tray_tid_clone.load(Ordering::Relaxed);
                    if tid != 0 {
                        unsafe { let _ = PostThreadMessageW(tid, WM_WAKEUP, WPARAM(0), LPARAM(0)); }
                    }
                }
            }
        }
    });

    std::thread::Builder::new()
        .name("oc-tray".into())
        .spawn(move || {
            let tid = unsafe { GetCurrentThreadId() };
            tray_tid.store(tid, Ordering::Relaxed);

            let (tray_tx, tray_rx) = std::sync::mpsc::channel::<TrayIconEvent>();
            let (menu_tx, menu_rx) = std::sync::mpsc::channel::<MenuEvent>();

            // Forward events to our channels AND wake the Win32 loop immediately.
            TrayIconEvent::set_event_handler(Some(move |ev| {
                let _ = tray_tx.send(ev);
                unsafe { let _ = PostThreadMessageW(tid, WM_WAKEUP, WPARAM(0), LPARAM(0)); }
            }));
            MenuEvent::set_event_handler(Some(move |ev| {
                let _ = menu_tx.send(ev);
                unsafe { let _ = PostThreadMessageW(tid, WM_WAKEUP, WPARAM(0), LPARAM(0)); }
            }));

            let icon_idle = build_badge_icon([13, 110, 253]);    // OpenCloud Blue
            let icon_sync = build_badge_icon([6, 182, 212]);     // Cyan
            let icon_paused = build_badge_icon([245, 158, 11]);  // Amber
            let icon_error = build_badge_icon([239, 68, 68]);    // Red

            let menu = Menu::new();
            let item_open_ui = MenuItem::new("Ouvrir OpenCloud RS", true, None);
            let item_sync = MenuItem::new("Synchroniser maintenant", true, None);
            let item_pause = MenuItem::new("Mettre en pause", true, None);
            let item_folder = MenuItem::new("Ouvrir le dossier local", true, None);
            let item_web = MenuItem::new("Ouvrir OpenCloud Web", true, None);
            let item_quit = MenuItem::new("Quitter OpenCloud RS", true, None);

            let id_open_ui = item_open_ui.id().clone();
            let id_sync = item_sync.id().clone();
            let id_pause = item_pause.id().clone();
            let id_folder = item_folder.id().clone();
            let id_web = item_web.id().clone();
            let id_quit = item_quit.id().clone();

            let _ = menu.append(&item_open_ui);
            let _ = menu.append(&PredefinedMenuItem::separator());
            let _ = menu.append(&item_sync);
            let _ = menu.append(&item_pause);
            let _ = menu.append(&PredefinedMenuItem::separator());
            let _ = menu.append(&item_folder);
            let _ = menu.append(&item_web);
            let _ = menu.append(&PredefinedMenuItem::separator());
            let _ = menu.append(&item_quit);

            let tray = match TrayIconBuilder::new()
                .with_menu(Box::new(menu))
                .with_tooltip("OpenCloud RS — Démarrage...")
                .with_icon(icon_idle.clone())
                .build()
            {
                Ok(t) => t,
                Err(err) => {
                    tracing::warn!("failed to create tray icon: {err}");
                    return;
                }
            };

            let mut msg = MSG::default();
            let mut last_ui_spawn: Option<std::time::Instant> = None;
            let mut last_tray_state: Option<(bool, EngineState, bool)> = None;

            loop {
                while let Ok(ev) = tray_rx.try_recv() {
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = ev
                    {
                        let now = std::time::Instant::now();
                        let allow = last_ui_spawn
                            .is_none_or(|t| now.duration_since(t) >= std::time::Duration::from_millis(500));
                        if allow {
                            last_ui_spawn = Some(now);
                            crate::runtime::spawn_ui_window();
                        }
                    }
                }

                while let Ok(ev) = menu_rx.try_recv() {
                    if ev.id == id_open_ui {
                        crate::runtime::spawn_ui_window();
                    } else if ev.id == id_sync {
                        if let Some(eng) = runtime.engine.blocking_read().as_ref() {
                            eng.trigger_sync();
                        }
                    } else if ev.id == id_pause {
                        if let Some(eng) = runtime.engine.blocking_read().as_ref() {
                            let next = !eng.is_paused();
                            eng.set_paused(next);
                            item_pause.set_text(if next {
                                "Reprendre la synchronisation"
                            } else {
                                "Mettre en pause"
                            });
                        }
                    } else if ev.id == id_folder {
                        let cfg = runtime.config.blocking_read();
                        if let Some(sp) = cfg.spaces.first() {
                            let _ = std::process::Command::new("explorer")
                                .arg(&sp.local_path)
                                .spawn();
                        }
                    } else if ev.id == id_web {
                        let cfg = runtime.config.blocking_read();
                        if let Some(acc) = &cfg.account {
                            let _ = std::process::Command::new("cmd")
                                .args(["/C", "start", "", &acc.server_url])
                                .spawn();
                        }
                    } else if ev.id == id_quit {
                        runtime.app_cancel.cancel();
                        unsafe { PostQuitMessage(0) };
                        return;
                    }
                }

                // Refresh tooltip & icon ONLY when state actually changes (avoids GDI handle churn).
                let snap = runtime.status_rx.borrow().clone();
                let has_account = runtime.config.blocking_read().account.is_some();
                let cur_state = (has_account, snap.state, snap.sse_connected);
                if last_tray_state != Some(cur_state) {
                    last_tray_state = Some(cur_state);
                    let (icon, tip) = if !has_account {
                        (&icon_error, "OpenCloud RS — Non connecté")
                    } else {
                        match snap.state {
                            EngineState::Syncing => (&icon_sync, "OpenCloud RS — Synchronisation en cours..."),
                            EngineState::Paused => (&icon_paused, "OpenCloud RS — En pause"),
                            EngineState::Error => (&icon_error, "OpenCloud RS — Erreur de synchronisation"),
                            EngineState::Idle => {
                                if snap.sse_connected {
                                    (&icon_idle, "OpenCloud RS — Synchronisé (SSE temps réel actif)")
                                } else {
                                    (&icon_idle, "OpenCloud RS — Synchronisé")
                                }
                            }
                        }
                    };
                    let _ = tray.set_icon(Some(icon.clone()));
                    let _ = tray.set_tooltip(Some(tip));
                }

                let ret = unsafe { GetMessageW(&mut msg, None, 0, 0) };
                if ret.0 <= 0 || msg.message == WM_SHUTDOWN {
                    break;
                }
                if msg.message != WM_WAKEUP {
                    unsafe {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }
            }
        })
        .ok();
}

#[cfg(windows)]
fn build_badge_icon(rgb: [u8; 3]) -> tray_icon::Icon {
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
                if (dist - 3.6).abs() <= 1.0 {
                    rgba[idx] = 255;
                    rgba[idx + 1] = 255;
                    rgba[idx + 2] = 255;
                    rgba[idx + 3] = 255;
                } else {
                    rgba[idx] = rgb[0];
                    rgba[idx + 1] = rgb[1];
                    rgba[idx + 2] = rgb[2];
                    rgba[idx + 3] = 255;
                }
            }
        }
    }
    tray_icon::Icon::from_rgba(rgba, W, H).expect("valid 16x16 icon")
}

#[cfg(not(windows))]
pub fn spawn_tray_thread(_runtime: Arc<DaemonRuntime>) {}
