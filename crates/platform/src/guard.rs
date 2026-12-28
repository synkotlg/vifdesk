//! Fenêtres qui n'obéissent qu'à la personne sur place : l'invité, qui tient la souris et le clavier du poste, ne doit pas
//! pouvoir s'accorder lui-même ce qu'on lui a retiré.
//!
//! Windows dit d'où vient chaque message reçu par la fenêtre : ceux de l'invité sont jetés à l'arrivée. X11 ne le dit pas :
//! c'est l'envoi qui est refusé, après avoir regardé, serveur figé, quelle fenêtre le recevrait. Le cadre de la fenêtre
//! reste utilisable, pour qu'elle ne gêne pas l'invité.

use std::sync::atomic::{AtomicBool, Ordering};

static REFUSED: AtomicBool = AtomicBool::new(false);

pub(crate) fn refuse() {
    REFUSED.store(true, Ordering::Relaxed);
}

/// Vrai une seule fois après un clic ou une touche de l'invité ignorés.
pub fn refused() -> bool {
    REFUSED.swap(false, Ordering::Relaxed)
}

/// Marque une fenêtre X11 de ce programme.
#[cfg(target_os = "linux")]
pub fn protect(window: u32) -> anyhow::Result<()> {
    crate::imp::protect(window)
}

/// Message d'une fenêtre protégée, avant son traitement. Vrai s'il vient de l'invité et doit être jeté.
///
/// # Safety
/// `msg` désigne la structure `MSG` que `GetMessage` vient de remplir sur ce thread.
#[cfg(windows)]
pub unsafe fn ignores(msg: *const std::ffi::c_void) -> bool {
    let theirs = crate::imp::from_guest(msg.cast());
    if theirs {
        refuse();
    }
    theirs
}
