//! Synchronisation du presse-papiers, identique des deux côtés. Le texte et les images partent d'eux-mêmes ; les fichiers
//! sont seulement signalés, car leur contenu ne doit quitter un poste qu'à la demande.

use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::time::Duration;
use std::sync::Arc;
use tokio::sync::{oneshot, watch};
use vifdesk_core::picture::Picture;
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

    pub fn image(&self, p: Picture) {
        let _ = self.0.send((Item::Image(Arc::new(p)), None));
    }

    /// Rend la main quand les fichiers peuvent être collés.
    pub async fn files(&self, f: Vec<PathBuf>) {
        let (tx, rx) = oneshot::channel();
        if self.0.send((Item::Files(f), Some(tx))).is_ok() {
            let _ = rx.await;
        }
    }
}

/// Compte ce qui est copié, d'un côté ou de l'autre : une image encore en route ne doit pas remplacer ce qui a été copié
/// après elle.
#[derive(Clone)]
pub struct Copies(Arc<watch::Sender<u64>>);

impl Default for Copies {
    fn default() -> Self {
        Self(Arc::new(watch::Sender::new(0)))
    }
}

impl Copies {
    /// Quelque chose vient d'être copié.
    pub fn another(&self) -> Copy {
        let mut mine = 0;
        self.0.send_modify(|n| {
            *n += 1;
            mine = *n;
        });
        Copy(self.0.subscribe(), mine)
    }
}

pub struct Copy(watch::Receiver<u64>, u64);

impl Copy {
    /// Rend la main quand autre chose a été copié depuis.
    pub async fn replaced(mut self) {
        if self.0.wait_for(|n| *n != self.1).await.is_err() {
            std::future::pending::<()>().await;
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
    // Derniers texte et image connus des deux côtés, et ce que nous venons d'écrire : ne pas renvoyer ce qu'on a reçu. Entre
    // deux Vifdesk d'un même poste, qui partagent ce presse-papiers, une image tournerait en rond.
    let mut last = String::new();
    let mut seen = 0;
    let mut ours = None;
    loop {
        match rx.recv_timeout(Duration::from_millis(250)) {
            Ok((item, done)) => {
                if let Err(e) = clip.set(&item) {
                    log::warn!("écriture du presse-papiers : {e:#}");
                }
                last.clear();
                seen = 0;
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
                        seen = 0;
                        f(Item::Text(t));
                    }
                    Item::Image(p) => {
                        last.clear();
                        let now = print(&p);
                        if now != seen && !echo {
                            f(Item::Image(p));
                        }
                        seen = now;
                    }
                    // Les mêmes fichiers copiés une seconde fois sont à nouveau à envoyer.
                    item if !echo => {
                        last.clear();
                        seen = 0;
                        f(item);
                    }
                    _ => {}
                }
            }
            Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}

/// Empreinte d'une image, jamais nulle.
fn print(p: &Picture) -> u64 {
    let mut h = DefaultHasher::new();
    (p.width, p.height, &p.rgba).hash(&mut h);
    h.finish().max(1)
}

/// Le système peut réécrire le chemin d'un dossier : seuls les noms des fichiers sont comparés.
fn same(a: &Item, b: &Item) -> bool {
    match (a, b) {
        (Item::Files(a), Item::Files(b)) => a.iter().map(|p| p.file_name()).eq(b.iter().map(|p| p.file_name())),
        // Le système peut arrondir les couleurs d'une image transparente.
        (Item::Image(a), Item::Image(b)) => (a.width, a.height) == (b.width, b.height),
        _ => a == b,
    }
}
