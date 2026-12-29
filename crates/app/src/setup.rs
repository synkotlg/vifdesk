//! Installation sur ce PC, sous Windows seulement : menu du premier lancement, et désinstallation. Un seul programme fait tout : il
//! se copie lui-même à sa place, puis s'y ouvre.
//!
//! Deux emplacements. Le dossier de la personne ne demande aucun droit. Celui du système, `Program Files`, va avec l'accès complet :
//! voir `platform::service`.

use crate::shell::{self, View, Waker, WindowSpec};
use crate::theme::{self, icon};
use anyhow::{bail, Result};
use std::sync::mpsc::{channel, Receiver};
use vifdesk_engine::config::Config;
use winit::window::Window;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(not(windows), allow(dead_code))]
pub enum Place {
    /// Ce système n'est pas concerné.
    Impossible,
    Nowhere,
    /// Dossier de la personne.
    Mine,
    /// Dossier du système, avec l'accès complet.
    System,
}

/// Choix du menu.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Wishes {
    pub desktop: bool,
    pub startup: bool,
    pub updates: bool,
    pub internet: bool,
    pub system: bool,
}

#[cfg(not(windows))]
mod imp {
    use super::*;

    pub fn place() -> Place {
        Place::Impossible
    }
    pub fn here() -> bool {
        false
    }
    pub fn moved() -> bool {
        false
    }
    pub fn refresh() {}
    pub fn on_desktop() -> bool {
        false
    }
    pub fn at_startup() -> bool {
        false
    }
    pub fn set_desktop(_on: bool) -> Result<()> {
        only()
    }
    pub fn set_startup(_on: bool) -> Result<()> {
        only()
    }
    pub fn install(_w: &Wishes) -> Result<()> {
        only()
    }
    pub fn uninstall(_everything: bool) -> Result<()> {
        only()
    }
    fn only() -> Result<()> {
        bail!("l'installation n'existe que sous Windows")
    }
}

#[cfg(windows)]
mod imp {
    use super::*;
    use anyhow::Context;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use vifdesk_engine::platform::{service, setup};
    use vifdesk_engine::update::Number;

    pub fn place() -> Place {
        match (service::installed(), setup::installed()) {
            (Some(_), _) => Place::System,
            (None, Some(_)) => Place::Mine,
            _ => Place::Nowhere,
        }
    }

    fn program() -> Option<PathBuf> {
        match place() {
            Place::System => service::program().ok(),
            Place::Mine => setup::program().ok(),
            _ => None,
        }
    }

    /// Ce programme est celui qui est installé.
    pub fn here() -> bool {
        let same = |a: &Path, b: &Path| a.to_string_lossy().eq_ignore_ascii_case(&b.to_string_lossy());
        matches!((std::env::current_exe(), program()), (Ok(me), Some(p)) if same(&me, &p))
    }

    /// Lance le programme installé à la place de celui-ci, s'il est de la même version ou plus récent : il s'est peut-être mis à
    /// jour depuis, et lui seul peut avoir l'accès complet.
    pub fn moved() -> bool {
        let version = match place() {
            Place::System => service::installed(),
            Place::Mine => setup::installed(),
            _ => None,
        };
        // Le système compare la version entière, révision comprise : l'agent ne prête ses droits qu'à elle.
        let same = |v: &str| v == crate::version() || v == env!("CARGO_PKG_VERSION");
        let fit = version.is_some_and(|v| same(&v) || v.parse::<Number>().is_ok_and(|v| v > Number::ours()));
        fit && !here() && program().is_some_and(|p| Command::new(p).spawn().is_ok())
    }

    /// Après une mise à jour, la liste des applications installées montre encore l'ancien numéro.
    pub fn refresh() {
        if place() == Place::Mine && here() && setup::installed().as_deref() != Some(env!("CARGO_PKG_VERSION")) {
            if let Err(e) = setup::install(&crate::version()) {
                log::warn!("{e:#}");
            }
        }
    }

    pub fn on_desktop() -> bool {
        setup::on_desktop()
    }

    pub fn at_startup() -> bool {
        setup::at_startup()
    }

    pub fn set_desktop(on: bool) -> Result<()> {
        let p = program().context("Vifdesk n'est pas installé")?;
        setup::set_desktop(on.then_some(&p))
    }

    pub fn set_startup(on: bool) -> Result<()> {
        let p = program().context("Vifdesk n'est pas installé")?;
        setup::set_startup(on.then(|| login(&p)).as_deref())
    }

    /// Réduit : la session s'ouvre sans fenêtre de plus.
    fn login(program: &Path) -> String {
        format!("\"{}\" reduit", program.display())
    }

    pub fn install(w: &Wishes) -> Result<()> {
        let pid = std::process::id();
        let program = if w.system {
            service::elevate(&format!("service install {pid}"))?;
            if let Err(e) = setup::remove() {
                log::warn!("installation précédente : {e:#}");
            }
            service::program()?
        } else {
            let new = setup::installed().is_none();
            let p = setup::install(&crate::version())?;
            if service::installed().is_some() {
                if let Err(e) = service::elevate(&format!("service remove {pid}")) {
                    // Accord refusé : tout reste comme avant.
                    if new {
                        let _ = setup::remove();
                    }
                    return Err(e);
                }
            }
            p
        };
        setup::set_desktop(w.desktop.then_some(&program))?;
        // Avec l'accès complet, il prend à l'ouverture de la session la suite de l'agent, avec les fichiers et le son.
        setup::set_startup((w.startup || w.system).then(|| login(&program)).as_deref())?;
        Config::update(|c| (c.no_update, c.internet, c.portable) = (!w.updates, w.internet, false))?;
        Command::new(program).spawn().context("lancement du programme installé")?;
        Ok(())
    }

    pub fn uninstall(everything: bool) -> Result<()> {
        if service::installed().is_some() {
            service::elevate(&format!("service remove {}", std::process::id()))?;
        }
        setup::set_desktop(None)?;
        setup::set_startup(None)?;
        setup::remove()?;
        if everything {
            Config::erase()?;
        }
        Ok(())
    }
}

pub use imp::*;

/// Le menu d'installation doit s'ouvrir à la place de l'accueil.
pub fn wanted(cfg: &Config) -> bool {
    place() != Place::Impossible && !here() && !cfg.portable
}

/// Ce qui est en place, ou ce qui convient d'ordinaire.
pub fn current(cfg: &Config) -> Wishes {
    let place = place();
    let known = matches!(place, Place::Mine | Place::System);
    Wishes {
        desktop: !known || on_desktop(),
        startup: at_startup(),
        updates: !cfg.no_update,
        internet: cfg.internet,
        system: place == Place::System,
    }
}

/// `vifdesk installer` et `vifdesk desinstaller`.
pub fn command(args: &[&str]) -> Result<()> {
    if place() == Place::Impossible {
        bail!("l'installation n'existe que sous Windows");
    }
    match args {
        ["installer"] => window(Page::Choose(current(&Config::load()?))),
        ["installer", "non"] => Config::update(|c| c.portable = true).map(drop),
        ["installer", "oui", words @ ..] => {
            let mut w = Wishes { desktop: false, startup: false, updates: true, internet: Config::load()?.internet, system: false };
            for word in words {
                match *word {
                    "bureau" => w.desktop = true,
                    "demarrage" => w.startup = true,
                    "sans-maj" => w.updates = false,
                    "sans-internet" => w.internet = false,
                    "complet" => w.system = true,
                    _ => bail!("choix inconnu : {word}. Au choix : bureau, demarrage, sans-maj, sans-internet, complet"),
                }
            }
            install(&w)
        }
        ["desinstaller"] => window(Page::Remove { everything: false }),
        ["desinstaller", "oui"] => uninstall(false),
        ["desinstaller", "oui", "tout"] => uninstall(true),
        _ => bail!("commande inconnue : voir vifdesk help"),
    }
}

enum Page {
    Choose(Wishes),
    Remove {
        /// Effacer aussi les réglages.
        everything: bool,
    },
    Removed,
}

struct Setup {
    page: Page,
    /// Travail en cours, sur un autre thread : Windows peut demander une confirmation.
    work: Option<Receiver<Result<(), String>>>,
    error: String,
    waker: Option<Waker>,
    leaving: bool,
}

fn window(page: Page) -> Result<()> {
    let (title, size) = match page {
        Page::Choose(_) => ("Installer Vifdesk", (600.0, 586.0)),
        _ => ("Désinstaller Vifdesk", (520.0, 270.0)),
    };
    shell::run(
        WindowSpec { title: title.into(), size, min: (460.0, 250.0), local_only: true, minimized: false, discreet: false },
        Setup { page, work: None, error: String::new(), waker: None, leaving: false },
    )
}

/// Ouvre le menu d'installation dans un autre programme, car celui-ci peut avoir à se fermer.
pub fn open(what: &str) -> Result<()> {
    std::process::Command::new(std::env::current_exe()?).arg(what).spawn()?;
    Ok(())
}

impl Setup {
    fn work(&mut self, f: impl FnOnce() -> Result<()> + Send + 'static) {
        let Some(waker) = self.waker.clone() else { return };
        self.error.clear();
        let (tx, rx) = channel();
        self.work = Some(rx);
        std::thread::spawn(move || {
            let _ = tx.send(f().map_err(|e| format!("{e:#}")));
            waker.wake();
        });
    }

    fn choose(&mut self, ui: &mut egui::Ui, mut w: Wishes) {
        let free = self.work.is_none();
        ui.add_enabled_ui(free, |ui| {
            theme::option(ui, icon::MONITOR, "Icône sur le bureau", "Pour l'ouvrir d'un double clic. Il est de toute façon dans le menu Démarrer.", &mut w.desktop);
            ui.separator();
            // L'accès complet en a besoin : il n'y a plus de choix à faire.
            let mut startup = w.startup || w.system;
            ui.add_enabled_ui(!w.system, |ui| {
                let about = "Réduit dans la barre des tâches : ce PC est joignable dès que la session est ouverte.";
                theme::option(ui, icon::POWER, "Ouvrir au démarrage de Windows", about, &mut startup);
            });
            if !w.system {
                w.startup = startup;
            }
            ui.separator();
            let about = "Deux fois par jour, auprès de GitHub. Une nouvelle version n'est installée que si sa signature est bonne.";
            theme::option(ui, icon::REFRESH, "Mises à jour automatiques", about, &mut w.updates);
            ui.separator();
            let about = "On entre avec l'identifiant et le mot de passe. Sans lui, ce PC ne répond que sur son réseau local.";
            theme::option(ui, icon::GLOBE, "Accès par Internet", about, &mut w.internet);
            ui.separator();
            let about = "Installe Vifdesk dans les dossiers du système, avec un service Windows. L'autre poste voit alors aussi l'écran de \
                         connexion et les autorisations d'administrateur. Windows demandera votre accord.";
            theme::option(ui, icon::KEY, "Accès complet", about, &mut w.system);
        });
        self.page = Page::Choose(w);
    }

    fn remove(&mut self, ui: &mut egui::Ui, mut everything: bool) {
        ui.label("Vifdesk, ses raccourcis et son accès complet seront retirés de ce PC. Plus personne ne pourra le contrôler avec Vifdesk.");
        ui.separator();
        ui.add_enabled_ui(self.work.is_none(), |ui| {
            let about = "Identifiant, mot de passe permanent, postes récents et choix. Sinon, ils serviront à la prochaine installation.";
            theme::option(ui, icon::TRASH, "Effacer aussi les réglages", about, &mut everything);
        });
        self.page = Page::Remove { everything };
    }

    fn buttons(&mut self, ui: &mut egui::Ui) {
        if self.work.is_some() {
            let system = matches!(self.page, Page::Choose(w) if w.system) || place() == Place::System;
            theme::status(ui, theme::MUTED, if system { "En cours. Windows demande votre accord dans une autre fenêtre." } else { "En cours" });
            return;
        }
        ui.horizontal(|ui| {
            self.actions(ui);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(theme::muted(format!("Version {}", env!("CARGO_PKG_VERSION"))));
            });
        });
        if !self.error.is_empty() {
            theme::status(ui, theme::DANGER, &theme::sentence(&self.error));
        }
    }

    fn actions(&mut self, ui: &mut egui::Ui) {
        match self.page {
            Page::Choose(w) => {
                let (again, other) = if place() == Place::Nowhere { ("Installer", "Utiliser sans installer") } else { ("Installer cette version", "Annuler") };
                if theme::primary(ui, icon::DOWNLOAD, again).clicked() {
                    self.work(move || install(&w));
                }
                if theme::secondary(ui, "", other).clicked() {
                    self.leaving = true;
                    if place() == Place::Nowhere {
                        let r = Config::update(|c| c.portable = true).and_then(|_| {
                            std::process::Command::new(std::env::current_exe()?).spawn()?;
                            Ok(())
                        });
                        if let Err(e) = r {
                            (self.leaving, self.error) = (false, format!("{e:#}"));
                        }
                    }
                }
            }
            Page::Remove { everything } => {
                if theme::danger(ui, icon::TRASH, "Désinstaller", true).clicked() {
                    self.work(move || uninstall(everything));
                }
                self.leaving |= theme::button(ui, "", "Annuler").clicked();
            }
            Page::Removed => self.leaving |= theme::button(ui, icon::CHECK, "Fermer").clicked(),
        }
    }
}

impl View for Setup {
    fn start(&mut self, _: &egui::Context, waker: Waker) {
        self.waker = Some(waker);
    }

    fn woken(&mut self, _: &Window) {
        let Some(r) = self.work.as_ref().and_then(|rx| rx.try_recv().ok()) else { return };
        self.work = None;
        match (r, &self.page) {
            (Ok(()), Page::Choose(_)) => self.leaving = true,
            (Ok(()), _) => self.page = Page::Removed,
            (Err(e), _) => self.error = e,
        }
    }

    fn done(&self) -> bool {
        self.leaving
    }

    fn ui(&mut self, ui: &mut egui::Ui, _: &Window) {
        egui::CentralPanel::default().frame(theme::page()).show(ui, |ui| {
            // Les boutons restent en bas, même dans une petite fenêtre : ce sont les choix qui défilent.
            let below = if self.error.is_empty() { 52.0 } else { 90.0 };
            let height = (ui.available_height() - below - 42.0).max(60.0);
            theme::card().show(ui, |ui| {
                ui.set_width(ui.available_width());
                theme::scroll("choix").max_height(height).show(ui, |ui| match self.page {
                    Page::Choose(w) => self.choose(ui, w),
                    Page::Remove { everything } => self.remove(ui, everything),
                    Page::Removed => drop(ui.label("Vifdesk est désinstallé. Vous pouvez fermer cette fenêtre.")),
                });
            });
            ui.add_space(4.0);
            self.buttons(ui);
        });
    }
}
