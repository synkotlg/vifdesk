//! Accès complet, sous Windows seulement : activation depuis les réglages, et programmes du service. Voir `platform::agent`.

use anyhow::Result;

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
    use vifdesk_engine::agent::Keeper;
    use vifdesk_engine::platform::{self, service};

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

    /// Lance le programme installé à la place de celui-ci, s'il est de la même version : lui seul a l'accès complet.
    pub fn moved() -> bool {
        let same = service::installed().is_some_and(|v| v == crate::version());
        same && !here() && service::program().is_ok_and(|p| Command::new(p).spawn().is_ok())
    }

    pub fn command(args: &[&str]) -> Result<()> {
        match args {
            [what @ ("install" | "remove"), asking @ ..] => {
                let asking = asking.first().and_then(|p| p.parse().ok());
                let r = if *what == "install" { service::install(&crate::version(), asking) } else { service::remove(asking) };
                if let (Err(e), Some(_)) = (&r, asking) {
                    // Lancé par la fenêtre des réglages : personne ne lirait la sortie texte.
                    platform::alert(&format!("Accès complet : {e:#}"));
                }
                r
            }
            ["run"] => {
                log_to("service.log");
                service::run()
            }
            ["agent", stop, keys] => {
                log_to("agent.log");
                agent(stop, keys).inspect_err(|e| log::error!("agent arrêté : {e:#}"))
            }
            _ => bail!("commande inconnue : service install, ou service remove"),
        }
    }

    fn agent(stop: &str, keys: &str) -> Result<()> {
        log::info!("Vifdesk {}", crate::version());
        let leash = Arc::new(service::Leash::new(stop, keys)?);
        let by = leash.clone();
        let keeper = Arc::new(Keeper::new(service::settings_dir()?, move || by.attention())?);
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
