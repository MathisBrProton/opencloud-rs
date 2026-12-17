//! Building blocks shared by the screens: navigation items, list rows, buttons, switches,
//! file icons. Colors and sizes come from `theme`.

use std::path::Path;

use eframe::egui::{self, Align, Color32, CornerRadius, FontId, Layout, Margin, Response, RichText, Sense, Shape, Stroke, Ui, UiBuilder};

use crate::theme::{icons, semibold, t, BODY, CAPTION, SUBTITLE, TITLE};

/// Segoe Fluent Icons glyphs.
pub mod ic {
    pub const HOME: char = '\u{E80F}';
    pub const LINK: char = '\u{E71B}';
    pub const HISTORY: char = '\u{E81C}';
    pub const FOLDER: char = '\u{E8B7}';
    pub const SETTINGS: char = '\u{E713}';
    pub const SYNC: char = '\u{E895}';
    pub const DONE: char = '\u{E930}';
    pub const PAUSE: char = '\u{E769}';
    pub const PLAY: char = '\u{E768}';
    pub const WARNING: char = '\u{E7BA}';
    pub const ERROR: char = '\u{E783}';
    pub const DELETE: char = '\u{E74D}';
    pub const BACK: char = '\u{E72B}';
    pub const ADD: char = '\u{E710}';
    pub const MORE: char = '\u{E712}';
    pub const PAGE: char = '\u{E7C3}';
    pub const REFRESH: char = '\u{E72C}';
    pub const INFO: char = '\u{E946}';
    pub const OPEN: char = '\u{E8A7}';
}

pub fn glyph(c: char, size: f32, color: Color32) -> RichText {
    RichText::new(c.to_string()).family(icons()).size(size).color(color)
}

pub fn caption(text: impl Into<String>) -> RichText {
    RichText::new(text.into()).size(CAPTION).color(t().text2)
}

pub fn secondary(text: impl Into<String>) -> RichText {
    RichText::new(text.into()).size(BODY).color(t().text2)
}

pub fn strong(text: impl Into<String>) -> RichText {
    RichText::new(text.into()).family(semibold())
}

pub fn title(ui: &mut Ui, text: &str) {
    ui.label(RichText::new(text).family(semibold()).size(TITLE));
}

pub fn subtitle(text: impl Into<String>) -> RichText {
    RichText::new(text.into()).family(semibold()).size(SUBTITLE)
}

/// Heading of a group of rows.
pub fn section(ui: &mut Ui, text: &str) {
    ui.add_space(4.0);
    ui.label(strong(text));
    ui.add_space(2.0);
}

/// Small heading above the rows of one day.
pub fn day_header(ui: &mut Ui, text: &str) {
    ui.add_space(6.0);
    ui.label(caption(text));
}

/// Icon and color of a file, after its type (folders are yellow, as in the Explorer).
pub fn file_icon(path: &str, is_dir: bool) -> (char, Color32) {
    if is_dir {
        return (ic::FOLDER, Color32::from_rgb(0xE8, 0xB0, 0x3C));
    }
    let ext = Path::new(path).extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    let c = match ext.as_str() {
        "pdf" => Color32::from_rgb(0xE0, 0x4B, 0x4B),
        "doc" | "docx" | "odt" | "rtf" | "txt" | "md" | "html" | "htm" => Color32::from_rgb(0x3B, 0x8E, 0xEA),
        "xls" | "xlsx" | "ods" | "csv" => Color32::from_rgb(0x21, 0xA3, 0x66),
        "ppt" | "pptx" | "odp" | "key" => Color32::from_rgb(0xE0, 0x6B, 0x3A),
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "svg" | "heic" | "bmp" | "tif" | "tiff" => Color32::from_rgb(0x5F, 0xAE, 0x45),
        "mp4" | "mov" | "mkv" | "avi" | "webm" => Color32::from_rgb(0x9B, 0x6B, 0xE0),
        "mp3" | "wav" | "flac" | "ogg" | "m4a" => Color32::from_rgb(0xD9, 0x55, 0x9C),
        "zip" | "7z" | "rar" | "tar" | "gz" => Color32::from_rgb(0xC0, 0x8B, 0x2E),
        "rs" | "py" | "js" | "ts" | "c" | "cpp" | "h" | "java" | "go" | "json" | "toml" | "yaml" | "yml" | "xml" | "sql" | "sh" | "ps1" => {
            Color32::from_rgb(0x8A, 0x8F, 0xA8)
        }
        _ => t().text2,
    };
    (ic::PAGE, c)
}

pub fn file_glyph(ui: &mut Ui, path: &str, is_dir: bool, size: f32) {
    let (g, c) = file_icon(path, is_dir);
    ui.label(glyph(g, size, c));
}

/// One destination of the navigation pane.
pub fn nav_item(ui: &mut Ui, icon: char, label: &str, selected: bool, badge: usize) -> Response {
    let th = t();
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 36.0), Sense::click());
    let p = ui.painter();
    if selected || resp.hovered() {
        p.rect_filled(rect, CornerRadius::same(4), if selected { th.selected } else { th.hover });
    }
    if selected {
        let bar = egui::Rect::from_center_size(egui::pos2(rect.left() + 1.5, rect.center().y), egui::vec2(3.0, 16.0));
        p.rect_filled(bar, CornerRadius::same(2), th.accent);
    }
    let fg = if selected { th.text } else { th.text2 };
    p.text(rect.left_center() + egui::vec2(14.0, 0.0), egui::Align2::LEFT_CENTER, icon, FontId::new(16.0, icons()), fg);
    p.text(rect.left_center() + egui::vec2(44.0, 0.0), egui::Align2::LEFT_CENTER, label, FontId::proportional(BODY), th.text);
    if badge > 0 {
        let txt = badge.min(99).to_string();
        let w = 8.0 + 7.0 * txt.len() as f32;
        let r = egui::Rect::from_center_size(egui::pos2(rect.right() - 10.0 - w / 2.0, rect.center().y), egui::vec2(w.max(18.0), 18.0));
        p.rect_filled(r, CornerRadius::same(9), th.accent);
        p.text(r.center(), egui::Align2::CENTER_CENTER, txt, FontId::new(11.0, semibold()), th.on_accent);
    }
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// The main action of a view, in the Windows accent color.
pub fn primary_button(ui: &mut Ui, text: &str) -> Response {
    let th = t();
    ui.scope(|ui| {
        let w = &mut ui.visuals_mut().widgets;
        for (s, fill) in [(&mut w.inactive, th.accent), (&mut w.hovered, th.accent_hover), (&mut w.active, th.accent_hover.gamma_multiply(0.9))] {
            s.weak_bg_fill = fill;
            s.bg_fill = fill;
            s.bg_stroke = Stroke::NONE;
            s.fg_stroke = Stroke::new(1.0_f32, th.on_accent);
        }
        ui.add(egui::Button::new(RichText::new(text).color(th.on_accent)).min_size(egui::vec2(96.0, 32.0)))
    })
    .inner
}

pub fn button(ui: &mut Ui, text: &str) -> Response {
    ui.add(egui::Button::new(text).min_size(egui::vec2(0.0, 32.0)))
}

/// Button showing only an icon (its name is given as a tooltip).
pub fn icon_button(ui: &mut Ui, icon: char, tip: &str) -> Response {
    ui.add(egui::Button::new(glyph(icon, 15.0, t().text)).min_size(egui::vec2(32.0, 32.0))).on_hover_text(tip)
}

/// Button without frame (links, "back").
pub fn text_button(ui: &mut Ui, text: RichText) -> Response {
    ui.add(egui::Button::new(text).frame(false)).on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// A row of a list: highlighted under the pointer, a hairline below. `tint` colors the
/// whole row (an item that needs attention).
pub fn row<R>(ui: &mut Ui, tint: Option<Color32>, divider: bool, add: impl FnOnce(&mut Ui) -> R) -> (R, Response) {
    let th = t();
    let bg = ui.painter().add(Shape::Noop);
    let res = ui.scope_builder(UiBuilder::new().sense(Sense::click()), |ui| {
        egui::Frame::new()
            .inner_margin(Margin::symmetric(10, 10))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 14.0;
                    add(ui)
                })
                .inner
            })
            .inner
    });
    let rect = res.response.rect;
    let fill = tint.or_else(|| res.response.hovered().then_some(th.hover));
    if let Some(f) = fill {
        ui.painter().set(bg, Shape::rect_filled(rect, CornerRadius::same(4), f));
    }
    if divider && tint.is_none() {
        ui.painter().hline((rect.left() + 10.0)..=(rect.right() - 10.0), rect.bottom(), Stroke::new(1.0_f32, th.divider));
    }
    ui.add_space(if tint.is_some() { 4.0 } else { 0.0 });
    (res.inner, res.response)
}

/// Name over a secondary line, in the remaining width (cut with "…" if too long).
pub fn two_lines(ui: &mut Ui, primary: RichText, second: RichText, trailing_width: f32) {
    let w = (ui.available_width() - trailing_width).max(80.0);
    ui.allocate_ui_with_layout(egui::vec2(w, 36.0), Layout::top_down(Align::Min), |ui| {
        ui.spacing_mut().item_spacing.y = 1.0;
        ui.add(egui::Label::new(primary).truncate());
        ui.add(egui::Label::new(second).truncate());
    });
}

/// Puts what `add` draws at the right end of the current row.
pub fn trailing<R>(ui: &mut Ui, add: impl FnOnce(&mut Ui) -> R) -> R {
    ui.with_layout(Layout::right_to_left(Align::Center), add).inner
}

/// A Windows on/off switch.
pub fn toggle(ui: &mut Ui, on: &mut bool) -> Response {
    let th = t();
    let size = egui::vec2(40.0, 20.0);
    let (rect, mut resp) = ui.allocate_exact_size(size, Sense::click());
    if resp.clicked() {
        *on = !*on;
        resp.mark_changed();
    }
    let k = ui.ctx().animate_bool_responsive(resp.id, *on);
    let p = ui.painter();
    let r = CornerRadius::same(10);
    if *on {
        p.rect_filled(rect, r, if resp.hovered() { th.accent_hover } else { th.accent });
    } else {
        p.rect(rect, r, if resp.hovered() { th.hover } else { Color32::TRANSPARENT }, Stroke::new(1.0_f32, th.text2), egui::StrokeKind::Inside);
    }
    let x = egui::lerp((rect.left() + 10.0)..=(rect.right() - 10.0), k);
    let knob = if *on { th.on_accent } else { th.text2 };
    p.circle_filled(egui::pos2(x, rect.center().y), if resp.hovered() { 7.0 } else { 6.0 }, knob);
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// Tabs inside a page (Windows "selector bar"): the selected one is underlined.
pub fn selector(ui: &mut Ui, current: &mut usize, labels: &[&str]) {
    let th = t();
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 20.0;
        for (i, l) in labels.iter().enumerate() {
            let sel = *current == i;
            let text = if sel { strong(*l) } else { RichText::new(*l).color(th.text2) };
            let resp = ui.add(egui::Label::new(text).sense(Sense::click())).on_hover_cursor(egui::CursorIcon::PointingHand);
            if sel {
                let r = resp.rect;
                let bar = egui::Rect::from_center_size(egui::pos2(r.center().x, r.bottom() + 5.0), egui::vec2(16.0, 3.0));
                ui.painter().rect_filled(bar, CornerRadius::same(2), th.accent);
            }
            if resp.clicked() {
                *current = i;
            }
        }
    });
    ui.add_space(6.0);
}

/// A setting: name and explanation on the left, its control on the right.
pub fn setting_row(ui: &mut Ui, name: &str, help: Option<&str>, control: impl FnOnce(&mut Ui)) {
    let th = t();
    let r = egui::Frame::new().inner_margin(Margin::symmetric(4, 12)).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal(|ui| {
            // The explanation wraps rather than squeezing the control.
            let left = (ui.available_width() * 0.58).max(240.0);
            ui.allocate_ui_with_layout(egui::vec2(left, 20.0), Layout::top_down(Align::Min), |ui| {
                ui.spacing_mut().item_spacing.y = 1.0;
                ui.add(egui::Label::new(name).wrap());
                if let Some(h) = help {
                    ui.add(egui::Label::new(caption(h)).wrap());
                }
            });
            trailing(ui, control);
        });
    });
    let rect = r.response.rect;
    ui.painter().hline(rect.x_range(), rect.bottom(), Stroke::new(1.0_f32, th.divider));
}

/// Circle with initials.
pub fn avatar(ui: &mut Ui, initials: &str, size: f32) {
    let th = t();
    let (rect, _) = ui.allocate_exact_size(egui::vec2(size, size), Sense::hover());
    ui.painter().circle_filled(rect.center(), size / 2.0, th.control_hover);
    ui.painter().circle_stroke(rect.center(), size / 2.0, Stroke::new(1.0_f32, th.stroke));
    ui.painter().text(rect.center(), egui::Align2::CENTER_CENTER, initials, FontId::new(size * 0.38, semibold()), th.text);
}

pub fn initials(name: &str) -> String {
    let s: String = name.split_whitespace().filter_map(|w| w.chars().next()).take(2).collect();
    if s.is_empty() { "?".into() } else { s.to_uppercase() }
}

/// A page with nothing to show yet: what it is for, and the first action.
pub fn empty_state(ui: &mut Ui, icon: char, heading: &str, body: &str, action: Option<&str>) -> bool {
    let mut clicked = false;
    ui.add_space(36.0);
    ui.vertical_centered(|ui| {
        ui.label(glyph(icon, 40.0, t().text3));
        ui.add_space(8.0);
        ui.label(subtitle(heading));
        ui.label(secondary(body));
        if let Some(a) = action {
            ui.add_space(10.0);
            clicked = primary_button(ui, a).clicked();
        }
    });
    clicked
}

/// A notice in a page (information, problem): colored background, icon, text.
pub fn notice(ui: &mut Ui, kind: Tone, text: &str) {
    let th = t();
    let (bg, fg, icon) = match kind {
        Tone::Info => (th.selected, th.accent, ic::INFO),
        Tone::Success => (th.success_bg, th.success, ic::DONE),
        Tone::Error => (th.critical_bg, th.critical, ic::ERROR),
    };
    egui::Frame::new().fill(bg).corner_radius(CornerRadius::same(4)).inner_margin(Margin::symmetric(14, 10)).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal(|ui| {
            ui.label(glyph(icon, 15.0, fg));
            ui.add(egui::Label::new(text).wrap());
        });
    });
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Info,
    Success,
    Error,
}

/// "2,1 Mo" (French units and decimal comma).
pub fn size(bytes: u64) -> String {
    let b = bytes as f64;
    let (v, unit) = if b >= 1e9 { (b / 1e9, "Go") } else if b >= 1e6 { (b / 1e6, "Mo") } else if b >= 1e3 { (b / 1e3, "Ko") } else { return format!("{bytes} octets") };
    let s = if v >= 100.0 { format!("{v:.0}") } else { format!("{v:.1}") };
    format!("{} {unit}", s.replace('.', ","))
}

/// "12 480" (thin space between thousands, as in French).
pub fn count(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push('\u{202F}');
        }
        out.push(c);
    }
    out
}

/// "Aujourd'hui", "Hier", "lundi 14 décembre".
pub fn day_label(ts: i64, today: chrono::NaiveDate) -> String {
    use chrono::Datelike;
    let Some(d) = chrono::DateTime::from_timestamp(ts, 0).map(|d| d.with_timezone(&chrono::Local).date_naive()) else { return String::new() };
    if d == today {
        return "Aujourd'hui".into();
    }
    if Some(d) == today.pred_opt() {
        return "Hier".into();
    }
    const DAYS: [&str; 7] = ["lundi", "mardi", "mercredi", "jeudi", "vendredi", "samedi", "dimanche"];
    const MONTHS: [&str; 12] = ["janvier", "février", "mars", "avril", "mai", "juin", "juillet", "août", "septembre", "octobre", "novembre", "décembre"];
    let mut s = format!("{} {} {}", DAYS[d.weekday().num_days_from_monday() as usize], d.day(), MONTHS[d.month0() as usize]);
    if d.year() != today.year() {
        s.push_str(&format!(" {}", d.year()));
    }
    let mut c = s.chars();
    c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
}

/// "il y a 3 minutes", "hier", "le 14 décembre".
pub fn ago(ts: i64) -> String {
    let now = chrono::Utc::now().timestamp();
    let s = (now - ts).max(0);
    match s {
        0..=59 => "à l'instant".into(),
        60..=3599 => plural(s / 60, "minute"),
        3600..=86_399 => plural(s / 3600, "heure"),
        _ => {
            let today = chrono::Local::now().date_naive();
            let d = day_label(ts, today);
            if d == "Hier" { "hier".into() } else { format!("le {}", d.to_lowercase()) }
        }
    }
}

fn plural(n: i64, unit: &str) -> String {
    format!("il y a {n} {unit}{}", if n > 1 { "s" } else { "" })
}

pub fn clock(ts: i64) -> String {
    chrono::DateTime::from_timestamp(ts, 0).map(|d| d.with_timezone(&chrono::Local).format("%H:%M").to_string()).unwrap_or_default()
}

/// "aujourd'hui à 16:20", "hier à 21:07", "le 14 décembre à 09:12".
pub fn when(ts: i64) -> String {
    let today = chrono::Local::now().date_naive();
    let d = day_label(ts, today);
    let day = match d.as_str() {
        "Aujourd'hui" => "aujourd'hui".to_string(),
        "Hier" => "hier".to_string(),
        other => format!("le {}", other.to_lowercase()),
    };
    format!("{day} à {}", clock(ts))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_and_sizes_read_the_french_way() {
        assert_eq!(size(2_100_000), "2,1 Mo");
        assert_eq!(size(18_400_000_000), "18,4 Go");
        assert_eq!(size(115_000), "115 Ko");
        assert_eq!(size(512), "512 octets");
        assert_eq!(count(12480), "12\u{202F}480");
        assert_eq!(count(999), "999");
        assert_eq!(initials("Mathis Brevet"), "MB");
        assert_eq!(initials(""), "?");
    }

    #[test]
    fn days_are_named() {
        let today = chrono::NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        let ts = |d: u32| chrono::NaiveDate::from_ymd_opt(2026, 12, d).unwrap().and_hms_opt(12, 0, 0).unwrap().and_local_timezone(chrono::Local).unwrap().timestamp();
        assert_eq!(day_label(ts(17), today), "Aujourd'hui");
        assert_eq!(day_label(ts(16), today), "Hier");
        assert_eq!(day_label(ts(14), today), "Lundi 14 décembre");
    }
}
