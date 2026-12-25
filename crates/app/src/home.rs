//! Fenêtre d'accueil : partager ce poste, se connecter à un autre.

use crate::shell::{icon_rgba, View, Waker};
use crate::theme::{self, icon};
use anyhow::Result;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Mutex;
use vifdesk_engine::client::Target;
use vifdesk_engine::config::{Config, Recent};
use vifdesk_engine::core::auth::{self, Secret};
use vifdesk_engine::directory::Listing;
use vifdesk_engine::door::Invite;
use vifdesk_engine::host::{Host, HostEvent, HostOptions};
use vifdesk_engine::hosting::Hosting;
use vifdesk_engine::platform;
use winit::event::WindowEvent;
use winit::window::Window;

pub struct Home {
    cfg: Config,
    rt: tokio::runtime::Runtime,
    /// `None` : un autre processus Vifdesk partage déjà ce poste.
    lock: Option<std::fs::File>,
    /// Le verrou arrive ici dès que l'autre processus se termine.
    freed: Option<Receiver<std::fs::File>>,
    host: Option<Host>,
    temporary: String,
    tx: Sender<HostEvent>,
    rx: Receiver<HostEvent>,
    waker: Option<Waker>,
    sessions: BTreeMap<u32, String>,
    /// Derniers fichiers reçus d'un invité : ce qui l'annonce, et l'un d'eux.
    received: Option<(String, PathBuf)>,
    relay: Option<(bool, String)>,
    internet: Option<Hosting>,
    invite: Option<Invite>,
    /// L'identifiant suffit par Internet, ou non.
    listing: Option<Listing>,
    /// Code affiché par l'autre poste, puis ce qu'il en est advenu.
    guest: String,
    answer: Option<Result<(), String>>,
    /// Réglage de la box déplié.
    by_box: bool,
    /// Montre aussi les autres façons d'entrer.
    more: bool,
    target: String,
    error: String,
    settings: Option<SettingsForm>,
    logo: Option<egui::TextureHandle>,
}

#[derive(Default)]
struct SettingsForm {
    password: String,
    relay: String,
    relay_key: String,
    message: String,
}

impl Home {
    pub fn new() -> Result<Self> {
        let cfg = Config::load()?;
        let lock = crate::single_instance(&cfg)?;
        let (tx, rx) = channel();
        Ok(Self {
            cfg,
            rt: vifdesk_engine::runtime()?,
            lock,
            freed: None,
            host: None,
            temporary: auth::random_password(),
            tx,
            rx,
            waker: None,
            sessions: BTreeMap::new(),
            received: None,
            relay: None,
            internet: None,
            invite: None,
            listing: None,
            guest: String::new(),
            answer: None,
            by_box: false,
            more: false,
            target: String::new(),
            error: String::new(),
            settings: None,
            logo: None,
        })
    }

    /// Attend la fin du processus qui partage ce poste, pour prendre le relais. Sans cela, l'accueil
    /// montrerait une adresse où plus personne ne répond.
    fn wait_turn(&mut self) {
        let Some(waker) = self.waker.clone() else { return };
        let (tx, rx) = channel();
        self.freed = Some(rx);
        let cfg = self.cfg.clone();
        std::thread::spawn(move || match crate::lock_file(&cfg).and_then(|f| f.lock().map(|()| f)) {
            Ok(f) => {
                let _ = tx.send(f);
                waker.wake();
            }
            Err(e) => log::warn!("relais du partage impossible : {e}"),
        });
    }

    fn secrets(&self) -> Vec<Secret> {
        std::iter::once(Secret::new(&self.temporary)).chain(self.cfg.password()).collect()
    }

    fn share(&mut self) {
        if self.lock.is_none() {
            return;
        }
        self.host = None;
        self.sessions.clear();
        self.relay = None;
        self.internet = None;
        self.invite = None;
        self.listing = None;
        self.answer = None;
        let _guard = self.rt.enter();
        let (tx, waker) = (Mutex::new(self.tx.clone()), self.waker.clone());
        let host = Host::start(crate::host_options(&self.cfg, self.secrets()), move |e| {
            let _ = tx.lock().unwrap().send(e);
            if let Some(w) = &waker {
                w.wake();
            }
        });
        match host {
            Ok(h) => self.host = Some(h),
            Err(e) => self.error = format!("Partage impossible : {e:#}"),
        }
    }

    fn connect(&mut self, target: &str) {
        self.error.clear();
        let run = target.parse::<Target>().and_then(|t| {
            let exe = std::env::current_exe()?;
            Ok(std::process::Command::new(exe).arg("view").arg(t.to_string()).spawn()?)
        });
        match run {
            // Le processus est attendu à part, pour ne pas laisser de zombie sous Linux.
            Ok(mut child) => drop(std::thread::spawn(move || child.wait())),
            Err(e) => self.error = format!("{e:#}"),
        }
    }

    fn this_desk(&mut self, ui: &mut egui::Ui) {
        let id = self.cfg.id.to_string();
        ui.horizontal(|ui| {
            ui.heading("Ce poste");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(theme::muted(if self.sessions.is_empty() { "Personne ne le contrôle" } else { "Contrôlé en ce moment" }));
            });
        });
        ui.label(theme::muted("Identifiant"));
        ui.horizontal(|ui| {
            ui.label(theme::strong(&id, 34.0).color(theme::ACCENT));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| theme::copy_button(ui, &id, "Copier l'identifiant"));
        });
        if self.lock.is_none() {
            theme::status(ui, theme::ACCENT, "Un autre Vifdesk ouvert partage déjà ce poste. Cette fenêtre prendra le relais dès qu'il sera fermé.");
            self.internet = self.cfg.noted_hosting();
            self.hosting(ui);
            return;
        }
        ui.label(theme::muted("Mot de passe, valable jusqu'à la fermeture"));
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new(&self.temporary).monospace().size(20.0));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if theme::icon_button(ui, icon::REFRESH, "Changer de mot de passe").clicked() {
                    self.temporary = auth::random_password();
                    if let Some(h) = &self.host {
                        h.set_secrets(self.secrets());
                    }
                }
                theme::copy_button(ui, &self.temporary, "Copier le mot de passe");
            });
        });
        self.hosting(ui);
        if self.cfg.relay.is_empty() {
            return;
        }
        match &self.relay {
            Some((true, _)) => theme::status(ui, theme::ACCENT, &format!("Joignable par identifiant via {}", self.cfg.relay)),
            Some((false, why)) => theme::status(ui, theme::DANGER, &format!("Serveur de mise en relation : {why}")),
            None => theme::status(ui, theme::MUTED, "Connexion au serveur de mise en relation"),
        }
    }

    /// Accès par Internet hébergé par ce poste.
    fn hosting(&mut self, ui: &mut egui::Ui) {
        ui.separator();
        let on = self.cfg.internet;
        let mut flip = false;
        ui.horizontal(|ui| {
            ui.label(theme::strong("Héberger l'accès par Internet", 14.5));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                flip = theme::switch(ui, on, "Héberger l'accès par Internet");
            });
        });
        if flip && self.save(|c| c.internet = !on) {
            self.internet = None;
            self.invite = None;
            self.listing = None;
            self.answer = None;
            self.cfg.note_hosting(None);
            if let Some(h) = &self.host {
                h.set_internet(!on);
            }
        }
        if !self.cfg.internet {
            theme::status(ui, theme::MUTED, "Joignable sur le réseau local seulement. L'activer permet d'entrer par Internet avec l'identifiant et le mot de passe : \
                 l'adresse de ce PC est alors inscrite, chiffrée, dans un annuaire public (réseau BitTorrent).");
            return;
        }
        // Sans chemin d'entrée, l'inscription ne sert à rien : la suite explique alors ce qui manque.
        let way = matches!(self.invite, Some(Invite::Code(_))) || matches!(self.internet, Some(Hosting::Open(_)));
        if self.host.is_some() {
            match &self.listing {
                Some(Listing::Listed) if way => {
                    theme::status(ui, theme::ACCENT, "Prêt pour Internet : l'identifiant et le mot de passe ci-dessus suffisent.");
                    let text = if self.more { "Masquer les autres moyens" } else { "Autres moyens d'entrer" };
                    if theme::button(ui, icon::SETTINGS, text).clicked() {
                        self.more = !self.more;
                    }
                    if !self.more {
                        return;
                    }
                }
                Some(Listing::Unlisted(why)) => {
                    theme::status(ui, theme::MUTED, &format!("Pas encore trouvable par son identifiant : {why}."));
                }
                _ if self.internet.is_some() && self.invite.is_none() || way => {
                    theme::status(ui, theme::MUTED, "Inscription dans l'annuaire public, quelques secondes");
                    return;
                }
                _ => {}
            }
        }
        // La box n'a rien ouvert d'elle-même : l'invitation d'abord, son réglage pour qui le demande.
        let closed = match self.internet {
            Some(Hosting::Open(_)) => false,
            None | Some(Hosting::Opening) => self.invite.is_some(),
            _ => true,
        };
        if closed && self.host.is_some() {
            let ready = self.invitation(ui);
            let mut copy = false;
            ui.horizontal(|ui| {
                if ready && theme::button(ui, icon::SETTINGS, if self.by_box { "Masquer la box" } else { "Passer par la box" }).clicked() {
                    self.by_box = !self.by_box;
                }
                copy = theme::button(ui, icon::COPY, "Copier le diagnostic").on_hover_text("À coller dans un message d'aide. Aucun mot de passe.").clicked();
            });
            if let (true, Some(h)) = (copy, &self.host) {
                ui.ctx().copy_text(format!("Vifdesk {}, {}\n{}", crate::version(), std::env::consts::OS, h.diagnostic()));
            }
            if ready && !self.by_box {
                return;
            }
        }
        let show = |ui: &mut egui::Ui, address: &str, color| {
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new(address).monospace().size(18.0).color(color));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    theme::copy_button(ui, address, "Copier l'adresse Internet");
                });
            });
        };
        match &self.internet {
            None | Some(Hosting::Opening) => {
                theme::status(ui, theme::MUTED, "Vérification de la box");
                if self.lock.is_none() {
                    // L'état vient d'un autre processus : le relire jusqu'à la réponse de la box.
                    ui.ctx().request_repaint_after(std::time::Duration::from_secs(1));
                }
            }
            Some(Hosting::Open(address)) => {
                show(ui, address, theme::ACCENT);
                theme::status(ui, theme::ACCENT, "Accès ouvert. Adresse à saisir sur l'autre poste, depuis l'extérieur.");
            }
            Some(Hosting::Unsure { address, why }) => {
                show(ui, address, theme::TEXT);
                theme::status(ui, theme::MUTED, why);
            }
            Some(Hosting::Failed(why)) => theme::status(ui, theme::DANGER, why),
        }
        if let (Some(Hosting::Unsure { .. } | Hosting::Failed(_)), Some(h)) = (&self.internet, &self.host) {
            let again = theme::button(ui, icon::REFRESH, "Vérifier à nouveau").clicked();
            // Le port était pris au lancement : il est peut-être libre maintenant.
            if again && h.port() != self.cfg.port {
                self.share();
            } else if again {
                h.check_internet();
            }
        }
    }

    /// Entrée sans toucher à la box. Faux si ce moyen ne marche pas ici.
    fn invitation(&mut self, ui: &mut egui::Ui) -> bool {
        let code = match &self.invite {
            Some(Invite::Code(c)) => c.clone(),
            Some(Invite::Closed(why)) => {
                theme::status(ui, theme::MUTED, why);
                return false;
            }
            None => {
                theme::status(ui, theme::MUTED, "Préparation du code d'invitation");
                return true;
            }
        };
        ui.label(theme::muted("1. Code d'invitation, à saisir sur l'autre PC"));
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new(&code).monospace().size(20.0).color(theme::ACCENT));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| theme::copy_button(ui, &code, "Copier l'invitation"));
        });
        ui.label(theme::muted("2. La première fois, l'autre PC affiche un code à son tour"));
        let mut go = false;
        ui.allocate_ui_with_layout(egui::vec2(ui.available_width(), 38.0), egui::Layout::right_to_left(egui::Align::Center), |ui| {
            go = theme::primary(ui, icon::CHECK, "Laisser entrer").clicked();
            let edit = egui::TextEdit::singleline(&mut self.guest).hint_text("Code de l'autre poste");
            let field = theme::field(ui, icon::KEY, ui.available_width(), edit);
            go |= field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
        });
        if let (true, Some(h)) = (go, &self.host) {
            self.answer = Some(h.let_in(&self.guest).map_err(|e| format!("{e:#}")));
            if let Some(Ok(())) = self.answer {
                self.guest.clear();
            }
        }
        match &self.answer {
            Some(Ok(())) => theme::status(ui, theme::ACCENT, "Porte ouverte à ce poste : la connexion se fait dans les secondes qui suivent."),
            Some(Err(why)) => theme::status(ui, theme::DANGER, why),
            None => {}
        }
        true
    }

    fn other_desk(&mut self, ui: &mut egui::Ui) {
        // Même hauteur de ligne que le titre voisin.
        ui.horizontal(|ui| ui.heading("Contrôler un autre poste"));
        let mut go = None;
        ui.label(theme::muted("Identifiant à 9 chiffres, code d'invitation ou adresse"));
        ui.allocate_ui_with_layout(egui::vec2(ui.available_width(), 38.0), egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let click = theme::primary(ui, icon::ARROW, "Connecter").clicked();
            let edit = egui::TextEdit::singleline(&mut self.target).hint_text("123 456 789");
            let field = theme::field(ui, icon::MONITOR, ui.available_width(), edit);
            if click || field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                go = Some(self.target.clone());
            }
        });
        if !self.error.is_empty() {
            theme::status(ui, theme::DANGER, &self.error);
        }
        ui.add_space(6.0);
        if self.cfg.recent.is_empty() {
            ui.add_space((ui.available_height() / 2.0 - 60.0).max(0.0));
            ui.vertical_centered(|ui| {
                ui.label(theme::glyph(icon::MONITOR, 34.0, theme::LINE));
                ui.label(theme::muted("Les postes déjà contrôlés apparaîtront ici."));
            });
        } else {
            ui.label(theme::muted("Postes récents"));
        }
        let mut forget: Option<Recent> = None;
        theme::scroll().show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 6.0;
            for r in &self.cfg.recent {
                let line = theme::row(ui, icon::MONITOR, &r.name, &r.target, 48.0);
                let place = egui::Rect::from_center_size(egui::pos2(line.rect.right() - 25.0, line.rect.center().y), egui::vec2(34.0, 34.0));
                let mut side = ui.new_child(egui::UiBuilder::new().id_salt(&r.target).max_rect(place));
                if theme::icon_button(&mut side, icon::CLOSE, "Oublier ce poste").clicked() {
                    forget = Some(r.clone());
                } else if line.clicked() {
                    go = Some(r.target.clone());
                }
            }
        });
        if let Some(r) = forget {
            self.save(|c| c.forget(&r.target));
        }
        if let Some(t) = go {
            self.connect(&t);
        }
    }

    /// Un contrôle en cours passe avant tout le reste, et se coupe d'un clic.
    fn controlled(&self, ui: &mut egui::Ui) {
        for (id, who) in &self.sessions {
            let frame = theme::card().fill(theme::CHOSEN).stroke(egui::Stroke::new(1.0, theme::ACCENT));
            frame.inner_margin(egui::Margin::symmetric(16, 8)).show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(theme::glyph(icon::HAND, 18.0, theme::ACCENT));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if theme::danger(ui, icon::CLOSE, "Déconnecter", true).clicked() {
                            if let Some(h) = &self.host {
                                h.disconnect(*id);
                            }
                        }
                        ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                            ui.add(egui::Label::new(theme::strong(format!("{who} contrôle ce poste"), 14.5)).truncate());
                        });
                    });
                });
            });
        }
    }

    fn received(&mut self, ui: &mut egui::Ui) {
        let Some((text, first)) = &self.received else { return };
        let mut close = false;
        theme::card().inner_margin(egui::Margin::symmetric(16, 8)).show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(theme::glyph(icon::DOWNLOAD, 18.0, theme::ACCENT));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    close = theme::icon_button(ui, icon::CLOSE, "Fermer").clicked();
                    if theme::button(ui, icon::FOLDER, "Ouvrir le dossier").clicked() {
                        platform::files::reveal(first);
                    }
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        ui.add(egui::Label::new(theme::strong(text, 14.5)).truncate());
                    });
                });
            });
        });
        if close {
            self.received = None;
        }
    }

    fn save(&mut self, f: impl FnOnce(&mut Config)) -> bool {
        match Config::update(f) {
            Ok(c) => {
                self.cfg = c;
                true
            }
            Err(e) => {
                self.error = format!("Réglage non enregistré : {e:#}");
                false
            }
        }
    }

    fn settings(&mut self, ui: &mut egui::Ui) {
        let Some(mut f) = self.settings.take() else { return };
        let mut open = true;
        let shown = egui::Modal::new(egui::Id::unique("reglages")).frame(theme::card()).show(ui.ctx(), |ui| {
            ui.set_width(420.0);
            ui.horizontal(|ui| {
                ui.heading("Réglages");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    open = !theme::icon_button(ui, icon::CLOSE, "Fermer les réglages").clicked();
                });
            });
            ui.separator();
            theme::section(ui, icon::KEY, "Accès permanent", "Pour prendre le contrôle sans personne devant ce poste.");
            let hint = if self.cfg.has_password() { "Défini. Nouveau mot de passe" } else { "Nouveau mot de passe" };
            theme::field(ui, "", f32::INFINITY, egui::TextEdit::singleline(&mut f.password).password(true).hint_text(hint));
            ui.horizontal(|ui| {
                if theme::button(ui, icon::CHECK, "Définir").clicked() {
                    if f.password.chars().count() < auth::MIN_PASSWORD {
                        f.message = format!("{} caractères au minimum.", auth::MIN_PASSWORD);
                    } else {
                        let p = std::mem::take(&mut f.password);
                        if self.save(|c| c.set_password(Some(&p))) {
                            f.message = "Mot de passe permanent défini.".into();
                        }
                    }
                }
                if self.cfg.has_password()
                    && theme::danger(ui, icon::TRASH, "Supprimer", true).clicked()
                    && self.save(|c| c.set_password(None))
                {
                    f.message = "Accès permanent supprimé.".into();
                }
            });
            if let Some(h) = &self.host {
                if !f.message.is_empty() {
                    h.set_secrets(self.secrets());
                }
            }
            ui.separator();
            theme::section(
                ui,
                icon::SERVER,
                "Serveur de mise en relation",
                "Facultatif : votre serveur vifdesk-relay, quand la box ne permet pas l'hébergement.",
            );
            theme::field(ui, icon::GLOBE, f32::INFINITY, egui::TextEdit::singleline(&mut f.relay).hint_text("Adresse, par exemple exemple.fr"));
            let key = egui::TextEdit::singleline(&mut f.relay_key).password(true).hint_text("Clé du serveur");
            theme::field(ui, icon::KEY, f32::INFINITY, key);
            if theme::button(ui, icon::CHECK, "Enregistrer").clicked() {
                let (r, k) = (f.relay.trim().to_owned(), f.relay_key.trim().to_owned());
                if self.save(|c| (c.relay, c.relay_key) = (r, k)) {
                    f.message = "Serveur enregistré.".into();
                    self.share();
                }
            }
            if !f.message.is_empty() {
                theme::status(ui, theme::ACCENT, &f.message);
            }
            ui.add_space(4.0);
            ui.label(theme::muted(format!("Version {}", crate::version())));
        });
        // Un clic à côté ne ferme pas : une saisie en cours serait perdue.
        open &= !shown.response.ctx.input(|i| i.key_pressed(egui::Key::Escape));
        if open {
            self.settings = Some(f);
        }
    }
}

impl View for Home {
    fn start(&mut self, ctx: &egui::Context, waker: Waker) {
        let image = egui::ColorImage::from_rgba_unmultiplied([96, 96], &icon_rgba(96));
        self.logo = Some(ctx.load_texture("logo", image, egui::TextureOptions::LINEAR));
        self.waker = Some(waker);
        if self.lock.is_none() {
            self.wait_turn();
        }
        self.share();
    }

    fn woken(&mut self) {
        if let Some(f) = self.freed.as_ref().and_then(|rx| rx.try_recv().ok()) {
            (self.lock, self.freed) = (Some(f), None);
            if let Ok(c) = Config::load() {
                self.cfg = c;
            }
            self.share();
        }
    }

    fn event(&mut self, ev: &WindowEvent, _: &Window) -> bool {
        if let WindowEvent::Focused(true) = ev {
            // Une visionneuse a pu ajouter un poste récent.
            if let Ok(c) = Config::load() {
                self.cfg = c;
            }
        }
        false
    }

    fn ui(&mut self, ui: &mut egui::Ui, win: &Window) {
        while let Ok(e) = self.rx.try_recv() {
            match e {
                HostEvent::Relay { online, detail } => self.relay = Some((online, detail)),
                HostEvent::Internet(s) => {
                    self.cfg.note_hosting(Some(&s));
                    self.internet = Some(s);
                }
                HostEvent::Invite(i) => self.invite = Some(i),
                HostEvent::Listing(l) => self.listing = Some(l),
                HostEvent::Guest(at) => drop(self.save(|c| c.remember_guest(at))),
                HostEvent::SessionStarted { session, name, addr } => {
                    self.answer = None;
                    self.sessions.insert(session, format!("{name} ({})", addr.ip()));
                    // Un contrôle à distance ne doit jamais passer inaperçu.
                    win.request_user_attention(Some(winit::window::UserAttentionType::Informational));
                }
                HostEvent::Received { session, count, first } => {
                    let who = self.sessions.get(&session).map_or("l'autre poste", String::as_str);
                    let what = if count > 1 { format!("{count} fichiers reçus") } else { "1 fichier reçu".into() };
                    self.received = Some((format!("{what} de {who}, dans Téléchargements"), first));
                }
                HostEvent::SessionEnded { session } => drop(self.sessions.remove(&session)),
            }
        }
        egui::CentralPanel::default().frame(egui::Frame::new().fill(theme::BG).inner_margin(20)).show(ui, |ui| {
            ui.horizontal(|ui| {
                if let Some(logo) = &self.logo {
                    ui.image((logo.id(), egui::vec2(28.0, 28.0)));
                }
                ui.label(theme::strong("Vifdesk", 20.0));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if theme::button(ui, icon::SETTINGS, "Réglages").clicked() {
                        self.settings = Some(SettingsForm {
                            relay: self.cfg.relay.clone(),
                            relay_key: self.cfg.relay_key.clone(),
                            ..Default::default()
                        });
                    }
                });
            });
            ui.add_space(6.0);
            self.controlled(ui);
            self.received(ui);
            ui.spacing_mut().item_spacing.x = 16.0;
            ui.columns(2, |c| {
                // Marges et bord de la carte.
                let h = c[0].available_height() - 42.0;
                for (i, ui) in c.iter_mut().enumerate() {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    theme::card().show(ui, |ui| {
                        ui.set_min_height(h);
                        ui.set_max_height(h);
                        ui.set_width(ui.available_width());
                        // Sans cela, les colonnes d'egui étirent les mots pour remplir chaque ligne.
                        ui.with_layout(egui::Layout::top_down(egui::Align::Min), |ui| {
                            if i == 0 {
                                theme::scroll().show(ui, |ui| self.this_desk(ui));
                            } else {
                                self.other_desk(ui);
                            }
                        });
                    });
                }
            });
        });
        self.settings(ui);
    }
}

pub fn options(cfg: &Config, secrets: Vec<Secret>) -> HostOptions {
    HostOptions {
        name: platform::hostname(),
        id: cfg.id,
        identity: cfg.identity(),
        port: cfg.port,
        secrets,
        relay: cfg.relay.clone(),
        relay_key: cfg.relay_key.clone(),
        internet: cfg.internet,
        memo: Some(cfg.path().with_file_name("box.txt")),
        peers: Some(cfg.peers()),
        guests: cfg.guests.clone(),
    }
}
