//! Apparence : fond vert très sombre, accent citron.

use egui::{Color32, CornerRadius, FontId, Margin, Stroke, TextStyle, Visuals};

pub const BG: Color32 = Color32::from_rgb(15, 21, 19);
pub const CARD: Color32 = Color32::from_rgb(24, 33, 30);
pub const FIELD: Color32 = Color32::from_rgb(11, 16, 14);
pub const LINE: Color32 = Color32::from_rgb(47, 62, 56);
pub const TEXT: Color32 = Color32::from_rgb(231, 238, 233);
pub const MUTED: Color32 = Color32::from_rgb(154, 172, 163);
pub const ACCENT: Color32 = Color32::from_rgb(198, 240, 92);
pub const DANGER: Color32 = Color32::from_rgb(255, 138, 112);

pub fn apply(ctx: &egui::Context) {
    let mut v = Visuals::dark();
    v.panel_fill = BG;
    v.window_fill = CARD;
    v.window_stroke = Stroke::new(1.0, LINE);
    v.extreme_bg_color = FIELD;
    v.override_text_color = Some(TEXT);
    v.selection.bg_fill = Color32::from_rgb(70, 92, 30);
    v.selection.stroke = Stroke::new(1.0, ACCENT);
    v.hyperlink_color = ACCENT;
    for (w, fill, line) in [
        (&mut v.widgets.inactive, Color32::from_rgb(38, 51, 46), LINE),
        (&mut v.widgets.hovered, Color32::from_rgb(50, 67, 60), MUTED),
        (&mut v.widgets.active, Color32::from_rgb(62, 82, 74), ACCENT),
        (&mut v.widgets.open, Color32::from_rgb(50, 67, 60), MUTED),
    ] {
        w.bg_fill = fill;
        w.weak_bg_fill = fill;
        w.bg_stroke = Stroke::new(1.0, line);
        w.fg_stroke = Stroke::new(1.0, TEXT);
        w.corner_radius = CornerRadius::same(6);
        w.expansion = 0.0;
    }
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, LINE);
    // Sans choix explicite, egui suivrait le thème clair du système et mélangerait les deux.
    ctx.set_theme(egui::Theme::Dark);
    ctx.set_visuals_of(egui::Theme::Dark, v);
    ctx.global_style_mut(|s| {
        s.spacing.button_padding = egui::vec2(12.0, 7.0);
        s.spacing.item_spacing = egui::vec2(8.0, 8.0);
        // Hauteur d'un bouton : sans elle, un texte placé avant un bouton est aligné trop haut.
        s.spacing.interact_size.y = 31.0;
        s.text_styles.insert(TextStyle::Body, FontId::proportional(14.0));
        s.text_styles.insert(TextStyle::Button, FontId::proportional(14.0));
        s.text_styles.insert(TextStyle::Small, FontId::proportional(12.0));
        s.text_styles.insert(TextStyle::Heading, FontId::proportional(18.0));
    });
}

pub fn card() -> egui::Frame {
    egui::Frame::new().fill(CARD).corner_radius(CornerRadius::same(10)).inner_margin(Margin::same(20))
}

/// Bouton de l'action principale.
pub fn primary(text: &str) -> egui::Button<'_> {
    egui::Button::new(egui::RichText::new(text).color(BG).strong()).fill(ACCENT).stroke(Stroke::NONE)
}

pub fn muted(text: impl Into<String>) -> egui::RichText {
    egui::RichText::new(text).color(MUTED)
}
