//! Détection de la personne assise devant le poste contrôlé.
//!
//! On ne retient qu'une chose : quelqu'un a agi. Ni la touche, ni la position ne sont lues ou transmises.

use anyhow::Result;
use std::time::{Duration, Instant};

/// Une souris posée sur une table qui vibre envoie de loin en loin un mouvement isolé : il en faut
/// plusieurs rapprochés.
const MOVES: u32 = 3;
const MOVES_WITHIN: Duration = Duration::from_millis(400);

pub(crate) struct Sensor {
    f: Box<dyn Fn() + Send>,
    moves: u32,
    since: Instant,
}

impl Sensor {
    pub(crate) fn pressed(&mut self) {
        (self.f)();
    }

    pub(crate) fn moved(&mut self) {
        if self.since.elapsed() > MOVES_WITHIN {
            self.moves = 0;
            self.since = Instant::now();
        }
        self.moves += 1;
        if self.moves >= MOVES {
            (self.f)();
        }
    }
}

/// Surveillance en cours ; cesse quand la valeur est abandonnée.
pub struct Presence(#[allow(dead_code)] crate::imp::presence::Watch);

impl Presence {
    /// Appelle `f`, depuis un thread dédié, à chaque action faite sur place. Les actions simulées par
    /// [`crate::Input`] sont ignorées.
    pub fn watch(f: impl Fn() + Send + 'static) -> Result<Self> {
        let sensor = Sensor { f: Box::new(f), moves: 0, since: Instant::now() };
        Ok(Self(crate::imp::presence::watch(sensor)?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::Arc;

    #[test]
    fn un_mouvement_isole_ne_compte_pas() {
        let n = Arc::new(AtomicU32::new(0));
        let c = n.clone();
        let count = move || {
            c.fetch_add(1, Ordering::Relaxed);
        };
        let mut s = Sensor { f: Box::new(count), moves: 0, since: Instant::now() };
        s.moved();
        s.moved();
        assert_eq!(n.load(Ordering::Relaxed), 0);
        s.moved();
        assert_eq!(n.load(Ordering::Relaxed), 1);
        s.pressed();
        assert_eq!(n.load(Ordering::Relaxed), 2);
    }
}
