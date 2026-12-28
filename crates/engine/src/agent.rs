//! Agent de l'accès complet : prête ses droits au Vifdesk de la session (voir `platform::agent`) et, quand personne n'a
//! ouvert de session Windows, partage lui-même l'écran de connexion avec les derniers réglages reçus.

use crate::config::Config;
use crate::host::{Host, HostEvent, HostOptions};
use crate::platform::agent::Duty;
use crate::PORT_WAIT;
use anyhow::Result;
use std::collections::BTreeSet;
use std::net::{Ipv4Addr, UdpSocket};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use vifdesk_core::proto::Rights;

/// Le Vifdesk de la session se relance parfois : on lui laisse le temps de revenir.
const GRACE: Duration = Duration::from_secs(3);
/// Une fois la session Windows ouverte, temps laissé à son Vifdesk pour prendre la suite quand plus aucun invité n'est là.
const FAREWELL: Duration = Duration::from_secs(60);

pub struct Keeper {
    dir: PathBuf,
    rt: tokio::runtime::Runtime,
    keys: Box<dyn Fn() + Send + Sync>,
    state: Mutex<State>,
    guests: Arc<Mutex<BTreeSet<u32>>>,
}

struct State {
    /// Un Vifdesk de la session partage déjà le poste.
    shared: bool,
    /// Dernier moment où il n'y avait pas lieu d'arrêter, ou de commencer.
    since: Instant,
    settings: Vec<u8>,
    host: Option<Host>,
}

impl Keeper {
    /// `dir` : ses réglages. `keys` : fait simuler Ctrl+Alt+Suppr par le service.
    pub fn new(dir: PathBuf, keys: impl Fn() + Send + Sync + 'static) -> Result<Self> {
        let state = State { shared: false, since: Instant::now(), settings: Vec::new(), host: None };
        Ok(Self { dir, rt: crate::runtime()?, keys: Box::new(keys), state: Mutex::new(state), guests: Arc::default() })
    }

    /// À appeler régulièrement. `occupied` : quelqu'un a ouvert une session Windows.
    pub fn tick(&self, occupied: bool) {
        let mut s = self.state.lock().unwrap();
        if s.shared {
            return;
        }
        if s.host.is_some() {
            if !occupied || !self.guests.lock().unwrap().is_empty() {
                s.since = Instant::now();
            } else if s.since.elapsed() > FAREWELL {
                log::info!("session Windows ouverte et plus aucun invité : fin du partage par l'agent");
                s.host = None;
            }
            return;
        }
        if occupied || s.since.elapsed() < GRACE {
            return;
        }
        s.since = Instant::now();
        match self.start() {
            Ok(Some(h)) => {
                log::info!("écran de connexion partagé sur le port {}", h.port());
                s.host = Some(h);
            }
            Ok(None) => {}
            Err(e) => log::warn!("écran de connexion non partagé : {e:#}"),
        }
    }

    /// `None` sans mot de passe permanent : personne ne connaîtrait celui à donner.
    fn start(&self) -> Result<Option<Host>> {
        if !self.dir.join("config.json").exists() {
            return Ok(None);
        }
        let cfg = Config::load_from(&self.dir)?;
        let Some(secret) = cfg.password() else { return Ok(None) };
        // Il n'y a encore personne à qui appartiendraient des fichiers, un presse-papiers ou un son.
        let rights = Rights { drawing: false, clipboard: false, files: false, sound: false, ..cfg.rights };
        let _guard = self.rt.enter();
        self.guests.lock().unwrap().clear();
        let guests = self.guests.clone();
        let host = Host::start(HostOptions { rights, ..cfg.host_options(vec![secret]) }, move |e| {
            log::info!("{e:?}");
            match e {
                HostEvent::SessionStarted { session, .. } => drop(guests.lock().unwrap().insert(session)),
                HostEvent::SessionEnded { session } => drop(guests.lock().unwrap().remove(&session)),
                _ => {}
            }
        })?;
        Ok(Some(host))
    }

    /// Fin de l'agent : un autre prendra la suite, dans une autre session Windows.
    pub fn leave(&self) {
        if let Some(h) = self.state.lock().unwrap().host.take() {
            h.hand_over();
        }
    }

    #[cfg(test)]
    fn port(&self) -> Option<u16> {
        self.state.lock().unwrap().host.as_ref().map(Host::port)
    }
}

impl Duty for Keeper {
    fn shared(&self, settings: Option<&[u8]>) {
        let mut s = self.state.lock().unwrap();
        s.since = Instant::now();
        s.shared = settings.is_some();
        let Some(new) = settings else { return };
        if let Some(h) = s.host.take() {
            log::info!("le Vifdesk de la session prend la suite");
            let port = h.port();
            h.hand_over();
            // Le port se libère une fois les invités prévenus : le Vifdesk de la session en prendrait un autre d'ici là.
            let end = Instant::now() + PORT_WAIT;
            while UdpSocket::bind((Ipv4Addr::UNSPECIFIED, port)).is_err() && Instant::now() < end {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        if s.settings != new {
            match Config::adopt(&self.dir, new) {
                Ok(()) => s.settings = new.to_vec(),
                Err(e) => log::warn!("réglages refusés : {e:#}"),
            }
        }
    }

    fn attention(&self) {
        (self.keys)();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// L'agent ne partage que devant un écran de connexion, et rend le port avant de répondre.
    #[test]
    fn l_agent_ne_prend_que_la_place_vide() {
        let tmp = std::env::temp_dir().join(format!("vifdesk-agent-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let k = Keeper::new(tmp.join("agent"), || {}).unwrap();
        let rest = |k: &Keeper, by| k.state.lock().unwrap().since -= by;
        rest(&k, GRACE);
        k.tick(false);
        assert_eq!(k.port(), None, "aucun réglage reçu");

        let mut cfg = Config::load_from(&tmp.join("poste")).unwrap();
        cfg.port = 0;
        cfg.remember("10.0.0.2", "bureau", None);
        k.shared(Some(&cfg.settings().unwrap()));
        k.shared(None);
        rest(&k, GRACE);
        k.tick(false);
        assert_eq!(k.port(), None, "aucun mot de passe permanent");

        cfg.set_password(Some("un mot de passe"));
        k.shared(Some(&cfg.settings().unwrap()));
        rest(&k, GRACE);
        k.tick(false);
        assert_eq!(k.port(), None, "déjà partagé");
        let kept = Config::load_from(&tmp.join("agent")).unwrap();
        assert_eq!((kept.id, kept.recent.len()), (cfg.id, 0), "les postes récents ne sortent pas de la session");

        k.shared(None);
        k.tick(false);
        assert_eq!(k.port(), None, "le temps d'une relance");
        rest(&k, GRACE);
        k.tick(true);
        assert_eq!(k.port(), None, "quelqu'un a ouvert sa session : à lui de choisir");
        k.tick(false);
        let port = k.port().expect("écran de connexion partagé");
        k.tick(true);
        assert!(k.port().is_some());
        k.shared(Some(&cfg.settings().unwrap()));
        assert_eq!(k.port(), None);
        UdpSocket::bind((Ipv4Addr::UNSPECIFIED, port)).expect("port rendu");
        k.shared(Some(b"{"));
        assert!(Config::load_from(&tmp.join("agent")).is_ok(), "des réglages illisibles n'effacent rien");

        // Session ouverte à distance, puis invité parti.
        k.shared(None);
        rest(&k, GRACE);
        k.tick(false);
        assert!(k.port().is_some());
        rest(&k, FAREWELL);
        k.tick(true);
        assert_eq!(k.port(), None);
        drop(k);
        std::fs::remove_dir_all(&tmp).unwrap();
    }
}
