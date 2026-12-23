//! Sessions de contrôle à distance : côté hôte, côté client, et mise en relation.

pub mod client;
pub mod config;
pub mod host;
pub mod hosting;

mod clip;
mod discovery;
mod flow;
mod rendezvous;
pub mod stun;

pub use vifdesk_core as core;
pub use vifdesk_platform as platform;

/// Exécuteur réseau léger, commun à toutes les parties.
pub fn runtime() -> std::io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread().worker_threads(2).thread_name("vifdesk-net").enable_all().build()
}
