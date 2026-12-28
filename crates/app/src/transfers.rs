//! Échanges de fichiers montrés dans la visionneuse et dans la fenêtre d'envoi : avancée, reprise après une coupure, fichiers copiés là-bas.

use crate::theme::{self, icon};
use std::path::PathBuf;
use std::time::{Duration, Instant};
use vifdesk_engine::client::{Session, Step};
use vifdesk_engine::core::proto::Offer;
use vifdesk_engine::platform::files::reveal;

/// Durée d'affichage de ce qui n'attend aucune réponse.
const SHOWN: Duration = Duration::from_secs(12);
const WIDTH: f32 = 330.0;

#[derive(Clone)]
enum What {
    Push(Vec<PathBuf>),
    Pull(Offer),
}

struct Job {
    id: u32,
    what: What,
    step: Step,
    /// Dernier changement d'état.
    since: Instant,
    /// Nombre de gestes au moment d'un Ctrl+V : s'il n'a pas changé à l'arrivée, les fichiers sont collés.
    paste: Option<u64>,
    pasted: bool,
}

pub struct Transfers {
    jobs: Vec<Job>,
    offer: Option<(Offer, Instant)>,
    /// Place occupée dans la fenêtre.
    pub rect: egui::Rect,
}

impl Default for Transfers {
    fn default() -> Self {
        Self { jobs: Vec::new(), offer: None, rect: egui::Rect::NOTHING }
    }
}

impl Transfers {
    fn start(&mut self, s: &Session, what: What, paste: Option<u64>) {
        let id = match &what {
            What::Push(p) => s.push(p.clone()),
            What::Pull(o) => s.pull(o.id),
        };
        self.jobs.push(Job { id, what, step: Step::Waiting, since: Instant::now(), paste, pasted: false });
    }

    pub fn push(&mut self, s: &Session, paths: Vec<PathBuf>, paste: Option<u64>) {
        if !paths.is_empty() {
            self.start(s, What::Push(paths), paste);
        }
    }

    pub fn offered(&mut self, s: &Session, offer: Option<Offer>) {
        let same = |a: &Offer, b: &Offer| (&a.names, a.count, a.bytes) == (&b.names, b.count, b.bytes);
        let cut = |j: &Job| j.step == Step::Interrupted && matches!((&j.what, &offer), (What::Pull(a), Some(b)) if same(a, b));
        if let Some(i) = self.jobs.iter().position(cut) {
            self.jobs.remove(i);
            self.offer = None;
            return offer.into_iter().for_each(|o| self.start(s, What::Pull(o), None));
        }
        self.offer = offer.map(|o| (o, Instant::now()));
    }

    /// Avancée d'un échange. Vrai si l'hôte attend maintenant un Ctrl+V.
    pub fn advance(&mut self, id: u32, step: Step, gestures: u64) -> bool {
        let Some(j) = self.jobs.iter_mut().find(|j| j.id == id) else { return false };
        if matches!(step, Step::Done(_) | Step::Failed(_)) {
            log::info!("échange de fichiers : {step:?}");
            j.pasted = matches!(step, Step::Done(_)) && j.paste == Some(gestures);
        }
        j.step = step;
        if !j.running() {
            j.since = Instant::now();
        }
        let paste = j.pasted;
        self.jobs.retain(|j| j.step != Step::Cancelled);
        paste
    }

    /// La liaison a coupé : ce qui n'est pas fini attend la prochaine connexion.
    pub fn interrupt(&mut self) {
        self.offer = None;
        for j in self.jobs.iter_mut().filter(|j| j.running()) {
            j.step = Step::Interrupted;
        }
    }

    pub fn interrupted(&self) -> bool {
        self.jobs.iter().any(|j| j.step == Step::Interrupted)
    }

    /// Relance les envois interrompus. Les récupérations attendent que l'hôte annonce de nouveau ses fichiers.
    pub fn resume(&mut self, s: &Session) {
        for j in self.jobs.iter_mut().filter(|j| j.step == Step::Interrupted) {
            if let What::Push(p) = &j.what {
                (j.id, j.step, j.paste) = (s.push(p.clone()), Step::Waiting, None);
            }
        }
    }

    pub fn is_empty(&self) -> bool {
        self.jobs.is_empty() && self.offer.is_none()
    }

    /// Cartes empilées dans le coin. `bar` : la barre est affichée, ce qui rappelle les fichiers copiés là-bas.
    /// `paste` : l'hôte peut coller ce qu'il reçoit.
    pub fn ui(&mut self, ui: &mut egui::Ui, s: &Session, bar: bool, paste: bool) {
        let now = Instant::now();
        let left = |since: Instant| SHOWN.saturating_sub(now - since);
        self.jobs.retain(|j| !matches!(j.step, Step::Done(_)) || !left(j.since).is_zero());
        let ends = self.jobs.iter().filter(|j| matches!(j.step, Step::Done(_))).map(|j| left(j.since));
        let offer = self.offer.as_ref().map(|(_, t)| left(*t));
        let ends = ends.chain(offer.filter(|d| !d.is_zero()));
        if let Some(d) = ends.min() {
            ui.ctx().request_repaint_after(d);
        }
        let before = std::mem::replace(&mut self.rect, egui::Rect::NOTHING);
        let offer = offer.is_some_and(|left| bar || !left.is_zero());
        if self.jobs.is_empty() && !offer {
            return;
        }
        let shown = egui::Area::new(egui::Id::unique("echanges")).anchor(egui::Align2::RIGHT_BOTTOM, [-14.0, -14.0]).show(ui.ctx(), |ui| {
            self.cards(ui, s, WIDTH, offer, paste);
        });
        self.rect = shown.response.rect;
        // egui place les cartes d'après leur taille précédente : une de plus dépasserait de la fenêtre.
        if self.rect.size() != before.size() {
            ui.ctx().request_repaint();
        }
    }

    /// Les mêmes cartes à la suite, de la largeur disponible. Elles restent jusqu'à ce qu'on les ferme.
    pub fn list(&mut self, ui: &mut egui::Ui, s: &Session, paste: bool) {
        // Marges et bord de la carte.
        let width = ui.available_width() - 30.0;
        self.cards(ui, s, width, true, paste);
    }

    fn cards(&mut self, ui: &mut egui::Ui, s: &Session, width: f32, offer: bool, paste: bool) {
        ui.spacing_mut().item_spacing.y = 8.0;
        let (mut close, mut again, mut take, mut ignore) = (None, None, false, false);
        if let (Some((o, _)), true) = (&self.offer, offer) {
            card(ui, width, icon::FILES, theme::ACCENT, &title(&o.names, o.count as usize), "Ignorer", &mut ignore, |ui| {
                let size = o.bytes.map(|b| format!(" ({})", size(b))).unwrap_or_default();
                ui.label(theme::muted(format!("Copié sur {}{size}", s.host_name)));
                take = theme::button(ui, icon::DOWNLOAD, "Récupérer sur ce poste").clicked();
            });
        }
        for (i, j) in self.jobs.iter().enumerate() {
            let mut shut = false;
            j.ui(ui, width, &s.host_name, paste, &mut shut, || again = Some(i));
            if shut {
                close = Some(i);
            }
        }
        if ignore || take {
            if let (Some((o, _)), true) = (self.offer.take(), take) {
                self.start(s, What::Pull(o), None);
            }
        }
        if let Some(i) = again {
            let j = self.jobs.remove(i);
            self.start(s, j.what, None);
        } else if let Some(i) = close {
            if self.jobs[i].running() {
                s.cancel(self.jobs[i].id);
            } else {
                self.jobs.remove(i);
            }
        }
    }
}

impl Job {
    fn running(&self) -> bool {
        matches!(self.step, Step::Waiting | Step::Running(_))
    }

    fn title(&self) -> String {
        match &self.what {
            What::Push(p) => title(&p.iter().take(1).filter_map(|p| Some(p.file_name()?.to_string_lossy().into_owned())).collect::<Vec<_>>(), p.len()),
            What::Pull(o) => title(&o.names, o.count as usize),
        }
    }

    fn ui(&self, ui: &mut egui::Ui, width: f32, host: &str, paste: bool, close: &mut bool, again: impl FnOnce()) {
        let push = matches!(self.what, What::Push(_));
        let (glyph, color) = match &self.step {
            Step::Done(_) => (icon::CHECK, theme::ACCENT),
            Step::Failed(_) => (icon::WARNING, theme::DANGER),
            _ if push => (icon::UPLOAD, theme::ACCENT),
            _ => (icon::DOWNLOAD, theme::ACCENT),
        };
        let tip = if self.running() { "Annuler" } else { "Fermer" };
        card(ui, width, glyph, color, &self.title(), tip, close, |ui| match &self.step {
            Step::Waiting => drop(ui.label(theme::muted("Préparation"))),
            Step::Running(p) => {
                theme::progress(ui, if p.total == 0 { 1.0 } else { p.done as f32 / p.total as f32 });
                if p.count > 1 {
                    let line = theme::muted(format!("Fichier {} sur {} : {}", p.index, p.count, p.name));
                    ui.add(egui::Label::new(line).truncate());
                }
                let mut line = format!("{} sur {}", size(p.done), size(p.total));
                if p.speed > 0 {
                    line += &format!(", {}/s, encore {}", size(p.speed), time((p.total - p.done.min(p.total)) / p.speed));
                }
                ui.label(theme::muted(line));
            }
            Step::Done(d) => {
                let what = if d.count > 1 { format!("{} fichiers, {}", d.count, size(d.bytes)) } else { size(d.bytes) };
                let place = match (push, self.pasted) {
                    (true, true) => format!("Ctrl+V envoyé à {host}. S'il n'a rien collé, tout est dans Téléchargements"),
                    (true, false) if !paste => format!("Dans Téléchargements sur {host}"),
                    (true, false) => format!("Dans Téléchargements sur {host}, ou à coller avec Ctrl+V où vous voulez"),
                    (false, _) => "Dans Téléchargements, ou à coller avec Ctrl+V où vous voulez".into(),
                };
                ui.label(theme::muted(format!("{what}. {place}.")));
                if let Some(first) = d.paths.first() {
                    if theme::button(ui, icon::FOLDER, "Ouvrir le dossier").clicked() {
                        reveal(first);
                    }
                }
            }
            Step::Failed(why) => {
                ui.label(theme::muted(theme::sentence(why)).color(theme::DANGER));
                if theme::button(ui, icon::REFRESH, "Réessayer").clicked() {
                    again();
                }
            }
            Step::Interrupted => drop(ui.label(theme::muted(format!("Interrompu. Recopiez ces fichiers sur {host} pour reprendre.")))),
            Step::Cancelled => {}
        });
    }
}

#[allow(clippy::too_many_arguments)]
fn card(ui: &mut egui::Ui, width: f32, glyph: &str, color: egui::Color32, title: &str, tip: &str, close: &mut bool, body: impl FnOnce(&mut egui::Ui)) {
    theme::floating(theme::LINE).inner_margin(egui::Margin::symmetric(14, 10)).show(ui, |ui| {
        ui.set_width(width);
        ui.spacing_mut().item_spacing.y = 6.0;
        ui.horizontal(|ui| {
            ui.label(theme::glyph(glyph, 18.0, color));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                *close = theme::icon_button(ui, icon::CLOSE, tip).clicked();
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    ui.add(egui::Label::new(theme::strong(title, 14.5)).truncate());
                });
            });
        });
        body(ui);
    });
}

/// « film.mkv », ou « film.mkv et 3 autres ».
fn title(names: &[String], count: usize) -> String {
    let first = names.first().map_or("Fichiers", String::as_str);
    match count {
        0 | 1 => first.into(),
        2 => format!("{first} et un autre"),
        n => format!("{first} et {} autres", n - 1),
    }
}

/// Taille lisible, en unités décimales comme les débits annoncés par les opérateurs.
pub fn size(bytes: u64) -> String {
    let b = bytes as f64;
    let (v, unit) = match bytes {
        0..=999 => return format!("{bytes} octets"),
        1_000..=999_499 => (b / 1e3, "ko"),
        999_500..=999_499_999 => (b / 1e6, "Mo"),
        999_500_000..=999_499_999_999 => (b / 1e9, "Go"),
        _ => (b / 1e12, "To"),
    };
    let digits = if unit == "ko" || v >= 99.95 { 0 } else { 1 };
    format!("{v:.digits$} {unit}").replace('.', ",")
}

fn time(secs: u64) -> String {
    match secs {
        0..=90 => format!("{} s", secs.max(1)),
        91..=5399 => format!("{} min", secs.div_ceil(60)),
        _ => format!("{} h {:02}", secs / 3600, secs % 3600 / 60),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn textes() {
        let all = [999, 1_000, 999_499, 999_500, 4_312_000_000, 128_000_000_000, 2_000_000_000_000].map(size);
        assert_eq!(all, ["999 octets", "1 ko", "999 ko", "1,0 Mo", "4,3 Go", "128 Go", "2,0 To"]);
        assert_eq!([0, 90, 91, 3599, 5400, 90_061].map(time), ["1 s", "90 s", "2 min", "60 min", "1 h 30", "25 h 01"]);
        let n = |n| title(&["film.mkv".into()], n);
        assert_eq!([n(1), n(2), n(4)], ["film.mkv", "film.mkv et un autre", "film.mkv et 3 autres"]);
    }
}
