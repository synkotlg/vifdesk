//! Fenêtre d'accueil : partager ce poste, se connecter à un autre.

use crate::shell::{View, Waker};
use crate::theme;
use anyhow::Result;
use std::collections::BTreeMap;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Mutex;
use vifdesk_engine::client::Target;
use vifdesk_engine::config::{Config, Recent};
use vifdesk_engine::core::auth::{self, Secret};
use vifdesk_engine::host::{Host, HostEvent, HostOptions};
use vifdesk_engine::platform;
use winit::event::WindowEvent;
use winit::window::Window;

pub struct Home {
    cfg: Config,
    rt: tokio::runtime::Runtime,
    /// `None` : un autre processus Vifdesk partage déjà ce poste.
    lock: Option<std::fs::File>,
    host: Option<Host>,
    temporary: String,
    tx: Sender<HostEvent>,
    rx: Receiver<HostEvent>,
    waker: Option<Waker>,
    sessions: BTreeMap<u32, String>,
    relay: Option<(bool, String)>,
    target: String,
    error: String,
    settings: Option<SettingsForm>,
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
            host: None,
            temporary: auth::random_password(),
            tx,
            rx,
            waker: None,
            sessions: BTreeMap::new(),
            relay: None,
            target: String::new(),
            error: String::new(),
            settings: None,
        })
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
        ui.heading("Ce poste");
        let id = self.cfg.id.to_string();
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new(&id).size(30.0).color(theme::ACCENT).strong());
            if ui.button("Copier").clicked() {
                ui.ctx().copy_text(id.clone());
            }
        });
        if self.lock.is_none() {
            ui.label("Déjà partagé en arrière-plan par un autre processus Vifdesk.");
            return;
        }
        ui.label(theme::muted("Mot de passe temporaire, valable jusqu'à la fermeture"));
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new(&self.temporary).monospace().size(20.0));
            if ui.button("Copier").clicked() {
                ui.ctx().copy_text(self.temporary.clone());
            }
            if ui.button("Changer").clicked() {
                self.temporary = auth::random_password();
                if let Some(h) = &self.host {
                    h.set_secrets(self.secrets());
                }
            }
        });
        let (color, text) = match (&self.relay, self.cfg.relay.is_empty()) {
            (_, true) => (theme::MUTED, "Joignable sur le réseau local et par adresse".to_owned()),
            (Some((true, _)), _) => (theme::ACCENT, format!("Joignable par Internet via {}", self.cfg.relay)),
            (Some((false, why)), _) => (theme::DANGER, format!("Serveur de mise en relation : {why}")),
            (None, _) => (theme::MUTED, "Connexion au serveur de mise en relation".to_owned()),
        };
        ui.colored_label(color, text);
        ui.add_space(6.0);
        ui.separator();
        if self.sessions.is_empty() {
            ui.label(theme::muted("Personne ne contrôle ce poste."));
        }
        for (id, who) in &self.sessions {
            ui.horizontal(|ui| {
                ui.colored_label(theme::ACCENT, format!("{who} contrôle ce poste"));
                if ui.button("Déconnecter").clicked() {
                    if let Some(h) = &self.host {
                        h.disconnect(*id);
                    }
                }
            });
        }
    }

    fn other_desk(&mut self, ui: &mut egui::Ui) {
        ui.heading("Contrôler un autre poste");
        let mut go = None;
        ui.horizontal(|ui| {
            let field = egui::TextEdit::singleline(&mut self.target).hint_text("Identifiant ou adresse");
            let field = ui.add(field.desired_width(ui.available_width() - 118.0).margin(egui::vec2(10.0, 8.0)));
            let enter = field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            if ui.add(theme::primary("Connecter")).clicked() || enter {
                go = Some(self.target.clone());
            }
        });
        if !self.error.is_empty() {
            ui.colored_label(theme::DANGER, &self.error);
        }
        ui.add_space(6.0);
        let mut forget: Option<Recent> = None;
        if self.cfg.recent.is_empty() {
            ui.label(theme::muted("Les postes déjà contrôlés apparaîtront ici."));
        }
        egui::ScrollArea::vertical().show(ui, |ui| {
            for r in &self.cfg.recent {
                ui.horizontal(|ui| {
                    let text = format!("{}   {}", r.name, r.target);
                    let w = ui.available_width() - 84.0;
                    if ui.add_sized([w, 34.0], egui::Button::new(text).truncate()).clicked() {
                        go = Some(r.target.clone());
                    }
                    if ui.button("Oublier").clicked() {
                        forget = Some(r.clone());
                    }
                });
            }
        });
        if let Some(r) = forget {
            self.save(|c| c.forget(&r.target));
        }
        if let Some(t) = go {
            self.connect(&t);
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
        egui::Window::new("Réglages").open(&mut open).collapsible(false).resizable(false).default_width(400.0).show(
            ui.ctx(),
            |ui| {
                ui.strong("Accès permanent");
                ui.label(theme::muted("Pour prendre le contrôle sans personne devant ce poste."));
                ui.horizontal(|ui| {
                    let hint = if self.cfg.has_password() { "Défini. Nouveau mot de passe" } else { "Nouveau mot de passe" };
                    ui.add(egui::TextEdit::singleline(&mut f.password).password(true).hint_text(hint));
                    if ui.button("Définir").clicked() {
                        if f.password.chars().count() < auth::MIN_PASSWORD {
                            f.message = format!("{} caractères au minimum.", auth::MIN_PASSWORD);
                        } else {
                            let p = std::mem::take(&mut f.password);
                            if self.save(|c| c.set_password(Some(&p))) {
                                f.message = "Mot de passe permanent défini.".into();
                            }
                        }
                    }
                    if self.cfg.has_password() && ui.button("Supprimer").clicked() && self.save(|c| c.set_password(None)) {
                        f.message = "Accès permanent supprimé.".into();
                    }
                });
                if let Some(h) = &self.host {
                    if !f.message.is_empty() {
                        h.set_secrets(self.secrets());
                    }
                }
                ui.add_space(8.0);
                ui.strong("Accès par Internet");
                ui.label(theme::muted("Adresse de votre serveur vifdesk-relay. Vide : réseau local seulement."));
                egui::Grid::new("relais").num_columns(2).show(ui, |ui| {
                    ui.label("Serveur");
                    ui.add(egui::TextEdit::singleline(&mut f.relay).hint_text("exemple.fr").desired_width(260.0));
                    ui.end_row();
                    ui.label("Clé");
                    ui.add(egui::TextEdit::singleline(&mut f.relay_key).password(true).desired_width(260.0));
                    ui.end_row();
                });
                if ui.button("Enregistrer").clicked() {
                    let (r, k) = (f.relay.trim().to_owned(), f.relay_key.trim().to_owned());
                    if self.save(|c| (c.relay, c.relay_key) = (r, k)) {
                        f.message = "Serveur enregistré.".into();
                        self.share();
                    }
                }
                if !f.message.is_empty() {
                    ui.colored_label(theme::ACCENT, &f.message);
                }
            },
        );
        if open {
            self.settings = Some(f);
        }
    }
}

impl View for Home {
    fn start(&mut self, _: &egui::Context, waker: Waker) {
        self.waker = Some(waker);
        self.share();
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
                HostEvent::SessionStarted { session, name, addr } => {
                    self.sessions.insert(session, format!("{name} ({})", addr.ip()));
                    // Un contrôle à distance ne doit jamais passer inaperçu.
                    win.request_user_attention(Some(winit::window::UserAttentionType::Informational));
                }
                HostEvent::SessionEnded { session } => drop(self.sessions.remove(&session)),
            }
        }
        egui::CentralPanel::default().frame(egui::Frame::new().fill(theme::BG).inner_margin(20)).show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new("Vifdesk").size(20.0).strong());
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("Réglages").clicked() {
                        self.settings = Some(SettingsForm {
                            relay: self.cfg.relay.clone(),
                            relay_key: self.cfg.relay_key.clone(),
                            ..Default::default()
                        });
                    }
                });
            });
            ui.add_space(8.0);
            ui.columns(2, |c| {
                let h = c[0].available_height() - 42.0;
                for (i, ui) in c.iter_mut().enumerate() {
                    theme::card().show(ui, |ui| {
                        ui.set_min_height(h);
                        ui.set_width(ui.available_width());
                        if i == 0 {
                            self.this_desk(ui);
                        } else {
                            self.other_desk(ui);
                        }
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
    }
}
