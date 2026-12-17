//! Look of the window, after Windows 11 (Fluent): Segoe UI and Segoe Fluent Icons, the
//! light or dark mode and the accent color the user chose in Windows, 4 px controls and
//! 8 px dialogs.

use std::sync::{Arc, RwLock};

use eframe::egui::{self, Color32, CornerRadius, FontData, FontFamily, FontId, Shadow, Stroke, TextStyle};

/// Colors of one mode (light or dark).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Theme {
    pub dark: bool,
    /// Navigation pane and title bar.
    pub base: Color32,
    /// Page behind the content.
    pub layer: Color32,
    /// Raised surfaces: dialogs, menus, fields.
    pub card: Color32,
    pub stroke: Color32,
    pub divider: Color32,
    pub text: Color32,
    pub text2: Color32,
    pub text3: Color32,
    pub hover: Color32,
    pub selected: Color32,
    pub control: Color32,
    pub control_hover: Color32,
    pub accent: Color32,
    pub accent_hover: Color32,
    pub on_accent: Color32,
    pub success: Color32,
    pub caution: Color32,
    pub critical: Color32,
    pub caution_bg: Color32,
    pub critical_bg: Color32,
    pub success_bg: Color32,
}

const DARK: Theme = Theme {
    dark: true,
    base: Color32::from_rgb(0x20, 0x20, 0x20),
    layer: Color32::from_rgb(0x27, 0x27, 0x27),
    card: Color32::from_rgb(0x2D, 0x2D, 0x2D),
    stroke: Color32::from_rgb(0x3A, 0x3A, 0x3A),
    divider: Color32::from_rgb(0x33, 0x33, 0x33),
    text: Color32::from_rgb(0xFF, 0xFF, 0xFF),
    text2: Color32::from_rgb(0xC5, 0xC5, 0xC5),
    text3: Color32::from_rgb(0x9A, 0x9A, 0x9A),
    hover: Color32::from_rgba_premultiplied(0x0F, 0x0F, 0x0F, 0x0F),
    selected: Color32::from_rgba_premultiplied(0x15, 0x15, 0x15, 0x15),
    control: Color32::from_rgb(0x2F, 0x2F, 0x2F),
    control_hover: Color32::from_rgb(0x35, 0x35, 0x35),
    accent: Color32::from_rgb(0x60, 0xCD, 0xFF),
    accent_hover: Color32::from_rgb(0x5A, 0xBC, 0xE9),
    on_accent: Color32::BLACK,
    success: Color32::from_rgb(0x6C, 0xCB, 0x5F),
    caution: Color32::from_rgb(0xFC, 0xE1, 0x00),
    critical: Color32::from_rgb(0xFF, 0x99, 0xA4),
    caution_bg: Color32::from_rgb(0x43, 0x35, 0x19),
    critical_bg: Color32::from_rgb(0x44, 0x27, 0x26),
    success_bg: Color32::from_rgb(0x39, 0x3D, 0x1B),
};

const LIGHT: Theme = Theme {
    dark: false,
    base: Color32::from_rgb(0xF3, 0xF3, 0xF3),
    layer: Color32::from_rgb(0xF9, 0xF9, 0xF9),
    card: Color32::from_rgb(0xFF, 0xFF, 0xFF),
    stroke: Color32::from_rgb(0xE0, 0xE0, 0xE0),
    divider: Color32::from_rgb(0xEA, 0xEA, 0xEA),
    text: Color32::from_rgb(0x1A, 0x1A, 0x1A),
    text2: Color32::from_rgb(0x5D, 0x5D, 0x5D),
    text3: Color32::from_rgb(0x8A, 0x8A, 0x8A),
    hover: Color32::from_rgba_premultiplied(0, 0, 0, 0x09),
    selected: Color32::from_rgba_premultiplied(0, 0, 0, 0x0F),
    control: Color32::from_rgb(0xFF, 0xFF, 0xFF),
    control_hover: Color32::from_rgb(0xF6, 0xF6, 0xF6),
    accent: Color32::from_rgb(0x00, 0x5F, 0xB8),
    accent_hover: Color32::from_rgb(0x19, 0x6E, 0xBF),
    on_accent: Color32::WHITE,
    success: Color32::from_rgb(0x0F, 0x7B, 0x0F),
    caution: Color32::from_rgb(0x9D, 0x5D, 0x00),
    critical: Color32::from_rgb(0xC4, 0x2B, 0x1C),
    caution_bg: Color32::from_rgb(0xFF, 0xF4, 0xCE),
    critical_bg: Color32::from_rgb(0xFD, 0xE7, 0xE9),
    success_bg: Color32::from_rgb(0xDF, 0xF6, 0xDD),
};

static CURRENT: RwLock<Theme> = RwLock::new(DARK);

/// The colors in use.
pub fn t() -> Theme {
    *CURRENT.read().unwrap()
}

/// Text sizes of Windows 11.
pub const CAPTION: f32 = 12.0;
pub const BODY: f32 = 14.0;
pub const SUBTITLE: f32 = 20.0;
pub const TITLE: f32 = 28.0;

pub fn semibold() -> FontFamily {
    FontFamily::Name("semibold".into())
}

pub fn icons() -> FontFamily {
    FontFamily::Name("icons".into())
}

/// Windows' own fonts, if present (otherwise egui's, still readable).
pub fn install_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    let dir = std::env::var_os("WINDIR").map(std::path::PathBuf::from).unwrap_or_else(|| "C:\\Windows".into()).join("Fonts");
    let load = |file: &str| std::fs::read(dir.join(file)).ok().map(|b| Arc::new(FontData::from_owned(b)));
    let fallback = fonts.families.get(&FontFamily::Proportional).cloned().unwrap_or_default();
    if let Some(regular) = load("segoeui.ttf") {
        fonts.font_data.insert("segoe".into(), regular);
        fonts.families.entry(FontFamily::Proportional).or_default().insert(0, "segoe".into());
    }
    let mut sb = Vec::new();
    if let Some(bold) = load("seguisb.ttf") {
        fonts.font_data.insert("segoe-semibold".into(), bold);
        sb.push("segoe-semibold".to_string());
    }
    sb.extend(fonts.families.get(&FontFamily::Proportional).cloned().unwrap_or(fallback));
    fonts.families.insert(semibold(), sb);
    let mut ic = Vec::new();
    if let Some(glyphs) = load("SegoeIcons.ttf").or_else(|| load("segmdl2.ttf")) {
        fonts.font_data.insert("fluent-icons".into(), glyphs);
        ic.push("fluent-icons".to_string());
    }
    ic.extend(fonts.families.get(&FontFamily::Proportional).cloned().unwrap_or_default());
    // Glyphs may also sit inside ordinary text ("+  Ajouter"): the icon font closes both lists.
    if ic.first().is_some_and(|f| f == "fluent-icons") {
        for fam in [FontFamily::Proportional, semibold()] {
            fonts.families.entry(fam).or_default().push("fluent-icons".into());
        }
    }
    fonts.families.insert(icons(), ic);
    ctx.set_fonts(fonts);
}

/// Reads the Windows mode and accent, and applies them if they changed. Cheap: called again
/// now and then so that the window follows a change made in the Windows settings.
pub fn refresh(ctx: &egui::Context) {
    let mut th = if system_dark() { DARK } else { LIGHT };
    if let Some((light2, dark1)) = system_accent() {
        if th.dark {
            th.accent = light2;
            th.accent_hover = light2.gamma_multiply(0.9);
        } else {
            th.accent = dark1;
            th.accent_hover = dark1.gamma_multiply(1.15);
        }
    }
    if *CURRENT.read().unwrap() == th && ctx.style().visuals.dark_mode == th.dark && ctx.style().spacing.item_spacing.y == 8.0 {
        return;
    }
    *CURRENT.write().unwrap() = th;
    apply(ctx, &th);
    title_bar(th);
}

fn apply(ctx: &egui::Context, th: &Theme) {
    let mut v = if th.dark { egui::Visuals::dark() } else { egui::Visuals::light() };
    v.panel_fill = th.layer;
    v.window_fill = th.card;
    v.window_stroke = Stroke::new(1.0_f32, th.stroke);
    v.window_corner_radius = CornerRadius::same(8);
    v.menu_corner_radius = CornerRadius::same(8);
    v.window_shadow = Shadow { offset: [0, 8], blur: 24, spread: 0, color: Color32::from_black_alpha(if th.dark { 110 } else { 40 }) };
    v.popup_shadow = Shadow { offset: [0, 4], blur: 12, spread: 0, color: Color32::from_black_alpha(if th.dark { 90 } else { 30 }) };
    v.extreme_bg_color = if th.dark { Color32::from_rgb(0x1E, 0x1E, 0x1E) } else { Color32::WHITE };
    v.faint_bg_color = th.hover;
    v.hyperlink_color = th.accent;
    v.selection.bg_fill = th.accent.gamma_multiply(0.45);
    v.selection.stroke = Stroke::new(1.0_f32, th.accent);
    v.warn_fg_color = th.caution;
    v.error_fg_color = th.critical;
    v.collapsing_header_frame = false;
    v.indent_has_left_vline = false;
    v.slider_trailing_fill = true;
    v.interact_cursor = Some(egui::CursorIcon::PointingHand);
    let radius = CornerRadius::same(4);
    let w = &mut v.widgets;
    w.noninteractive.bg_fill = th.layer;
    w.noninteractive.weak_bg_fill = th.layer;
    w.noninteractive.bg_stroke = Stroke::new(1.0_f32, th.divider);
    // Text of labels; hints in fields are drawn dimmer from it.
    w.noninteractive.fg_stroke = Stroke::new(1.0_f32, th.text);
    w.noninteractive.corner_radius = radius;
    for (s, fill) in [(&mut w.inactive, th.control), (&mut w.hovered, th.control_hover), (&mut w.active, th.control_hover), (&mut w.open, th.control_hover)] {
        s.bg_fill = fill;
        s.weak_bg_fill = fill;
        s.bg_stroke = Stroke::new(1.0_f32, th.stroke);
        s.fg_stroke = Stroke::new(1.0_f32, th.text);
        s.corner_radius = radius;
        s.expansion = 0.0;
    }
    w.hovered.bg_stroke = Stroke::new(1.0_f32, th.stroke.gamma_multiply(1.3));
    w.active.bg_fill = th.control;
    ctx.set_visuals(v);

    let mut style = (*ctx.style()).clone();
    style.text_styles = [
        (TextStyle::Small, FontId::proportional(CAPTION)),
        (TextStyle::Body, FontId::proportional(BODY)),
        (TextStyle::Button, FontId::proportional(BODY)),
        (TextStyle::Heading, FontId::new(SUBTITLE, semibold())),
        (TextStyle::Monospace, FontId::monospace(13.0)),
    ]
    .into();
    style.spacing.item_spacing = egui::vec2(8.0, 8.0);
    style.spacing.button_padding = egui::vec2(12.0, 6.0);
    style.spacing.interact_size = egui::vec2(32.0, 32.0);
    style.spacing.combo_height = 280.0;
    style.spacing.text_edit_width = 260.0;
    style.spacing.icon_width = 18.0;
    style.spacing.icon_width_inner = 10.0;
    style.spacing.icon_spacing = 8.0;
    style.spacing.menu_margin = egui::Margin::same(4);
    style.spacing.window_margin = egui::Margin::same(24);
    style.spacing.scroll.bar_width = 6.0;
    style.spacing.scroll.floating = true;
    ctx.set_style(style);
}

/// Title bar of the window in the same color as the navigation pane, like Windows' own apps.
pub fn title_bar(th: Theme) {
    #[cfg(windows)]
    {
        use windows::core::{HSTRING, PCWSTR};
        use windows::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_CAPTION_COLOR, DWMWA_USE_IMMERSIVE_DARK_MODE};
        use windows::Win32::UI::WindowsAndMessaging::FindWindowW;
        let Ok(hwnd) = (unsafe { FindWindowW(PCWSTR::null(), &HSTRING::from("OpenCloud RS")) }) else { return };
        if hwnd.is_invalid() {
            return;
        }
        let dark: i32 = th.dark.into();
        // COLORREF: 0x00BBGGRR.
        let caption: u32 = u32::from(th.base.r()) | (u32::from(th.base.g()) << 8) | (u32::from(th.base.b()) << 16);
        // SAFETY: valid window handle and attribute sizes.
        unsafe {
            let _ = DwmSetWindowAttribute(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, &dark as *const i32 as _, 4);
            let _ = DwmSetWindowAttribute(hwnd, DWMWA_CAPTION_COLOR, &caption as *const u32 as _, 4);
        }
    }
    #[cfg(not(windows))]
    let _ = th;
}

#[cfg(windows)]
fn reg_value(key: &str, name: &str) -> Option<Vec<u8>> {
    use windows::core::HSTRING;
    use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_ANY};
    let mut size = 64u32;
    let mut buf = vec![0u8; 64];
    // SAFETY: the buffer is `size` bytes long.
    let res = unsafe {
        RegGetValueW(HKEY_CURRENT_USER, &HSTRING::from(key), &HSTRING::from(name), RRF_RT_ANY, None, Some(buf.as_mut_ptr() as _), Some(&mut size))
    };
    res.is_ok().then(|| {
        buf.truncate(size as usize);
        buf
    })
}

fn system_dark() -> bool {
    #[cfg(windows)]
    {
        reg_value(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize", "AppsUseLightTheme")
            .and_then(|b| b.first().copied())
            .is_none_or(|v| v == 0)
    }
    #[cfg(not(windows))]
    true
}

/// The accent shades Windows uses for controls: (for dark mode, for light mode).
fn system_accent() -> Option<(Color32, Color32)> {
    #[cfg(windows)]
    {
        let p = reg_value(r"Software\Microsoft\Windows\CurrentVersion\Explorer\Accent", "AccentPalette")?;
        if p.len() < 20 {
            return None;
        }
        let c = |i: usize| Color32::from_rgb(p[i * 4], p[i * 4 + 1], p[i * 4 + 2]);
        Some((c(1), c(4)))
    }
    #[cfg(not(windows))]
    None
}
