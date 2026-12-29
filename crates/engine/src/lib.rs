//! Sessions de contrôle à distance : côté hôte, côté client, et mise en relation.

pub mod agent;
pub mod card;
pub mod client;
pub mod config;
pub mod door;
pub mod files;
pub mod host;
pub mod hosting;

use anyhow::Result;
use std::collections::BTreeSet;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use vifdesk_core::quic::{self, Bound, Identity};

mod clip;
pub mod directory;
pub mod discovery;
mod flow;
mod rendezvous;
mod sound;
pub mod stun;
pub mod update;

pub use vifdesk_core as core;
pub use vifdesk_platform as platform;

/// Temps laissé au partage ou à la session d'avant pour rendre son port : les correspondants sont prévenus d'abord.
const PORT_WAIT: Duration = Duration::from_secs(2);

/// Ouvre le port demandé, ou un autre s'il reste pris : la recherche locale, l'UPnP et le relais donneront le
/// bon aux clients. Une règle posée à la main sur la box, elle, ne suit pas : `hosting` le dit.
fn listen(port: u16, identity: Option<&Identity>) -> Result<Bound> {
    // Ports déjà tenus par ce programme : eux seuls se libèrent d'eux-mêmes, inutile d'attendre les autres.
    static HELD: Mutex<BTreeSet<u16>> = Mutex::new(BTreeSet::new());
    let ours = HELD.lock().unwrap_or_else(|e| e.into_inner()).contains(&port);
    let end = Instant::now() + if ours { PORT_WAIT } else { Duration::ZERO };
    loop {
        match quic::bind(port, identity) {
            Ok(n) => {
                HELD.lock().unwrap_or_else(|e| e.into_inner()).insert(port);
                return Ok(n);
            }
            Err(_) if port != 0 && Instant::now() < end => std::thread::sleep(Duration::from_millis(10)),
            Err(e) if port != 0 => {
                log::warn!("{e:#}, utilisation d'un port libre");
                return quic::bind(0, identity);
            }
            r => return r,
        }
    }
}

/// Exécuteur réseau léger, commun à toutes les parties.
pub fn runtime() -> std::io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread().worker_threads(2).thread_name("vifdesk-net").enable_all().build()
}
