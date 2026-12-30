//! Accès au système : écran, souris, clavier, presse-papiers.

use anyhow::Result;
use std::collections::BTreeSet;
use std::time::Duration;
use std::sync::Arc;
use vifdesk_core::codec::hardware::Cards;
use vifdesk_core::codec::{FrameRef, Rect};
use vifdesk_core::proto::{Card, CursorShape, MouseButton, MAX_CARDS};

#[cfg(target_os = "linux")]
#[path = "x11/mod.rs"]
mod imp;
#[cfg(windows)]
#[path = "windows/mod.rs"]
mod imp;

pub mod agent;
pub mod board;
pub mod clipboard;
pub mod files;
// Employé sous Windows ; compilé et testé partout.
#[cfg(any(windows, test))]
mod firewall;
pub mod guard;
pub mod keygrab;
pub mod presence;
pub mod sound;
mod together;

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

/// Service Windows de l'accès complet.
#[cfg(windows)]
pub use imp::{service, setup};

/// À appeler une fois, avant toute autre fonction : coordonnées en pixels réels sous Windows.
pub fn init() {
    #[cfg(windows)]
    imp::init();
}

/// Vrai si le pare-feu de ce poste est réglé pour refuser les connexions entrantes vers ce programme.
/// Faux dans le doute : seul le pare-feu Windows sait répondre.
pub fn firewall_blocks(port: u16) -> bool {
    #[cfg(windows)]
    return imp::firewall_blocks(port).inspect_err(|e| log::warn!("pare-feu : {e:#}")).unwrap_or(false);
    #[cfg(not(windows))]
    {
        let _ = port;
        false
    }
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

/// Maintient les minuteries précises, le programme prioritaire et le Wi-Fi sur sa liaison tant que la valeur existe : un par
/// session, hôte ou visionneuse. Sans effet ailleurs que sous Windows.
pub struct Boost(());

#[cfg(windows)]
static BOOSTS: std::sync::Mutex<usize> = std::sync::Mutex::new(0);

impl Boost {
    pub fn new() -> Self {
        #[cfg(windows)]
        {
            let mut n = BOOSTS.lock().unwrap_or_else(|e| e.into_inner());
            *n += 1;
            // Interrupteur réservé aux mesures.
            if *n == 1 && std::env::var_os("VIFDESK_SANS_PRIORITE").is_none() {
                imp::boost(true);
            }
        }
        Self(())
    }
}

impl Default for Boost {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for Boost {
    fn drop(&mut self) {
        #[cfg(windows)]
        {
            let mut n = BOOSTS.lock().unwrap_or_else(|e| e.into_inner());
            *n -= 1;
            if *n == 0 && std::env::var_os("VIFDESK_SANS_PRIORITE").is_none() {
                imp::boost(false);
            }
        }
    }
}

/// Rattache la sortie texte au terminal qui a lancé le programme (application Windows sans console).
pub fn attach_console() {
    #[cfg(windows)]
    imp::attach_console();
}

/// Cherche une fenêtre de ce titre ouverte par ce même programme, et la met devant si `show`. Faux s'il n'y en a pas.
pub fn find_twin(title: &str, show: bool) -> bool {
    #[cfg(windows)]
    return imp::find_twin(title, show);
    #[cfg(not(windows))]
    {
        let _ = (title, show);
        false
    }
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

/// Adresses des cartes réseau en service, celles qui mènent à Internet d'abord.
pub fn network_cards() -> Vec<Card> {
    let mut all = imp::network_cards().inspect_err(|e| log::info!("cartes réseau : {e:#}")).unwrap_or_default();
    all.retain(|c| *c != [0; 6]);
    all.truncate(MAX_CARDS);
    all
}

/// Cartes graphiques capables d'encoder la vidéo, si ce système sait les employer.
pub fn video_cards() -> Option<Arc<dyn Cards>> {
    #[cfg(windows)]
    return Some(Arc::new(imp::encoder::Gpus));
    #[cfg(not(windows))]
    None
}

/// Un plantage de ce programme l'arrêtera net, sans le rapport d'erreurs de Windows, qui dure parfois des secondes et peut s'afficher.
pub fn crash_quietly() {
    #[cfg(windows)]
    imp::crash_quietly();
}

/// Lance un programme de console sans ouvrir de fenêtre noire.
pub fn no_window(c: &mut std::process::Command) {
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(c, windows::Win32::System::Threading::CREATE_NO_WINDOW.0);
    #[cfg(not(windows))]
    let _ = c;
}

/// Reçoit une page du Web, au plus `max` octets, avec les certificats et le proxy de Windows.
pub fn fetch(url: &str, max: u64, sink: &mut dyn FnMut(&[u8]) -> Result<()>) -> Result<()> {
    #[cfg(windows)]
    return imp::http::fetch(url, max, sink);
    #[cfg(not(windows))]
    {
        let _ = (url, max, sink);
        anyhow::bail!("téléchargement non prévu sur ce système")
    }
}

/// Temps écoulé depuis le dernier geste de la personne sur place. Nul sur un système qui ne sait pas le dire.
pub fn idle() -> Duration {
    #[cfg(windows)]
    return imp::idle();
    #[cfg(not(windows))]
    Duration::ZERO
}

/// Capture d'un écran. À créer et utiliser depuis un seul thread.
pub trait Capture {
    /// Attend une modification au plus `timeout`, puis appelle `f` avec l'image. Renvoie `false` si
    /// rien n'a changé. Une erreur signifie que la capture doit être recréée (résolution modifiée,
    /// bureau verrouillé...).
    fn next(&mut self, timeout: Duration, f: &mut dyn FnMut(&FrameRef)) -> Result<bool>;
    /// Dit si la dernière image rendue contenait un vrai changement.
    fn changed(&mut self, _yes: bool) {}
    /// Méthode employée, pour le diagnostic.
    fn method(&self) -> &'static str;
}

pub fn capture(d: &Display) -> Result<Box<dyn Capture>> {
    imp::capture(d)
}

pub use together::whole;

/// Capture de tous ces écrans en une image, celle que décrit [`whole`].
pub fn capture_all(list: &[Display]) -> Result<Box<dyn Capture>> {
    Ok(Box::new(together::Together::new(list, imp::capture)?))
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
    /// Faux : refusé, une fenêtre protégée l'aurait reçu.
    fn mouse_button(&mut self, b: MouseButton, down: bool) -> Result<bool>;
    fn wheel(&mut self, dx: i16, dy: i16) -> Result<()>;
    fn key(&mut self, scancode: u16, down: bool) -> Result<bool>;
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
        let held = self.buttons.contains(&b);
        self.buttons.retain(|o| *o != b);
        if !down && !held {
            // Jamais enfoncé, ou déjà relâché de force : le relâcher ouvrirait un menu avec le bouton droit.
            return Ok(());
        }
        if down {
            // Noté d'abord : même après une erreur, il faudra le relâcher.
            self.buttons.push(b);
        }
        if !self.imp.mouse_button(b, down)? {
            self.buttons.retain(|o| *o != b);
        }
        Ok(())
    }

    pub fn wheel(&mut self, dx: i16, dy: i16) -> Result<()> {
        self.imp.wheel(dx, dy)
    }

    pub fn key(&mut self, scancode: u16, down: bool) -> Result<()> {
        if down {
            if !self.keys.insert(scancode) && self.imp.auto_repeats() {
                return Ok(());
            }
        } else if !self.keys.remove(&scancode) {
            return Ok(());
        }
        if !self.imp.key(scancode, down)? {
            self.keys.remove(&scancode);
        }
        Ok(())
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
