use eframe::egui::{self, Color32, CornerRadius, Margin, RichText, Stroke};

pub const BG_BASE: Color32 = Color32::from_rgb(18, 20, 24);
pub const BG_SIDEBAR: Color32 = Color32::from_rgb(22, 25, 31);
pub const BG_CARD: Color32 = Color32::from_rgb(27, 31, 39);
pub const BORDER: Color32 = Color32::from_rgb(42, 48, 60);
pub const ACCENT: Color32 = Color32::from_rgb(37, 99, 235);
pub const GREEN: Color32 = Color32::from_rgb(34, 197, 94);
pub const AMBER: Color32 = Color32::from_rgb(245, 158, 11);
pub const RED: Color32 = Color32::from_rgb(239, 68, 68);
pub const CYAN: Color32 = Color32::from_rgb(6, 182, 212);
pub const TEXT_MUTED: Color32 = Color32::from_rgb(148, 163, 184);

pub fn apply_theme(ctx: &egui::Context) {
    let mut visuals = egui::Visuals::dark();
    visuals.window_fill = BG_BASE;
    visuals.panel_fill = BG_BASE;
    visuals.extreme_bg_color = Color32::from_rgb(14, 16, 20);
    visuals.widgets.noninteractive.bg_fill = BG_CARD;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, BORDER);
    visuals.widgets.inactive.bg_fill = Color32::from_rgb(35, 41, 52);
    visuals.widgets.hovered.bg_fill = Color32::from_rgb(47, 56, 71);
    visuals.widgets.active.bg_fill = ACCENT;
    visuals.selection.bg_fill = ACCENT;
    ctx.set_visuals(visuals);

    let mut style = (*ctx.style()).clone();
    style.spacing.item_spacing = egui::vec2(10.0, 8.0);
    style.spacing.button_padding = egui::vec2(12.0, 7.0);
    style.visuals.widgets.inactive.corner_radius = CornerRadius::same(7);
    style.visuals.widgets.hovered.corner_radius = CornerRadius::same(7);
    style.visuals.widgets.active.corner_radius = CornerRadius::same(7);
    ctx.set_style(style);
}

pub fn card_frame() -> egui::Frame {
    egui::Frame::new()
        .fill(BG_CARD)
        .stroke(Stroke::new(1.0_f32, BORDER))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::same(14))
}

pub fn pill(ui: &mut egui::Ui, label: &str, color: Color32) {
    egui::Frame::new()
        .fill(color.gamma_multiply(0.18))
        .stroke(Stroke::new(1.0_f32, color.gamma_multiply(0.55)))
        .corner_radius(CornerRadius::same(12))
        .inner_margin(Margin::symmetric(8, 3))
        .show(ui, |ui| {
            ui.label(RichText::new(label).color(color).size(11.5).strong());
        });
}
