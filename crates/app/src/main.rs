// Pas de fenêtre de console sous Windows ; les commandes texte se rattachent au terminal appelant.
#![cfg_attr(windows, windows_subsystem = "windows")]

mod full;
mod home;
mod keys;
mod quad;
mod rights;
mod setup;
mod shell;
mod theme;
mod transfers;
mod update;
mod viewer;

use anyhow::{bail, ensure, Context, Result};
use std::io::BufRead;
use std::sync::Mutex;
use std::time::Duration;
use vifdesk_engine::client::Target;
use vifdesk_engine::config::{Access, Config};
use vifdesk_engine::directory::Listing;
use vifdesk_engine::door::Invite;
use vifdesk_engine::core::auth::{self, Secret, MIN_PASSWORD};
use vifdesk_engine::host::{Host, HostEvent};
use vifdesk_engine::platform;

const HELP: &str = "\
Vifdesk : contrôle de poste à distance

  vifdesk                    ouvre la fenêtre d'accueil
  vifdesk installer          Windows : ouvre le menu d'installation (« installer oui bureau demarrage » s'en passe)
  vifdesk desinstaller       Windows : retire Vifdesk de ce PC
  vifdesk files CIBLE        échange des fichiers avec un poste, sans voir ni contrôler son écran
  vifdesk view CIBLE         contrôle un poste (identifiant à 9 chiffres ou adresse[:port])
  vifdesk host               partage ce poste sans fenêtre
  vifdesk password           définit le mot de passe permanent, lu sur l'entrée standard
  vifdesk autostart on|off   partage ce poste à chaque ouverture de session
  vifdesk internet on|off    permet, ou non, d'entrer par Internet avec l'identifiant
  vifdesk internet           dit si cet accès est prêt, et donne un code d'invitation
  vifdesk service install    Windows, en administrateur : accès à l'écran de connexion et aux autorisations
  vifdesk service remove     retire cet accès
  vifdesk id                 affiche l'identifiant de ce poste
  vifdesk carte              essaie l'encodage vidéo par la carte graphique
  vifdesk version            affiche la version de ce programme
  vifdesk licences           affiche les licences des polices, des icônes et du codec audio inclus";

const LICENCES: [(&str, &str); 4] = [
    ("Figtree (textes)", include_str!("../assets/polices/LICENCE-Figtree.txt")),
    ("JetBrains Mono (mots de passe et adresses)", include_str!("../assets/polices/LICENCE-JetBrainsMono.txt")),
    ("Lucide (icônes)", include_str!("../assets/polices/LICENCE-Lucide.txt")),
    ("Opus (son)", include_str!("../assets/licences/LICENCE-Opus.txt")),
];

fn main() {
    platform::attach_console();
    platform::init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    // Le service et l'agent ont leur propre journal.
    if !matches!(args[..], ["service", "run" | "agent" | "update", ..]) {
        logger().init();
    }
    let window = matches!(args[..], [] | ["view" | "files" | "reduit", ..] | ["suite"] | ["suite", "reduit"] | ["installer" | "desinstaller"]);
    if window {
        let print = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            print(info);
            if std::thread::current().name() == Some("main") {
                platform::alert(&format!("Erreur interne, l'application va se fermer.\n\n{info}"));
            }
        }));
    }
    if let Err(e) = run(&args) {
        match window {
            true => platform::alert(&format!("{e:#}")),
            false => eprintln!("vifdesk : {e:#}"),
        }
        std::process::exit(1);
    }
}

fn logger() -> env_logger::Builder {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info,quinn=warn,winit=warn"))
}

/// Numéro, puis révision du code quand elle est connue : deux postes à comparer d'un coup d'œil.
pub fn version() -> String {
    let code = option_env!("GITHUB_SHA").and_then(|s| s.get(..7)).unwrap_or("compilation locale");
    format!("{} ({code})", env!("CARGO_PKG_VERSION"))
}

fn run(args: &[&str]) -> Result<()> {
    match args {
        [] | ["reduit"] => {
            if setup::moved() {
                return Ok(());
            }
            let minimized = !args.is_empty();
            let cfg = Config::load()?;
            // Déjà ouvert, peut-être réduit : le montrer plutôt qu'ouvrir une seconde fenêtre, qui ne partagerait rien.
            if single_instance(&cfg)?.is_none() && platform::find_twin("Vifdesk", !minimized) {
                return Ok(());
            }
            if !minimized && setup::wanted(&cfg) {
                return setup::command(&["installer"]);
            }
            home(minimized, None)
        }
        // Nouvelle version qui prend la suite de l'ancienne, avec son mot de passe temporaire : voir `update::hand_over`.
        ["suite", how @ ..] => {
            let temporary = read_line().filter(|p| p.chars().count() <= 64);
            update::wait_turn(&Config::load()?);
            match how {
                ["host"] => host(temporary),
                _ => home(*how == ["reduit"], Some(temporary.unwrap_or_else(auth::random_password))),
            }
        }
        ["service", what @ ..] => full::command(what),
        ["installer" | "desinstaller", ..] => setup::command(args),
        ["view", target @ ..] if !target.is_empty() => {
            let target: Target = target.join(" ").parse()?;
            let name = Config::load()?.title(&target.to_string());
            shell::run(
                shell::WindowSpec { title: format!("{name} - Vifdesk"), size: (1280.0, 760.0), min: (480.0, 320.0), local_only: false, minimized: false, discreet: false },
                viewer::Viewer::new(target, false)?,
            )
        }
        ["files", target @ ..] if !target.is_empty() => {
            let target: Target = target.join(" ").parse()?;
            let name = Config::load()?.title(&target.to_string());
            shell::run(
                shell::WindowSpec { title: format!("Fichiers, {name} - Vifdesk"), size: (560.0, 600.0), min: (440.0, 420.0), local_only: false, minimized: false, discreet: false },
                viewer::Viewer::new(target, true)?,
            )
        }
        ["host"] => host(None),
        ["password"] => {
            let p = read_line().context("mot de passe attendu sur l'entrée standard")?;
            ensure!(p.chars().count() >= MIN_PASSWORD, "{MIN_PASSWORD} caractères au minimum");
            Config::update(|c| c.set_password(Some(&p)))?;
            println!("Mot de passe permanent défini.");
            Ok(())
        }
        ["autostart", v @ ("on" | "off")] => autostart(*v == "on"),
        ["internet", v @ ("on" | "off")] => {
            let on = *v == "on";
            let cfg = Config::update(|c| c.internet = on)?;
            println!("Accès par Internet {}.", if on { "activé" } else { "désactivé" });
            if single_instance(&cfg)?.is_some() {
                println!("Il s'appliquera au prochain partage de ce poste.");
            }
            Ok(())
        }
        ["internet"] => internet(),
        ["id"] => {
            println!("{}", Config::load()?.id);
            Ok(())
        }
        ["carte"] => {
            if let Err(e) = vifdesk_engine::card::trial(1920, 1080) {
                println!("{e:#}");
                std::process::exit(vifdesk_engine::card::NOTHING);
            }
            Ok(())
        }
        ["version"] => {
            println!("{}", version());
            Ok(())
        }
        ["licences"] => {
            for (name, text) in LICENCES {
                println!("== {name}\n\n{}\n", text.trim());
            }
            Ok(())
        }
        ["-h" | "--help" | "help"] => {
            println!("{HELP}");
            Ok(())
        }
        ["-V" | "--version"] => {
            println!("vifdesk {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        _ => bail!("commande inconnue\n\n{HELP}"),
    }
}

/// `temporary` : mot de passe à garder, après une mise à jour.
fn home(minimized: bool, temporary: Option<String>) -> Result<()> {
    let discreet = temporary.is_some();
    shell::run(
        shell::WindowSpec { title: "Vifdesk".into(), size: (900.0, 560.0), min: (760.0, 420.0), local_only: true, minimized, discreet },
        home::Home::new(temporary)?,
    )
}

fn internet() -> Result<()> {
    let cfg = Config::load()?;
    ensure!(cfg.internet, "accès par Internet désactivé : vifdesk internet on");
    ensure!(single_instance(&cfg)?.is_none(), "ce poste n'est pas partagé en ce moment");
    let a = cfg.noted_access();
    match (&a.listing, &a.invite) {
        (_, Some(Invite::Closed(why))) => bail!(why.clone()),
        (Some(Listing::Listed), Some(_)) => println!("{}", Access::LISTED),
        (Some(Listing::Unlisted(why)), Some(_)) => println!("Pas encore trouvable par son identifiant : {why}"),
        _ => bail!("inscription en cours : réessayez dans quelques secondes"),
    }
    println!("Code d'invitation, en secours : {}", a.code().unwrap_or_default());
    Ok(())
}

fn read_line() -> Option<String> {
    let l = std::io::stdin().lock().lines().next()?.ok()?;
    Some(l.trim_end_matches(['\r', '\n']).to_owned()).filter(|l| !l.is_empty())
}

pub fn lock_file(cfg: &Config) -> std::io::Result<std::fs::File> {
    std::fs::OpenOptions::new().write(true).create(true).truncate(false).open(cfg.path().with_file_name("host.lock"))
}

/// Un seul processus partage le poste à la fois. Le verrou disparaît avec le processus.
pub fn single_instance(cfg: &Config) -> Result<Option<std::fs::File>> {
    let f = lock_file(cfg)?;
    match f.try_lock() {
        Ok(()) => Ok(Some(f)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Donne les réglages à l'agent de l'accès complet, s'il y en a un, et lui fait rendre le port. À appeler avant de partager.
pub fn announce(cfg: &Config) {
    match cfg.settings() {
        Ok(s) => drop(platform::agent::share(&s)),
        Err(e) => log::warn!("{e:#}"),
    }
}

fn host(temporary: Option<String>) -> Result<()> {
    let mut cfg = Config::load()?;
    let _lock = single_instance(&cfg)?.context("ce poste est déjà partagé par un autre processus Vifdesk")?;
    // Sans mot de passe permanent, un temporaire est créé et affiché.
    let temporary = (!cfg.has_password()).then(|| temporary.unwrap_or_else(auth::random_password));
    println!("Identifiant : {}", cfg.id);
    if let Some(p) = &temporary {
        println!("Mot de passe temporaire : {p}");
    }
    let stamp = |c: &Config| std::fs::metadata(c.path()).and_then(|m| m.modified()).ok();
    let updates = update::Updates::start(!cfg.no_update, || ());
    let share = async move {
        loop {
            while platform::agent::displaced() {
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            let secrets: Vec<Secret> = cfg.password().or_else(|| temporary.as_deref().map(Secret::new)).into_iter().collect();
            announce(&cfg);
            let host = {
                let (noted, updates, access) = (cfg.clone(), updates.clone(), Mutex::new(Access::default()));
                noted.note_access(&Access::default());
                Host::start(cfg.host_options(secrets), move |e| match e {
                    HostEvent::Newer => drop(updates.as_ref().map(update::Updates::called)),
                    HostEvent::Invite(i) => {
                        match &i {
                            Invite::Code(c) => println!("Code d'invitation : {c}"),
                            Invite::Closed(why) => println!("Accès par Internet : {why}"),
                        }
                        let mut a = access.lock().unwrap();
                        a.invite = Some(i);
                        noted.note_access(&a);
                    }
                    HostEvent::Listing(l) => {
                        match &l {
                            Listing::Listed => println!("{}", Access::LISTED),
                            Listing::Unlisted(why) => println!("Pas encore trouvable par son identifiant : {why}"),
                        }
                        let mut a = access.lock().unwrap();
                        a.listing = Some(l);
                        noted.note_access(&a);
                    }
                    HostEvent::Guest(at) => drop(Config::update(|c| c.remember_guest(at))),
                    e => log::info!("{e:?}"),
                })?
            };
            println!("À l'écoute sur le port UDP {}", host.port());
            // Les réglages modifiés depuis l'accueil ou la ligne de commande s'appliquent sans relancer.
            let mut seen = stamp(&cfg);
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                if platform::agent::displaced() {
                    println!("Une autre session Windows est affichée : elle prend la suite.");
                    host.hand_over();
                    break;
                }
                let ready = updates.as_ref().filter(|u| !cfg.no_update && matches!(u.state(), update::State::Ready(_)) && !host.busy());
                if let Some(update::Next::Run(program)) = ready.and_then(|u| u.apply()) {
                    println!("Une nouvelle version prend la suite.");
                    host.hand_over();
                    return update::hand_over(program, &["host"], temporary.as_deref().unwrap_or(""));
                }
                let now = stamp(&cfg);
                if now == seen {
                    continue;
                }
                seen = now;
                let Ok(new) = Config::load() else { continue };
                let network = (new.port, &new.relay, &new.relay_key) != (cfg.port, &cfg.relay, &cfg.relay_key);
                cfg = new;
                if network {
                    break;
                }
                announce(&cfg);
                if let Some(u) = &updates {
                    u.set_automatic(!cfg.no_update);
                }
                host.set_internet(cfg.internet);
                host.set_default_rights(cfg.rights);
                host.set_secrets(cfg.password().or_else(|| temporary.as_deref().map(Secret::new)).into_iter().collect());
            }
        }
    };
    vifdesk_engine::runtime()?.block_on(async {
        tokio::select! {
            r = share => r,
            // Arrêt propre : l'hôte relâche les touches et prévient les clients.
            _ = stop_requested() => Ok(()),
        }
    })
}

async fn stop_requested() {
    #[cfg(unix)]
    if let Ok(mut term) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
        }
        return;
    }
    if tokio::signal::ctrl_c().await.is_err() {
        std::future::pending::<()>().await;
    }
}

#[cfg(windows)]
fn autostart(on: bool) -> Result<()> {
    if on {
        check_unattended()?;
    }
    let line = format!("\"{}\" host", std::env::current_exe()?.display());
    platform::setup::set_startup(on.then_some(&line))?;
    println!("Démarrage automatique {}.", if on { "activé" } else { "désactivé" });
    Ok(())
}

#[cfg(not(windows))]
fn autostart(on: bool) -> Result<()> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| std::path::Path::new(&h).join(".config")))
        .context("dossier personnel introuvable")?;
    let path = base.join("autostart/vifdesk.desktop");
    if on {
        check_unattended()?;
        std::fs::create_dir_all(path.parent().context("chemin invalide")?)?;
        let exe = std::env::current_exe()?;
        let text = format!("[Desktop Entry]\nType=Application\nName=Vifdesk\nExec=\"{}\" host\n", exe.display());
        std::fs::write(&path, text)?;
    } else if path.exists() {
        std::fs::remove_file(&path)?;
    }
    println!("Démarrage automatique {}.", if on { "activé" } else { "désactivé" });
    Ok(())
}

fn check_unattended() -> Result<()> {
    ensure!(Config::load()?.has_password(), "définir d'abord un mot de passe permanent : vifdesk password");
    Ok(())
}
