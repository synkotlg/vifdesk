//! Accès au système : écran, souris, clavier, presse-papiers.

use anyhow::Result;
use std::collections::BTreeSet;
use std::time::Duration;
use vifdesk_core::codec::{FrameRef, Rect};
use vifdesk_core::proto::{CursorShape, MouseButton};

#[cfg(target_os = "linux")]
#[path = "x11.rs"]
mod imp;
#[cfg(windows)]
#[path = "windows/mod.rs"]
mod imp;

pub mod clipboard;
pub mod keygrab;

/// Écran physique, dans les coordonnées du bureau.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Display {
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub primary: bool,
}

pub fn displays() -> Result<Vec<Display>> {
    imp::displays()
}

/// À appeler une fois, avant toute autre fonction : coordonnées en pixels réels sous Windows.
pub fn init() {
    #[cfg(windows)]
    imp::init();
}

/// Maintient l'écran allumé tant que la valeur existe : un écran en veille ne produit plus d'image.
pub struct KeepAwake(());

impl KeepAwake {
    pub fn new() -> Self {
        #[cfg(windows)]
        imp::keep_awake(true);
        Self(())
    }
}

impl Default for KeepAwake {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for KeepAwake {
    fn drop(&mut self) {
        #[cfg(windows)]
        imp::keep_awake(false);
    }
}

/// Rattache la sortie texte au terminal qui a lancé le programme (application Windows sans console).
pub fn attach_console() {
    #[cfg(windows)]
    imp::attach_console();
}

/// Message d'erreur pour une application à fenêtre. Sous Windows, elle n'a pas de sortie texte
/// visible quand on la lance par un double-clic.
pub fn alert(text: &str) {
    eprintln!("vifdesk : {text}");
    #[cfg(windows)]
    imp::alert(text);
}

pub fn hostname() -> String {
    imp::hostname().filter(|h| !h.is_empty()).unwrap_or_else(|| "Poste sans nom".into())
}

/// Capture d'un écran. À créer et utiliser depuis un seul thread.
pub trait Capture {
    /// Attend une modification au plus `timeout`, puis appelle `f` avec l'image. Renvoie `false` si
    /// rien n'a changé. Une erreur signifie que la capture doit être recréée (résolution modifiée,
    /// bureau verrouillé...).
    fn next(&mut self, timeout: Duration, f: &mut dyn FnMut(&FrameRef)) -> Result<bool>;
    /// Méthode employée, pour le diagnostic.
    fn method(&self) -> &'static str;
}

pub fn capture(d: &Display) -> Result<Box<dyn Capture>> {
    imp::capture(d)
}

#[derive(Default)]
pub struct CursorUpdate {
    /// `Some(None)` : le curseur vient d'être masqué.
    pub shape: Option<Option<CursorShape>>,
    /// Position dans les coordonnées du bureau.
    pub pos: Option<(i32, i32)>,
}

pub trait Cursor {
    fn poll(&mut self) -> Result<CursorUpdate>;
}

pub fn cursor() -> Result<Box<dyn Cursor>> {
    imp::cursor()
}

trait Inject: Send {
    fn mouse_move(&mut self, x: i32, y: i32) -> Result<()>;
    fn mouse_button(&mut self, b: MouseButton, down: bool) -> Result<()>;
    fn wheel(&mut self, dx: i16, dy: i16) -> Result<()>;
    fn key(&mut self, scancode: u16, down: bool) -> Result<()>;
    /// Le système répète-t-il de lui-même une touche virtuelle maintenue ?
    fn auto_repeats(&self) -> bool;
    /// Attend que le système ait pris en compte tout ce qui précède.
    fn settle(&mut self) {}
}

/// Clavier et souris virtuels. Mémorise ce qui est enfoncé pour pouvoir tout relâcher.
pub struct Input {
    imp: Box<dyn Inject>,
    keys: BTreeSet<u16>,
    buttons: Vec<MouseButton>,
}

impl Input {
    pub fn new() -> Result<Self> {
        Ok(Self { imp: imp::inject()?, keys: BTreeSet::new(), buttons: Vec::new() })
    }

    pub fn mouse_move(&mut self, x: i32, y: i32) -> Result<()> {
        self.imp.mouse_move(x, y)
    }

    pub fn mouse_button(&mut self, b: MouseButton, down: bool) -> Result<()> {
        self.buttons.retain(|o| *o != b);
        if down {
            self.buttons.push(b);
        }
        self.imp.mouse_button(b, down)
    }

    pub fn wheel(&mut self, dx: i16, dy: i16) -> Result<()> {
        self.imp.wheel(dx, dy)
    }

    pub fn key(&mut self, scancode: u16, down: bool) -> Result<()> {
        if down {
            if !self.keys.insert(scancode) && self.imp.auto_repeats() {
                return Ok(());
            }
        } else {
            self.keys.remove(&scancode);
        }
        self.imp.key(scancode, down)
    }

    pub fn release_all(&mut self) {
        for k in std::mem::take(&mut self.keys) {
            let _ = self.imp.key(k, false);
        }
        for b in std::mem::take(&mut self.buttons) {
            let _ = self.imp.mouse_button(b, false);
        }
        // Sans attendre, fermer juste après pourrait laisser une touche enfoncée sur le poste.
        self.imp.settle();
    }
}

impl Drop for Input {
    fn drop(&mut self) {
        self.release_all();
    }
}

/// Réunit les rectangles trop nombreux : au-delà, les parcourir coûte plus que comparer les pixels.
#[allow(dead_code)]
fn simplify(rects: &mut Vec<Rect>) {
    if rects.len() > 256 {
        let all = rects.iter().fold(Rect::new(0, 0, 0, 0), |a, r| a.union(r));
        *rects = vec![all];
    }
}
