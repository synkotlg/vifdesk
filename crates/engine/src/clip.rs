//! Synchronisation du presse-papiers, identique des deux côtés. Le texte part de lui-même ; les fichiers sont
//! seulement signalés, car leur contenu ne doit quitter un poste qu'à la demande.

use std::path::PathBuf;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::time::Duration;
use tokio::sync::oneshot;
use vifdesk_core::proto::MAX_CLIPBOARD;
use vifdesk_platform::clipboard::Clipboard;
pub use vifdesk_platform::clipboard::Item;

type Order = (Item, Option<oneshot::Sender<()>>);

/// Écrit dans le presse-papiers local.
#[derive(Clone)]
pub struct Clip(Sender<Order>);

impl Clip {
    pub fn text(&self, t: String) {
        let _ = self.0.send((Item::Text(t), None));
    }

    /// Rend la main quand les fichiers peuvent être collés.
    pub async fn files(&self, f: Vec<PathBuf>) {
        let (tx, rx) = oneshot::channel();
        if self.0.send((Item::Files(f), Some(tx))).is_ok() {
            let _ = rx.await;
        }
    }
}

/// Surveille le presse-papiers local. `f` reçoit les fichiers déjà copiés, puis tout ce qui est copié sur place.
/// S'arrête quand la valeur rendue est abandonnée.
pub fn spawn(f: impl Fn(Item) + Send + 'static) -> Clip {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::Builder::new().name("vifdesk-clip".into()).spawn(move || run(rx, f)).expect("création de thread");
    Clip(tx)
}

fn run(rx: Receiver<Order>, f: impl Fn(Item)) {
    let mut clip = match Clipboard::new() {
        Ok(c) => c,
        Err(e) => return log::info!("presse-papiers indisponible : {e:#}"),
    };
    if let Some(i) = clip.files() {
        f(i);
    }
    // Dernier texte connu des deux côtés, et ce que nous venons d'écrire : ne pas renvoyer ce qu'on a reçu.
    let mut last = String::new();
    let mut ours = None;
    loop {
        match rx.recv_timeout(Duration::from_millis(250)) {
            Ok((item, done)) => {
                if let Err(e) = clip.set(&item) {
                    log::warn!("écriture du presse-papiers : {e:#}");
                }
                if let Item::Text(t) = &item {
                    last.clone_from(t);
                }
                ours = Some(item);
                drop(done);
            }
            Err(RecvTimeoutError::Timeout) => {
                let Some(item) = clip.poll() else { continue };
                let echo = ours.take().is_some_and(|o| same(&o, &item));
                match item {
                    Item::Text(t) if t == last || t.is_empty() => {}
                    Item::Text(t) if t.len() > MAX_CLIPBOARD => f(Item::Other),
                    Item::Text(t) => {
                        last.clone_from(&t);
                        f(Item::Text(t));
                    }
                    // Les mêmes fichiers copiés une seconde fois sont à nouveau à envoyer.
                    item if !echo => {
                        last.clear();
                        f(item);
                    }
                    _ => {}
                }
            }
            Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}

/// Le système peut réécrire le chemin d'un dossier : seuls les noms des fichiers sont comparés.
fn same(a: &Item, b: &Item) -> bool {
    match (a, b) {
        (Item::Files(a), Item::Files(b)) => a.iter().map(|p| p.file_name()).eq(b.iter().map(|p| p.file_name())),
        _ => a == b,
    }
}
