//! Windows 8 et suivants : Desktop Duplication pour l'image (repli sur GDI), SendInput pour agir.

mod dxgi;
mod gdi;

use crate::{Capture, Cursor, CursorUpdate, Display, Inject};
use anyhow::{bail, ensure, Context, Result};
use std::sync::OnceLock;
use vifdesk_core::proto::{CursorShape, MouseButton};
use windows::core::BOOL;
use windows::Win32::Foundation::{HINSTANCE, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::Console::{AttachConsole, ATTACH_PARENT_PROCESS};
use windows::Win32::System::DataExchange::GetClipboardSequenceNumber;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Power::{
    SetThreadExecutionState, ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED,
};
use windows::Win32::System::StationsAndDesktops::*;
use windows::Win32::UI::HiDpi::{SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

/// Marque nos propres entrées simulées, pour que l'interception clavier ne les renvoie pas en boucle.
const INJECTED_TAG: usize = 0x5649_4644;

pub fn init() {
    // Échoue sans conséquence si l'application l'a déjà réglé.
    // SAFETY: appel sans pointeur.
    let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
}

pub fn hostname() -> Option<String> {
    std::env::var("COMPUTERNAME").ok()
}

pub fn keep_awake(on: bool) {
    let flags = if on { ES_CONTINUOUS | ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED } else { ES_CONTINUOUS };
    // SAFETY: appel sans pointeur. L'état est attaché au thread appelant.
    unsafe { SetThreadExecutionState(flags) };
}

pub fn attach_console() {
    // Sans effet si le programme n'a pas été lancé depuis un terminal.
    // SAFETY: appel sans pointeur.
    let _ = unsafe { AttachConsole(ATTACH_PARENT_PROCESS) };
}

pub fn alert(text: &str) {
    let text = windows::core::HSTRING::from(text);
    // SAFETY: les deux chaînes vivent pendant l'appel.
    unsafe { MessageBoxW(None, &text, windows::core::w!("Vifdesk"), MB_OK | MB_ICONERROR) };
}

/// Rattache le thread au bureau qui reçoit les entrées (il change avec l'écran de verrouillage ou
/// l'UAC). N'aboutit que si le processus a les droits sur ce bureau.
fn attach_input_desktop() {
    // SAFETY: le handle obtenu reste ouvert tant que le thread l'utilise, comme l'exige l'API.
    unsafe {
        if let Ok(d) = OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_ACCESS_FLAGS(0x1000_0000)) {
            if SetThreadDesktop(d).is_err() {
                let _ = CloseDesktop(d);
            }
        }
    }
}

fn wide(s: &[u16]) -> String {
    String::from_utf16_lossy(&s[..s.iter().position(|c| *c == 0).unwrap_or(s.len())])
}

pub fn displays() -> Result<Vec<Display>> {
    unsafe extern "system" fn each(m: HMONITOR, _: HDC, _: *mut RECT, out: LPARAM) -> BOOL {
        // SAFETY: `out` est le vecteur passé par `displays`, vivant pendant l'énumération.
        let out = unsafe { &mut *(out.0 as *mut Vec<Display>) };
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        // SAFETY: `cbSize` annonce la version étendue de la structure.
        if unsafe { GetMonitorInfoW(m, (&raw mut info).cast()) }.as_bool() {
            let r = info.monitorInfo.rcMonitor;
            out.push(Display {
                name: wide(&info.szDevice),
                x: r.left,
                y: r.top,
                width: (r.right - r.left) as u32,
                height: (r.bottom - r.top) as u32,
                primary: info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY != 0,
            });
        }
        true.into()
    }
    attach_input_desktop();
    let mut out: Vec<Display> = Vec::new();
    // SAFETY: `each` n'utilise `out` que pendant cet appel synchrone.
    let ok = unsafe { EnumDisplayMonitors(None, None, Some(each), LPARAM(&raw mut out as isize)) };
    ensure!(ok.as_bool() && !out.is_empty(), "aucun écran détecté");
    out.sort_by_key(|d| (!d.primary, d.x, d.y));
    Ok(out)
}

pub fn capture(d: &Display) -> Result<Box<dyn Capture>> {
    attach_input_desktop();
    if std::env::var_os("VIFDESK_GDI").is_none() {
        match dxgi::DxgiCapture::new(d) {
            Ok(c) => return Ok(Box::new(c)),
            Err(e) => log::info!("Desktop Duplication indisponible ({e:#}), repli sur GDI"),
        }
    }
    Ok(Box::new(gdi::GdiCapture::new(d)?))
}

// ---------------------------------------------------------------------------------------------

struct WinCursor {
    handle: Option<isize>,
    pos: (i32, i32),
}

pub fn cursor() -> Result<Box<dyn Cursor>> {
    attach_input_desktop();
    Ok(Box::new(WinCursor { handle: None, pos: (i32::MIN, 0) }))
}

impl Cursor for WinCursor {
    fn poll(&mut self) -> Result<CursorUpdate> {
        let mut out = CursorUpdate::default();
        let mut ci = CURSORINFO { cbSize: size_of::<CURSORINFO>() as u32, ..Default::default() };
        // SAFETY: structure initialisée avec sa taille.
        unsafe { GetCursorInfo(&mut ci) }?;
        let pos = (ci.ptScreenPos.x, ci.ptScreenPos.y);
        if pos != self.pos {
            self.pos = pos;
            out.pos = Some(pos);
        }
        let visible = ci.flags.0 & CURSOR_SHOWING.0 != 0 && !ci.hCursor.is_invalid();
        let handle = if visible { ci.hCursor.0 as isize } else { 0 };
        if self.handle != Some(handle) {
            self.handle = Some(handle);
            out.shape = Some(if visible { cursor_shape(ci.hCursor) } else { None });
        }
        Ok(out)
    }
}

fn cursor_shape(h: HCURSOR) -> Option<CursorShape> {
    let mut info = ICONINFO::default();
    // SAFETY: `h` vient de GetCursorInfo ; les bitmaps rendus nous appartiennent et sont libérés ici.
    unsafe {
        GetIconInfo(HICON(h.0), &mut info).ok()?;
        let shape = read_icon(&info);
        let _ = DeleteObject(info.hbmMask.into());
        if !info.hbmColor.is_invalid() {
            let _ = DeleteObject(info.hbmColor.into());
        }
        shape.filter(CursorShape::is_valid)
    }
}

/// SAFETY: les bitmaps de `info` doivent être valides.
unsafe fn read_icon(info: &ICONINFO) -> Option<CursorShape> {
    let (mw, mh, mask) = unsafe { bitmap_pixels(info.hbmMask) }?;
    let mut rgba = Vec::new();
    let (w, h);
    if info.hbmColor.is_invalid() {
        // Curseur monochrome : masque ET puis masque OU, l'un au-dessus de l'autre.
        (w, h) = (mw, mh / 2);
        let (and, xor) = mask.split_at(w * h * 4);
        for (a, x) in and.chunks_exact(4).zip(xor.chunks_exact(4)) {
            rgba.extend_from_slice(match (a[0] != 0, x[0] != 0) {
                (true, false) => &[0, 0, 0, 0],
                // Inversion de l'écran, impossible à transmettre telle quelle : noir bien visible.
                (true, true) => &[0, 0, 0, 255],
                (false, false) => &[0, 0, 0, 255],
                (false, true) => &[255, 255, 255, 255],
            });
        }
    } else {
        let (cw, ch, color) = unsafe { bitmap_pixels(info.hbmColor) }?;
        (w, h) = (cw, ch);
        let has_alpha = color.chunks_exact(4).any(|p| p[3] != 0);
        for (i, p) in color.chunks_exact(4).enumerate() {
            let a = if has_alpha { p[3] } else if mask.get(i * 4).is_some_and(|m| *m != 0) { 0 } else { 255 };
            rgba.extend_from_slice(&[p[2], p[1], p[0], a]);
        }
    }
    Some(CursorShape {
        width: w as u16,
        height: h as u16,
        hot_x: (info.xHotspot as u16).min((w as u16).saturating_sub(1)),
        hot_y: (info.yHotspot as u16).min((h as u16).saturating_sub(1)),
        rgba,
    })
}

/// Pixels BGRA d'un bitmap, de haut en bas.
unsafe fn bitmap_pixels(b: HBITMAP) -> Option<(usize, usize, Vec<u8>)> {
    let mut bm = BITMAP::default();
    // SAFETY: `bm` et `px` ont exactement les tailles annoncées à GDI.
    unsafe {
        if GetObjectW(b.into(), size_of::<BITMAP>() as i32, Some((&raw mut bm).cast())) == 0 {
            return None;
        }
        let (w, h) = (bm.bmWidth as usize, bm.bmHeight as usize);
        if w == 0 || h == 0 || w > 512 || h > 1024 {
            return None;
        }
        let mut px = vec![0u8; w * h * 4];
        let mut bi = bitmap_info(w, h);
        let dc = GetDC(None);
        let n = GetDIBits(dc, b, 0, h as u32, Some(px.as_mut_ptr().cast()), &mut bi, DIB_RGB_COLORS);
        ReleaseDC(None, dc);
        (n as usize == h).then_some((w, h, px))
    }
}

fn bitmap_info(w: usize, h: usize) -> BITMAPINFO {
    BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w as i32,
            // Hauteur négative : première ligne en haut.
            biHeight: -(h as i32),
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    }
}

// ---------------------------------------------------------------------------------------------

struct SendInputs {
    desk: Option<(i32, i32, i32, i32)>,
}

pub fn inject() -> Result<Box<dyn Inject>> {
    Ok(Box::new(SendInputs { desk: None }))
}

fn send(i: INPUT) -> Result<()> {
    // SAFETY: une seule structure, taille exacte.
    let post = || unsafe { SendInput(&[i], size_of::<INPUT>() as i32) } == 1;
    if !post() {
        // Bureau changé (verrouillage, UAC) : on le suit si le système l'autorise.
        attach_input_desktop();
        if !post() {
            bail!("entrée refusée par Windows : fenêtre administrateur ou écran sécurisé au premier plan");
        }
    }
    Ok(())
}

fn mouse(flags: MOUSE_EVENT_FLAGS, dx: i32, dy: i32, data: i32) -> Result<()> {
    send(INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT { dx, dy, mouseData: data as u32, dwFlags: flags, time: 0, dwExtraInfo: INJECTED_TAG },
        },
    })
}

impl Inject for SendInputs {
    fn mouse_move(&mut self, x: i32, y: i32) -> Result<()> {
        // SAFETY: appels sans pointeur.
        let (vx, vy, vw, vh) = *self.desk.insert(unsafe {
            (
                GetSystemMetrics(SM_XVIRTUALSCREEN),
                GetSystemMetrics(SM_YVIRTUALSCREEN),
                GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1),
                GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1),
            )
        });
        // Windows retrouve le pixel par `n * taille / 65536` : on arrondit au-dessus pour tomber juste.
        let n = |p: i32, size: i32| (((p.clamp(0, size - 1) as i64) * 65536 + size as i64 - 1) / size as i64) as i32;
        mouse(MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK, n(x - vx, vw), n(y - vy, vh), 0)
    }

    fn mouse_button(&mut self, b: MouseButton, down: bool) -> Result<()> {
        // Si les boutons sont inversés sur ce poste, Windows les réinverse : on compense.
        // SAFETY: appel sans pointeur.
        let swapped = unsafe { GetSystemMetrics(SM_SWAPBUTTON) } != 0;
        let b = match b {
            MouseButton::Left if swapped => MouseButton::Right,
            MouseButton::Right if swapped => MouseButton::Left,
            b => b,
        };
        let (flags, data) = match (b, down) {
            (MouseButton::Left, true) => (MOUSEEVENTF_LEFTDOWN, 0),
            (MouseButton::Left, false) => (MOUSEEVENTF_LEFTUP, 0),
            (MouseButton::Right, true) => (MOUSEEVENTF_RIGHTDOWN, 0),
            (MouseButton::Right, false) => (MOUSEEVENTF_RIGHTUP, 0),
            (MouseButton::Middle, true) => (MOUSEEVENTF_MIDDLEDOWN, 0),
            (MouseButton::Middle, false) => (MOUSEEVENTF_MIDDLEUP, 0),
            (MouseButton::Back, true) => (MOUSEEVENTF_XDOWN, 1),
            (MouseButton::Back, false) => (MOUSEEVENTF_XUP, 1),
            (MouseButton::Forward, true) => (MOUSEEVENTF_XDOWN, 2),
            (MouseButton::Forward, false) => (MOUSEEVENTF_XUP, 2),
        };
        mouse(flags, 0, 0, data)
    }

    fn wheel(&mut self, dx: i16, dy: i16) -> Result<()> {
        if dy != 0 {
            mouse(MOUSEEVENTF_WHEEL, 0, 0, dy as i32)?;
        }
        if dx != 0 {
            mouse(MOUSEEVENTF_HWHEEL, 0, 0, dx as i32)?;
        }
        Ok(())
    }

    fn key(&mut self, scancode: u16, down: bool) -> Result<()> {
        let mut flags = if down { KEYBD_EVENT_FLAGS(0) } else { KEYEVENTF_KEYUP };
        let mut ki = KEYBDINPUT { dwExtraInfo: INJECTED_TAG, ..Default::default() };
        match scancode {
            // Pause n'a pas de code matériel simple : on passe par sa touche virtuelle.
            0x45 => ki.wVk = VK_PAUSE,
            _ => {
                flags |= KEYEVENTF_SCANCODE;
                ki.wScan = scancode & 0xFF;
                if scancode & 0xFF00 == 0xE000 {
                    flags |= KEYEVENTF_EXTENDEDKEY;
                }
            }
        }
        ki.dwFlags = flags;
        send(INPUT { r#type: INPUT_KEYBOARD, Anonymous: INPUT_0 { ki } })
    }

    fn auto_repeats(&self) -> bool {
        false
    }
}

// ---------------------------------------------------------------------------------------------

pub struct ClipboardWatch {
    seq: u32,
}

impl ClipboardWatch {
    pub fn new() -> Result<Self> {
        // SAFETY: appel sans pointeur.
        Ok(Self { seq: unsafe { GetClipboardSequenceNumber() } })
    }
    pub fn changed(&mut self) -> bool {
        // SAFETY: appel sans pointeur.
        let s = unsafe { GetClipboardSequenceNumber() };
        std::mem::replace(&mut self.seq, s) != s
    }
}

// ---------------------------------------------------------------------------------------------

type KeyHandler = Box<dyn Fn(u16, bool) + Send>;
static KEYS: OnceLock<std::sync::mpsc::Sender<(u16, bool)>> = OnceLock::new();

pub fn install_hook(f: KeyHandler) -> bool {
    let (tx, rx) = std::sync::mpsc::channel();
    if KEYS.set(tx).is_err() {
        return false;
    }
    // Le traitement se fait hors du thread d'interception : Windows désactive un filtre trop lent.
    std::thread::spawn(move || rx.into_iter().for_each(|(k, d)| f(k, d)));
    let (ready, installed) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        // SAFETY: `hook` est une fonction statique ; la boucle de messages tourne sur ce même thread.
        unsafe {
            let module = GetModuleHandleW(None).map(|m| HINSTANCE(m.0)).ok();
            let ok = SetWindowsHookExW(WH_KEYBOARD_LL, Some(hook), module, 0);
            let _ = ready.send(ok.is_ok());
            if ok.is_err() {
                return;
            }
            let mut m = MSG::default();
            while GetMessageW(&mut m, None, 0, 0).as_bool() {}
        }
    });
    installed.recv().unwrap_or(false)
}

unsafe extern "system" fn hook(code: i32, w: WPARAM, l: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 && crate::keygrab::ACTIVE.load(std::sync::atomic::Ordering::Relaxed) {
        // SAFETY: Windows garantit une KBDLLHOOKSTRUCT valide pour HC_ACTION.
        let k = unsafe { &*(l.0 as *const KBDLLHOOKSTRUCT) };
        if k.dwExtraInfo != INJECTED_TAG {
            let down = matches!(w.0 as u32, WM_KEYDOWN | WM_SYSKEYDOWN);
            let sc = match k.scanCode {
                // Ctrl fantôme généré par AltGr : le poste distant générera le sien.
                0x21D => None,
                // Maj droite est signalée à tort comme étendue.
                0x36 => Some(0x36),
                0 => None,
                s if k.flags.contains(LLKHF_EXTENDED) => Some(0xE000 | (s & 0xFF) as u16),
                s => Some((s & 0xFF) as u16),
            };
            if let (Some(sc), Some(tx)) = (sc, KEYS.get()) {
                let _ = tx.send((sc, down));
            }
            return LRESULT(1);
        }
    }
    // SAFETY: transmission des paramètres reçus.
    unsafe { CallNextHookEx(None, code, w, l) }
}

/// Coin supérieur gauche d'un écran, pour les API qui veulent un point.
fn origin(d: &Display) -> POINT {
    POINT { x: d.x, y: d.y }
}

fn ctx<T>(r: windows::core::Result<T>, what: &'static str) -> Result<T> {
    r.context(what)
}
