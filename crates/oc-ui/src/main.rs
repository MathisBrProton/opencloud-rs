#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod theme;

use eframe::egui;

fn main() -> eframe::Result<()> {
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
