//! Dessin par-dessus l'écran : une fenêtre transparente, toujours devant, que la souris traverse.
//! Comme elle fait partie de l'écran, la capture la transmet au client sans rien de plus.

use crate::Display;
use anyhow::{Context, Result};
use std::sync::mpsc::{sync_channel, SyncSender, TrySendError};

/// Suite de points reliés, en pixels depuis le coin de l'écran.
pub(crate) struct Stroke {
    pub color: Option<[u8; 3]>,
    pub width: u32,
    pub points: Vec<(i32, i32)>,
}

/// Au-delà, le client envoie plus vite que le système ne dessine.
const QUEUE: usize = 256;

/// Tableau ouvert sur un écran ; l'abandonner efface tout.
pub struct Board {
    tx: Option<SyncSender<Stroke>>,
    waker: crate::imp::board::Waker,
    last: Option<(i32, i32)>,
}

impl Board {
    pub fn open(d: &Display) -> Result<Self> {
        let (tx, rx) = sync_channel(QUEUE);
        let (ready, opened) = std::sync::mpsc::channel();
        let d = d.clone();
        std::thread::Builder::new()
            .name("vifdesk-dessin".into())
            .spawn(move || crate::imp::board::run(&d, rx, ready))?;
        let waker = opened.recv().context("fenêtre de dessin")??;
        Ok(Self { tx: Some(tx), waker, last: None })
    }

    /// Trace `points` à la suite du trait en cours, ou d'un nouveau trait. Sans couleur, efface.
    pub fn stroke(&mut self, start: bool, color: Option<[u8; 3]>, width: u32, points: Vec<(i32, i32)>) {
        let last = self.last.filter(|_| !start);
        let Some(end) = points.last().copied() else { return };
        self.last = Some(end);
        let mut points: Vec<_> = last.into_iter().chain(points).collect();
        if points.len() == 1 {
            // Un point seul : un trait d'un pixel, que tous les systèmes dessinent.
            points.push((end.0 + 1, end.1));
        }
        let Some(tx) = &self.tx else { return };
        match tx.try_send(Stroke { color, width, points }) {
            Ok(()) => self.waker.wake(),
            Err(TrySendError::Full(_)) => log::warn!("dessin trop rapide, trait ignoré"),
            Err(TrySendError::Disconnected(_)) => {}
        }
    }
}

impl Drop for Board {
    fn drop(&mut self) {
        self.tx = None;
        self.waker.wake();
    }
}
