//! Linux sous X11 : MIT-SHM pour l'image, DAMAGE pour savoir ce qui a changé, XTEST pour agir.

pub mod board;
pub mod presence;

use crate::{Capture, Cursor, CursorUpdate, Display, Inject};
use anyhow::{bail, ensure, Context, Result};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::time::{Duration, Instant};
use vifdesk_core::codec::{FrameRef, Rect};
use vifdesk_core::proto::{Card, CursorShape, MouseButton};
use x11rb::connection::{Connection, RequestConnection};
use x11rb::protocol::damage::{self, ConnectionExt as _};
use x11rb::protocol::randr::{self, ConnectionExt as _};
use x11rb::protocol::shm::{self, ConnectionExt as _};
use x11rb::protocol::xfixes::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{self, ConnectionExt as _, ImageFormat};
use x11rb::protocol::xtest::ConnectionExt as _;
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

fn connect() -> Result<(RustConnection, xproto::Screen)> {
    if std::env::var_os("DISPLAY").is_none() {
        bail!("aucun serveur X11 (variable DISPLAY absente) ; les sessions Wayland pures ne sont pas prises en charge");
    }
    let (conn, n) = x11rb::connect(None).context("connexion au serveur X11")?;
    let screen = conn.setup().roots[n].clone();
    Ok((conn, screen))
}

pub fn hostname() -> Option<String> {
    let mut b = [0u8; 256];
    // SAFETY: tampon valide de la taille annoncée.
    let ok = unsafe { libc::gethostname(b.as_mut_ptr().cast(), b.len()) } == 0;
    let end = b.iter().position(|c| *c == 0)?;
    ok.then(|| String::from_utf8_lossy(&b[..end]).into_owned())
}

pub fn network_cards() -> Result<Vec<Card>> {
    let mut out = Vec::new();
    for dir in std::fs::read_dir("/sys/class/net")?.flatten().map(|e| e.path()) {
        let read = |f| std::fs::read_to_string(dir.join(f)).unwrap_or_default();
        // Une carte virtuelle n'a pas d'appareil.
        if !dir.join("device").exists() || read("operstate").trim() == "down" {
            continue;
        }
        let bytes: Vec<u8> = read("address").trim().split(':').filter_map(|b| u8::from_str_radix(b, 16).ok()).collect();
        out.extend(Card::try_from(bytes));
    }
    Ok(out)
}

pub fn displays() -> Result<Vec<Display>> {
    let (conn, screen) = connect()?;
    let whole = Display {
        name: "Écran".into(),
        x: 0,
        y: 0,
        width: screen.width_in_pixels as u32,
        height: screen.height_in_pixels as u32,
        primary: true,
    };
    if conn.extension_information(randr::X11_EXTENSION_NAME)?.is_none() {
        return Ok(vec![whole]);
    }
    conn.randr_query_version(1, 5)?.reply()?;
    let mut out = Vec::new();
    for m in conn.randr_get_monitors(screen.root, true)?.reply()?.monitors {
        let name = conn.get_atom_name(m.name)?.reply()?.name;
        out.push(Display {
            name: String::from_utf8_lossy(&name).into_owned(),
            x: m.x as i32,
            y: m.y as i32,
            width: m.width as u32,
            height: m.height as u32,
            primary: m.primary,
        });
    }
    if out.is_empty() {
        out.push(whole);
    }
    Ok(out)
}

/// Attend un événement X11 au plus `timeout`.
fn wait_event(conn: &RustConnection, timeout: Duration) -> Result<Option<Event>> {
    if let Some(e) = conn.poll_for_event()? {
        return Ok(Some(e));
    }
    conn.flush()?;
    let mut p = libc::pollfd { fd: conn.stream().as_raw_fd(), events: libc::POLLIN, revents: 0 };
    // Arrondi au-dessus : une attente de 0 ms ferait tourner la boucle à vide.
    let ms = timeout.as_micros().div_ceil(1000).min(60_000) as i32;
    // SAFETY: un seul descripteur valide, détenu par `conn`.
    unsafe { libc::poll(&mut p, 1, ms) };
    Ok(conn.poll_for_event()?)
}

struct Shm {
    ptr: *mut u8,
    len: usize,
    _fd: OwnedFd,
}

impl Shm {
    fn new(len: usize) -> Result<(Self, OwnedFd)> {
        // SAFETY: création puis projection d'un fichier anonyme dont on contrôle la taille.
        unsafe {
            let raw = libc::memfd_create(c"vifdesk".as_ptr(), libc::MFD_CLOEXEC);
            ensure!(raw >= 0, "memfd_create : {}", std::io::Error::last_os_error());
            let fd = OwnedFd::from_raw_fd(raw);
            ensure!(libc::ftruncate(raw, len as i64) == 0, "ftruncate : {}", std::io::Error::last_os_error());
            let ptr = libc::mmap(std::ptr::null_mut(), len, libc::PROT_READ, libc::MAP_SHARED, raw, 0);
            ensure!(ptr != libc::MAP_FAILED, "mmap : {}", std::io::Error::last_os_error());
            let dup = fd.try_clone()?;
            Ok((Self { ptr: ptr.cast(), len, _fd: fd }, dup))
        }
    }
}

impl Drop for Shm {
    fn drop(&mut self) {
        // SAFETY: projection créée dans `new`, plus utilisée ensuite.
        unsafe { libc::munmap(self.ptr.cast(), self.len) };
    }
}

struct X11Capture {
    conn: RustConnection,
    root: xproto::Window,
    area: Rect,
    seg: shm::Seg,
    shm: Shm,
    damage: damage::Damage,
    region: xfixes::Region,
    first: bool,
}

pub fn capture(d: &Display) -> Result<Box<dyn Capture>> {
    let (conn, screen) = connect()?;
    ensure!(matches!(screen.root_depth, 24 | 30 | 32), "profondeur de couleur {} non gérée", screen.root_depth);
    ensure!(screen.root_depth != 30, "écran 10 bits par couleur non géré");
    for ext in [shm::X11_EXTENSION_NAME, damage::X11_EXTENSION_NAME, xfixes::X11_EXTENSION_NAME] {
        ensure!(conn.extension_information(ext)?.is_some(), "extension X11 {ext} absente");
    }
    let v = conn.shm_query_version()?.reply()?;
    ensure!((v.major_version, v.minor_version) >= (1, 2), "MIT-SHM trop ancien");
    conn.damage_query_version(1, 1)?.reply()?;
    conn.xfixes_query_version(5, 0)?.reply()?;
    // Un changement de curseur doit réveiller la boucle de capture, comme sous Windows.
    conn.xfixes_select_cursor_input(screen.root, xfixes::CursorNotifyMask::DISPLAY_CURSOR)?;
    if conn.extension_information(randr::X11_EXTENSION_NAME)?.is_some() {
        conn.randr_select_input(screen.root, randr::NotifyMask::SCREEN_CHANGE)?;
    }
    let area = Rect::new(d.x.max(0) as usize, d.y.max(0) as usize, d.width as usize, d.height as usize);
    let (shm, fd) = Shm::new(area.area() * 4)?;
    let seg = conn.generate_id()?;
    conn.shm_attach_fd(seg, fd, false)?.check().context("mémoire partagée X11")?;
    let region = conn.generate_id()?;
    conn.xfixes_create_region(region, &[])?;
    let damage = conn.generate_id()?;
    conn.damage_create(damage, screen.root, damage::ReportLevel::NON_EMPTY)?.check()?;
    Ok(Box::new(X11Capture { conn, root: screen.root, area, seg, shm, damage, region, first: true }))
}

impl X11Capture {
    /// Rapatrie les lignes `y0..y1` de l'écran capturé.
    fn fetch(&self, y0: usize, y1: usize) -> Result<()> {
        let a = self.area;
        self.conn
            .shm_get_image(
                self.root,
                a.x as i16,
                (a.y + y0) as i16,
                a.w as u16,
                (y1 - y0) as u16,
                !0,
                ImageFormat::Z_PIXMAP.into(),
                self.seg,
                (y0 * a.w * 4) as u32,
            )?
            .reply()
            .context("lecture de l'écran X11")?;
        Ok(())
    }

    fn emit(&self, dirty: &[Rect], f: &mut dyn FnMut(&FrameRef)) {
        // SAFETY: le serveur n'écrit dans la zone que pendant `fetch`, dont on a attendu la réponse.
        let data = unsafe { std::slice::from_raw_parts(self.shm.ptr, self.shm.len) };
        f(&FrameRef { data, stride: self.area.w * 4, width: self.area.w, height: self.area.h, dirty });
    }
}

impl Capture for X11Capture {
    fn next(&mut self, timeout: Duration, f: &mut dyn FnMut(&FrameRef)) -> Result<bool> {
        if std::mem::take(&mut self.first) {
            self.conn.damage_subtract(self.damage, x11rb::NONE, x11rb::NONE)?;
            self.fetch(0, self.area.h)?;
            self.emit(&[Rect::new(0, 0, self.area.w, self.area.h)], f);
            return Ok(true);
        }
        let deadline = Instant::now() + timeout;
        loop {
            let (mut damaged, mut cursor) = (false, false);
            let mut ev = wait_event(&self.conn, deadline.saturating_duration_since(Instant::now()))?;
            while let Some(e) = ev {
                match e {
                    Event::DamageNotify(_) => damaged = true,
                    Event::XfixesCursorNotify(_) => cursor = true,
                    Event::RandrScreenChangeNotify(_) => bail!("configuration d'écran modifiée"),
                    _ => {}
                }
                ev = self.conn.poll_for_event()?;
            }
            if damaged {
                self.conn.damage_subtract(self.damage, x11rb::NONE, self.region)?;
                let a = self.area;
                let mut dirty: Vec<Rect> = self
                    .conn
                    .xfixes_fetch_region(self.region)?
                    .reply()?
                    .rectangles
                    .iter()
                    .filter_map(|r| {
                        let x0 = (r.x as i32).max(a.x as i32);
                        let y0 = (r.y as i32).max(a.y as i32);
                        let x1 = (r.x as i32 + r.width as i32).min(a.right() as i32);
                        let y1 = (r.y as i32 + r.height as i32).min(a.bottom() as i32);
                        (x1 > x0 && y1 > y0).then(|| {
                            Rect::new(x0 as usize - a.x, y0 as usize - a.y, (x1 - x0) as usize, (y1 - y0) as usize)
                        })
                    })
                    .collect();
                if !dirty.is_empty() {
                    crate::simplify(&mut dirty);
                    let y0 = dirty.iter().map(|r| r.y).min().unwrap_or(0);
                    let y1 = dirty.iter().map(|r| r.bottom()).max().unwrap_or(a.h);
                    self.fetch(y0, y1)?;
                    self.emit(&dirty, f);
                    return Ok(true);
                }
            }
            if cursor || Instant::now() >= deadline {
                return Ok(false);
            }
        }
    }

    fn method(&self) -> &'static str {
        "X11 SHM + DAMAGE"
    }
}

struct X11Cursor {
    conn: RustConnection,
    root: xproto::Window,
    first: bool,
    pos: (i32, i32),
}

pub fn cursor() -> Result<Box<dyn Cursor>> {
    let (conn, screen) = connect()?;
    conn.xfixes_query_version(5, 0)?.reply()?;
    conn.xfixes_select_cursor_input(screen.root, xfixes::CursorNotifyMask::DISPLAY_CURSOR)?;
    Ok(Box::new(X11Cursor { conn, root: screen.root, first: true, pos: (-1, -1) }))
}

impl Cursor for X11Cursor {
    fn poll(&mut self) -> Result<CursorUpdate> {
        let mut out = CursorUpdate::default();
        let p = self.conn.query_pointer(self.root)?.reply()?;
        let pos = (p.root_x as i32, p.root_y as i32);
        if pos != self.pos {
            self.pos = pos;
            out.pos = Some(pos);
        }
        let mut changed = std::mem::take(&mut self.first);
        while let Some(e) = self.conn.poll_for_event()? {
            changed |= matches!(e, Event::XfixesCursorNotify(_));
        }
        if changed {
            let c = self.conn.xfixes_get_cursor_image()?.reply()?;
            // X11 fournit de l'ARGB prémultiplié.
            let rgba = c
                .cursor_image
                .iter()
                .flat_map(|p| {
                    let a = p >> 24;
                    let un = |v: u32| ((v & 0xFF) * 255).checked_div(a).unwrap_or(0).min(255) as u8;
                    [un(p >> 16), un(p >> 8), un(*p), a as u8]
                })
                .collect::<Vec<u8>>();
            let visible = rgba.chunks_exact(4).any(|p| p[3] != 0);
            let shape = CursorShape { width: c.width, height: c.height, hot_x: c.xhot, hot_y: c.yhot, rgba };
            out.shape = Some((visible && shape.is_valid()).then_some(shape));
        }
        Ok(out)
    }
}

struct XTest {
    conn: RustConnection,
    root: xproto::Window,
    wheel: (i32, i32),
    mark: xproto::Atom,
    /// Alt est tenue.
    alt: bool,
}

const ALT: u16 = 0x38;
/// Fenêtres emboîtées examinées au plus.
const DEPTH: usize = 16;

/// Propriété portée par les fenêtres qui n'obéissent qu'à la personne sur place.
fn mark(conn: &RustConnection) -> Result<xproto::Atom> {
    Ok(conn.intern_atom(false, b"_VIFDESK_LOCAL")?.reply()?.atom)
}

pub fn protect(window: u32, bar: u32) -> Result<()> {
    let (conn, _) = connect()?;
    conn.change_property32(xproto::PropMode::REPLACE, window, mark(&conn)?, xproto::AtomEnum::CARDINAL, &[bar])?.check()?;
    Ok(())
}

pub fn inject() -> Result<Box<dyn Inject>> {
    let (conn, screen) = connect()?;
    ensure!(
        conn.extension_information(x11rb::protocol::xtest::X11_EXTENSION_NAME)?.is_some(),
        "extension X11 XTEST absente : contrôle impossible"
    );
    // Sans cela, une application qui bloque le serveur bloquerait aussi nos entrées.
    conn.xtest_grab_control(true)?;
    let mark = mark(&conn)?;
    Ok(Box::new(XTest { conn, root: screen.root, wheel: (0, 0), mark, alt: false }))
}

impl XTest {
    fn fake(&self, kind: u8, detail: u8, x: i16, y: i16) -> Result<()> {
        self.conn.xtest_fake_input(kind, detail, x11rb::CURRENT_TIME, self.root, x, y, 0)?;
        self.conn.flush()?;
        Ok(())
    }

    /// Agit seulement si `hit` répond non. Le serveur est figé entre les deux : aucune fenêtre ne peut venir se glisser
    /// sous le clic. Faux si l'action a été refusée.
    fn unless(&self, hit: impl Fn(&Self) -> Result<bool>, act: impl Fn(&Self) -> Result<()>) -> Result<bool> {
        self.conn.grab_server()?;
        let r = hit(self).and_then(|hit| if hit { Ok(false) } else { act(self).map(|()| true) });
        self.conn.ungrab_server()?;
        self.conn.flush()?;
        if let Ok(false) = r {
            crate::guard::refuse();
        }
        r
    }

    /// Hauteur de la barre de titre, si cette fenêtre est protégée.
    fn marked(&self, w: xproto::Window) -> Result<Option<u32>> {
        let r = self.conn.get_property(false, w, self.mark, xproto::AtomEnum::CARDINAL, 0, 1)?.reply()?;
        Ok(r.value32().and_then(|mut v| v.next()))
    }

    /// Une fenêtre protégée est-elle sous le pointeur, ailleurs que par sa barre de titre ?
    fn pointed(&self) -> Result<bool> {
        let mut w = self.root;
        for _ in 0..DEPTH {
            w = self.conn.query_pointer(w)?.reply()?.child;
            if w == x11rb::NONE {
                break;
            }
            if let Some(bar) = self.marked(w)? {
                let y = self.conn.query_pointer(w)?.reply()?.win_y;
                return Ok(!(0..bar as i32).contains(&(y as i32)));
            }
        }
        Ok(false)
    }

    /// Une fenêtre protégée reçoit-elle le clavier ?
    fn focused(&self) -> Result<bool> {
        let mut w = self.conn.get_input_focus()?.reply()?.focus;
        for _ in 0..DEPTH {
            // Aucune fenêtre, celle sous le pointeur, ou le bureau.
            if w == x11rb::NONE || w == self.root {
                break;
            }
            if w == u32::from(xproto::InputFocus::POINTER_ROOT) {
                return self.pointed();
            }
            if self.marked(w)?.is_some() {
                return Ok(true);
            }
            w = self.conn.query_tree(w)?.reply()?.parent;
        }
        Ok(false)
    }

    fn button(&self, n: u8, down: bool) -> Result<()> {
        self.fake(if down { xproto::BUTTON_PRESS_EVENT } else { xproto::BUTTON_RELEASE_EVENT }, n, 0, 0)
    }
}

impl Inject for XTest {
    fn mouse_move(&mut self, x: i32, y: i32) -> Result<()> {
        self.fake(xproto::MOTION_NOTIFY_EVENT, 0, x as i16, y as i16)
    }

    fn mouse_button(&mut self, b: MouseButton, down: bool) -> Result<bool> {
        let n = match b {
            MouseButton::Left => 1,
            MouseButton::Middle => 2,
            MouseButton::Right => 3,
            MouseButton::Back => 8,
            MouseButton::Forward => 9,
        };
        if down {
            return self.unless(Self::pointed, |x| x.button(n, true));
        }
        self.button(n, false).map(|()| true)
    }

    fn wheel(&mut self, dx: i16, dy: i16) -> Result<()> {
        // X11 ne connaît que les crans entiers : on cumule les petits mouvements des pavés tactiles.
        self.wheel.0 += dx as i32;
        self.wheel.1 += dy as i32;
        for (acc, neg, pos) in [(self.wheel.1, 5, 4), (self.wheel.0, 6, 7)] {
            let n = if acc < 0 { neg } else { pos };
            for _ in 0..acc.abs() / 120 {
                self.button(n, true)?;
                self.button(n, false)?;
            }
        }
        self.wheel.0 %= 120;
        self.wheel.1 %= 120;
        Ok(())
    }

    fn key(&mut self, scancode: u16, down: bool) -> Result<bool> {
        let Some(code) = evdev(scancode) else {
            log::debug!("touche {scancode:#06x} sans équivalent");
            return Ok(true);
        };
        let kind = if down { xproto::KEY_PRESS_EVENT } else { xproto::KEY_RELEASE_EVENT };
        let act = |x: &Self| x.fake(kind, code + 8, 0, 0);
        if scancode == ALT {
            self.alt = down;
        }
        // Les touches de combinaison seules sont sans effet, et Alt+Tab permet d'aller vers une autre fenêtre.
        let free = matches!(scancode, 0x1D | 0xE01D | 0x2A | 0x36 | ALT | 0xE038 | 0xE05B | 0xE05C) || scancode == 0x0F && self.alt;
        if down && !free {
            return self.unless(Self::focused, act);
        }
        act(self).map(|()| true)
    }

    fn auto_repeats(&self) -> bool {
        true
    }

    fn settle(&mut self) {
        let _ = self.conn.get_input_focus().map(|c| c.reply());
    }
}

/// Code « set 1 » vers code evdev du noyau Linux ; X11 y ajoute 8.
fn evdev(sc: u16) -> Option<u8> {
    Some(match sc {
        0x45 => 119,
        0xE045 => 69,
        0x01..=0x58 => sc as u8,
        0x70 => 93,
        0x73 => 89,
        0x79 => 92,
        0x7B => 94,
        0x7D => 124,
        0xE010 => 165,
        0xE019 => 163,
        0xE01C => 96,
        0xE01D => 97,
        0xE020 => 113,
        0xE022 => 164,
        0xE024 => 166,
        0xE02E => 114,
        0xE030 => 115,
        0xE035 => 98,
        0xE037 => 99,
        0xE038 => 100,
        0xE047 => 102,
        0xE048 => 103,
        0xE049 => 104,
        0xE04B => 105,
        0xE04D => 106,
        0xE04F => 107,
        0xE050 => 108,
        0xE051 => 109,
        0xE052 => 110,
        0xE053 => 111,
        0xE05B => 125,
        0xE05C => 126,
        0xE05D => 127,
        _ => return None,
    })
}

pub struct ClipboardWatch {
    conn: RustConnection,
}

impl ClipboardWatch {
    pub fn new() -> Result<Self> {
        let (conn, screen) = connect()?;
        conn.xfixes_query_version(5, 0)?.reply()?;
        let atom = conn.intern_atom(false, b"CLIPBOARD")?.reply()?.atom;
        conn.xfixes_select_selection_input(screen.root, atom, xfixes::SelectionEventMask::SET_SELECTION_OWNER)?;
        conn.flush()?;
        Ok(Self { conn })
    }

    pub fn changed(&mut self) -> bool {
        let mut any = false;
        while let Ok(Some(_)) = self.conn.poll_for_event() {
            any = true;
        }
        any
    }
}
