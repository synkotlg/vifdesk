//! Fenêtre d'accueil : partager ce poste, se connecter à un autre.

use crate::full;
use crate::shell::{View, Waker};
use crate::theme::{self, icon};
use crate::rights;
use crate::setup::{self, Place, Wishes};
use crate::update::{self, Next, State, Updates};
use anyhow::Result;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use vifdesk_engine::client::Target;
use vifdesk_engine::config::{Access, Config, Recent};
use vifdesk_engine::core::auth::{self, Secret};
use vifdesk_engine::core::proto::Rights;
use vifdesk_engine::directory::Listing;
use vifdesk_engine::discovery;
use vifdesk_engine::door::{Entry, Invite};
use vifdesk_engine::card::CARD;
use vifdesk_engine::host::{Host, HostEvent};
use vifdesk_engine::platform;
use vifdesk_engine::update::Number;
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
    sessions: BTreeMap<u32, Guest>,
    /// Derniers fichiers reçus d'un invité : ce qui l'annonce, et l'un d'eux.
    received: Option<(String, PathBuf)>,
    relay: Option<(bool, String)>,
    access: Access,
    /// Code affiché par l'autre poste, puis ce qu'il en est advenu.
    guest: String,
    answer: Option<Result<(), String>>,
    /// Montre aussi le code d'invitation.
    more: bool,
    target: String,
    error: String,
    settings: Option<SettingsForm>,
    /// Accès complet, et le changement en cours : il attend la confirmation demandée par Windows.
    full: full::State,
    changing: Option<Receiver<Result<(), String>>>,
    /// Le programme installé prend la suite.
    leaving: bool,
    /// Une autre session Windows est affichée : son agent partage le poste à notre place.
    away: bool,
    moves: Option<Receiver<bool>>,
    /// Poste récent en cours de modification : comment le joindre, et son nom.
    editing: Option<(String, String)>,
    waking: Option<Waking>,
    /// Absent si ce programme ne se met pas à jour, ou si un autre Vifdesk ouvert s'en occupe.
    updates: Option<Updates>,
    /// La personne a demandé la nouvelle version sans attendre.
    asked: bool,
    /// Vient de remplacer une version plus ancienne : le dire une fois.
    renewed: bool,
    /// Visionneuses ouvertes d'ici.
    viewers: Arc<AtomicUsize>,
}

/// Poste à qui l'on a demandé de s'allumer.
struct Waking {
    name: String,
    /// `None` : son adresse ne permet pas de savoir s'il s'est allumé.
    answer: Option<Receiver<bool>>,
    awake: Option<bool>,
}

/// Temps laissé à un poste pour s'allumer.
const BOOT: Duration = Duration::from_secs(150);

/// Sans un geste pendant ce temps, personne n'est devant ce poste : la fenêtre peut se fermer et se rouvrir.
const AWAY: Duration = Duration::from_secs(300);

/// Poste connecté à celui-ci.
struct Guest {
    who: String,
    /// Faux : il échange seulement des fichiers.
    control: bool,
    rights: Rights,
}

#[derive(Default)]
struct SettingsForm {
    password: String,
    relay: String,
    relay_key: String,
    message: String,
    /// Ce programme est-il celui qui est installé ? Rien si ce système n'est pas concerné. Demandé à Windows une seule fois.
    installed: Option<bool>,
    desktop: bool,
    startup: bool,
}

impl Home {
    /// `temporary` : mot de passe à garder, après une mise à jour.
    pub fn new(temporary: Option<String>) -> Result<Self> {
        let cfg = Config::load()?;
        let lock = crate::single_instance(&cfg)?;
        let (tx, rx) = channel();
        Ok(Self {
            cfg,
            rt: vifdesk_engine::runtime()?,
            lock,
            freed: None,
            host: None,
            renewed: temporary.is_some(),
            temporary: temporary.unwrap_or_else(auth::random_password),
            tx,
            rx,
            waker: None,
            sessions: BTreeMap::new(),
            received: None,
            relay: None,
            access: Access::default(),
            guest: String::new(),
            answer: None,
            more: false,
            target: String::new(),
            error: String::new(),
            settings: None,
            full: full::state(),
            changing: None,
            leaving: false,
            away: false,
            moves: None,
            editing: None,
            waking: None,
            updates: None,
            asked: false,
            viewers: Arc::default(),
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

    /// Guette les changements de session Windows.
    fn follow(&mut self) {
        let Some(waker) = self.waker.clone() else { return };
        let (tx, rx) = channel();
        self.moves = Some(rx);
        let mut away = self.away;
        std::thread::spawn(move || loop {
            std::thread::sleep(Duration::from_secs(1));
            let now = platform::agent::displaced();
            if now != away {
                away = now;
                if tx.send(now).is_err() {
                    return;
                }
                waker.wake();
            }
        });
    }

    fn secrets(&self) -> Vec<Secret> {
        std::iter::once(Secret::new(&self.temporary)).chain(self.cfg.password()).collect()
    }

    fn share(&mut self) {
        if self.lock.is_none() || self.away {
            return;
        }
        self.host = None;
        self.sessions.clear();
        self.relay = None;
        self.access = Access::default();
        self.cfg.note_access(&self.access);
        self.answer = None;
        crate::announce(&self.cfg);
        let _guard = self.rt.enter();
        if self.updates.is_none() {
            if let Some(w) = self.waker.clone() {
                self.updates = Updates::start(!self.cfg.no_update, move || w.wake());
            }
        }
        let (tx, waker, updates) = (Mutex::new(self.tx.clone()), self.waker.clone(), self.updates.clone());
        let host = Host::start(self.cfg.host_options(self.secrets()), move |e| {
            if let (HostEvent::Newer, Some(u)) = (&e, &updates) {
                // Sans passer par la fenêtre, qui ne lit rien tant qu'elle est réduite.
                return u.called();
            }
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

    /// `verb` : `view` pour contrôler, `files` pour échanger des fichiers.
    fn connect(&mut self, target: &str, verb: &str) {
        self.error.clear();
        self.waking = None;
        let run = target.parse::<Target>().and_then(|t| {
            let exe = std::env::current_exe()?;
            Ok(std::process::Command::new(exe).arg(verb).arg(t.to_string()).spawn()?)
        });
        match run {
            // Le processus est attendu à part, pour ne pas laisser de zombie sous Linux.
            Ok(mut child) => {
                let viewers = self.viewers.clone();
                viewers.fetch_add(1, Ordering::Relaxed);
                std::thread::spawn(move || {
                    let _ = child.wait();
                    viewers.fetch_sub(1, Ordering::Relaxed);
                });
            }
            Err(e) => self.error = format!("{e:#}"),
        }
    }

    /// Rallume un poste du même réseau, puis guette sa réponse.
    fn wake(&mut self, r: &Recent) {
        let Some(waker) = self.waker.clone() else { return };
        let (tx, rx) = channel();
        let id = match r.target.parse() {
            Ok(Target::Id(id)) => Some(id),
            _ => None,
        };
        self.waking = Some(Waking { name: r.shown().into(), answer: id.map(|_| rx), awake: None });
        let cards = r.cards.clone();
        self.rt.spawn(async move {
            let end = tokio::time::Instant::now() + BOOT;
            let mut awake = false;
            // Le signal n'a pas d'accusé de réception : il part plusieurs fois.
            for n in 0.. {
                if n < 5 {
                    log::info!("signal d'allumage : {} envois", discovery::wake(&cards).await);
                }
                match id {
                    Some(id) => awake = matches!(discovery::find(id).await, Ok(Some(_))),
                    None => tokio::time::sleep(Duration::from_secs(1)).await,
                }
                if awake || tokio::time::Instant::now() > end || id.is_none() && n == 5 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            let _ = tx.send(awake);
            waker.wake();
        });
    }

    fn waking(&mut self, ui: &mut egui::Ui) {
        let Some(w) = &mut self.waking else { return };
        if let Some(a) = w.answer.as_ref().and_then(|rx| rx.try_recv().ok()) {
            w.awake = Some(a);
        }
        let name = &w.name;
        let help = "L'allumage ne marche que depuis le même réseau, sur un PC branché dont la carte réseau accepte le « Wake-on-LAN ».";
        match (&w.answer, w.awake) {
            (_, Some(true)) => theme::status(ui, theme::ACCENT, &format!("{name} est allumé.")),
            (_, Some(false)) => theme::status(ui, theme::DANGER, &format!("{name} ne répond pas. {help}")),
            (Some(_), None) => theme::status(ui, theme::MUTED, &format!("Signal d'allumage envoyé à {name}. Attente de sa réponse, deux minutes au plus.")),
            (None, None) => theme::status(ui, theme::MUTED, &format!("Signal d'allumage envoyé à {name}. {help}")),
        }
    }

    fn this_desk(&mut self, ui: &mut egui::Ui) {
        let id = self.cfg.id.to_string();
        ui.horizontal(|ui| {
            ui.heading("Ce poste");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if theme::icon_button(ui, icon::SETTINGS, "Réglages").clicked() {
                    self.settings = Some(SettingsForm {
                        relay: self.cfg.relay.clone(),
                        relay_key: self.cfg.relay_key.clone(),
                        installed: (setup::place() != Place::Impossible).then(setup::here),
                        desktop: setup::on_desktop(),
                        startup: setup::at_startup(),
                        ..Default::default()
                    });
                }
                ui.label(theme::muted(match self.sessions.values().map(|g| g.control).max() {
                    None => "Personne ne le contrôle",
                    Some(true) => "Contrôlé en ce moment",
                    Some(false) => "Échange de fichiers en cours",
                }));
            });
        });
        ui.label(theme::muted("Identifiant"));
        ui.horizontal(|ui| {
            ui.label(theme::strong(&id, 34.0).color(theme::ACCENT));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| theme::copy_button(ui, &id, "Copier l'identifiant"));
        });
        if self.lock.is_none() {
            theme::status(ui, theme::ACCENT, "Un autre Vifdesk ouvert partage déjà ce poste. Cette fenêtre prendra le relais dès qu'il sera fermé.");
            self.internet(ui);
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
        self.internet(ui);
        if self.cfg.relay.is_empty() {
            return;
        }
        match &self.relay {
            Some((true, _)) => theme::status(ui, theme::ACCENT, &format!("Joignable par identifiant via {}", self.cfg.relay)),
            Some((false, why)) => theme::status(ui, theme::DANGER, &format!("Serveur de mise en relation : {why}")),
            None => theme::status(ui, theme::MUTED, "Connexion au serveur de mise en relation"),
        }
    }

    /// Entrée par Internet, et ce qui manque quand elle n'est pas prête.
    fn internet(&mut self, ui: &mut egui::Ui) {
        ui.separator();
        let on = self.cfg.internet;
        let mut flip = false;
        ui.horizontal(|ui| {
            ui.label(theme::strong("Accès par Internet", 14.5));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                flip = theme::switch(ui, on, "Accès par Internet");
            });
        });
        if flip && self.save(|c| c.internet = !on) {
            self.access = Access::default();
            self.answer = None;
            if let Some(h) = &self.host {
                self.cfg.note_access(&self.access);
                h.set_internet(!on);
            }
        }
        if !self.cfg.internet {
            theme::status(ui, theme::MUTED, "Joignable sur le réseau local seulement. L'activer permet d'entrer par Internet avec l'identifiant et le mot de passe : \
                 l'adresse de ce PC est alors inscrite, chiffrée, dans un annuaire public (réseau BitTorrent).");
            return;
        }
        if self.host.is_none() {
            // L'état vient d'un autre processus, qui ne prévient pas de ses changements.
            self.access = self.cfg.noted_access();
            ui.ctx().request_repaint_after(std::time::Duration::from_secs(if self.access.ready() { 20 } else { 1 }));
        }
        match (&self.access.listing, &self.access.invite) {
            (_, Some(Invite::Closed(why))) => theme::status(ui, theme::DANGER, why),
            (Some(Listing::Listed), Some(_)) => {
                theme::status(ui, theme::ACCENT, "Prêt pour Internet : l'identifiant et le mot de passe ci-dessus suffisent.");
                let text = if self.more { "Masquer le code d'invitation" } else { "Code d'invitation" };
                if theme::button(ui, icon::KEY, text).on_hover_text("En secours, si l'identifiant ne suffit pas").clicked() {
                    self.more = !self.more;
                }
                if !self.more {
                    return;
                }
            }
            (Some(Listing::Unlisted(why)), _) => {
                // Court une fois le code saisi : la suite doit tenir dans la fenêtre.
                theme::status(ui, theme::MUTED, &match &self.answer {
                    Some(_) => "Pas encore trouvable par son identifiant.".into(),
                    None => format!("Pas encore trouvable par son identifiant : {why}. En attendant, le code d'invitation fonctionne."),
                });
            }
            _ => {
                theme::status(ui, theme::MUTED, "Inscription dans l'annuaire public, quelques secondes");
                return;
            }
        }
        self.invitation(ui);
    }

    /// Entrée sans passer par l'annuaire : les deux personnes se donnent un code.
    fn invitation(&mut self, ui: &mut egui::Ui) {
        let Some(code) = self.access.code().map(str::to_owned) else { return };
        ui.label(theme::muted("1. Code d'invitation, à saisir sur l'autre PC"));
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new(&code).monospace().size(20.0).color(theme::ACCENT));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| theme::copy_button(ui, &code, "Copier l'invitation"));
        });
        // Seul le Vifdesk qui partage ce poste peut laisser entrer quelqu'un.
        if self.host.is_none() {
            return;
        }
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
        // Avant le message, qui le pousserait hors de la fenêtre au moment où il sert.
        if let Some(h) = &self.host {
            if theme::button(ui, icon::COPY, "Copier le diagnostic").on_hover_text("À coller dans un message d'aide. Aucun mot de passe.").clicked() {
                ui.ctx().copy_text(format!("Vifdesk {}, {}\n{}", crate::version(), std::env::consts::OS, h.diagnostic()));
            }
        }
        match &self.answer {
            Some(Ok(())) => match self.host.as_ref().and_then(|h| h.entry()) {
                Some((Entry::Entered, _)) => theme::status(ui, theme::ACCENT, "L'autre PC est entré."),
                Some((Entry::Arrived, _)) => {
                    theme::status(ui, theme::ACCENT, "L'autre PC est arrivé. Il lui reste à donner le bon mot de passe.")
                }
                Some((Entry::Stuck, _)) if self.access.ready() => theme::status(
                    ui,
                    theme::DANGER,
                    "L'autre PC n'est pas encore là. Essayez plutôt avec l'identifiant : il passe par un chemin de plus que le code. \
                     Même version de Vifdesk sur les deux PC.",
                ),
                Some((Entry::Stuck, _)) => theme::status(
                    ui,
                    theme::DANGER,
                    "L'autre PC n'est pas encore là. Après une minute, relancez la connexion là-bas, puis saisissez ici son nouveau code. \
                     Même version de Vifdesk sur les deux PC.",
                ),
                _ => {
                    ui.ctx().request_repaint_after(std::time::Duration::from_secs(1));
                    theme::status(ui, theme::MUTED, "Code accepté. En attente de l'autre PC, quelques secondes : gardez sa fenêtre ouverte.");
                }
            },
            Some(Err(why)) => theme::status(ui, theme::DANGER, why),
            None => {}
        }
    }

    fn other_desk(&mut self, ui: &mut egui::Ui) {
        // Même hauteur de ligne que le titre voisin.
        ui.horizontal(|ui| ui.heading("Un autre poste"));
        let mut go: Option<(String, &str)> = None;
        ui.label(theme::muted("Identifiant à 9 chiffres, code d'invitation ou adresse"));
        let field = theme::field(ui, icon::MONITOR, f32::INFINITY, egui::TextEdit::singleline(&mut self.target).hint_text("123 456 789"));
        if field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
            go = Some((self.target.clone(), "view"));
        }
        ui.horizontal(|ui| {
            if theme::primary(ui, icon::ARROW, "Contrôler").on_hover_text("Voir son écran et le piloter").clicked() {
                go = Some((self.target.clone(), "view"));
            }
            if theme::secondary(ui, icon::FILES, "Fichiers seulement").on_hover_text("Échanger des fichiers sans voir ni piloter son écran").clicked() {
                go = Some((self.target.clone(), "files"));
            }
        });
        if !self.error.is_empty() {
            theme::status(ui, theme::DANGER, &self.error);
        }
        self.waking(ui);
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
        let mut wake: Option<Recent> = None;
        let (mut edit, mut done) = (None, None);
        theme::scroll("postes").show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 6.0;
            for r in &self.cfg.recent {
                if let Some((_, name)) = self.editing.as_mut().filter(|e| e.0 == r.target) {
                    done = edit_recent(ui, r, name);
                    continue;
                }
                let room = if r.cards.is_empty() { 86.0 } else { 122.0 };
                let line = theme::row(ui, icon::MONITOR, r.shown(), &r.target, room);
                let place = egui::Rect::from_min_max(egui::pos2(line.rect.right() - room + 6.0, line.rect.top()), line.rect.max - egui::vec2(8.0, 0.0));
                let layout = egui::Layout::right_to_left(egui::Align::Center);
                let mut side = ui.new_child(egui::UiBuilder::new().id_salt(&r.target).max_rect(place).layout(layout));
                side.spacing_mut().item_spacing.x = 2.0;
                if theme::icon_button(&mut side, icon::PENCIL, "Renommer ou oublier ce poste").clicked() {
                    edit = Some((r.target.clone(), r.shown().to_owned()));
                } else if !r.cards.is_empty() && theme::icon_button(&mut side, icon::POWER, "Allumer ce poste, s'il est sur le même réseau que celui-ci").clicked() {
                    wake = Some(r.clone());
                } else if theme::icon_button(&mut side, icon::FILES, "Échanger des fichiers, sans son écran").clicked() {
                    go = Some((r.target.clone(), "files"));
                } else if line.on_hover_text("Contrôler ce poste").clicked() {
                    go = Some((r.target.clone(), "view"));
                }
            }
        });
        if edit.is_some() {
            self.editing = edit;
        }
        if let Some(r) = wake {
            self.wake(&r);
        }
        if let (Some(e), Some((target, name))) = (done, &self.editing) {
            let (target, name) = (target.clone(), name.clone());
            self.editing = None;
            match e {
                Edit::Rename => drop(self.save(|c| c.rename(&target, &name))),
                Edit::Forget => drop(self.save(|c| c.forget(&target))),
                Edit::Nothing => {}
            }
        }
        if let Some((t, verb)) = go {
            self.connect(&t, verb);
        }
    }

    /// Une connexion en cours passe avant tout le reste : chaque autorisation se retire et se rend d'un clic.
    fn controlled(&mut self, ui: &mut egui::Ui) {
        for (id, g) in &mut self.sessions {
            let frame = theme::card().fill(theme::CHOSEN).stroke(egui::Stroke::new(1.0, theme::ACCENT));
            frame.inner_margin(egui::Margin::symmetric(16, 8)).show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(theme::glyph(if g.control { icon::HAND } else { icon::FILES }, 18.0, theme::ACCENT));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if theme::danger(ui, icon::CLOSE, "Déconnecter", true).clicked() {
                            if let Some(h) = &self.host {
                                h.disconnect(*id);
                            }
                        }
                        ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                            let does = if g.control { "contrôle ce poste" } else { "échange des fichiers, sans voir l'écran" };
                            ui.add(egui::Label::new(theme::strong(format!("{} {does}", g.who), 14.5)).truncate());
                        });
                    });
                });
                if let (true, Some(h)) = (rights::buttons(ui, &mut g.rights, g.control), &self.host) {
                    h.set_rights(*id, g.rights);
                }
            });
        }
    }

    /// Installe la version prête quand personne ne se sert de ce Vifdesk, puis lui laisse la place.
    fn renew(&mut self, win: &Window) {
        let Some(u) = self.updates.as_ref().filter(|u| !self.leaving && matches!(u.state(), State::Ready(_))) else { return };
        if self.busy() || self.changing.is_some() {
            return;
        }
        let reduced = win.is_minimized() == Some(true);
        // Fermer et rouvrir une fenêtre sous les yeux de quelqu'un le gênerait.
        let alone = || self.viewers.load(Ordering::Relaxed) == 0 && (reduced || !win.has_focus() && (u.urgent() || platform::idle() > AWAY));
        if !self.asked && (self.cfg.no_update || !alone()) {
            return;
        }
        let program = match u.apply() {
            Some(Next::Run(p)) => p,
            Some(Next::Wait) => return,
            None => return self.asked = false,
        };
        self.host = None;
        let how: &[&str] = if reduced { &["reduit"] } else { &[] };
        match update::hand_over(program, how, &self.temporary) {
            Ok(()) => self.leaving = true,
            Err(e) => {
                u.failed(format!("{e:#}"));
                self.asked = false;
                self.share();
            }
        }
    }

    fn busy(&self) -> bool {
        self.host.as_ref().is_some_and(Host::busy)
    }

    /// Version prête, en cours d'installation, ou qui vient de l'être.
    fn novelty(&mut self, ui: &mut egui::Ui) {
        let state = self.updates.as_ref().map(Updates::state);
        let text = match &state {
            Some(State::Ready(v)) => format!("Vifdesk {v} est prêt"),
            Some(State::Installing(v)) => format!("Installation de Vifdesk {v}"),
            _ if self.renewed => format!("Vifdesk s'est mis à jour : version {}", Number::ours()),
            _ => return,
        };
        let ready = matches!(state, Some(State::Ready(_)));
        let busy = self.busy();
        theme::card().inner_margin(egui::Margin::symmetric(16, 8)).show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(theme::glyph(if ready { icon::DOWNLOAD } else { icon::CHECK }, 18.0, theme::ACCENT));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ready && busy {
                        ui.label(theme::muted("Il s'installera après la connexion en cours."));
                    } else if ready {
                        let tip = "Vifdesk se ferme et se rouvre aussitôt, avec le même mot de passe.";
                        self.asked |= theme::button(ui, icon::REFRESH, "Relancer").on_hover_text(tip).clicked();
                    } else if !matches!(state, Some(State::Installing(_))) && theme::icon_button(ui, icon::CLOSE, "Fermer").clicked() {
                        self.renewed = false;
                    }
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        ui.add(egui::Label::new(theme::strong(text, 14.5)).truncate());
                    });
                });
            });
        });
    }

    /// Mises à jour, dans les réglages.
    fn updating(&mut self, ui: &mut egui::Ui) {
        let Some(u) = self.updates.clone() else { return };
        ui.separator();
        let on = !self.cfg.no_update;
        let (mut flip, mut look) = (false, false);
        ui.horizontal(|ui| {
            ui.label(theme::glyph(icon::REFRESH, 16.0, theme::ACCENT));
            ui.label(theme::strong("Mises à jour automatiques", 15.0));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                flip = theme::switch(ui, on, "Mises à jour automatiques");
            });
        });
        ui.label(theme::muted(if on {
            "Deux fois par jour, Vifdesk demande à GitHub s'il existe une version plus récente, vérifie sa signature et l'installe quand \
             personne ne s'en sert."
        } else {
            "Vifdesk ne demande rien à GitHub, sauf avec le bouton ci-dessous."
        }));
        let state = u.state();
        ui.horizontal(|ui| {
            let calm = !matches!(state, State::Looking | State::Installing(_) | State::Ready(_));
            look = ui.add_enabled_ui(calm, |ui| theme::button(ui, icon::REFRESH, "Vérifier maintenant")).inner.clicked();
            match &state {
                State::Unknown => {}
                State::Looking => drop(ui.label(theme::muted("Recherche en cours"))),
                State::Current => drop(ui.label(theme::muted("À jour."))),
                State::Ready(v) => drop(ui.label(theme::muted(format!("Version {v} prête.")))),
                State::Installing(v) => drop(ui.label(theme::muted(format!("Installation de la version {v}")))),
                State::Failed(_) => {}
            }
        });
        if let State::Failed(why) = &state {
            theme::status(ui, theme::DANGER, &format!("Mise à jour impossible pour l'instant : {why}."));
        }
        if look {
            u.look();
        }
        if flip && self.save(|c| c.no_update = on) {
            u.set_automatic(!on);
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
                if self.host.is_some() {
                    crate::announce(&self.cfg);
                }
                true
            }
            Err(e) => {
                self.error = format!("Réglage non enregistré : {e:#}");
                false
            }
        }
    }

    /// Écran de connexion, autorisations et fenêtres d'administrateur : Windows les cache à un programme ordinaire.
    fn full_access(&mut self, ui: &mut egui::Ui, f: &mut SettingsForm) {
        if self.full == full::State::Impossible {
            return;
        }
        ui.separator();
        theme::section(
            ui,
            icon::MONITOR,
            "Accès complet",
            "L'autre poste voit et utilise aussi l'écran de connexion, les autorisations d'administrateur et Ctrl+Alt+Suppr. Vifdesk \
             s'installe alors sur ce PC et s'ouvre, réduit, en même temps que Windows.",
        );
        if self.changing.is_some() {
            theme::status(ui, theme::MUTED, "En attente de la confirmation de Windows");
            return;
        }
        let mut wanted = None;
        ui.horizontal(|ui| {
            match self.full {
                full::State::Off if theme::button(ui, icon::CHECK, "Activer").clicked() => wanted = Some(true),
                full::State::Other if theme::button(ui, icon::REFRESH, "Mettre à jour").clicked() => wanted = Some(true),
                _ => {}
            }
            if self.full != full::State::Off && theme::danger(ui, icon::TRASH, "Retirer", true).clicked() {
                wanted = Some(false);
            }
        });
        match self.full {
            full::State::Other => theme::status(ui, theme::MUTED, "Activé par une autre version de Vifdesk : celle-ci n'en profite pas encore."),
            full::State::On if !self.cfg.has_password() => {
                theme::status(ui, theme::MUTED, "Sans mot de passe permanent, personne ne peut entrer quand aucune session Windows n'est ouverte.")
            }
            full::State::On => theme::status(ui, theme::ACCENT, "Activé."),
            _ => {}
        }
        if let (Some(on), Some(waker)) = (wanted, self.waker.clone()) {
            f.message.clear();
            let w = Wishes { system: on, desktop: setup::on_desktop(), ..setup::current(&self.cfg) };
            let (tx, rx) = channel();
            self.changing = Some(rx);
            std::thread::spawn(move || {
                let _ = tx.send(setup::install(&w).map_err(|e| format!("{e:#}")));
                waker.wake();
            });
        }
    }

    /// Vifdesk sur ce PC : l'installer, ou ce que l'installation a posé.
    fn installation(&mut self, ui: &mut egui::Ui, f: &mut SettingsForm) {
        let Some(here) = f.installed else { return };
        ui.separator();
        let mut open = None;
        if here {
            let (mut desktop, mut startup) = (f.desktop, f.startup);
            theme::option(ui, icon::MONITOR, "Icône sur le bureau", "Pour ouvrir Vifdesk d'un double clic.", &mut desktop);
            ui.separator();
            let about = "Réduit dans la barre des tâches : ce PC est joignable dès que la session est ouverte.";
            theme::option(ui, icon::POWER, "Ouvrir au démarrage de Windows", about, &mut startup);
            let mut done = Ok(());
            if desktop != f.desktop {
                done = setup::set_desktop(desktop);
            } else if startup != f.startup {
                done = setup::set_startup(startup);
            }
            match done {
                Ok(()) => (f.desktop, f.startup) = (desktop, startup),
                Err(e) => f.message = format!("Réglage non enregistré : {e:#}"),
            }
            if theme::danger(ui, icon::TRASH, "Désinstaller", true).clicked() {
                open = Some("desinstaller");
            }
        } else {
            let about = "Vifdesk sert ici sans être installé. L'installer le met dans le menu Démarrer et, au choix, sur le bureau, au \
                         démarrage de Windows et dans les dossiers du système.";
            theme::section(ui, icon::DOWNLOAD, "Installation", about);
            if theme::button(ui, icon::DOWNLOAD, "Installer").clicked() {
                open = Some("installer");
            }
        }
        if let Some(what) = open {
            match setup::open(&[what]) {
                // Il rend la place : un programme ouvert ne se remplace pas, et un poste ne se partage qu'une fois.
                Ok(()) => self.leaving = true,
                Err(e) => f.message = format!("{e:#}"),
            }
        }
    }

    /// Encodage de la vidéo par la carte graphique.
    fn card(&mut self, ui: &mut egui::Ui) {
        if platform::video_cards().is_none() {
            return;
        }
        ui.separator();
        let on = !self.cfg.no_card;
        let mut flip = false;
        ui.horizontal(|ui| {
            ui.label(theme::glyph(icon::MONITOR, 16.0, theme::ACCENT));
            ui.label(theme::strong("Vidéo par la carte graphique", 15.0));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                flip = theme::switch(ui, on, "Vidéo par la carte graphique");
            });
        });
        let verdict = CARD.verdict();
        ui.label(theme::muted(match (on, verdict.is_empty()) {
            (false, _) => "Le processeur encode seul les vidéos que l'autre poste regarde.".into(),
            (true, true) => "Elle soulage le processeur quand l'autre poste regarde une vidéo. Essayée d'abord, et gardée seulement si elle suit.".into(),
            (true, false) => format!("Dernier essai : {verdict}."),
        }));
        if flip && self.save(|c| c.no_card = on) {
            CARD.allow(!on);
        }
    }

    /// Suite donnée à [`Self::full_access`].
    fn changed(&mut self) {
        let Some(r) = self.changing.as_ref().and_then(|rx| rx.try_recv().ok()) else { return };
        self.changing = None;
        self.full = full::state();
        // Le programme installé prend la suite.
        let Err(e) = r else {
            self.leaving = true;
            return;
        };
        if let Some(f) = &mut self.settings {
            f.message = format!("Accès complet : {e}");
        }
    }

    fn settings(&mut self, ui: &mut egui::Ui) {
        let Some(mut f) = self.settings.take() else { return };
        let mut open = true;
        let shown = theme::modal("reglages").show(ui.ctx(), |ui| {
            ui.set_width(420.0);
            ui.horizontal(|ui| {
                ui.heading("Réglages");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    open = !theme::icon_button(ui, icon::CLOSE, "Fermer les réglages").clicked();
                });
            });
            ui.separator();
            // Une petite fenêtre ne montre pas tout : la suite défile.
            let height = ui.ctx().content_rect().height() - 190.0;
            theme::scroll("réglages").max_height(height).min_scrolled_height(height).show(ui, |ui| {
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
                theme::section(ui, icon::CHECK, "Autorisations", "Accordées à chaque connexion, puis modifiables pendant celle-ci depuis l'accueil.");
                let mut may = self.cfg.rights;
                if rights::buttons(ui, &mut may, true) && self.save(|c| c.rights = may) {
                    if let Some(h) = &self.host {
                        h.set_default_rights(may);
                    }
                }
                self.installation(ui, &mut f);
                self.full_access(ui, &mut f);
                self.card(ui);
                self.updating(ui);
                ui.separator();
                theme::section(
                    ui,
                    icon::SERVER,
                    "Serveur de mise en relation",
                    "Facultatif : votre serveur vifdesk-relay, quand l'accès par Internet ne passe pas autrement.",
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
        });
        // Un clic à côté ne ferme pas : une saisie en cours serait perdue.
        open &= !shown.response.ctx.input(|i| i.key_pressed(egui::Key::Escape));
        if open {
            self.settings = Some(f);
        }
    }
}

/// Ce qu'il faut faire d'un poste récent.
enum Edit {
    Rename,
    Forget,
    Nothing,
}

/// Ligne d'un poste récent en cours de modification.
fn edit_recent(ui: &mut egui::Ui, r: &Recent, name: &mut String) -> Option<Edit> {
    let mut done = None;
    theme::card().fill(theme::FIELD).inner_margin(9).show(ui, |ui| {
        let field = theme::field(ui, icon::PENCIL, f32::INFINITY, egui::TextEdit::singleline(name).hint_text(&r.name).char_limit(64));
        if field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
            done = Some(Edit::Rename);
        } else if !field.lost_focus() && !field.has_focus() && ui.memory(|m| m.focused().is_none()) {
            field.request_focus();
        }
        ui.horizontal(|ui| {
            if theme::button(ui, icon::CHECK, "Enregistrer").clicked() {
                done = Some(Edit::Rename);
            }
            if theme::danger(ui, icon::TRASH, "Oublier", true).on_hover_text("Retire ce poste de la liste, avec son mot de passe").clicked() {
                done = Some(Edit::Forget);
            }
            if theme::icon_button(ui, icon::CLOSE, "Annuler").clicked() || ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                done = Some(Edit::Nothing);
            }
        });
    });
    done
}

impl Drop for Home {
    /// Fenêtre fermée alors qu'une version attendait : la prochaine ouverture sera la bonne.
    fn drop(&mut self) {
        let Some(u) = self.updates.as_ref().filter(|u| matches!(u.state(), State::Ready(_))) else { return };
        if !self.leaving && !self.cfg.no_update && !std::thread::panicking() {
            u.apply();
        }
    }
}

impl View for Home {
    fn start(&mut self, _: &egui::Context, waker: Waker) {
        self.waker = Some(waker);
        setup::refresh();
        if self.lock.is_none() {
            self.wait_turn();
        }
        self.away = platform::agent::displaced();
        if self.full != full::State::Impossible {
            self.follow();
        }
        self.share();
    }

    fn woken(&mut self, win: &Window) {
        while let Some(away) = self.moves.as_ref().and_then(|rx| rx.try_recv().ok()) {
            self.away = away;
            match self.host.take() {
                Some(h) if away => h.hand_over(),
                h => self.host = h,
            }
            if !away {
                self.share();
            }
        }
        if let Some(f) = self.freed.as_ref().and_then(|rx| rx.try_recv().ok()) {
            (self.lock, self.freed) = (Some(f), None);
            if let Ok(c) = Config::load() {
                self.cfg = c;
            }
            self.share();
        }
        self.changed();
        self.renew(win);
    }

    fn done(&self) -> bool {
        self.leaving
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
                HostEvent::Invite(i) => {
                    self.access.invite = Some(i);
                    self.cfg.note_access(&self.access);
                }
                HostEvent::Listing(l) => {
                    self.access.listing = Some(l);
                    self.cfg.note_access(&self.access);
                }
                HostEvent::Guest(at) => drop(self.save(|c| c.remember_guest(at))),
                HostEvent::SessionStarted { session, name, addr, control } => {
                    self.answer = None;
                    self.sessions.insert(session, Guest { who: format!("{name} ({})", addr.ip()), control, rights: self.cfg.rights });
                    // Un contrôle à distance ne doit jamais passer inaperçu.
                    win.request_user_attention(Some(winit::window::UserAttentionType::Informational));
                }
                HostEvent::Control { session } => {
                    if let Some(g) = self.sessions.get_mut(&session) {
                        g.control = true;
                    }
                    win.request_user_attention(Some(winit::window::UserAttentionType::Informational));
                }
                HostEvent::Received { session, count, first } => {
                    let who = self.sessions.get(&session).map_or("l'autre poste", |g| g.who.as_str());
                    let what = if count > 1 { format!("{count} fichiers reçus") } else { "1 fichier reçu".into() };
                    self.received = Some((format!("{what} de {who}, dans Téléchargements"), first));
                }
                HostEvent::SessionEnded { session } => drop(self.sessions.remove(&session)),
                HostEvent::Newer => {}
            }
        }
        egui::CentralPanel::default().frame(theme::page()).show(ui, |ui| {
            self.controlled(ui);
            self.novelty(ui);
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
                                theme::scroll("ce poste").show(ui, |ui| self.this_desk(ui));
                            } else {
                                self.other_desk(ui);
                            }
                        });
                    });
                }
            });
        });
        self.settings(ui);
        if self.asked {
            self.renew(win);
        }
    }
}
