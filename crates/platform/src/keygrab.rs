//! Interception des touches système (Windows, Alt+Tab, Alt+F4...) côté visionneuse, pour les
//! transmettre au poste distant au lieu de les laisser agir localement.

use std::sync::atomic::{AtomicBool, Ordering};

pub(crate) static ACTIVE: AtomicBool = AtomicBool::new(false);

/// Active ou suspend l'interception. À suspendre dès que la visionneuse perd le focus.
pub fn set_active(on: bool) {
    ACTIVE.store(on, Ordering::SeqCst);
}

/// Installe l'interception, inactive au départ. `f` reçoit le code matériel et l'état de la touche,
/// depuis un thread dédié. Renvoie `false` si le système ne le permet pas : les touches ordinaires
/// passent alors par la fenêtre.
pub fn install(f: impl Fn(u16, bool) + Send + 'static) -> bool {
    #[cfg(windows)]
    return crate::imp::install_hook(Box::new(f));
    #[cfg(not(windows))]
    {
        drop(f);
        false
    }
}
