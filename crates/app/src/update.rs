//! Mises à jour de ce programme : recherche régulière sur un thread à part, qui dort le reste du temps, puis mise en place quand
//! personne ne se sert de Vifdesk. Voir `vifdesk_engine::update`.
//!
//! Le programme ordinaire se remplace lui-même. Celui de l'accès complet n'en a pas le droit : le service s'en charge, et chaque
//! Vifdesk ouvert laisse ensuite la place au nouveau.

use crate::full;
use anyhow::{ensure, Context, Result};
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use vifdesk_engine::config::Config;
use vifdesk_engine::update::{self, Number, Release, Source};

/// Le démarrage de Windows, et celui du réseau, passent d'abord.
const FIRST: Duration = Duration::from_secs(20);
const EVERY: Duration = Duration::from_secs(12 * 3600);
const RETRY: Duration = Duration::from_secs(1800);
/// Un poste plus récent qui se présente fait chercher tout de suite, mais pas plus souvent : il peut mentir.
const CALLED: Duration = Duration::from_secs(600);
/// Une version prête attend le bon moment, que l'accueil juge à cet intervalle.
const PACE: Duration = Duration::from_secs(20);
/// Un autre Vifdesk a pu faire changer le programme installé.
const GLANCE: Duration = Duration::from_secs(60);
/// Temps laissé au service pour télécharger et installer, et intervalle entre deux regards.
const SERVICE: Duration = Duration::from_secs(600);
const SOON: Duration = Duration::from_secs(1);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum State {
    /// Pas encore cherchée.
    Unknown,
    Looking,
    Current,
    /// N'attend plus que de prendre la place de celle-ci.
    Ready(Number),
    /// Le service l'installe.
    Installing(Number),
    Failed(String),
}

enum Order {
    /// Chercher maintenant. Faux : à cause d'un poste plus récent.
    Look(bool),
    Automatic(bool),
    /// L'état vient de changer : ne pas dormir jusqu'à la prochaine recherche.
    Stir,
}

/// Version prête : son programme, vérifié, ou rien si le service la télécharge lui-même.
type Ready = (Release, Option<PathBuf>);

struct Shared {
    state: State,
    since: Instant,
    ready: Option<Ready>,
    /// Un poste plus récent n'a pas pu entrer : ne pas attendre que l'endroit soit désert.
    urgent: bool,
}

impl Shared {
    fn set(&mut self, state: State) {
        (self.state, self.since) = (state, Instant::now());
    }
}

#[derive(Clone)]
pub struct Updates {
    shared: Arc<Mutex<Shared>>,
    orders: Sender<Order>,
}

/// Comment la nouvelle version prend la suite.
pub enum Next {
    /// Elle est en place : lancer ce programme et s'arrêter.
    Run(PathBuf),
    /// Le service l'installe : elle sera prête plus tard.
    Wait,
}

impl Updates {
    /// `None` si ce programme ne sait pas se mettre à jour. `wake` : appelé quand l'état change, et de temps en temps tant qu'une
    /// version attend.
    pub fn start(automatic: bool, wake: impl Fn() + Send + 'static) -> Option<Self> {
        let source = Source::known()?;
        let (orders, rx) = channel();
        let shared = Shared { state: State::Unknown, since: Instant::now(), ready: None, urgent: false };
        let shared = Arc::new(Mutex::new(shared));
        let watch = Watch { source, shared: shared.clone(), automatic, wake: Box::new(wake) };
        std::thread::Builder::new().name("vifdesk-maj".into()).spawn(move || watch.run(&rx)).ok()?;
        Some(Self { shared, orders })
    }

    pub fn state(&self) -> State {
        self.shared.lock().unwrap().state.clone()
    }

    pub fn urgent(&self) -> bool {
        self.shared.lock().unwrap().urgent
    }

    pub fn look(&self) {
        let _ = self.orders.send(Order::Look(true));
    }

    /// Un poste plus récent s'est présenté.
    pub fn called(&self) {
        let _ = self.orders.send(Order::Look(false));
    }

    pub fn set_automatic(&self, on: bool) {
        let _ = self.orders.send(Order::Automatic(on));
    }

    pub fn failed(&self, why: String) {
        self.shared.lock().unwrap().set(State::Failed(why));
    }

    /// Met en place la version prête. À n'appeler que quand personne n'est connecté à ce poste.
    pub fn apply(&self) -> Option<Next> {
        if let Some((p, _)) = full::renewed() {
            return Some(Next::Run(p));
        }
        let mut s = self.shared.lock().unwrap();
        let (release, program) = s.ready.take()?;
        let done = match program {
            Some(new) => std::env::current_exe().map_err(Into::into).and_then(|exe| {
                update::replace(&new, &release, &exe)?;
                Ok(Next::Run(exe))
            }),
            None => vifdesk_engine::platform::agent::update().map(|()| Next::Wait),
        };
        log::info!("mise en place de la version {}", release.version);
        s.set(match &done {
            Ok(_) => State::Installing(release.version),
            Err(e) => State::Failed(format!("{e:#}")),
        });
        let _ = self.orders.send(Order::Stir);
        done.inspect_err(|e| log::warn!("mise à jour : {e:#}")).ok()
    }
}

struct Watch {
    source: Source,
    shared: Arc<Mutex<Shared>>,
    automatic: bool,
    wake: Box<dyn Fn() + Send>,
}

impl Watch {
    fn run(mut self, orders: &Receiver<Order>) {
        if let Ok(exe) = std::env::current_exe() {
            update::tidy(&exe);
        }
        let mut next = Instant::now() + FIRST;
        let mut called: Option<Instant> = None;
        loop {
            let state = self.shared.lock().unwrap().state.clone();
            let pace = match state {
                State::Installing(_) => SOON,
                State::Ready(_) => PACE,
                _ if full::by_service() => GLANCE,
                _ => EVERY,
            };
            let go = match orders.recv_timeout(pace.min(next.saturating_duration_since(Instant::now()))) {
                Ok(Order::Look(true)) => true,
                Ok(Order::Stir) => false,
                Ok(Order::Look(false)) if !self.automatic => false,
                Ok(Order::Look(false)) => {
                    let go = called.is_none_or(|t| t.elapsed() > CALLED);
                    if go {
                        log::info!("un poste au Vifdesk plus récent s'est présenté");
                        called = Some(Instant::now());
                        self.shared.lock().unwrap().urgent = true;
                    }
                    go
                }
                Ok(Order::Automatic(on)) => {
                    self.automatic = on;
                    false
                }
                Err(RecvTimeoutError::Timeout) => self.automatic && Instant::now() >= next,
                Err(RecvTimeoutError::Disconnected) => return,
            };
            if self.settle() {
                continue;
            }
            if go {
                next = Instant::now() + if self.look() { EVERY } else { RETRY };
            } else if Instant::now() >= next {
                next = Instant::now() + EVERY;
            }
        }
    }

    fn set(&self, state: State) {
        self.shared.lock().unwrap().set(state);
        (self.wake)();
    }

    /// Ce que devient une version prête ou en cours d'installation. Vrai s'il est inutile d'en chercher une autre.
    fn settle(&self) -> bool {
        let (state, since) = {
            let s = self.shared.lock().unwrap();
            (s.state.clone(), s.since)
        };
        if let Some((_, v)) = full::renewed() {
            match state {
                State::Ready(r) if r == v => (self.wake)(),
                _ => self.set(State::Ready(v)),
            }
            return true;
        }
        match state {
            State::Ready(_) => (self.wake)(),
            State::Installing(_) if since.elapsed() < SERVICE => return true,
            State::Installing(_) => self.set(State::Failed("le service de l'accès complet ne l'a pas installée".into())),
            _ => {}
        }
        false
    }

    /// Faux si la recherche a échoué.
    fn look(&self) -> bool {
        let ready = self.shared.lock().unwrap().ready.as_ref().map(|r| r.0.version);
        if ready.is_none() {
            self.set(State::Looking);
        }
        match self.newer(ready.unwrap_or(Number::ours())) {
            Ok(Some(r)) => {
                let version = r.0.version;
                log::info!("version {version} prête");
                self.shared.lock().unwrap().ready = Some(r);
                self.set(State::Ready(version));
                true
            }
            Ok(None) => {
                if ready.is_none() {
                    self.shared.lock().unwrap().urgent = false;
                    self.set(State::Current);
                }
                true
            }
            Err(e) => {
                log::info!("recherche d'une nouvelle version : {e:#}");
                if ready.is_none() {
                    self.set(State::Failed(format!("{e:#}")));
                }
                false
            }
        }
    }

    fn newer(&self, than: Number) -> Result<Option<Ready>> {
        let Some(release) = self.source.newer(than)? else { return Ok(None) };
        if full::by_service() {
            return Ok(Some((release, None)));
        }
        ensure!(
            update::replaceable(&std::env::current_exe()?),
            "la version {} existe, mais Vifdesk ne peut pas écrire dans le dossier où il se trouve. Le déplacer, par exemple dans Documents",
            release.version
        );
        log::info!("téléchargement de la version {}", release.version);
        let new = self.source.bring(&release, &folder()?)?;
        Ok(Some((release, Some(new))))
    }
}

fn folder() -> Result<PathBuf> {
    Ok(vifdesk_engine::config::default_dir()?.join("maj"))
}

/// Lance le programme qui prend la suite de celui-ci, et lui donne le mot de passe temporaire : la personne qui l'a déjà noté peut
/// continuer de s'en servir. `how` : `reduit`, `host`, ou rien.
pub fn hand_over(program: PathBuf, how: &[&str], temporary: &str) -> Result<()> {
    let mut c = Command::new(program);
    let mut child = c.arg("suite").args(how).stdin(Stdio::piped()).spawn().context("lancement de la nouvelle version")?;
    if let Some(mut to) = child.stdin.take() {
        // Par l'entrée standard : une ligne de commande se lit depuis les autres programmes.
        writeln!(to, "{temporary}")?;
    }
    Ok(())
}

/// Attend que le programme d'avant ait rendu le poste.
pub fn wait_turn(cfg: &Config) {
    let end = Instant::now() + Duration::from_secs(15);
    while matches!(crate::single_instance(cfg), Ok(None)) && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(30));
    }
    let _ = folder().and_then(|d| Ok(std::fs::remove_dir_all(d)?));
}
