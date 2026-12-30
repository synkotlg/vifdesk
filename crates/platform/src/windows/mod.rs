//! Windows 8 et suivants : Desktop Duplication pour l'image (repli sur GDI), SendInput pour agir.

pub mod agent;
pub mod board;
mod dxgi;
pub mod encoder;
mod gdi;
pub mod http;
pub mod presence;
pub mod service;
pub mod setup;
mod wifi;

use crate::firewall::{self, Profile, Rule};
use crate::{Capture, Cursor, CursorUpdate, Display, Inject};
use anyhow::{bail, ensure, Context, Result};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::OnceLock;
use std::time::Duration;
use vifdesk_core::proto::{Card, CursorShape, MouseButton};
use windows::core::{Interface, BOOL};
use windows::Win32::Foundation::{ERROR_BUFFER_OVERFLOW, E_ACCESSDENIED, HANDLE, HINSTANCE, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::NetworkManagement::WindowsFirewall::*;
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED};
use windows::Win32::System::Console::{AttachConsole, ATTACH_PARENT_PROCESS};
use windows::Win32::System::DataExchange::GetClipboardSequenceNumber;
use windows::Win32::Media::{timeBeginPeriod, timeEndPeriod};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Power::{
    SetThreadExecutionState, ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED,
};
use windows::Win32::System::StationsAndDesktops::*;
use windows::Win32::System::Threading::*;
use windows::Win32::System::Ole::IEnumVARIANT;
use windows::Win32::System::Variant::{VARIANT, VT_DISPATCH, VT_UNKNOWN};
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

pub fn crash_quietly() {
    use windows::Win32::System::Diagnostics::Debug::{SetErrorMode, SEM_FAILCRITICALERRORS, SEM_NOGPFAULTERRORBOX};
    // SAFETY: appel sans pointeur.
    unsafe { SetErrorMode(SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX) };
}

pub fn hostname() -> Option<String> {
    std::env::var("COMPUTERNAME").ok()
}

pub fn network_cards() -> Result<Vec<Card>> {
    use windows::Win32::NetworkManagement::IpHelper::*;
    use windows::Win32::NetworkManagement::Ndis::IfOperStatusUp;
    use windows::Win32::Networking::WinSock::AF_INET;
    let flags = GAA_FLAG_SKIP_UNICAST | GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER | GAA_FLAG_INCLUDE_GATEWAYS;
    // Structures alignées sur 8 octets ; Windows conseille 15 Ko et donne la taille voulue s'il faut plus.
    let mut buf: Vec<u64> = vec![0; 2048];
    let mut tries = 0;
    loop {
        let mut len = (buf.len() * 8) as u32;
        // SAFETY: `len` annonce la taille de `buf`.
        let r = unsafe { GetAdaptersAddresses(AF_INET.0 as u32, flags, None, Some(buf.as_mut_ptr().cast()), &mut len) };
        match r {
            0 => break,
            r if r == ERROR_BUFFER_OVERFLOW.0 && tries < 3 => buf.resize(len as usize / 8 + 512, 0),
            r => anyhow::bail!("liste des cartes réseau : erreur {r}"),
        }
        tries += 1;
    }
    let mut out = Vec::new();
    let mut next = buf.as_ptr() as *const IP_ADAPTER_ADDRESSES_LH;
    // SAFETY: liste chaînée écrite par Windows dans `buf`, finie par un pointeur nul.
    while let Some(a) = unsafe { next.as_ref() } {
        next = a.Next;
        let real = matches!(a.IfType, IF_TYPE_ETHERNET_CSMACD | IF_TYPE_IEEE80211) && a.OperStatus == IfOperStatusUp;
        if real && a.PhysicalAddressLength == 6 {
            let card: Card = a.PhysicalAddress[..6].try_into()?;
            out.push((a.FirstGatewayAddress.is_null(), card));
        }
    }
    out.sort_by_key(|c| c.0);
    Ok(out.into_iter().map(|c| c.1).collect())
}

pub fn keep_awake(on: bool) {
    let flags = if on { ES_CONTINUOUS | ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED } else { ES_CONTINUOUS };
    // SAFETY: appel sans pointeur. L'état est attaché au thread appelant.
    unsafe { SetThreadExecutionState(flags) };
}

/// Pendant une session, demande à Windows de ne pas brider le programme. Fenêtre masquée ou réduite,
/// Windows 11 le relègue sinon sur les coeurs lents et ramène ses minuteries à 15,6 ms, alors que
/// l'envoi sur le réseau en compte 2.
pub fn boost(on: bool) {
    let all = PROCESS_POWER_THROTTLING_EXECUTION_SPEED | PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION;
    // SAFETY: structure complète, taille exacte ; le descripteur du processus courant est toujours valide.
    unsafe {
        let me = GetCurrentProcess();
        let ask = |mask: u32| {
            let s = PROCESS_POWER_THROTTLING_STATE { Version: 1, ControlMask: mask, StateMask: 0 };
            SetProcessInformation(me, ProcessPowerThrottling, (&raw const s).cast(), size_of_val(&s) as u32)
        };
        // Windows 10 ne connaît que le premier réglage, et refuse les deux ensemble.
        if ask(if on { all } else { 0 }).is_err() && on {
            let _ = ask(PROCESS_POWER_THROTTLING_EXECUTION_SPEED);
        }
        if on {
            timeBeginPeriod(1);
        } else {
            timeEndPeriod(1);
        }
        let _ = SetPriorityClass(me, if on { ABOVE_NORMAL_PRIORITY_CLASS } else { NORMAL_PRIORITY_CLASS });
    }
    wifi::steady(on);
}

/// Lit seulement les règles, ce que tout utilisateur a le droit de faire.
pub fn firewall_blocks(port: u16) -> Result<bool> {
    let raw = std::env::current_exe()?;
    // Les règles portent le chemin complet, pas sa forme abrégée ni un lien.
    let full = std::fs::canonicalize(&raw).unwrap_or_else(|_| raw.clone());
    let exe = [raw, full].map(|p| p.to_string_lossy().trim_start_matches(r"\\?\").to_owned());
    // SAFETY: chaque ouverture réussie de COM est suivie d'une fermeture, après la fin de la lecture.
    unsafe {
        let com = CoInitializeEx(None, COINIT_MULTITHREADED);
        let r = firewall_state();
        if com.is_ok() {
            CoUninitialize();
        }
        r.map(|(profiles, rules)| firewall::blocks(&profiles, &rules, &exe, port))
    }
}

/// Types de réseau en service et règles actives pour les connexions entrantes.
///
/// # Safety
/// COM doit être prêt sur ce thread.
unsafe fn firewall_state() -> Result<(Vec<Profile>, Vec<Rule>)> {
    // SAFETY: COM est prêt ; chaque valeur vit pendant l'appel qui l'emploie.
    unsafe {
        let fw: INetFwPolicy2 = CoCreateInstance(&NetFwPolicy2, None, CLSCTX_INPROC_SERVER)?;
        let current = fw.CurrentProfileTypes()?;
        let mut profiles = Vec::new();
        for p in [NET_FW_PROFILE2_DOMAIN, NET_FW_PROFILE2_PRIVATE, NET_FW_PROFILE2_PUBLIC] {
            if current & p.0 != 0 {
                profiles.push(Profile {
                    bit: p.0,
                    enabled: fw.get_FirewallEnabled(p)?.as_bool(),
                    block_all: fw.get_BlockAllInboundTraffic(p)?.as_bool(),
                    allow_default: fw.get_DefaultInboundAction(p)? == NET_FW_ACTION_ALLOW,
                });
            }
        }
        let list: IEnumVARIANT = fw.Rules()?._NewEnum()?.cast()?;
        let mut rules = Vec::new();
        loop {
            let (mut v, mut n) = ([VARIANT::default()], 0);
            list.Next(&mut v, &mut n).ok()?;
            if n == 0 {
                break;
            }
            // Une règle illisible fait échouer la lecture : l'ignorer donnerait une fausse alerte.
            let v = &v[0].Anonymous.Anonymous;
            let r: INetFwRule = match v.vt {
                VT_DISPATCH => (*v.Anonymous.pdispVal).as_ref().context("règle vide")?.cast()?,
                VT_UNKNOWN => (*v.Anonymous.punkVal).as_ref().context("règle vide")?.cast()?,
                t => bail!("règle de type inattendu : {}", t.0),
            };
            if r.Direction()? != NET_FW_RULE_DIR_IN || !r.Enabled()?.as_bool() {
                continue;
            }
            let package = r.cast::<INetFwRule3>().and_then(|r| r.LocalAppPackageId()).unwrap_or_default();
            rules.push(Rule {
                app: r.ApplicationName().unwrap_or_default().to_string(),
                other: firewall::is_other(&r.Name()?.to_string(), &r.ServiceName().unwrap_or_default().to_string(), &package.to_string()),
                profiles: r.Profiles()?,
                protocol: r.Protocol()?,
                ports: r.LocalPorts().unwrap_or_default().to_string(),
                allow: r.Action()? == NET_FW_ACTION_ALLOW,
            });
        }
        // Windows en a toujours : n'en voir aucune, c'est ne pas avoir su les lire.
        ensure!(!rules.is_empty(), "aucune règle lisible");
        log::debug!("pare-feu : {} règles, réseaux {profiles:?}", rules.len());
        Ok((profiles, rules))
    }
}

pub fn idle() -> Duration {
    let mut i = LASTINPUTINFO { cbSize: size_of::<LASTINPUTINFO>() as u32, dwTime: 0 };
    // SAFETY: `i` annonce sa taille et vit pendant l'appel.
    unsafe {
        if !GetLastInputInfo(&mut i).as_bool() {
            return Duration::ZERO;
        }
        // Les deux compteurs repartent de zéro tous les 49 jours.
        Duration::from_millis(windows::Win32::System::SystemInformation::GetTickCount().wrapping_sub(i.dwTime) as u64)
    }
}

pub fn attach_console() {
    // Sans effet si le programme n'a pas été lancé depuis un terminal.
    // SAFETY: appel sans pointeur.
    let _ = unsafe { AttachConsole(ATTACH_PARENT_PROCESS) };
}

pub fn find_twin(title: &str, show: bool) -> bool {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
    let Ok(me) = std::env::current_exe() else { return false };
    let title = windows::core::HSTRING::from(title);
    let mut at = None;
    // SAFETY: `title` vit pendant les appels, le processus ouvert est fermé par `OwnedHandle`. Une fenêtre qui disparaît
    // entre-temps fait seulement échouer l'appel suivant.
    unsafe {
        while let Ok(win) = FindWindowExW(None, at, None, &title) {
            at = Some(win);
            let mut pid = 0;
            GetWindowThreadProcessId(win, Some(&mut pid));
            if pid == std::process::id() {
                continue;
            }
            let Ok(p) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else { continue };
            let p = OwnedHandle::from_raw_handle(p.0);
            if agent::image(HANDLE(p.as_raw_handle())).is_ok_and(|i| agent::same_path(&i, &me)) {
                if show {
                    if IsIconic(win).as_bool() {
                        let _ = ShowWindow(win, SW_RESTORE);
                    }
                    let _ = SetForegroundWindow(win);
                }
                return true;
            }
        }
    }
    false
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

/// Nom du bureau affiché : `Default` d'ordinaire, `Winlogon` pour la connexion et les autorisations. Une erreur veut dire
/// que Windows le cache à ce programme.
fn input_desktop() -> Result<String> {
    let mut name = [0u16; 64];
    // SAFETY: bureau ouvert puis refermé ici ; la taille annoncée est celle de `name`.
    unsafe {
        let d = OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_READOBJECTS)?;
        let r = GetUserObjectInformationW(HANDLE(d.0), UOI_NAME, Some(name.as_mut_ptr().cast()), size_of_val(&name) as u32, None);
        let _ = CloseDesktop(d);
        r?;
    }
    Ok(wide(&name))
}

/// L'agent peut agir sur tous les bureaux, à condition d'y rattacher son thread chaque fois que Windows en change.
fn follow_input_desktop() {
    thread_local!(static ON: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) });
    if let Ok(now) = input_desktop() {
        ON.with_borrow_mut(|on| {
            if *on != now {
                attach_input_desktop();
                *on = now;
            }
        });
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
    /// Replis de suite : l'écran de verrouillage ou l'UAC ne coupent Desktop Duplication qu'un instant,
    /// mais certaines machines ne l'ont jamais.
    static FAILURES: AtomicU32 = AtomicU32::new(0);
    attach_input_desktop();
    if input_desktop().is_err_and(|e| e.downcast_ref::<windows::core::Error>().is_some_and(|e| e.code() == E_ACCESSDENIED)) {
        return agent::capture(d);
    }
    if std::env::var_os("VIFDESK_GDI").is_some() {
        return Ok(Box::new(gdi::GdiCapture::new(d, None)?));
    }
    match dxgi::DxgiCapture::new(d) {
        Ok(c) => {
            FAILURES.store(0, Ordering::Relaxed);
            Ok(Box::new(c))
        }
        Err(e) => {
            let n = FAILURES.fetch_add(1, Ordering::Relaxed).min(6);
            let retry = Duration::from_secs(1 << n);
            log::info!("Desktop Duplication indisponible ({e:#}), repli sur GDI, nouvel essai dans {retry:?}");
            Ok(Box::new(gdi::GdiCapture::new(d, Some(retry))?))
        }
    }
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

pub struct SendInputs {
    desk: Option<(i32, i32, i32, i32)>,
}

pub fn inject() -> Result<Box<dyn Inject>> {
    let own = SendInputs { desk: None };
    if agent::here() {
        return Ok(Box::new(own));
    }
    Ok(Box::new(agent::Hands { link: agent::Link::connect().ok(), own }))
}

fn send(i: INPUT) -> Result<()> {
    if agent::here() {
        follow_input_desktop();
    }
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

/// Clic dans une fenêtre, ou touche, simulés par [`SendInputs`]. Les déplacements, la molette et les relâchements passent, et les
/// clics dans les `bar` pixels du haut aussi.
///
/// # Safety
/// `msg` désigne le dernier message rendu par `GetMessage` sur ce thread.
pub unsafe fn from_guest(msg: *const MSG, bar: i32) -> bool {
    let press = match (*msg).message {
        WM_LBUTTONDOWN | WM_LBUTTONDBLCLK | WM_RBUTTONDOWN | WM_RBUTTONDBLCLK | WM_MBUTTONDOWN | WM_MBUTTONDBLCLK | WM_XBUTTONDOWN
        | WM_XBUTTONDBLCLK => {
            // Position dans la fenêtre, y dans les 16 bits du haut.
            let y = ((*msg).lParam.0 >> 16) as i16 as i32;
            !(0..bar).contains(&y)
        }
        WM_KEYDOWN | WM_SYSKEYDOWN => true,
        _ => false,
    };
    press && GetMessageExtraInfo().0 as usize == INJECTED_TAG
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

    fn mouse_button(&mut self, b: MouseButton, down: bool) -> Result<bool> {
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
        mouse(flags, 0, 0, data).map(|()| true)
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

    fn key(&mut self, scancode: u16, down: bool) -> Result<bool> {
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
        send(INPUT { r#type: INPUT_KEYBOARD, Anonymous: INPUT_0 { ki } }).map(|()| true)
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

/// Place des fichiers dans le presse-papiers, à déplacer plutôt qu'à copier : ils viennent d'être reçus, et une seconde
/// copie de plusieurs gigaoctets ne servirait à rien.
pub fn set_files(paths: &[std::path::PathBuf]) -> Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::System::DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard, RegisterClipboardFormatW, SetClipboardData};
    use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
    use windows::Win32::System::Ole::{CF_HDROP, DROPEFFECT_MOVE};

    /// # Safety
    /// Le presse-papiers doit être ouvert par ce thread.
    unsafe fn put(format: u32, data: &[u8]) -> Result<()> {
        let mem = GlobalAlloc(GMEM_MOVEABLE, data.len())?;
        let to = GlobalLock(mem) as *mut u8;
        anyhow::ensure!(!to.is_null(), "mémoire indisponible");
        std::ptr::copy_nonoverlapping(data.as_ptr(), to, data.len());
        let _ = GlobalUnlock(mem);
        // Le système devient propriétaire de cette mémoire.
        SetClipboardData(format, Some(HANDLE(mem.0)))?;
        Ok(())
    }

    // Structure DROPFILES : place des noms, puis, en dernier, le choix de l'UTF-16.
    let mut drop: Vec<u8> = [20u32, 0, 0, 0, 1].iter().flat_map(|v| v.to_le_bytes()).collect();
    for p in paths {
        drop.extend(p.as_os_str().encode_wide().chain([0]).flat_map(u16::to_le_bytes));
    }
    drop.extend([0, 0]);

    // Un autre programme peut tenir le presse-papiers un court instant.
    let mut tries = 0;
    // SAFETY: ouvert puis refermé ici ; les données copiées par `put` ont la taille de leur bloc.
    unsafe {
        while let Err(e) = OpenClipboard(None) {
            tries += 1;
            if tries == 30 {
                return Err(e.into());
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        let r = (|| {
            EmptyClipboard()?;
            put(CF_HDROP.0 as u32, &drop)?;
            let effect = RegisterClipboardFormatW(windows::core::w!("Preferred DropEffect"));
            put(effect, &DROPEFFECT_MOVE.0.to_le_bytes())
        })();
        let _ = CloseClipboard();
        r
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
