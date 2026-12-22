//! Synchronisation du presse-papiers, identique des deux côtés.

use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::time::Duration;
use vifdesk_core::proto::MAX_CLIPBOARD;
use vifdesk_platform::clipboard::Clipboard;

/// Surveille le presse-papiers local. Les textes envoyés dans le canal rendu y sont écrits ; `f`
/// reçoit les textes copiés localement. S'arrête quand le canal est abandonné.
pub fn spawn(f: impl Fn(String) + Send + 'static) -> Sender<String> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::Builder::new().name("vifdesk-clip".into()).spawn(move || run(rx, f)).expect("création de thread");
    tx
}

fn run(rx: Receiver<String>, f: impl Fn(String)) {
    let mut clip = match Clipboard::new() {
        Ok(c) => c,
        Err(e) => return log::info!("presse-papiers indisponible : {e:#}"),
    };
    // Dernier texte connu des deux côtés, pour ne pas renvoyer ce qu'on vient de recevoir.
    let mut last: Option<String> = None;
    loop {
        match rx.recv_timeout(Duration::from_millis(250)) {
            Ok(t) => {
                if let Err(e) = clip.set(&t) {
                    log::warn!("écriture du presse-papiers : {e:#}");
                }
                last = Some(t);
            }
            Err(RecvTimeoutError::Timeout) => {
                if let Some(t) = clip.poll() {
                    if !t.is_empty() && t.len() <= MAX_CLIPBOARD && last.as_ref() != Some(&t) {
                        last = Some(t.clone());
                        f(t);
                    }
                }
            }
            Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}
