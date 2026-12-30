//! Fenêtre de contrôle d'un poste distant, ou d'échange de fichiers seulement.

use crate::quad::{Placement, Quad};
use crate::shell::{self, View, Waker};
use crate::theme::{self, icon};
use crate::{keys, rights};
use crate::transfers::Transfers;
use anyhow::Result;
use egui_glow::glow;
use std::collections::{BTreeSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use vifdesk_engine::client::{self, Hint, Me, Event, RelayConfig, Session, Target, Via};
use vifdesk_engine::config::Config;
use vifdesk_engine::core::auth::{Credential, LoginError, Secret};
use vifdesk_engine::core::proto::{self, ClientMsg, CursorShape, DisplayInfo, MouseButton, Purpose, Quality, Rights, Settings, Tool};
use vifdesk_engine::core::proto::{ALL_DISPLAYS, PEN_COLOR};
use vifdesk_engine::platform::{self, keygrab};
use winit::event::{ElementState, MouseScrollDelta, WindowEvent};
use winit::event_loop::ActiveEventLoop;
use winit::window::{Cursor, CustomCursor, Fullscreen, Window};

enum Msg {
    /// Fichiers choisis dans la liste du système.
    Picked(Result<Vec<PathBuf>>),
    Connected(Box<Session>),
    /// Code que l'autre poste doit recevoir pour laisser entrer celui-ci.
    Hint(Hint),
    Refused { why: String, ask_password: bool },
    Event(Event),
}

enum Phase {
    Ask { why: String },
    Connecting,
    Knocking { code: String, ports: &'static str, since: Instant },
    Live,
    Closed(String),
}

const KEY_V: u16 = 0x2F;

/// Point de passage unique des touches, qu'elles viennent de la fenêtre ou de l'interception système.
#[derive(Default)]
struct Keys {
    session: Mutex<Option<Arc<Session>>>,
    held: Mutex<BTreeSet<u16>>,
    /// Fichiers copiés sur ce poste, à envoyer à la suite d'un Ctrl+V.
    paste: Mutex<Option<Vec<PathBuf>>>,
    /// Le V de ce Ctrl+V est encore enfoncé : l'hôte ne doit pas le voir.
    pasting: AtomicBool,
    /// Touches et clics envoyés, hors Ctrl, Maj et Alt.
    gestures: AtomicU64,
    toggle_fullscreen: AtomicBool,
    waker: Mutex<Option<Waker>>,
}

impl Keys {
    fn key(&self, scancode: u16, down: bool) {
        let session = self.session.lock().unwrap();
        let Some(s) = &*session else { return };
        let mut held = self.held.lock().unwrap();
        if down {
            held.insert(scancode);
        } else {
            held.remove(&scancode);
        }
        let any = |a, b| held.contains(&a) || held.contains(&b);
        // Ctrl+Alt+Entrée : seul raccourci gardé en local, pour pouvoir toujours quitter le plein écran.
        if scancode == 0x1C && any(0x1D, 0xE01D) && any(0x38, 0xE038) {
            if down && !self.toggle_fullscreen.swap(true, Ordering::Relaxed) {
                s.send(ClientMsg::ReleaseAll);
                if let Some(w) = &*self.waker.lock().unwrap() {
                    w.wake();
                }
            }
            return;
        }
        if scancode == KEY_V {
            if self.pasting.load(Ordering::Relaxed) {
                self.pasting.store(down, Ordering::Relaxed);
                return;
            }
            // Des fichiers copiés ici n'existent pas encore là-bas : les envoyer d'abord, ils seront collés ensuite.
            let copied = if down && any(0x1D, 0xE01D) && !any(0x38, 0xE038) { s.take_copied() } else { None };
            if copied.is_some() {
                self.pasting.store(true, Ordering::Relaxed);
                *self.paste.lock().unwrap() = copied;
                if let Some(w) = &*self.waker.lock().unwrap() {
                    w.wake();
                }
                return;
            }
        }
        if down && !matches!(scancode, 0x1D | 0xE01D | 0x2A | 0x36 | 0x38 | 0xE038) {
            self.gestures.fetch_add(1, Ordering::Relaxed);
        }
        s.send(ClientMsg::Key { scancode, down });
    }

    /// Colle à distance les fichiers qui viennent d'arriver.
    fn paste(&self) {
        let session = self.session.lock().unwrap();
        let Some(s) = &*session else { return };
        let held = self.held.lock().unwrap();
        let ctrl = held.contains(&0x1D) || held.contains(&0xE01D);
        for (scancode, down) in [(0x1D, true), (KEY_V, true), (KEY_V, false), (0x1D, false)] {
            // Ctrl déjà tenu par la personne : il doit le rester.
            if scancode == KEY_V || !ctrl {
                s.send(ClientMsg::Key { scancode, down });
            }
        }
    }

    fn release_all(&self) {
        self.held.lock().unwrap().clear();
        self.pasting.store(false, Ordering::Relaxed);
        if let Some(s) = &*self.session.lock().unwrap() {
            s.send(ClientMsg::ReleaseAll);
        }
    }
}

struct Rates {
    since: Instant,
    frames: u64,
    bytes: u64,
    /// Valeurs affichées et leurs unités.
    shown: [(String, &'static str); 4],
}

pub struct Viewer {
    target: Target,
    /// Nom du poste dans les titres.
    title: String,
    /// Échange de fichiers seulement, sans voir l'écran.
    files: bool,
    /// Ce que permet l'autre poste.
    rights: Rights,
    /// L'hôte accepte Ctrl+Alt+Suppr.
    secure: bool,
    /// Ctrl est tenu, dans la fenêtre de fichiers.
    ctrl: bool,
    relay: RelayConfig,
    /// Identifiant de ce poste, dont dépend le port qu'il reprend à chaque invitation.
    me: Me,
    /// Recherche par Internet en cours.
    far: bool,
    rt: tokio::runtime::Runtime,
    phase: Phase,
    password: String,
    remember: bool,
    /// Accès accepté par l'hôte, pour se reconnecter sans rien demander.
    secret: Option<Secret>,
    /// Depuis quand la liaison est coupée, pendant les nouvelles tentatives.
    lost: Option<Instant>,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    waker: Option<Waker>,
    session: Option<Arc<Session>>,
    keys: Arc<Keys>,
    hook: bool,
    quad: Option<Quad>,
    place: Placement,
    pointer: (f64, f64),
    buttons: Vec<MouseButton>,
    focused: bool,
    fullscreen: bool,
    /// Le titre de la fenêtre a changé : l'échange de fichiers est devenu un contrôle.
    renamed: bool,
    displays: Vec<DisplayInfo>,
    /// Taille de l'image de tous les écrans réunis, si l'hôte la propose.
    all: Option<(u32, u32)>,
    display: u8,
    /// Écran choisi ici, redemandé après une coupure.
    wanted: u8,
    settings: Settings,
    /// La fréquence de l'écran où se trouve la fenêtre est connue.
    paced: bool,
    shape: Option<Option<CursorShape>>,
    cursor: Option<CustomCursor>,
    remote_pointer: Option<(u16, u16)>,
    /// Outil de dessin choisi : la souris dessine au lieu de piloter le poste distant.
    tool: Option<Tool>,
    /// Dernier point du trait en cours.
    stroke: Option<(u16, u16)>,
    echo: VecDeque<Echo>,
    transfers: Transfers,
    /// Des fichiers tenus par la souris survolent la fenêtre.
    hover: bool,
    /// Fichiers déposés, annoncés un par un par le système.
    dropped: Vec<PathBuf>,
    picking: bool,
    /// La personne sur place a la main.
    local: bool,
    notice: Option<(String, Instant)>,
    /// L'avis annonce une bonne nouvelle.
    good: bool,
    bar_rect: egui::Rect,
    bar_until: Instant,
    bar_shown: bool,
    show_stats: bool,
    rates: Rates,
    quit: bool,
}

/// Segment tracé à l'instant, montré ici sans attendre qu'il revienne dans l'image du poste distant.
struct Echo {
    at: Instant,
    from: (u16, u16),
    to: (u16, u16),
}

/// Marge ajoutée à l'aller-retour avant de retirer un segment : l'image l'a alors remplacé.
const ECHO: Duration = Duration::from_millis(200);

/// Durée d'affichage d'un avis.
const NOTICE: Duration = Duration::from_secs(6);

/// Après une coupure, temps entre deux tentatives, et temps au bout duquel il faut un clic.
const RETRY: Duration = Duration::from_secs(3);
const GIVE_UP: Duration = Duration::from_secs(5 * 60);

/// Hauteur de la bande, en haut de la fenêtre, qui fait apparaître la barre.
const REVEAL: f64 = 3.0;

impl Viewer {
    pub fn new(target: Target, files: bool) -> Result<Self> {
        let cfg = Config::load()?;
        let (tx, rx) = channel();
        let keys = Arc::new(Keys::default());
        let k = keys.clone();
        let hook = keygrab::install(move |sc, down| k.key(sc, down));
        Ok(Self {
            me: Me { peers: Some(cfg.peers()), way: Arc::new(cfg.way_to(&target.to_string()).into()), ..Me::default() },
            far: false,
            relay: RelayConfig { host: cfg.relay.clone(), key: cfg.relay_key.clone() },
            title: cfg.title(&target.to_string()),
            target,
            files,
            rights: Rights::default(),
            secure: false,
            ctrl: false,
            rt: vifdesk_engine::runtime()?,
            phase: Phase::Connecting,
            password: String::new(),
            remember: false,
            secret: None,
            lost: None,
            tx,
            rx,
            waker: None,
            session: None,
            keys,
            hook,
            quad: None,
            place: Placement::default(),
            pointer: (0.0, 0.0),
            buttons: Vec::new(),
            focused: true,
            fullscreen: false,
            renamed: false,
            displays: Vec::new(),
            all: None,
            display: 0,
            wanted: 0,
            settings: Settings { sound: !cfg.muted, ..Default::default() },
            paced: false,
            shape: None,
            cursor: None,
            remote_pointer: None,
            tool: None,
            stroke: None,
            echo: VecDeque::new(),
            transfers: Transfers::default(),
            hover: false,
            dropped: Vec::new(),
            picking: false,
            local: false,
            notice: None,
            good: false,
            bar_rect: egui::Rect::NOTHING,
            bar_until: Instant::now(),
            bar_shown: false,
            show_stats: false,
            rates: Rates { since: Instant::now(), frames: 0, bytes: 0, shown: Default::default() },
            quit: false,
        })
    }

    fn live(&self) -> bool {
        matches!(self.phase, Phase::Live)
    }

    /// Ce qui est permis ici et maintenant.
    fn may(&self) -> Rights {
        self.rights.during(!self.files)
    }

    fn tell(&mut self, text: String, good: bool) {
        self.notice = Some((text, Instant::now()));
        self.good = good;
    }

    fn permitted(&mut self, r: Rights) {
        let was = self.may();
        self.rights = r;
        let now = self.may();
        let (lost, won) = (rights::missing(was, now), rights::missing(now, was));
        if self.files {
            // La fenêtre de fichiers le montre d'elle-même.
        } else if !lost.is_empty() {
            self.tell(format!("Pas permis par l'autre poste : {}", lost.join(", ")), false);
        } else if !won.is_empty() {
            self.tell(format!("Permis par l'autre poste : {}", won.join(", ")), true);
        }
        if !now.drawing && self.tool.is_some() {
            self.pick(None);
            self.echo.clear();
        }
        if !now.mouse {
            self.buttons.clear();
        }
    }

    fn connect(&mut self, cred: Credential, after: Duration) {
        let Some(waker) = self.waker.clone() else { return };
        self.phase = Phase::Connecting;
        self.rights = Rights::default();
        let purpose = if self.files { Purpose::Files } else { Purpose::Control { display: self.wanted } };
        self.far = false;
        let (target, relay, me, tx) = (self.target.clone(), self.relay.clone(), self.me.clone(), self.tx.clone());
        self.rt.spawn(async move {
            tokio::time::sleep(after).await;
            let result = async {
                let link = client::dial(&target, &relay, me, |h| {
                    let _ = tx.send(Msg::Hint(h));
                    waker.wake();
                })
                .await?;
                let (tx, waker) = (Mutex::new(tx.clone()), waker.clone());
                link.login(&platform::hostname(), cred, purpose, move |e| {
                    // Les images passent par l'écran partagé : un simple réveil suffit.
                    if !matches!(e, Event::Frame) {
                        let _ = tx.lock().unwrap().send(Msg::Event(e));
                    }
                    waker.wake();
                })
                .await
            };
            let msg = match result.await {
                Ok(s) => Msg::Connected(Box::new(s)),
                Err(e) => {
                    let ask_password = matches!(e, LoginError::BadPassword);
                    let why = match e {
                        LoginError::BadPassword => "Mot de passe refusé.".into(),
                        LoginError::Locked { secs } => format!("Trop d'essais. Réessayez dans {secs} s."),
                        LoginError::Busy => "Ce poste a déjà atteint son nombre maximal de sessions.".into(),
                        LoginError::Version { host } if host < proto::VERSION => {
                            "Le Vifdesk de ce poste est plus ancien que celui-ci. À partir de la version 0.17, il vient de s'en apercevoir et se \
                             met à jour : réessayez dans une ou deux minutes. Sinon, il faut y copier la dernière version."
                                .into()
                        }
                        LoginError::Version { .. } => {
                            "Ce Vifdesk est plus ancien que celui de l'autre poste. Dans l'accueil : Réglages, puis « Vérifier maintenant ».".into()
                        }
                        LoginError::Other(e) => format!("{e:#}"),
                    };
                    Msg::Refused { why, ask_password }
                }
            };
            let _ = tx.send(msg);
            waker.wake();
        });
    }

    /// Demande autant d'images que cet écran peut en montrer : au-delà de 60, un geste se voit plus tôt.
    fn set_pace(&mut self, win: &Window) {
        let hz = win.current_monitor().and_then(|m| m.refresh_rate_millihertz()).map_or(60, |m| (m + 500) / 1000);
        let fps = hz.clamp(60, 240) as u8;
        if fps != self.settings.max_fps {
            log::info!("écran à {hz} Hz : jusqu'à {fps} images par seconde");
            self.settings.max_fps = fps;
            if let Some(s) = &self.session {
                s.send(ClientMsg::Settings(self.settings));
            }
        }
    }

    fn drain(&mut self) {
        while let Ok(m) = self.rx.try_recv() {
            match m {
                Msg::Connected(s) => {
                    let s: Arc<Session> = Arc::from(s);
                    let (target, name) = (self.target.to_string(), s.host_name.clone());
                    let secret = self.remember.then(|| s.secret.clone());
                    let way = *self.me.way.lock().unwrap();
                    let keep = |c: &mut Config| {
                        c.remember(&target, &name, secret.as_ref());
                        c.remember_way(&target, way);
                    };
                    if let Err(e) = Config::update(keep) {
                        log::warn!("poste récent non enregistré : {e:#}");
                    }
                    s.send(ClientMsg::Settings(self.settings));
                    self.transfers.resume(&s);
                    *self.keys.session.lock().unwrap() = Some(s.clone());
                    self.secret = Some(s.secret.clone());
                    self.lost = None;
                    self.session = Some(s);
                    self.local = false;
                    self.tool = None;
                    self.password.clear();
                    self.phase = Phase::Live;
                    self.bar_until = Instant::now() + Duration::from_secs(4);
                }
                Msg::Hint(Hint::GiveCode(code, ports)) => self.phase = Phase::Knocking { code, ports, since: Instant::now() },
                Msg::Hint(Hint::Internet) => self.far = true,
                Msg::Refused { why, ask_password } => {
                    if ask_password {
                        // Le prochain essai s'ajouterait au mot de passe refusé.
                        self.password.clear();
                        self.secret = None;
                    }
                    match (&self.secret, self.lost) {
                        (Some(s), Some(since)) if since.elapsed() < GIVE_UP => self.connect(Credential::Known(s.clone()), RETRY),
                        _ => {
                            self.lost = None;
                            self.phase = if ask_password { Phase::Ask { why } } else { Phase::Closed(why) };
                        }
                    }
                }
                Msg::Event(Event::Displays { list, current, all }) => {
                    self.displays = list;
                    self.all = all;
                    self.display = current;
                }
                Msg::Event(Event::Cursor(c)) => self.shape = Some(c),
                Msg::Event(Event::CursorPos { x, y }) => self.remote_pointer = Some((x, y)),
                Msg::Event(Event::LocalControl(on)) => self.local = on,
                Msg::Event(Event::Rights(r)) => self.permitted(r),
                Msg::Event(Event::Secure(on)) => self.secure = on,
                Msg::Event(Event::Cards(cards)) => {
                    let target = self.target.to_string();
                    if let Err(e) = Config::update(|c| c.remember_cards(&target, &cards)) {
                        log::warn!("cartes réseau non enregistrées : {e:#}");
                    }
                }
                Msg::Event(Event::Notice(t)) => self.tell(t, false),
                Msg::Event(Event::Offer(o)) => {
                    if let Some(s) = &self.session {
                        self.transfers.offered(s, o);
                    }
                }
                Msg::Event(Event::Transfer { id, step }) => {
                    if self.transfers.advance(id, step, self.keys.gestures.load(Ordering::Relaxed)) {
                        self.keys.paste();
                    }
                }
                Msg::Picked(files) => {
                    self.picking = false;
                    match files {
                        Ok(f) => self.dropped.extend(f),
                        Err(e) => self.tell(format!("Choix de fichiers impossible : {e:#}"), false),
                    }
                }
                Msg::Event(Event::Closed { why, lost }) => {
                    self.transfers.interrupt();
                    *self.keys.session.lock().unwrap() = None;
                    self.session = None;
                    self.phase = Phase::Closed(if why.is_empty() { "Session terminée.".into() } else { why });
                    if let (Some(s), true) = (&self.secret, lost) {
                        self.lost = Some(Instant::now());
                        self.connect(Credential::Known(s.clone()), Duration::ZERO);
                    }
                }
                Msg::Event(Event::Frame) => {}
            }
        }
    }

    /// Envoie ce qui a été déposé, choisi ou collé.
    fn send_files(&mut self) {
        let Some(s) = &self.session else { return };
        self.transfers.push(s, std::mem::take(&mut self.dropped), None);
        if let Some(files) = self.keys.paste.lock().unwrap().take() {
            // Le Ctrl+V de la fin n'a de sens que s'il peut coller.
            let may = self.may();
            let paste = (may.keyboard && may.clipboard).then(|| self.keys.gestures.load(Ordering::Relaxed));
            self.transfers.push(s, files, paste);
        }
    }

    fn pick_files(&mut self) {
        let (Some(waker), false) = (self.waker.clone(), self.picking) else { return };
        self.picking = true;
        self.keys.release_all();
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(Msg::Picked(platform::files::pick()));
            waker.wake();
        });
    }

    fn over_bar(&self, win: &Window) -> bool {
        let k = win.scale_factor();
        let p = egui::pos2((self.pointer.0 / k) as f32, (self.pointer.1 / k) as f32);
        self.bar_shown && self.bar_rect.expand(6.0).contains(p)
    }

    /// Vrai si le pointeur est tout en haut de l'image, ou sur la barre de titre.
    fn at_top(&self, win: &Window) -> bool {
        self.pointer.1 <= shell::top(win) * win.scale_factor() + REVEAL
    }

    /// Vrai si le pointeur est sur une des barres ou sur les échanges de fichiers : ses clics ne vont pas à l'hôte.
    fn over_ui(&self, win: &Window) -> bool {
        let k = win.scale_factor();
        let p = egui::pos2((self.pointer.0 / k) as f32, (self.pointer.1 / k) as f32);
        self.pointer.1 < shell::top(win) * k || self.over_bar(win) || self.transfers.rect.contains(p)
    }

    fn update_grab(&self) {
        keygrab::set_active(self.hook && self.live() && self.focused && self.fullscreen && self.may().keyboard);
    }

    fn set_fullscreen(&mut self, on: bool, win: &Window) {
        self.fullscreen = on;
        win.set_fullscreen(on.then_some(Fullscreen::Borderless(None)));
        self.keys.release_all();
        self.update_grab();
    }

    fn send(&self, m: ClientMsg) {
        if let Some(s) = &self.session {
            s.send(m);
        }
    }

    fn pick(&mut self, tool: Option<Tool>) {
        // Un bouton de souris encore tenu à distance le resterait pendant tout le dessin.
        self.keys.release_all();
        self.buttons.clear();
        self.stroke = None;
        self.tool = tool;
    }

    /// Prolonge le trait jusqu'au pointeur, ou en commence un.
    fn draw_to_pointer(&mut self, tool: Tool, start: bool) {
        let Some(at) = self.place.normalize(self.pointer.0, self.pointer.1) else { return };
        let from = if start { at } else { self.stroke.unwrap_or(at) };
        self.stroke = Some(at);
        match tool {
            Tool::Pen => self.echo.push_back(Echo { at: Instant::now(), from, to: at }),
            Tool::Eraser => self.echo.clear(),
        }
        self.send(ClientMsg::Draw { tool, start, points: vec![at] });
    }

    /// Trait en cours et contour de la gomme.
    fn drawing(&mut self, ui: &egui::Ui, k: f64) {
        let Some(s) = &self.session else { return };
        let keep = s.rtt() + ECHO;
        while self.echo.front().is_some_and(|e| e.at.elapsed() > keep) {
            self.echo.pop_front();
        }
        let height = match self.display {
            ALL_DISPLAYS => self.all.map(|a| a.1),
            n => self.displays.get(n as usize).map(|d| d.height),
        };
        let height = height.unwrap_or(1080);
        let width = |t: Tool| (t.width(height) as f64 * self.place.h / height as f64 / k) as f32;
        let p = ui.ctx().layer_painter(egui::LayerId::background());
        let [r, g, b] = PEN_COLOR;
        let (color, pen) = (egui::Color32::from_rgb(r, g, b), width(Tool::Pen));
        for e in &self.echo {
            let at = |v: (u16, u16)| {
                let (x, y) = self.place.to_window(v.0, v.1);
                egui::pos2((x / k) as f32, (y / k) as f32)
            };
            p.line_segment([at(e.from), at(e.to)], egui::Stroke::new(pen, color));
            p.circle_filled(at(e.to), pen / 2.0, color);
        }
        if let Some(e) = self.echo.front() {
            ui.ctx().request_repaint_after(keep.saturating_sub(e.at.elapsed()));
        }
        if self.tool == Some(Tool::Eraser) && !self.bar_rect.contains(egui::pos2((self.pointer.0 / k) as f32, (self.pointer.1 / k) as f32)) {
            let at = egui::pos2((self.pointer.0 / k) as f32, (self.pointer.1 / k) as f32);
            p.circle_stroke(at, width(Tool::Eraser) / 2.0, egui::Stroke::new(3.0, theme::BG));
            p.circle_stroke(at, width(Tool::Eraser) / 2.0, egui::Stroke::new(1.5, theme::TEXT));
        }
    }

    fn dialog(&mut self, ui: &mut egui::Ui) {
        let mut connect = false;
        let title = self.title.clone();
        egui::Area::new(egui::Id::unique("dialogue")).anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0]).show(ui.ctx(), |ui| {
            theme::floating(theme::LINE).inner_margin(28).show(ui, |ui| {
                ui.set_width(340.0);
                ui.horizontal(|ui| {
                    ui.label(theme::glyph(icon::MONITOR, 22.0, theme::ACCENT));
                    ui.add(egui::Label::new(theme::strong(&title, 18.0)).truncate());
                });
                ui.add_space(4.0);
                match &self.phase {
                    Phase::Connecting => {
                        ui.horizontal(|ui| {
                            ui.add(egui::Spinner::new().size(16.0).color(theme::ACCENT));
                            ui.label(theme::muted(match self.lost {
                                Some(_) => "Liaison coupée. Nouvelles tentatives en cours",
                                None if self.far => "Recherche de ce poste par Internet, une dizaine de secondes",
                                None => "Connexion : recherche du chemin le plus rapide",
                            }));
                        });
                        if self.lost.is_some() {
                            if self.transfers.interrupted() {
                                ui.label(theme::muted("L'échange de fichiers reprendra là où il s'est arrêté."));
                            }
                            ui.add_space(4.0);
                            self.quit |= theme::button(ui, icon::CLOSE, "Fermer").clicked();
                        }
                    }
                    Phase::Knocking { code, ports, since } => {
                        ui.label("Donnez ce code à la personne devant l'autre PC :");
                        ui.horizontal(|ui| {
                            ui.label(egui::RichText::new(code).monospace().size(24.0).color(theme::ACCENT));
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| theme::copy_button(ui, code, "Copier le code"));
                        });
                        ui.label(theme::muted(
                            "Elle le colle dans « Code de l'autre poste », sous son code d'invitation, puis clique sur « Laisser entrer ». \
                             La connexion se fait alors toute seule. Gardez cette fenêtre ouverte.",
                        ));
                        ui.label(theme::muted(format!(
                            "Rien après une minute ? Vérifiez que l'invitation affichée là-bas est toujours {}, et que les deux PC ont la même \
                             version de Vifdesk.",
                            self.target
                        )));
                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            self.quit |= theme::button(ui, icon::CLOSE, "Annuler").clicked();
                            if theme::button(ui, icon::COPY, "Copier le diagnostic").on_hover_text("À coller dans un message d'aide. Aucun mot de passe.").clicked() {
                                ui.ctx().copy_text(format!(
                                    "Vifdesk {}, {}\ncôté qui contrôle, code affiché depuis {} s\naccès par Internet : {ports}\n{} paquet(s) reçu(s) de l'autre poste",
                                    crate::version(),
                                    std::env::consts::OS,
                                    since.elapsed().as_secs(),
                                    self.me.heard.load(Ordering::Relaxed),
                                ));
                            }
                        });
                    }
                    Phase::Ask { why } => {
                        ui.label(theme::muted("Mot de passe affiché sur le poste distant, ou son mot de passe permanent"));
                        let edit = egui::TextEdit::singleline(&mut self.password).password(true).hint_text("Mot de passe");
                        let field = theme::field(ui, icon::KEY, f32::INFINITY, edit);
                        if !field.has_focus() && !field.lost_focus() {
                            field.request_focus();
                        }
                        if !why.is_empty() {
                            theme::status(ui, theme::DANGER, why);
                        }
                        ui.horizontal(|ui| {
                            if theme::switch(ui, self.remember, "Mémoriser l'accès sur ce poste") {
                                self.remember = !self.remember;
                            }
                            ui.label("Mémoriser l'accès sur ce poste");
                        });
                        ui.add_space(4.0);
                        let ready = !self.password.is_empty();
                        let go = ui.add_enabled_ui(ready, |ui| theme::primary(ui, icon::ARROW, "Se connecter").clicked()).inner;
                        let enter = field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                        connect = (go || enter) && ready;
                    }
                    Phase::Closed(why) => {
                        ui.label(theme::sentence(why));
                        if self.transfers.interrupted() {
                            ui.label(theme::muted("L'échange de fichiers reprendra là où il s'est arrêté."));
                        }
                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            connect = theme::primary(ui, icon::REFRESH, "Se reconnecter").clicked();
                            self.quit |= theme::button(ui, icon::CLOSE, "Fermer").clicked();
                        });
                    }
                    Phase::Live => {}
                }
            });
        });
        if connect {
            if self.password.is_empty() {
                self.begin();
            } else {
                self.connect(Credential::Password(self.password.clone()), Duration::ZERO);
            }
        }
    }

    /// Utilise l'accès mémorisé s'il existe, sinon demande le mot de passe.
    fn begin(&mut self) {
        if let Some(s) = &self.secret {
            return self.connect(Credential::Known(s.clone()), Duration::ZERO);
        }
        let known = Config::load().ok().and_then(|c| c.recent(&self.target.to_string())?.secret());
        match known {
            Some(s) => {
                self.remember = true;
                self.connect(Credential::Known(s), Duration::ZERO);
            }
            None => self.phase = Phase::Ask { why: String::new() },
        }
    }

    fn bar(&mut self, ui: &mut egui::Ui, win: &Window) {
        let now = Instant::now();
        if self.at_top(win) && self.focused || self.over_bar(win) {
            self.bar_until = now + Duration::from_millis(900);
        }
        if self.tool.is_some() {
            // Les outils restent sous la main, sauf pendant un trait, qui peut passer dessous.
            self.bar_until = if self.stroke.is_some() { now } else { now + Duration::from_secs(1) };
        }
        self.bar_shown = now < self.bar_until;
        if !self.bar_shown {
            return;
        }
        if self.tool.is_none() {
            ui.ctx().request_repaint_after(self.bar_until - now);
        }
        let Some(s) = self.session.clone() else { return };
        // Dans une petite fenêtre, il ne reste que les icônes ; leur nom apparaît sous la souris.
        let screens = if self.displays.len() > 1 { 80.0 * (self.displays.len() + 1) as f32 } else { 0.0 };
        let wide = ui.ctx().content_rect().width() >= 1030.0 + screens + if self.secure { 40.0 } else { 0.0 };
        let shown = egui::Area::new(egui::Id::unique("barre")).anchor(egui::Align2::CENTER_TOP, [0.0, 8.0 + shell::top(win) as f32]).show(ui.ctx(), |ui| {
            theme::floating(theme::LINE).inner_margin(egui::Margin::symmetric(10, 6)).show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    if wide {
                        ui.add_space(6.0);
                        ui.label(theme::strong(&s.host_name, 14.5));
                        ui.label(theme::muted(if s.via == Via::Direct { "direct" } else { "via relais" }));
                        gap(ui);
                    }
                    if self.displays.len() > 1 {
                        let named = |(i, d): (usize, &DisplayInfo)| {
                            (i as u8, format!("Écran {}", i + 1), format!("{} ({} x {})", d.name, d.width, d.height))
                        };
                        let mut all: Vec<_> = self.displays.iter().enumerate().map(named).collect();
                        // Une image plus large que ce que gère la carte graphique d'ici ne s'afficherait pas.
                        if let Some((w, h)) = self.all.filter(|a| self.quad.as_ref().is_some_and(|q| a.0.max(a.1) <= q.max_side)) {
                            all.push((ALL_DISPLAYS, "Tous".into(), format!("Tous les écrans ensemble ({w} x {h})")));
                        }
                        if let Some(n) = theme::segments(ui, self.display, &all) {
                            self.wanted = n;
                            s.send(ClientMsg::SelectDisplay(n));
                        }
                    }
                    let all = [
                        (Quality::Auto, "Auto", "S'adapte à la liaison"),
                        (Quality::Speed, "Fluide", "Moins de données : pour les liaisons lentes"),
                        (Quality::Sharp, "Net", "Qualité maximale : pour le réseau local"),
                    ];
                    if let Some(q) = theme::segments(ui, self.settings.quality, &all.map(|(q, n, t)| (q, n.into(), t.into()))) {
                        self.settings.quality = q;
                        s.send(ClientMsg::Settings(self.settings));
                    }
                    gap(ui);
                    let may = self.may();
                    for (tool, glyph, name, tip) in [
                        (Tool::Pen, icon::PENCIL, "Crayon", "Dessine sur l'écran distant ; recliquer rend la souris"),
                        (Tool::Eraser, icon::ERASER, "Gomme", "Efface le dessin sous la souris ; recliquer rend la souris"),
                    ] {
                        let on = self.tool == Some(tool);
                        if ui.add_enabled_ui(may.drawing, |ui| theme::tool(ui, glyph, name, wide, on, tip)).inner.clicked() {
                            self.pick((!on).then_some(tool));
                        }
                    }
                    let wipe = |ui: &mut egui::Ui| theme::tool(ui, icon::TRASH, "Tout effacer", wide, false, "Retire tout le dessin");
                    if ui.add_enabled_ui(may.drawing, wipe).inner.clicked() {
                        self.echo.clear();
                        s.send(ClientMsg::ClearDrawing);
                    }
                    gap(ui);
                    let tip = format!("Envoie des fichiers à {}. Les glisser dans la fenêtre marche aussi, comme les copier ici puis Ctrl+V.", s.host_name);
                    if ui.add_enabled_ui(may.files, |ui| theme::tool(ui, icon::UPLOAD, "Fichiers", wide, false, &tip)).inner.clicked() {
                        self.pick_files();
                    }
                    let on = self.settings.sound;
                    let (glyph, tip) = match on {
                        true => (icon::SOUND, "Vous entendez l'autre poste. Cliquer pour couper ici"),
                        false => (icon::SILENT, "Son coupé ici. Cliquer pour entendre l'autre poste"),
                    };
                    if ui.add_enabled_ui(may.sound, |ui| theme::tool(ui, glyph, "Son", false, on && may.sound, tip)).inner.clicked() {
                        self.settings.sound = !on;
                        s.send(ClientMsg::Settings(self.settings));
                        if let Err(e) = Config::update(|c| c.muted = on) {
                            log::warn!("réglage du son non enregistré : {e:#}");
                        }
                    }
                    let tip = "Ouvre le gestionnaire des tâches distant (Ctrl+Maj+Échap)";
                    let tasks = |ui: &mut egui::Ui| theme::tool(ui, icon::TASKS, "Gestionnaire des tâches", false, false, tip);
                    if ui.add_enabled_ui(may.keyboard, tasks).inner.clicked() {
                        for (scancode, down) in [(0x1D, true), (0x2A, true), (1, true), (1, false), (0x2A, false), (0x1D, false)] {
                            s.send(ClientMsg::Key { scancode, down });
                        }
                    }
                    if self.secure {
                        let tip = "Ouvre l'écran de sécurité de Windows sur l'autre poste, par exemple pour ouvrir une session";
                        let attention = |ui: &mut egui::Ui| theme::tool(ui, icon::KEY, "Ctrl+Alt+Suppr", false, false, tip);
                        if ui.add_enabled_ui(may.keyboard, attention).inner.clicked() {
                            s.send(ClientMsg::SecureAttention);
                        }
                    }
                    if theme::tool(ui, icon::GAUGE, "Mesures", false, self.show_stats, "Images par seconde, débit et délai").clicked() {
                        self.show_stats = !self.show_stats;
                    }
                    let (glyph, name) =
                        if self.fullscreen { (icon::MINIMIZE, "Fenêtre") } else { (icon::MAXIMIZE, "Plein écran") };
                    if theme::tool(ui, glyph, name, false, false, "Ctrl+Alt+Entrée").clicked() {
                        self.keys.toggle_fullscreen.store(true, Ordering::Relaxed);
                    }
                    self.quit |= theme::danger(ui, icon::LEAVE, "Quitter", wide).on_hover_text("Met fin au contrôle").clicked();
                });
            });
        });
        self.bar_rect = shown.response.rect;
    }

    /// Fenêtre d'échange de fichiers : une zone de dépôt, et ce qui est en cours.
    fn files_window(&mut self, ui: &mut egui::Ui, win: &Window) {
        let Some(s) = self.session.clone() else { return };
        let may = self.may();
        egui::CentralPanel::default().frame(theme::page()).show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(theme::glyph(icon::FILES, 20.0, theme::ACCENT));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    self.quit |= theme::danger(ui, icon::LEAVE, "Quitter", false).on_hover_text("Quitter").clicked();
                    let tip = "Voir et piloter l'écran de l'autre poste";
                    let see = |ui: &mut egui::Ui| theme::button(ui, icon::MONITOR, "Voir son écran").on_hover_text(tip);
                    let seen = ui.add_enabled_ui(self.rights.screen, see).inner.on_disabled_hover_text("L'autre poste ne le permet pas");
                    if seen.clicked() {
                        self.files = false;
                        s.take_control();
                        s.send(ClientMsg::Settings(self.settings));
                        self.renamed = true;
                        win.set_min_inner_size(Some(shell::around((480.0, 320.0))));
                        let _ = win.request_inner_size(shell::around((1280.0, 760.0)));
                        self.bar_until = Instant::now() + Duration::from_secs(4);
                    }
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        ui.add(egui::Label::new(theme::strong(&s.host_name, 18.0)).truncate());
                    });
                });
            });
            ui.add_space(6.0);
            let color = if self.hover && may.files { theme::ACCENT } else { theme::LINE };
            theme::card().stroke(egui::Stroke::new(1.0, color)).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.vertical_centered(|ui| {
                    ui.add_space(8.0);
                    ui.label(theme::glyph(icon::UPLOAD, 34.0, if may.files { theme::ACCENT } else { theme::MUTED }));
                    if may.files {
                        ui.label(theme::strong("Déposez ici des fichiers ou des dossiers", 16.0));
                        ui.label(theme::muted("Ou copiez-les sur ce PC, puis Ctrl+V dans cette fenêtre."));
                    } else {
                        ui.label(theme::strong("L'autre poste ne permet pas les fichiers", 16.0));
                        ui.label(theme::muted("L'échange reprendra dès que la personne sur place l'autorisera."));
                    }
                    ui.add_space(4.0);
                    if ui.add_enabled_ui(may.files, |ui| theme::primary(ui, icon::FOLDER, "Choisir des fichiers").clicked()).inner {
                        self.pick_files();
                    }
                    ui.add_space(4.0);
                });
            });
            if let Some((text, t)) = &self.notice {
                let left = NOTICE.saturating_sub(t.elapsed());
                if left.is_zero() {
                    self.notice = None;
                } else {
                    ui.ctx().request_repaint_after(left);
                    theme::status(ui, if self.good { theme::ACCENT } else { theme::DANGER }, text);
                }
            }
            if self.transfers.is_empty() {
                ui.add_space(6.0);
                ui.label(theme::muted(format!(
                    "Tout arrive dans le dossier Téléchargements de {}. Pour recevoir : les fichiers copiés sur l'autre poste (Ctrl+C) apparaissent ici.",
                    s.host_name
                )));
            }
            theme::scroll("fichiers").show(ui, |ui| self.transfers.list(ui, &s, false));
        });
    }

    fn stats(&mut self, ui: &mut egui::Ui) {
        let Some(s) = &self.session else { return };
        let dt = self.rates.since.elapsed();
        if dt > Duration::from_millis(700) {
            let now = s.screen().stats;
            let (n, b) = (now.frames - self.rates.frames, now.bytes - self.rates.bytes);
            let (w, h) = s.screen().size();
            self.rates = Rates {
                since: Instant::now(),
                frames: now.frames,
                bytes: now.bytes,
                shown: [
                    (format!("{w} x {h}"), "écran"),
                    (format!("{:.0}", n as f64 / dt.as_secs_f64()), "images/s"),
                    (format!("{:.2}", b as f64 * 8e-6 / dt.as_secs_f64()), "Mb/s"),
                    (format!("{:.1}", s.rtt().as_secs_f64() * 1000.0), "ms aller-retour"),
                ],
            };
        }
        ui.ctx().request_repaint_after(Duration::from_millis(750));
        egui::Area::new(egui::Id::unique("mesures")).anchor(egui::Align2::LEFT_BOTTOM, [10.0, -10.0]).show(ui.ctx(), |ui| {
            theme::floating(theme::LINE).inner_margin(egui::Margin::symmetric(14, 6)).show(ui, |ui| {
                ui.horizontal(|ui| {
                    for (value, unit) in &self.rates.shown {
                        ui.label(egui::RichText::new(value).monospace().size(14.0).color(theme::ACCENT));
                        ui.label(theme::muted(*unit));
                        ui.add_space(6.0);
                    }
                });
            });
        });
    }

    fn sync_cursor(&self, win: &Window) {
        if !self.live() || self.files || !self.may().screen || self.over_ui(win) {
            win.set_cursor_visible(true);
            win.set_cursor(winit::window::CursorIcon::Default);
            return;
        }
        if self.tool.is_some() {
            win.set_cursor_visible(true);
            win.set_cursor(winit::window::CursorIcon::Crosshair);
            return;
        }
        match &self.cursor {
            Some(c) => {
                win.set_cursor(Cursor::Custom(c.clone()));
                win.set_cursor_visible(true);
            }
            // Curseur masqué à distance (jeu, vidéo) : masqué ici aussi, sauf hors de l'image.
            None => win.set_cursor_visible(self.shape.is_none()),
        }
    }
}

/// Sépare deux groupes de la barre.
fn gap(ui: &mut egui::Ui) {
    ui.add_space(3.0);
    ui.add(egui::Separator::default().vertical().shrink(5.0));
    ui.add_space(3.0);
}

/// Message posé sur l'image distante.
fn notice(ui: &mut egui::Ui, glyph: &str, color: egui::Color32, text: &str) {
    theme::floating(color).inner_margin(egui::Margin::symmetric(16, 8)).show(ui, |ui| {
        ui.horizontal(|ui| {
            ui.label(theme::glyph(glyph, 18.0, color));
            // Mis en lignes d'après la fenêtre : la zone flottante, elle, garderait la largeur du message précédent.
            let width = (ui.ctx().content_rect().width() - 100.0).max(120.0);
            let font = egui::TextStyle::Body.resolve(ui.style());
            let text = ui.painter().layout(text.into(), font, ui.visuals().text_color(), width);
            ui.label(text);
        });
    });
}

fn button(b: winit::event::MouseButton) -> Option<MouseButton> {
    use winit::event::MouseButton as W;
    Some(match b {
        W::Left => MouseButton::Left,
        W::Right => MouseButton::Right,
        W::Middle => MouseButton::Middle,
        W::Back => MouseButton::Back,
        W::Forward => MouseButton::Forward,
        W::Other(_) => return None,
    })
}

impl View for Viewer {
    fn start(&mut self, _: &egui::Context, waker: Waker) {
        *self.keys.waker.lock().unwrap() = Some(waker.clone());
        self.waker = Some(waker);
        self.begin();
    }

    /// Fenêtre réduite, rien n'est dessiné, mais les échanges de fichiers et la reconnexion continuent.
    fn woken(&mut self, _: &Window) {
        self.drain();
    }

    fn title(&mut self) -> Option<String> {
        std::mem::take(&mut self.renamed).then(|| format!("{} - Vifdesk", self.title))
    }

    fn cursor(&self, win: &Window) {
        self.sync_cursor(win);
    }

    fn event(&mut self, ev: &WindowEvent, win: &Window) -> bool {
        if let WindowEvent::Moved(_) | WindowEvent::ScaleFactorChanged { .. } = ev {
            self.paced = false;
        }
        if let WindowEvent::Focused(f) = ev {
            self.focused = *f;
            if !f {
                // Sinon une touche relâchée ailleurs resterait enfoncée à distance.
                self.keys.release_all();
                self.buttons.clear();
                self.stroke = None;
            }
            self.update_grab();
            return false;
        }
        if !self.live() {
            if let WindowEvent::CursorMoved { position, .. } = ev {
                self.pointer = (position.x, position.y);
            }
            return false;
        }
        if self.files {
            match ev {
                WindowEvent::ModifiersChanged(m) => self.ctrl = m.state().control_key(),
                WindowEvent::KeyboardInput { event, is_synthetic: false, .. } => {
                    let v = keys::scancode(event.physical_key) == Some(KEY_V);
                    if v && self.ctrl && event.state == ElementState::Pressed && !event.repeat {
                        match self.session.as_ref().and_then(|s| s.take_copied()) {
                            Some(files) => self.dropped.extend(files),
                            None => self.tell("Rien à coller : copiez d'abord des fichiers sur ce PC.".into(), false),
                        }
                        win.request_redraw();
                    }
                    return v;
                }
                WindowEvent::HoveredFile(_) | WindowEvent::HoveredFileCancelled | WindowEvent::DroppedFile(_) => {}
                _ => return false,
            }
        }
        let may = self.may();
        match ev {
            WindowEvent::HoveredFile(_) | WindowEvent::HoveredFileCancelled | WindowEvent::DroppedFile(_) => {
                self.hover = matches!(ev, WindowEvent::HoveredFile(_));
                if let (WindowEvent::DroppedFile(p), true) = (ev, may.files) {
                    self.dropped.push(p.clone());
                }
                win.request_redraw();
                true
            }
            _ if self.files => false,
            WindowEvent::CursorMoved { position, .. } => {
                let was = self.over_ui(win);
                self.pointer = (position.x, position.y);
                let is = self.over_ui(win);
                if let Some(tool) = self.tool {
                    if self.stroke.is_some() {
                        self.draw_to_pointer(tool, false);
                    }
                    if self.stroke.is_some() || tool == Tool::Eraser {
                        win.request_redraw();
                    }
                } else if !is || !self.buttons.is_empty() {
                    if let (Some((x, y)), true) = (self.place.normalize(position.x, position.y), may.mouse) {
                        self.send(ClientMsg::MouseMove { x, y });
                    }
                    if self.remote_pointer.take().is_some() {
                        win.request_redraw();
                    }
                }
                if was != is {
                    self.sync_cursor(win);
                }
                // L'interface n'a besoin de la souris que près de la barre ; ailleurs, la lui donner
                // redessinerait la fenêtre à chaque mouvement.
                !(was || is || self.at_top(win) || self.bar_shown)
            }
            // En fenêtre, le bord haut est trop fin pour s'y arrêter : sortir par là montre aussi la barre.
            WindowEvent::CursorLeft { .. } => {
                if self.pointer.1 < 48.0 * win.scale_factor() && self.buttons.is_empty() {
                    self.bar_until = Instant::now() + Duration::from_millis(2500);
                    win.request_redraw();
                }
                false
            }
            WindowEvent::MouseInput { state, button: b, .. } => {
                let Some(b) = button(*b) else { return true };
                let down = *state == ElementState::Pressed;
                if down && self.over_ui(win) {
                    return false;
                }
                if let Some(tool) = self.tool {
                    if b == MouseButton::Left {
                        self.stroke = None;
                        if down {
                            self.draw_to_pointer(tool, true);
                        }
                        win.request_redraw();
                    }
                    return !self.bar_shown || down;
                }
                let held = self.buttons.contains(&b);
                if !down && !held {
                    return false;
                }
                self.buttons.retain(|o| *o != b);
                if !may.mouse {
                    return true;
                }
                if down {
                    self.buttons.push(b);
                    self.keys.gestures.fetch_add(1, Ordering::Relaxed);
                }
                self.send(ClientMsg::MouseButton { button: b, down });
                true
            }
            WindowEvent::MouseWheel { delta, .. } => {
                if self.over_ui(win) {
                    return false;
                }
                let (x, y) = match delta {
                    MouseScrollDelta::LineDelta(x, y) => (*x as f64 * 120.0, *y as f64 * 120.0),
                    MouseScrollDelta::PixelDelta(p) => (p.x * 2.0, p.y * 2.0),
                };
                let c = |v: f64| v.round().clamp(-12000.0, 12000.0) as i16;
                if may.mouse {
                    self.send(ClientMsg::Wheel { dx: c(-x), dy: c(y) });
                }
                true
            }
            WindowEvent::KeyboardInput { event, is_synthetic, .. } => {
                if let (Some(sc), false) = (keys::scancode(event.physical_key), *is_synthetic) {
                    self.keys.key(sc, event.state == ElementState::Pressed);
                }
                true
            }
            WindowEvent::ModifiersChanged(_) | WindowEvent::Ime(_) => true,
            _ => false,
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, win: &Window) {
        self.drain();
        self.update_grab();
        if self.keys.toggle_fullscreen.swap(false, Ordering::Relaxed) {
            self.set_fullscreen(!self.fullscreen, win);
        }
        if !self.live() {
            if self.fullscreen {
                self.set_fullscreen(false, win);
            }
            return self.dialog(ui);
        }
        self.send_files();
        if self.files {
            return self.files_window(ui, win);
        }
        let may = self.may();
        if !may.screen {
            egui::Area::new(egui::Id::unique("masque")).anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0]).show(ui.ctx(), |ui| {
                ui.vertical_centered(|ui| {
                    ui.label(theme::glyph(icon::HIDDEN, 40.0, theme::MUTED));
                    ui.label(theme::strong("L'autre poste ne montre pas son écran", 18.0));
                    ui.label(theme::muted("Il apparaîtra ici dès que la personne sur place le permettra."));
                });
            });
        }
        self.bar(ui, win);
        if let Some(s) = self.session.clone() {
            self.transfers.ui(ui, &s, self.bar_shown, may.clipboard);
            if self.hover && may.files {
                egui::Area::new(egui::Id::unique("depot")).anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0]).show(ui.ctx(), |ui| {
                    notice(ui, icon::UPLOAD, theme::ACCENT, &format!("Déposer pour envoyer à {}", s.host_name));
                });
            }
        }
        if self.show_stats {
            self.stats(ui);
        }
        let k = win.scale_factor();
        self.drawing(ui, k);
        if let (Some((x, y)), true) = (self.remote_pointer, may.screen) {
            // Quelqu'un bouge la souris sur place : on montre où.
            let (x, y) = self.place.to_window(x, y);
            let at = egui::pos2((x / k) as f32, (y / k) as f32);
            let p = ui.ctx().layer_painter(egui::LayerId::background());
            p.circle_stroke(at, 7.0, egui::Stroke::new(3.0, theme::BG));
            p.circle_stroke(at, 7.0, egui::Stroke::new(1.5, theme::ACCENT));
        }
        // Au-dessus des mesures et des échanges de fichiers quand ils sont affichés.
        let mut low: f32 = if self.show_stats { -70.0 } else { -24.0 };
        if self.transfers.rect.is_positive() {
            let height = ui.ctx().content_rect().height();
            low = low.min(self.transfers.rect.top() - height - 10.0).max(-0.75 * height);
        }
        if self.local && (may.mouse || may.keyboard) {
            egui::Area::new(egui::Id::unique("main")).anchor(egui::Align2::CENTER_BOTTOM, [0.0, low]).show(ui.ctx(), |ui| {
                let text = "La personne sur place a la main. Vous la retrouvez 3 s après son dernier geste.";
                notice(ui, icon::HAND, theme::ACCENT, text);
            });
        }
        if let Some((text, t)) = &self.notice {
            let left = NOTICE.saturating_sub(t.elapsed());
            if left.is_zero() {
                self.notice = None;
            } else {
                ui.ctx().request_repaint_after(left);
                egui::Area::new(egui::Id::unique("avis")).anchor(egui::Align2::CENTER_BOTTOM, [0.0, if self.local { low - 60.0 } else { low }]).show(ui.ctx(), |ui| {
                    let (glyph, color) = if self.good { (icon::CHECK, theme::ACCENT) } else { (icon::WARNING, theme::DANGER) };
                    notice(ui, glyph, color, text);
                });
            }
        }
    }

    fn paint(&mut self, gl: &glow::Context, win: &Window) {
        let shown = self.may().screen;
        let Some(s) = &self.session else { return };
        if !shown {
            self.place = Placement::default();
            return;
        }
        if self.quad.is_none() {
            match Quad::new(gl) {
                Ok(q) => self.quad = Some(q),
                Err(e) => {
                    log::error!("{e:#}");
                    self.phase = Phase::Closed(format!("Affichage impossible : {e:#}"));
                    return;
                }
            }
        }
        let Some(quad) = &mut self.quad else { return };
        let size = win.inner_size().into();
        let mut screen = s.screen();
        let up = screen.take_update();
        let (corner, room) = shell::room(win);
        self.place = Placement::fit(screen.size(), corner, room, self.fullscreen);
        if up.resized || !up.dirty.is_empty() {
            quad.upload(gl, screen.size(), screen.pixels(), up);
        }
        drop(screen);
        if self.place.w > 0.0 {
            quad.draw(gl, self.place, size);
        }
    }

    fn after(&mut self, win: &Window, el: &ActiveEventLoop) {
        if !self.paced {
            self.paced = true;
            self.set_pace(win);
        }
        if let Some(Some(c)) = &self.shape {
            let made = CustomCursor::from_rgba(c.rgba.clone(), c.width, c.height, c.hot_x, c.hot_y);
            match made {
                Ok(src) => self.cursor = Some(el.create_custom_cursor(src)),
                Err(e) => log::debug!("curseur : {e}"),
            }
            self.shape = None;
            self.sync_cursor(win);
        } else if matches!(self.shape, Some(None)) && self.cursor.take().is_some() {
            self.sync_cursor(win);
        }
        if self.quit {
            el.exit();
        }
    }
}

impl Drop for Viewer {
    fn drop(&mut self) {
        keygrab::set_active(false);
        self.keys.release_all();
        *self.keys.session.lock().unwrap() = None;
        self.session = None;
        // Laisse partir le message de fermeture.
        std::thread::sleep(Duration::from_millis(60));
    }
}
