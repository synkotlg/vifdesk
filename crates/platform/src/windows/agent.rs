//! Tube entre l'hôte et l'agent, des deux côtés. Voir `crate::agent`.

use super::{ctx, input_desktop, SendInputs};
use crate::agent::wire::{get, put, Ask, Reply};
use crate::agent::Duty;
use crate::{Capture, Display, Inject, Input};
use anyhow::{bail, ensure, Context, Result};
use std::fs::{File, OpenOptions};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use vifdesk_core::codec::{FrameRef, Rect};
use vifdesk_core::proto::MouseButton;
use windows::core::PWSTR;
use windows::Win32::Foundation::*;
use windows::Win32::Security::Authorization::*;
use windows::Win32::Security::*;
use windows::Win32::Storage::FileSystem::*;
use windows::Win32::System::Memory::*;
use windows::Win32::System::Pipes::*;
use windows::Win32::System::Threading::*;

const PIPE: &str = r"\\.\pipe\Vifdesk-agent";
/// Lire et écrire, sans le droit de créer une autre extrémité du tube, qui permettrait de se faire passer pour l'agent.
const TALK: u32 = (FILE_GENERIC_READ.0 | FILE_GENERIC_WRITE.0) & !FILE_CREATE_PIPE_INSTANCE.0;
const MAX_LINKS: u32 = 16;

/// Ce processus est l'agent.
static SELF: OnceLock<Arc<dyn Duty>> = OnceLock::new();
static IS_AGENT: AtomicBool = AtomicBool::new(false);

/// Vrai dans l'agent, qui a le droit de suivre l'écran d'un bureau à l'autre.
pub fn here() -> bool {
    IS_AGENT.load(Ordering::Relaxed)
}

fn raw(h: &impl AsRawHandle) -> HANDLE {
    HANDLE(h.as_raw_handle())
}

// ---------------------------------------------------------------------------------------------
// Mémoire partagée

struct Map {
    view: MEMORY_MAPPED_VIEW_ADDRESS,
    size: usize,
    handle: OwnedHandle,
}

// SAFETY: la vue est une adresse du processus, sans lien avec un thread.
unsafe impl Send for Map {}

impl Map {
    fn create(size: usize) -> Result<Self> {
        // SAFETY: mémoire anonyme, sans nom qu'un autre programme pourrait ouvrir.
        let handle = unsafe {
            let h = CreateFileMappingW(INVALID_HANDLE_VALUE, None, PAGE_READWRITE, (size as u64 >> 32) as u32, size as u32, None)?;
            OwnedHandle::from_raw_handle(h.0)
        };
        Self::view(handle, size, FILE_MAP_WRITE)
    }

    fn view(handle: OwnedHandle, size: usize, how: FILE_MAP) -> Result<Self> {
        // SAFETY: `handle` est une mémoire partagée d'au moins `size` octets, sinon l'appel échoue.
        let view = unsafe { MapViewOfFile(raw(&handle), how, 0, 0, size) };
        ensure!(!view.Value.is_null(), "mémoire partagée : {}", windows::core::Error::from_thread());
        Ok(Self { view, size, handle })
    }

    fn bytes(&self) -> &[u8] {
        // SAFETY: la vue fait `size` octets et vit autant que `self`. L'agent n'y écrit qu'entre une demande et sa réponse.
        unsafe { std::slice::from_raw_parts(self.view.Value.cast(), self.size) }
    }

    fn bytes_mut(&mut self) -> &mut [u8] {
        // SAFETY: comme `bytes`, pour une vue ouverte en écriture par `create`.
        unsafe { std::slice::from_raw_parts_mut(self.view.Value.cast(), self.size) }
    }
}

impl Drop for Map {
    fn drop(&mut self) {
        // SAFETY: vue ouverte par `view`, fermée une seule fois.
        let _ = unsafe { UnmapViewOfFile(self.view) };
    }
}

// ---------------------------------------------------------------------------------------------
// Côté agent

pub fn serve(duty: Arc<dyn Duty>) -> Result<()> {
    IS_AGENT.store(true, Ordering::Relaxed);
    let _ = SELF.set(duty.clone());
    let me = std::env::current_exe()?;
    let shares = Arc::new(Mutex::new(0));
    let mut first = true;
    loop {
        let pipe = match listen(first) {
            Ok(p) => p,
            // Toutes les liaisons sont prises.
            Err(e) if !first => {
                log::warn!("tube de l'agent : {e:#}");
                std::thread::sleep(Duration::from_millis(200));
                continue;
            }
            Err(e) => return Err(e),
        };
        first = false;
        // SAFETY: tube créé par `listen`, sans opération en cours.
        match unsafe { ConnectNamedPipe(raw(&pipe), None) } {
            Err(e) if e.code() != ERROR_PIPE_CONNECTED.to_hresult() => {
                log::debug!("tube de l'agent : {e}");
                continue;
            }
            _ => {}
        }
        let (duty, shares, me) = (duty.clone(), shares.clone(), me.clone());
        std::thread::Builder::new().name("vifdesk-agent".into()).spawn(move || {
            let mut sharing = false;
            let end = attend(pipe, &me, &*duty, &shares, &mut sharing);
            log::debug!("liaison avec l'hôte finie : {end:?}");
            if sharing {
                let mut n = shares.lock().unwrap();
                *n -= 1;
                if *n == 0 {
                    duty.shared(None);
                }
            }
        })?;
    }
}

fn listen(first: bool) -> Result<File> {
    // Le système a tous les droits, la personne connectée sur place celui de parler, et personne d'autre.
    let sddl: Vec<u16> = format!("D:P(A;;GA;;;SY)(A;;{TALK:#x};;;IU)\0").encode_utf16().collect();
    let mut sd = PSECURITY_DESCRIPTOR::default();
    let name: Vec<u16> = PIPE.encode_utf16().chain([0]).collect();
    // SAFETY: chaînes terminées par zéro ; la description est libérée après l'appel qui la copie.
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(windows::core::PCWSTR(sddl.as_ptr()), SDDL_REVISION_1, &mut sd, None)?;
        let sa = SECURITY_ATTRIBUTES { nLength: size_of::<SECURITY_ATTRIBUTES>() as u32, lpSecurityDescriptor: sd.0, bInheritHandle: false.into() };
        // Refuse de démarrer si un autre programme a déjà pris ce nom.
        let open = PIPE_ACCESS_DUPLEX | if first { FILE_FLAG_FIRST_PIPE_INSTANCE } else { FILE_FLAGS_AND_ATTRIBUTES(0) };
        let mode = PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS;
        let h = CreateNamedPipeW(windows::core::PCWSTR(name.as_ptr()), open, mode, MAX_LINKS, 16 << 10, 16 << 10, 0, Some(&sa));
        let r = if h.is_invalid() { Err(windows::core::Error::from_thread()) } else { Ok(File::from_raw_handle(h.0)) };
        let _ = LocalFree(Some(HLOCAL(sd.0)));
        ctx(r, "création du tube")
    }
}

/// Chemin complet du programme d'un processus.
pub fn image(process: HANDLE) -> Result<PathBuf> {
    let mut b = [0u16; 1024];
    let mut n = b.len() as u32;
    // SAFETY: `n` annonce la place disponible dans `b`.
    unsafe { QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, PWSTR(b.as_mut_ptr()), &mut n) }?;
    Ok(String::from_utf16_lossy(&b[..n as usize]).into())
}

pub fn same_path(a: &std::path::Path, b: &std::path::Path) -> bool {
    a.to_string_lossy().trim_start_matches(r"\\?\").eq_ignore_ascii_case(b.to_string_lossy().trim_start_matches(r"\\?\"))
}

/// Capture ouverte pour un hôte.
struct Eyes {
    cap: Box<dyn Capture>,
    map: Map,
}

fn attend(mut pipe: File, me: &std::path::Path, duty: &dyn Duty, shares: &Mutex<usize>, sharing: &mut bool) -> Result<()> {
    let client = guest(&pipe, me)?;
    let mut hands: Option<Input> = None;
    let mut eyes: Option<Eyes> = None;
    loop {
        let reply = match get(&mut pipe)? {
            Ask::Share(s) => {
                if !std::mem::replace(sharing, true) {
                    *shares.lock().unwrap() += 1;
                }
                duty.shared(Some(&s));
                Reply::Done
            }
            Ask::Here => Reply::Done,
            Ask::Attention => {
                duty.attention();
                Reply::Done
            }
            Ask::Update => {
                duty.update();
                Reply::Done
            }
            Ask::Release => {
                if let Some(h) = &mut hands {
                    h.release_all();
                }
                Reply::Done
            }
            Ask::Open { x, y, width, height } => {
                eyes = None;
                match open(x, y, width, height, raw(&client)) {
                    Ok((e, map)) => {
                        let method = e.cap.method().to_owned();
                        eyes = Some(e);
                        Reply::Opened { map, method }
                    }
                    Err(e) => Reply::Failed(format!("{e:#}")),
                }
            }
            Ask::Next { wait_ms, changed } => match &mut eyes {
                None => Reply::Failed("aucune capture ouverte".into()),
                Some(e) => look(e, wait_ms, changed).map_or_else(|e| Reply::Failed(format!("{e:#}")), Reply::Frame),
            },
            gesture => {
                if hands.is_none() {
                    hands = Some(Input::new()?);
                }
                let h = hands.as_mut().context("entrées indisponibles")?;
                let r = match gesture {
                    Ask::Move { x, y } => h.mouse_move(x, y),
                    Ask::Button { button, down } => h.mouse_button(button, down),
                    Ask::Wheel { dx, dy } => h.wheel(dx, dy),
                    Ask::Key { scancode, down } => h.key(scancode, down),
                    _ => Ok(()),
                };
                if let Err(e) = r {
                    log::debug!("geste refusé : {e:#}");
                }
                continue;
            }
        };
        put(&mut pipe, &reply)?;
    }
}

/// N'accepte que le programme installé, lancé dans la même session. Rend son processus.
fn guest(pipe: &File, me: &std::path::Path) -> Result<OwnedHandle> {
    let (mut pid, mut theirs, mut ours) = (0, 0, 0);
    // SAFETY: les pointeurs visent des variables locales ; le processus ouvert est confié à `OwnedHandle`.
    let process = unsafe {
        GetNamedPipeClientProcessId(raw(pipe), &mut pid)?;
        GetNamedPipeClientSessionId(raw(pipe), &mut theirs)?;
        windows::Win32::System::RemoteDesktop::ProcessIdToSessionId(GetCurrentProcessId(), &mut ours)?;
        ensure!(theirs == ours, "autre session Windows");
        OwnedHandle::from_raw_handle(OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_DUP_HANDLE, false, pid)?.0)
    };
    let image = image(raw(&process))?;
    ensure!(same_path(&image, me), "programme refusé : {}", image.display());
    Ok(process)
}

fn open(x: i32, y: i32, width: u32, height: u32, client: HANDLE) -> Result<(Eyes, u64)> {
    // L'hôte désigne un écran, il n'en invente pas : sa taille fixe celle de la mémoire.
    let d = super::displays()?.into_iter().find(|d| (d.x, d.y, d.width, d.height) == (x, y, width, height));
    let d = d.context("écran inconnu de l'agent")?;
    let cap = super::capture(&d)?;
    let map = Map::create(d.width as usize * d.height as usize * 4)?;
    let mut out = HANDLE::default();
    // SAFETY: la copie appartient à l'hôte, qui ne pourra que lire.
    unsafe { DuplicateHandle(GetCurrentProcess(), raw(&map.handle), client, &mut out, FILE_MAP_READ.0, false, DUPLICATE_HANDLE_OPTIONS(0)) }?;
    Ok((Eyes { cap, map }, out.0 as u64))
}

fn look(e: &mut Eyes, wait_ms: u16, changed: bool) -> Result<Option<Vec<[u32; 4]>>> {
    e.cap.changed(changed);
    let (cap, to) = (&mut e.cap, e.map.bytes_mut());
    let mut zones = None;
    cap.next(Duration::from_millis(wait_ms.min(1000) as u64), &mut |f: &FrameRef| {
        let row = f.width * 4;
        if row * f.height != to.len() {
            return;
        }
        for r in f.dirty {
            for y in r.y..(r.y + r.h).min(f.height) {
                let (a, b) = (r.x.min(f.width) * 4, (r.x + r.w).min(f.width) * 4);
                to[y * row + a..y * row + b].copy_from_slice(&f.data[y * f.stride + a..y * f.stride + b]);
            }
        }
        zones = Some(f.dirty.iter().map(|r| [r.x as u32, r.y as u32, r.w as u32, r.h as u32]).collect());
    })?;
    Ok(zones)
}

// ---------------------------------------------------------------------------------------------
// Côté hôte

pub struct Link(File);

impl Link {
    pub fn connect() -> Result<Self> {
        ensure!(!here(), "l'agent n'a pas besoin de lui-même");
        let mut tries = 0;
        let pipe = loop {
            // Le système ne doit pas pouvoir agir en notre nom, ni un imposteur.
            match OpenOptions::new().access_mode(TALK).security_qos_flags(SECURITY_IDENTIFICATION.0).open(PIPE) {
                Ok(p) => break p,
                Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY.0 as i32) && tries < 25 => {
                    tries += 1;
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(e) => return Err(e).context("agent absent"),
            }
        };
        ensure!(by_system(&pipe)?, "ce tube n'est pas celui du service Vifdesk");
        Ok(Self(pipe))
    }

    fn tell(&mut self, a: &Ask) -> Result<()> {
        put(&mut self.0, a)
    }

    fn ask(&mut self, a: &Ask) -> Result<Reply> {
        self.tell(a)?;
        match get(&mut self.0)? {
            Reply::Failed(why) => bail!(why),
            r => Ok(r),
        }
    }
}

/// Le tube appartient au système : un programme ordinaire ne peut pas s'en attribuer un ainsi.
fn by_system(pipe: &File) -> Result<bool> {
    let (mut owner, mut sd) = (PSID::default(), PSECURITY_DESCRIPTOR::default());
    // SAFETY: `owner` pointe dans `sd`, libéré après la comparaison.
    unsafe {
        GetSecurityInfo(raw(pipe), SE_KERNEL_OBJECT, OWNER_SECURITY_INFORMATION, Some(&mut owner), None, None, None, Some(&mut sd)).ok()?;
        let ok = IsWellKnownSid(owner, WinLocalSystemSid).as_bool() || IsWellKnownSid(owner, WinBuiltinAdministratorsSid).as_bool();
        let _ = LocalFree(Some(HLOCAL(sd.0)));
        Ok(ok)
    }
}

/// Liaison qui dit que ce programme partage le poste, et les réglages à redire si l'agent a été relancé.
static SHARE: Mutex<(Option<Link>, Vec<u8>)> = Mutex::new((None, Vec::new()));

fn shared(a: &Ask) -> Result<()> {
    let mut s = SHARE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(l) = &mut s.0 {
        match l.ask(a) {
            Ok(_) => return Ok(()),
            Err(e) => log::info!("agent perdu : {e:#}"),
        }
    }
    s.0 = None;
    let mut l = Link::connect()?;
    l.ask(&Ask::Share(s.1.clone()))?;
    if !matches!(a, Ask::Share(_)) {
        l.ask(a)?;
    }
    s.0 = Some(l);
    Ok(())
}

pub fn share(settings: &[u8]) -> Result<()> {
    SHARE.lock().unwrap_or_else(|e| e.into_inner()).1 = settings.to_vec();
    shared(&Ask::Share(settings.to_vec()))
}

pub fn present() -> bool {
    here() || shared(&Ask::Here).is_ok()
}

pub fn attention() -> Result<()> {
    match SELF.get() {
        Some(d) => {
            d.attention();
            Ok(())
        }
        None => shared(&Ask::Attention).context("Ctrl+Alt+Suppr"),
    }
}

pub fn update() -> Result<()> {
    shared(&Ask::Update).context("mise à jour")
}

/// Souris et clavier de l'agent, acceptés même par les fenêtres d'administrateur. Sans lui, les nôtres.
pub struct Hands {
    pub link: Option<Link>,
    pub own: SendInputs,
}

impl Hands {
    fn tell(&mut self, a: Ask) -> bool {
        let Some(l) = &mut self.link else { return false };
        let r = match a {
            Ask::Release => l.ask(&a).map(drop),
            _ => l.tell(&a),
        };
        if let Err(e) = r {
            log::info!("agent perdu : {e:#}");
            self.link = None;
        }
        self.link.is_some()
    }
}

impl Inject for Hands {
    fn mouse_move(&mut self, x: i32, y: i32) -> Result<()> {
        if self.tell(Ask::Move { x, y }) { Ok(()) } else { self.own.mouse_move(x, y) }
    }
    fn mouse_button(&mut self, button: MouseButton, down: bool) -> Result<bool> {
        if self.tell(Ask::Button { button, down }) { Ok(true) } else { self.own.mouse_button(button, down) }
    }
    fn wheel(&mut self, dx: i16, dy: i16) -> Result<()> {
        if self.tell(Ask::Wheel { dx, dy }) { Ok(()) } else { self.own.wheel(dx, dy) }
    }
    fn key(&mut self, scancode: u16, down: bool) -> Result<bool> {
        if self.tell(Ask::Key { scancode, down }) { Ok(true) } else { self.own.key(scancode, down) }
    }
    fn auto_repeats(&self) -> bool {
        false
    }
    fn settle(&mut self) {
        self.tell(Ask::Release);
    }
}

/// Écran protégé, vu par l'agent. Se ferme dès que Windows rend l'écran ordinaire.
struct Borrowed {
    link: Link,
    map: Map,
    size: (usize, usize),
    method: &'static str,
    changed: bool,
}

pub fn capture(d: &Display) -> Result<Box<dyn Capture>> {
    let link = Link::connect().inspect_err(|e| log::debug!("agent : {e:#}"));
    let mut link = link.ok().context(
        "Windows y affiche un écran protégé (connexion ou autorisation). Pour le voir d'ici, activer « Accès complet » dans les réglages de ce poste",
    )?;
    let size = d.width as usize * d.height as usize * 4;
    match link.ask(&Ask::Open { x: d.x, y: d.y, width: d.width, height: d.height })? {
        Reply::Opened { map, method } => {
            // SAFETY: l'agent vient de créer cette copie pour nous seuls.
            let handle = unsafe { OwnedHandle::from_raw_handle(map as usize as _) };
            let map = Map::view(handle, size, FILE_MAP_READ)?;
            let method = if method.starts_with("GDI") { "GDI, par l'agent" } else { "Desktop Duplication, par l'agent" };
            Ok(Box::new(Borrowed { link, map, size: (d.width as usize, d.height as usize), method, changed: false }))
        }
        r => bail!("réponse inattendue de l'agent : {r:?}"),
    }
}

impl Capture for Borrowed {
    fn next(&mut self, timeout: Duration, f: &mut dyn FnMut(&FrameRef)) -> Result<bool> {
        ensure!(input_desktop().is_err(), "retour à l'écran ordinaire");
        let ask = Ask::Next { wait_ms: timeout.as_millis().min(1000) as u16, changed: self.changed };
        let Reply::Frame(zones) = self.link.ask(&ask)? else { bail!("réponse inattendue de l'agent") };
        let Some(zones) = zones else { return Ok(false) };
        let (width, height) = self.size;
        let dirty: Vec<Rect> = zones.iter().map(|z| Rect::new(z[0] as usize, z[1] as usize, z[2] as usize, z[3] as usize)).collect();
        f(&FrameRef { data: self.map.bytes(), stride: width * 4, width, height, dirty: &dirty });
        Ok(true)
    }

    fn changed(&mut self, yes: bool) {
        self.changed = yes;
    }

    fn method(&self) -> &'static str {
        self.method
    }
}

/// Texte terminé par zéro, pour les fonctions de Windows.
pub fn zero(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}
