//! Accès complet sous Windows : voir et utiliser l'écran de connexion, les demandes d'autorisation (UAC) et les fenêtres
//! d'administrateur, que Windows cache à tout programme ordinaire.
//!
//! Un service lance un agent, avec les droits du système, dans la session affichée. L'agent prête ses yeux et ses mains au
//! Vifdesk de la personne connectée, qui garde le réseau, les fichiers et le presse-papiers sans aucun droit de plus. Les
//! deux se parlent par un tube local, réservé au programme installé là où seul un administrateur peut écrire.

use anyhow::Result;
use std::sync::Arc;

#[cfg(any(windows, test))]
pub(crate) mod wire {
    use anyhow::{ensure, Result};
    use serde::de::DeserializeOwned;
    use serde::{Deserialize, Serialize};
    use std::io::{Read, Write};
    use vifdesk_core::proto::{self, MouseButton};

    /// Le plus long message : les réglages d'un poste.
    pub const MAX: usize = 256 << 10;

    /// De l'hôte à l'agent. Les gestes n'ont pas de réponse, le reste en a une.
    #[derive(Serialize, Deserialize, Debug, PartialEq)]
    pub enum Ask {
        /// L'hôte partage le poste, avec ces réglages, tant que cette liaison dure.
        Share(Vec<u8>),
        Here,
        /// Ctrl+Alt+Suppr.
        Attention,
        Move { x: i32, y: i32 },
        Button { button: MouseButton, down: bool },
        Wheel { dx: i16, dy: i16 },
        Key { scancode: u16, down: bool },
        /// Relâche tout.
        Release,
        /// Ouvre la capture de l'écran dont voici le coin et la taille.
        Open { x: i32, y: i32, width: u32, height: u32 },
        /// Image suivante. `changed` dit si la précédente montrait un vrai changement.
        Next { wait_ms: u16, changed: bool },
        /// Le service peut installer la dernière version publiée.
        Update,
    }

    #[derive(Serialize, Deserialize, Debug, PartialEq)]
    pub enum Reply {
        Done,
        /// Mémoire partagée où l'agent écrit chaque image : 4 octets par pixel, sans espace entre les lignes.
        Opened { map: u64, method: String },
        /// Zones modifiées (x, y, largeur, hauteur), ou rien de neuf.
        Frame(Option<Vec<[u32; 4]>>),
        Failed(String),
    }

    pub fn put(to: &mut impl Write, m: &impl Serialize) -> Result<()> {
        Ok(to.write_all(&proto::frame(m)?)?)
    }

    pub fn get<T: DeserializeOwned>(from: &mut impl Read) -> Result<T> {
        let mut n = [0; 4];
        from.read_exact(&mut n)?;
        let n = u32::from_le_bytes(n) as usize;
        ensure!(n <= MAX, "message de {n} octets refusé");
        let mut b = vec![0; n];
        from.read_exact(&mut b)?;
        proto::parse(&b)
    }
}

/// Ce que l'agent demande au programme qui l'héberge.
pub trait Duty: Send + Sync {
    /// Le Vifdesk de la session partage le poste (`Some` : ses réglages), ou s'est arrêté. Au retour, son port est libre.
    fn shared(&self, settings: Option<&[u8]>);
    /// Ctrl+Alt+Suppr.
    fn attention(&self);
    /// Personne ne se sert du poste à distance : le service peut chercher et installer une nouvelle version.
    fn update(&self);
}

/// Sert les demandes, sans fin. À n'appeler que depuis l'agent, lancé par le service.
pub fn serve(duty: Arc<dyn Duty>) -> Result<()> {
    #[cfg(windows)]
    return crate::imp::agent::serve(duty);
    #[cfg(not(windows))]
    {
        drop(duty);
        anyhow::bail!("l'accès complet n'existe que sous Windows")
    }
}

/// Annonce à l'agent que ce programme partage le poste, ou de nouveaux réglages. Faux sans accès complet.
pub fn share(settings: &[u8]) -> bool {
    #[cfg(windows)]
    return crate::imp::agent::share(settings).inspect_err(|e| log::info!("accès complet indisponible : {e:#}")).is_ok();
    #[cfg(not(windows))]
    {
        let _ = settings;
        false
    }
}

/// L'agent répond : les écrans protégés et Ctrl+Alt+Suppr sont accessibles.
pub fn present() -> bool {
    #[cfg(windows)]
    return crate::imp::agent::present();
    #[cfg(not(windows))]
    false
}

/// Une autre session Windows est affichée à la place de la nôtre, et son agent s'en occupe : ne plus partager d'ici là.
pub fn displaced() -> bool {
    #[cfg(windows)]
    return crate::imp::service::displaced();
    #[cfg(not(windows))]
    false
}

/// Ctrl+Alt+Suppr.
pub fn attention() -> Result<()> {
    #[cfg(windows)]
    return crate::imp::agent::attention();
    #[cfg(not(windows))]
    anyhow::bail!("Ctrl+Alt+Suppr n'existe que sous Windows")
}

/// Laisse le service installer la dernière version publiée. Il la cherche et la vérifie lui-même : ce programme, qui n'a aucun
/// droit, ne lui désigne rien.
pub fn update() -> Result<()> {
    #[cfg(windows)]
    return crate::imp::agent::update();
    #[cfg(not(windows))]
    anyhow::bail!("l'accès complet n'existe que sous Windows")
}

#[cfg(test)]
mod tests {
    use super::wire::*;

    #[test]
    fn messages_de_l_agent() {
        let mut b = Vec::new();
        put(&mut b, &Ask::Share(vec![7; 3000])).unwrap();
        put(&mut b, &Ask::Next { wait_ms: 250, changed: true }).unwrap();
        let mut r = &b[..];
        let seen = Reply::Frame(Some(vec![[0, 0, 1920, 1080]]));
        let mut answer = Vec::new();
        put(&mut answer, &seen).unwrap();
        assert_eq!(get::<Reply>(&mut &answer[..]).unwrap(), seen);
        assert_eq!(get::<Ask>(&mut r).unwrap(), Ask::Share(vec![7; 3000]));
        assert_eq!(get::<Ask>(&mut r).unwrap(), Ask::Next { wait_ms: 250, changed: true });
        assert!(get::<Ask>(&mut r).is_err(), "liaison coupée");
        // Longueur mensongère, puis message inconnu.
        assert!(get::<Ask>(&mut &[255, 255, 255, 255, 0][..]).is_err());
        assert!(get::<Ask>(&mut &[1, 0, 0, 0, 200][..]).is_err());
    }
}
