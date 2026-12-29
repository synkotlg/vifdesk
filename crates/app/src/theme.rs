//! Apparence : fond vert très sombre, accent citron. Polices, icônes et composants communs.

use egui::{
    vec2, Align2, Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, FontTweak, Margin, Rect, Response, RichText, Role,
    Sense, Shadow, Stroke, StrokeKind, TextStyle, Ui, Vec2, Visuals, WidgetInfo,
};
use std::sync::Arc;

pub const BG: Color32 = Color32::from_rgb(13, 19, 17);
pub const CARD: Color32 = Color32::from_rgb(23, 32, 29);
pub const FIELD: Color32 = Color32::from_rgb(12, 17, 15);
pub const RAISED: Color32 = Color32::from_rgb(36, 49, 44);
pub const HOVER: Color32 = Color32::from_rgb(47, 63, 57);
pub const LINE: Color32 = Color32::from_rgb(42, 56, 51);
pub const TEXT: Color32 = Color32::from_rgb(232, 239, 234);
pub const MUTED: Color32 = Color32::from_rgb(152, 170, 161);
pub const ACCENT: Color32 = Color32::from_rgb(198, 240, 92);
/// Fond d'un élément choisi, sous un texte citron.
pub const CHOSEN: Color32 = Color32::from_rgb(50, 66, 28);
pub const DANGER: Color32 = Color32::from_rgb(255, 138, 112);

/// Hauteur commune des boutons et des champs.
const ROW: f32 = 34.0;

/// Icônes Lucide gardées dans `icones.ttf`.
pub mod icon {
    pub const COPY: &str = "\u{e09e}";
    pub const REFRESH: &str = "\u{e145}";
    pub const SETTINGS: &str = "\u{e154}";
    pub const PENCIL: &str = "\u{e1f9}";
    pub const ERASER: &str = "\u{e28f}";
    pub const TRASH: &str = "\u{e18e}";
    pub const MONITOR: &str = "\u{e11d}";
    pub const MAXIMIZE: &str = "\u{e112}";
    pub const MINIMIZE: &str = "\u{e11a}";
    pub const CLOSE: &str = "\u{e1b2}";
    pub const GAUGE: &str = "\u{e4e1}";
    pub const TASKS: &str = "\u{e1d9}";
    pub const WARNING: &str = "\u{e193}";
    pub const HAND: &str = "\u{e1d7}";
    pub const ARROW: &str = "\u{e049}";
    pub const CHECK: &str = "\u{e06c}";
    pub const GLOBE: &str = "\u{e0e8}";
    pub const LEAVE: &str = "\u{e10e}";
    pub const KEY: &str = "\u{e4a3}";
    pub const SERVER: &str = "\u{e153}";
    pub const FILES: &str = "\u{e0cf}";
    pub const UPLOAD: &str = "\u{e19e}";
    pub const DOWNLOAD: &str = "\u{e0b2}";
    pub const FOLDER: &str = "\u{e247}";
    pub const MOUSE: &str = "\u{e28e}";
    pub const KEYBOARD: &str = "\u{e284}";
    pub const CLIPBOARD: &str = "\u{e085}";
    pub const SOUND: &str = "\u{e1ab}";
    pub const SILENT: &str = "\u{e1ac}";
    pub const HIDDEN: &str = "\u{e1dc}";
    pub const POWER: &str = "\u{e140}";
}

fn bold() -> FontFamily {
    FontFamily::Name("fort".into())
}

fn icons() -> FontFamily {
    FontFamily::Name("icones".into())
}

fn fonts() -> FontDefinitions {
    let mut f = FontDefinitions::default();
    for (name, data) in [
        ("texte", &include_bytes!("../assets/polices/texte.ttf")[..]),
        ("fort", include_bytes!("../assets/polices/fort.ttf")),
        ("code", include_bytes!("../assets/polices/code.ttf")),
        ("icones", include_bytes!("../assets/polices/icones.ttf")),
    ] {
        // Le texte de Figtree est posé un peu bas dans sa ligne : le remonter le centre face aux icônes.
        let y_offset_factor = if name == "texte" || name == "fort" { -0.05 } else { 0.0 };
        let tweak = FontTweak { y_offset_factor, ..Default::default() };
        f.font_data.insert(name.into(), Arc::new(FontData::from_static(data).tweak(tweak)));
    }
    // Les polices d'egui restent en secours, pour un nom de poste en grec ou en cyrillique.
    let spare = f.families[&FontFamily::Proportional].clone();
    f.families.insert(bold(), [vec!["fort".into()], spare].concat());
    f.families.insert(icons(), vec!["icones".into()]);
    f.families.get_mut(&FontFamily::Proportional).unwrap().insert(0, "texte".into());
    f.families.get_mut(&FontFamily::Monospace).unwrap().insert(0, "code".into());
    f
}

pub fn apply(ctx: &egui::Context) {
    ctx.set_fonts(fonts());
    let mut v = Visuals::dark();
    v.panel_fill = BG;
    v.window_fill = CARD;
    v.window_stroke = Stroke::new(1.0, LINE);
    v.window_corner_radius = CornerRadius::same(12);
    v.window_shadow = shadow();
    v.popup_shadow = shadow();
    v.extreme_bg_color = FIELD;
    v.override_text_color = Some(TEXT);
    v.selection.bg_fill = CHOSEN;
    v.selection.stroke = Stroke::new(1.0, ACCENT);
    v.hyperlink_color = ACCENT;
    for (w, fill, line) in [
        (&mut v.widgets.inactive, RAISED, LINE),
        (&mut v.widgets.hovered, HOVER, MUTED),
        (&mut v.widgets.active, HOVER, ACCENT),
        (&mut v.widgets.open, HOVER, MUTED),
    ] {
        w.bg_fill = fill;
        w.weak_bg_fill = fill;
        w.bg_stroke = Stroke::new(1.0, line);
        w.fg_stroke = Stroke::new(1.5, TEXT);
        w.corner_radius = CornerRadius::same(8);
        w.expansion = 0.0;
    }
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, LINE);
    // Sans choix explicite, egui suivrait le thème clair du système et mélangerait les deux.
    ctx.set_theme(egui::Theme::Dark);
    ctx.set_visuals_of(egui::Theme::Dark, v);
    ctx.global_style_mut(|s| {
        s.spacing.button_padding = vec2(14.0, 8.0);
        s.spacing.item_spacing = vec2(8.0, 8.0);
        // Hauteur d'un bouton : sans elle, un texte placé avant un bouton est aligné trop haut.
        s.spacing.interact_size.y = ROW;
        s.text_styles.insert(TextStyle::Body, FontId::proportional(14.5));
        s.text_styles.insert(TextStyle::Button, FontId::proportional(14.5));
        s.text_styles.insert(TextStyle::Small, FontId::proportional(13.0));
        s.text_styles.insert(TextStyle::Monospace, FontId::monospace(13.0));
        s.text_styles.insert(TextStyle::Heading, FontId::new(17.0, bold()));
    });
}

fn shadow() -> Shadow {
    Shadow { offset: [0, 6], blur: 24, spread: 0, color: Color32::from_black_alpha(110) }
}

/// Contenu d'une fenêtre, sous sa barre de titre.
pub fn page() -> egui::Frame {
    egui::Frame::new().fill(BG).inner_margin(Margin { left: 20, right: 20, top: 4, bottom: 20 })
}

pub fn card() -> egui::Frame {
    egui::Frame::new().fill(CARD).stroke(Stroke::new(1.0, LINE)).corner_radius(CornerRadius::same(12)).inner_margin(Margin::same(20))
}

/// Panneau au premier plan, au milieu de la place laissée par la barre de titre.
pub fn modal(name: &str) -> egui::Modal {
    let id = egui::Id::unique(name);
    egui::Modal::new(id).area(egui::Modal::default_area(id).anchor(Align2::CENTER_CENTER, vec2(0.0, BAR / 2.0))).frame(card())
}

/// Panneau posé sur l'image distante.
pub fn floating(line: Color32) -> egui::Frame {
    card().stroke(Stroke::new(1.0, line)).shadow(shadow())
}

pub fn strong(text: impl Into<String>, size: f32) -> RichText {
    RichText::new(text).font(FontId::new(size, bold()))
}

pub fn muted(text: impl Into<String>) -> RichText {
    RichText::new(text).size(13.0).color(MUTED)
}

pub fn glyph(icon: &str, size: f32, color: Color32) -> RichText {
    RichText::new(icon).font(FontId::new(size, icons())).color(color)
}

/// Titre d'un groupe de réglages.
pub fn section(ui: &mut Ui, icon: &str, title: &str, about: &str) {
    ui.horizontal(|ui| {
        ui.label(glyph(icon, 16.0, ACCENT));
        ui.label(strong(title, 15.0));
    });
    ui.label(muted(about));
}

/// Pastille de couleur suivie d'un texte.
pub fn status(ui: &mut Ui, color: Color32, text: &str) {
    ui.horizontal_top(|ui| {
        let line = ui.text_style_height(&TextStyle::Small);
        let (r, _) = ui.allocate_exact_size(vec2(8.0, line), Sense::hover());
        ui.painter().circle_filled(r.center(), 3.5, color);
        ui.add(egui::Label::new(muted(text).color(if color == DANGER { DANGER } else { MUTED })).wrap());
    });
}

/// Icône et texte dessinés à la main : egui n'aligne pas deux polices dans un même bouton.
fn face(ui: &mut Ui, id: &str, icon: &str, text: Option<&str>, height: f32, look: impl FnOnce(&Response) -> Look) -> Response {
    let label = |ui: &Ui, t: &str| ui.painter().layout_no_wrap(t.to_owned(), FontId::new(14.0, bold()), TEXT);
    let galley = text.map(|t| label(ui, t));
    let glyph = if icon.is_empty() { 0.0 } else { 16.0 };
    let gap = if icon.is_empty() || galley.is_none() { 0.0 } else { 8.0 };
    let inner = glyph + gap + galley.as_ref().map_or(0.0, |g| g.size().x);
    let pad = if galley.is_some() { 13.0 } else { (height - inner) / 2.0 };
    let (rect, r) = ui.allocate_exact_size(vec2(inner + 2.0 * pad, height), Sense::click());
    r.widget_info(|| WidgetInfo::labeled(Role::Button, ui.is_enabled(), id));
    if ui.is_rect_visible(rect) {
        let l = if ui.is_enabled() { look(&r) } else { Look { fill: RAISED, line: Stroke::NONE, color: MUTED } };
        let line = if r.has_focus() { Stroke::new(1.5, ACCENT) } else { l.line };
        let color = l.color;
        ui.painter().rect(rect, CornerRadius::same(8), l.fill, line, StrokeKind::Inside);
        let x = rect.left() + pad;
        if !icon.is_empty() {
            let at = egui::pos2(x + glyph / 2.0, rect.center().y);
            ui.painter().text(at, Align2::CENTER_CENTER, icon, FontId::new(glyph, icons()), color);
        }
        if let Some(g) = galley {
            let at = egui::pos2(x + glyph + gap, rect.center().y - g.size().y / 2.0);
            ui.painter().galley_with_override_text_color(at, g, color);
        }
    }
    r
}

struct Look {
    fill: Color32,
    line: Stroke,
    color: Color32,
}

fn pick(r: &Response, idle: Color32) -> Color32 {
    if r.hovered() || r.is_pointer_button_down_on() { HOVER } else { idle }
}

/// Bouton de l'action principale.
pub fn primary(ui: &mut Ui, icon: &str, text: &str) -> Response {
    face(ui, text, icon, Some(text), 38.0, |r| Look {
        fill: if r.hovered() { Color32::from_rgb(214, 250, 122) } else { ACCENT },
        line: Stroke::NONE,
        color: BG,
    })
}

/// Autre action possible, à côté de la principale.
pub fn secondary(ui: &mut Ui, icon: &str, text: &str) -> Response {
    face(ui, text, icon, Some(text), 38.0, |r| Look { fill: pick(r, RAISED), line: Stroke::new(1.0, LINE), color: TEXT })
}

pub fn button(ui: &mut Ui, icon: &str, text: &str) -> Response {
    face(ui, text, icon, Some(text), ROW, |r| Look { fill: pick(r, RAISED), line: Stroke::new(1.0, LINE), color: TEXT })
}

/// Bouton réduit à son icône, sans fond au repos. `tip` dit ce qu'il fait.
pub fn icon_button(ui: &mut Ui, icon: &str, tip: &str) -> Response {
    face(ui, tip, icon, None, ROW, |r| Look {
        fill: pick(r, Color32::TRANSPARENT),
        line: Stroke::NONE,
        color: if r.hovered() { TEXT } else { MUTED },
    })
    .on_hover_text(tip)
}

/// Copie `text` ; une coche le confirme un instant.
pub fn copy_button(ui: &mut Ui, text: &str, tip: &str) {
    const SHOWN: f64 = 1.4;
    let id = ui.scope_id().with(tip);
    let now = ui.input(|i| i.time);
    let left = ui.data(|d| d.get_temp::<f64>(id)).map_or(0.0, |t| t + SHOWN - now);
    let r = face(ui, tip, if left > 0.0 { icon::CHECK } else { icon::COPY }, None, ROW, |r| Look {
        fill: pick(r, Color32::TRANSPARENT),
        line: Stroke::NONE,
        color: if left > 0.0 { ACCENT } else if r.hovered() { TEXT } else { MUTED },
    });
    if left > 0.0 {
        ui.ctx().request_repaint_after(std::time::Duration::from_secs_f64(left));
    }
    if r.on_hover_text(if left > 0.0 { "Copié" } else { tip }).clicked() {
        ui.ctx().copy_text(text.to_owned());
        ui.data_mut(|d| d.insert_temp(id, now));
        ui.ctx().request_repaint();
    }
}

/// Outil de la barre, avec son nom s'il y a la place. `on` : outil en service.
pub fn tool(ui: &mut Ui, icon: &str, name: &str, wide: bool, on: bool, tip: &str) -> Response {
    let r = face(ui, name, icon, wide.then_some(name), ROW, |r| Look {
        fill: if on { CHOSEN } else { pick(r, Color32::TRANSPARENT) },
        line: Stroke::NONE,
        color: if on { ACCENT } else { TEXT },
    });
    let r = r.on_disabled_hover_text(format!("{name}\nL'autre poste ne le permet pas"));
    if wide { r.on_hover_text(tip) } else { r.on_hover_text(format!("{name}\n{tip}")) }
}

/// Bouton d'une autorisation : allumé quand elle est donnée, barré sinon. Rend `true` quand on le bascule.
/// `idle` : pourquoi elle est sans effet en ce moment. Un `add_enabled_ui` empêcherait le passage à la ligne.
pub fn permission(ui: &mut Ui, icon: &str, name: &str, on: bool, tip: &str, idle: Option<&str>) -> bool {
    let on = on && idle.is_none();
    let color = std::cell::Cell::new(MUTED);
    let r = face(ui, name, icon, Some(name), ROW, |r| {
        let hot = r.hovered() && idle.is_none();
        color.set(if on { ACCENT } else if idle.is_some() { MUTED.gamma_multiply(0.45) } else if hot { TEXT } else { MUTED });
        let line = if on || hot { color.get() } else { LINE };
        Look { fill: if on { CHOSEN } else { FIELD }, line: Stroke::new(1.0, line), color: color.get() }
    });
    if !on {
        let c = egui::pos2(r.rect.left() + 21.0, r.rect.center().y);
        for (width, color) in [(4.0, FIELD), (1.5, color.get())] {
            ui.painter().line_segment([c + vec2(-8.0, -8.0), c + vec2(8.0, 8.0)], Stroke::new(width, color));
        }
    }
    r.widget_info(|| WidgetInfo::selected(Role::CheckBox, idle.is_none(), on, name));
    r.on_hover_text(idle.unwrap_or(tip)).clicked() && idle.is_none()
}

/// Bouton qui met fin à quelque chose.
pub fn danger(ui: &mut Ui, icon: &str, text: &str, wide: bool) -> Response {
    face(ui, text, icon, wide.then_some(text), ROW, |r| Look {
        fill: if r.hovered() { Color32::from_rgb(84, 40, 32) } else { Color32::from_rgb(52, 34, 29) },
        line: Stroke::NONE,
        color: DANGER,
    })
}

/// Choix parmi quelques valeurs, dans un même cadre. Rend celle qui vient d'être choisie.
pub fn segments<T: PartialEq + Copy>(ui: &mut Ui, current: T, all: &[(T, String, String)]) -> Option<T> {
    let mut chosen = None;
    egui::Frame::new().fill(FIELD).corner_radius(CornerRadius::same(9)).inner_margin(Margin::same(3)).show(ui, |ui| {
        ui.spacing_mut().item_spacing.x = 2.0;
        for (v, name, tip) in all {
            let on = *v == current;
            let r = face(ui, name, "", Some(name), ROW - 6.0, |r| Look {
                fill: if on { CHOSEN } else { pick(r, Color32::TRANSPARENT) },
                line: Stroke::NONE,
                color: if on { ACCENT } else { MUTED },
            });
            if r.on_hover_text(tip).clicked() && !on {
                chosen = Some(*v);
            }
        }
    });
    chosen
}

/// Interrupteur. Rend `true` quand il vient d'être basculé.
pub fn switch(ui: &mut Ui, on: bool, name: &str) -> bool {
    let (rect, r) = ui.allocate_exact_size(vec2(40.0, 22.0), Sense::click());
    r.widget_info(|| WidgetInfo::selected(Role::CheckBox, ui.is_enabled(), on, name));
    let t = ui.ctx().animate_bool(r.id, on);
    let mix = |a: Color32, b: Color32| a.lerp_to_gamma(b, t);
    let line = if r.has_focus() { ACCENT } else { mix(LINE, ACCENT) };
    ui.painter().rect(rect, 11.0, mix(if r.hovered() { HOVER } else { RAISED }, ACCENT), Stroke::new(1.0, line), StrokeKind::Inside);
    let x = egui::lerp(rect.left() + 11.0..=rect.right() - 11.0, t);
    ui.painter().circle_filled(egui::pos2(x, rect.center().y), 7.5, mix(MUTED, BG));
    r.clicked()
}

/// Hauteur de la barre de titre.
pub const BAR: f32 = 40.0;

#[derive(Clone, Copy, PartialEq)]
pub enum Caption {
    Minimize,
    Maximize,
    Restore,
    Close,
}

/// Bouton de la barre de titre, tracé au pixel près. La zone sensible va jusqu'au bord : dans une fenêtre agrandie, le coin de l'écran
/// la ferme.
pub fn caption(ui: &mut Ui, what: Caption) -> Response {
    let name = match what {
        Caption::Minimize => "Réduire",
        Caption::Maximize => "Agrandir",
        Caption::Restore => "Rétablir",
        Caption::Close => "Fermer",
    };
    let (rect, r) = ui.allocate_exact_size(vec2(44.0, BAR), Sense::click());
    r.widget_info(|| WidgetInfo::labeled(Role::Button, true, name));
    let near = r.hovered() || r.is_pointer_button_down_on();
    if near {
        ui.painter().rect_filled(rect.shrink2(vec2(4.0, 6.0)), 8.0, if what == Caption::Close { Color32::from_rgb(196, 58, 44) } else { HOVER });
    }
    let line = Stroke::new(1.2, if near { TEXT } else { MUTED });
    // Au milieu d'un pixel : un trait fin reste net.
    let px = 1.0 / ui.ctx().pixels_per_point();
    let snap = |v: f32| (v / px).floor() * px + px / 2.0;
    let c = egui::pos2(snap(rect.center().x), snap(rect.center().y));
    let square = |at: egui::Pos2, half: f32| ui.painter().rect_stroke(egui::Rect::from_center_size(at, vec2(half, half) * 2.0), 1.5, line, StrokeKind::Middle);
    match what {
        Caption::Minimize => drop(ui.painter().line_segment([c - vec2(5.0, 0.0), c + vec2(5.0, 0.0)], line)),
        Caption::Maximize => drop(square(c, 5.0)),
        Caption::Restore => {
            square(c + vec2(-1.0, 1.0), 4.0);
            let corner = [vec2(-2.0, -5.0), vec2(5.0, -5.0), vec2(5.0, 2.0)].map(|d| c + d);
            ui.painter().line(corner.to_vec(), line);
        }
        Caption::Close => {
            for s in [1.0, -1.0] {
                ui.painter().line_segment([c - vec2(4.5, 4.5 * s), c + vec2(4.5, 4.5 * s)], line);
            }
        }
    }
    r.on_hover_text(name)
}

/// Choix à activer : icône, nom, interrupteur à droite, explication dessous.
pub fn option(ui: &mut Ui, icon: &str, title: &str, about: &str, on: &mut bool) {
    ui.horizontal(|ui| {
        ui.label(glyph(icon, 16.0, ACCENT));
        ui.label(strong(title, 15.0));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| *on ^= switch(ui, *on, title));
    });
    ui.add(egui::Label::new(muted(about)).wrap());
}

/// Champ de saisie d'une ligne, avec une icône à gauche.
pub fn field(ui: &mut Ui, icon: &str, width: f32, edit: egui::TextEdit<'_>) -> Response {
    let margin = Margin { left: if icon.is_empty() { 12 } else { 38 }, right: 12, top: 9, bottom: 9 };
    let r = ui.add(edit.desired_width(width).min_size(vec2(0.0, 38.0)).align(Align2::LEFT_CENTER).margin(margin));
    if !icon.is_empty() {
        let at = egui::pos2(r.rect.left() + 20.0, r.rect.center().y);
        let color = if r.has_focus() { ACCENT } else { MUTED };
        ui.painter().text(at, Align2::CENTER_CENTER, icon, FontId::new(16.0, icons()), color);
    }
    r
}

/// Zone défilante. Sans barre : celle d'egui 0.38 redemande une image à chaque image dès que le contenu dépasse. Le
/// fondu en bas de la zone montre qu'il y a une suite. `name` : propre à chaque zone. Deux zones de même place dans deux colonnes
/// auraient sinon le même état, que chacune effacerait à chaque image : la fenêtre se redessinerait sans fin.
pub fn scroll(name: &str) -> egui::ScrollArea {
    egui::ScrollArea::vertical().id_salt(name).scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
}

/// Majuscule au début d'une raison venue du moteur, écrite pour suivre un deux-points.
pub fn sentence(text: &str) -> String {
    let mut c = text.chars();
    c.next().map_or(String::new(), |f| f.to_uppercase().chain(c).collect())
}

/// Barre d'avancement, de 0 à 1.
pub fn progress(ui: &mut Ui, done: f32) {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 6.0), Sense::hover());
    let round = CornerRadius::same(3);
    ui.painter().rect_filled(rect, round, RAISED);
    let width = (rect.width() * done.clamp(0.0, 1.0)).max(6.0);
    ui.painter().rect_filled(Rect::from_min_size(rect.min, vec2(width, 6.0)), round, ACCENT);
}

/// Ligne cliquable d'une liste : icône, nom, détail. `room` : place laissée à droite pour un bouton.
pub fn row(ui: &mut Ui, icon: &str, name: &str, detail: &str, room: f32) -> Response {
    let (rect, r) = ui.allocate_exact_size(vec2(ui.available_width(), 50.0), Sense::click());
    r.widget_info(|| WidgetInfo::labeled(Role::Button, ui.is_enabled(), format!("{name} {detail}")));
    let line = if r.has_focus() { Stroke::new(1.5, ACCENT) } else { Stroke::NONE };
    let p = ui.painter();
    p.rect(rect, CornerRadius::same(9), if ui.rect_contains_pointer(rect) { RAISED } else { FIELD }, line, StrokeKind::Inside);
    let tile = Rect::from_min_size(rect.min + vec2(9.0, 9.0), Vec2::splat(32.0));
    p.rect_filled(tile, CornerRadius::same(7), CHOSEN);
    p.text(tile.center(), Align2::CENTER_CENTER, icon, FontId::new(16.0, icons()), ACCENT);
    let left = tile.right() + 11.0;
    let width = rect.right() - left - room;
    for (text, font, color, y) in [
        (name, FontId::new(14.5, bold()), TEXT, rect.top() + 7.0),
        (detail, FontId::monospace(12.0), MUTED, rect.top() + 27.0),
    ] {
        let mut job = egui::text::LayoutJob::simple_singleline(text.to_owned(), font, color);
        job.wrap = egui::text::TextWrapping::truncate_at_width(width);
        p.galley(egui::pos2(left, y), p.layout_job(job), color);
    }
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Chaque icône doit exister dans la police réduite, et le français ne pas passer par une police de secours.
    #[test]
    fn caracteres_presents() {
        let ctx = egui::Context::default();
        apply(&ctx);
        let _ = ctx.run_ui(Default::default(), |_| {});
        let has = |family: FontFamily, text: &str| ctx.fonts_mut(|f| f.has_glyphs(&FontId::new(16.0, family), text));
        for i in [
            icon::COPY, icon::REFRESH, icon::SETTINGS, icon::PENCIL, icon::ERASER, icon::TRASH, icon::MONITOR, icon::MAXIMIZE,
            icon::MINIMIZE, icon::CLOSE, icon::GAUGE, icon::TASKS, icon::WARNING, icon::HAND, icon::ARROW, icon::CHECK,
            icon::GLOBE, icon::LEAVE, icon::KEY, icon::SERVER, icon::FILES, icon::UPLOAD, icon::DOWNLOAD, icon::FOLDER,
            icon::MOUSE, icon::KEYBOARD, icon::CLIPBOARD, icon::SOUND, icon::SILENT, icon::HIDDEN, icon::POWER,
        ] {
            assert!(has(icons(), i), "{i:?}");
        }
        assert!(has(bold(), "Éàèùçœ « » ’ … Écran réglé"));
    }

    /// Rien ne bouge, la souris est posée sur une zone défilante : la fenêtre ne doit plus se redessiner.
    #[test]
    fn repos_sous_la_souris() {
        let ctx = egui::Context::default();
        apply(&ctx);
        let mut time = 0.0;
        let mut frame = |events: Vec<egui::Event>| {
            time += 1.0 / 60.0;
            let screen_rect = Some(egui::Rect::from_min_size(egui::Pos2::ZERO, vec2(300.0, 200.0)));
            let input = egui::RawInput { time: Some(time), screen_rect, events, ..Default::default() };
            let out = ctx.run_ui(input, |ui| {
                ui.columns(2, |c| {
                    for (ui, name) in c.iter_mut().zip(["gauche", "droite"]) {
                        scroll(name).show(ui, |ui| (0..30).for_each(|i| drop(ui.label(format!("Ligne {i}")))));
                    }
                });
            });
            out.viewport_output[&egui::ViewportId::ROOT].repaint_delay
        };
        frame(vec![egui::Event::PointerMoved(egui::pos2(60.0, 60.0))]);
        let last = (0..120).map(|_| frame(Vec::new())).last().unwrap();
        assert!(last > std::time::Duration::from_secs(60), "{last:?} : {:?}", ctx.repaint_causes());
    }
}
