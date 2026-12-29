//! Accès complet, sous Windows seulement : activation depuis les réglages, et programmes du service. Voir `platform::agent`.

use anyhow::Result;
use std::path::PathBuf;
use vifdesk_engine::update::Number;

#[derive(Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(windows), allow(dead_code))]
pub enum State {
    /// Ce système n'en a pas besoin, ou ne le permet pas.
    Impossible,
    Off,
    On,
    /// Activé par une autre version de Vifdesk, qui ne prête ses droits qu'à elle-même.
    Other,
}

#[cfg(not(windows))]
mod imp {
    use super::*;

    pub fn state() -> State {
        State::Impossible
    }
    pub fn change(_on: bool) -> Result<()> {
        anyhow::bail!("l'accès complet n'existe que sous Windows")
    }
    pub fn command(_args: &[&str]) -> Result<()> {
        change(true)
    }
    pub fn moved() -> bool {
        false
    }
    pub fn by_service() -> bool {
        false
    }
    pub fn renewed() -> Option<(PathBuf, Number)> {
        None
    }
}

#[cfg(windows)]
mod imp {
    use super::*;
    use anyhow::{bail, ensure, Context};
    use std::io::{Seek, Write};
    use std::os::windows::process::CommandExt;
    use std::process::Command;
    use std::sync::Arc;
    use std::time::Duration;
    use vifdesk_engine::agent::{Keeper, Service};
    use vifdesk_engine::platform::{self, service};
    use vifdesk_engine::update::Source;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    /// Au-delà, le journal repart de zéro : l'agent peut tourner des mois.
    const MAX_LOG: u64 = 2 << 20;

    fn here() -> bool {
        let same = || Ok::<_, anyhow::Error>(std::env::current_exe()?.to_string_lossy().eq_ignore_ascii_case(&service::program()?.to_string_lossy()));
        same().unwrap_or(false)
    }

    pub fn state() -> State {
        match service::installed() {
            None => State::Off,
            Some(v) if here() && v == crate::version() => State::On,
            Some(_) => State::Other,
        }
    }

    /// Active ou retire l'accès complet. Windows demande une confirmation ; à l'aboutissement, le programme installé démarre.
    pub fn change(on: bool) -> Result<()> {
        let pid = std::process::id();
        service::elevate(&format!("service {} {pid}", if on { "install" } else { "remove" }))?;
        autostart(on)?;
        if on {
            Command::new(service::program()?).spawn().context("lancement du programme installé")?;
        }
        Ok(())
    }

    /// Ouvre Vifdesk, réduit, à l'ouverture de la session : il prend la suite de l'agent, avec les fichiers et le son.
    fn autostart(on: bool) -> Result<()> {
        let mut c = Command::new("reg");
        c.creation_flags(CREATE_NO_WINDOW);
        if on {
            let line = format!("\"{}\" reduit", service::program()?.display());
            c.args(["add", crate::RUN_KEY, "/v", "Vifdesk", "/t", "REG_SZ", "/d", &line, "/f"]);
        } else {
            c.args(["delete", crate::RUN_KEY, "/v", "Vifdesk", "/f"]);
        }
        let out = c.output().context("commande reg")?;
        ensure!(out.status.success() || !on, "ouverture automatique : {}", String::from_utf8_lossy(&out.stderr).trim());
        Ok(())
    }

    /// Lance le programme installé à la place de celui-ci, s'il est de la même version ou plus récent : lui seul a l'accès complet,
    /// et il s'est peut-être mis à jour depuis.
    pub fn moved() -> bool {
        let fit = service::installed().is_some_and(|v| v == crate::version() || v.parse::<Number>().is_ok_and(|v| v > Number::ours()));
        fit && !here() && service::program().is_ok_and(|p| Command::new(p).spawn().is_ok())
    }

    /// Ce programme est celui de l'accès complet : seul le service peut le remplacer.
    pub fn by_service() -> bool {
        here() && service::installed().is_some()
    }

    /// Programme installé, et sa version, si le service l'a mis à jour depuis le lancement de celui-ci.
    pub fn renewed() -> Option<(PathBuf, Number)> {
        let v = service::installed().filter(|_| here())?.parse().ok()?;
        (v > Number::ours()).then_some((service::program().ok()?, v))
    }

    /// Cherche une nouvelle version, depuis le service, et la laisse s'installer. Rien ne vient des programmes de la session :
    /// l'annonce, la signature et l'empreinte sont vérifiées ici, dans un dossier où seul le système écrit.
    fn renew() {
        let run = || -> Result<()> {
            let Some(source) = Source::known() else { return Ok(()) };
            let Some(release) = source.newer(Number::ours())? else {
                log::info!("aucune version plus récente");
                return Ok(());
            };
            log::info!("téléchargement de la version {}", release.version);
            let program = source.bring(&release, &service::settings_dir()?.join("maj"))?;
            log::info!("installation");
            // Il arrête ce service, remplace son programme et le relance : la suite est entre ses mains.
            Command::new(program).args(["service", "update"]).creation_flags(CREATE_NO_WINDOW).spawn()?;
            Ok(())
        };
        if let Err(e) = run() {
            log::warn!("mise à jour : {e:#}");
        }
    }

    pub fn command(args: &[&str]) -> Result<()> {
        match args {
            [what @ ("install" | "remove"), asking @ ..] => {
                let asking = asking.first().and_then(|p| p.parse().ok());
                let spare = asking.map_or(service::Spare::Nobody, service::Spare::One);
                let r = if *what == "install" { service::install(&crate::version(), spare) } else { service::remove(spare) };
                if let (Err(e), Some(_)) = (&r, asking) {
                    // Lancé par la fenêtre des réglages : personne ne lirait la sortie texte.
                    platform::alert(&format!("Accès complet : {e:#}"));
                }
                r
            }
            // Lancé par le service d'avant, avec les droits du système.
            ["update"] => {
                log_to("maj.log");
                let r = service::install(&crate::version(), service::Spare::Everyone);
                match &r {
                    Ok(()) => log::info!("version {} installée", crate::version()),
                    Err(e) => log::error!("version {} non installée : {e:#}", crate::version()),
                }
                r
            }
            ["run"] => {
                log_to("service.log");
                std::thread::spawn(|| {
                    // Le programme qui vient d'installer celui-ci s'y trouve, et finit à peine.
                    std::thread::sleep(Duration::from_secs(20));
                    let _ = service::settings_dir().and_then(|d| Ok(std::fs::remove_dir_all(d.join("maj"))?));
                });
                service::run(renew)
            }
            ["agent", stop, keys, update] => {
                log_to("agent.log");
                agent(service::Leash::new(stop, keys, update)?).inspect_err(|e| log::error!("agent arrêté : {e:#}"))
            }
            _ => bail!("commande inconnue : service install, ou service remove"),
        }
    }

    struct Tied(Arc<service::Leash>);

    impl Service for Tied {
        fn attention(&self) {
            self.0.attention();
        }
        fn update(&self) {
            self.0.update();
        }
    }

    fn agent(leash: service::Leash) -> Result<()> {
        log::info!("Vifdesk {}", crate::version());
        let leash = Arc::new(leash);
        let keeper = Arc::new(Keeper::new(service::settings_dir()?, Tied(leash.clone()))?);
        let duty = keeper.clone();
        std::thread::spawn(move || {
            if let Err(e) = platform::agent::serve(duty) {
                log::error!("agent arrêté : {e:#}");
                std::process::exit(1);
            }
        });
        while leash.holds(Duration::from_secs(1)) {
            keeper.tick(leash.occupied());
        }
        log::info!("fin de l'agent");
        keeper.leave();
        Ok(())
    }

    struct Capped(std::fs::File);

    impl Write for Capped {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            if self.0.stream_position()? > MAX_LOG {
                self.0.set_len(0)?;
                self.0.rewind()?;
            }
            self.0.write(b)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            self.0.flush()
        }
    }

    /// Un service n'a pas de sortie texte. Le dossier n'est lisible que par un administrateur.
    fn log_to(name: &str) {
        // À la suite du précédent : l'agent est relancé à chaque changement de session Windows.
        let open = |d: std::path::PathBuf| {
            let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(false).open(d.join(name))?;
            f.seek(std::io::SeekFrom::End(0))?;
            anyhow::Ok(f)
        };
        let Ok(file) = service::settings_dir().and_then(open) else { return };
        crate::logger().target(env_logger::Target::Pipe(Box::new(Capped(file)))).init();
        std::panic::set_hook(Box::new(|p| log::error!("{p}")));
    }
}

pub use imp::*;
