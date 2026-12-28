//! Son : ce que joue le poste (hôte) et sa restitution (client). Toujours 48 kHz, deux voies entrelacées.
//!
//! À ouvrir, employer et fermer depuis un seul thread. Une erreur signifie que l'appareil doit être rouvert : débranché,
//! remplacé, ou absent.

pub use imp::{Recorder, Speaker};
#[cfg(target_os = "linux")]
use vifdesk_core::sound::silent;
use vifdesk_core::sound::{CHANNELS, RATE};

#[cfg(target_os = "linux")]
#[path = "x11/sound.rs"]
mod imp;
#[cfg(windows)]
#[path = "windows/sound.rs"]
mod imp;
