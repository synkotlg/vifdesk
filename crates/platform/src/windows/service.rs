//! Service de l'accès complet : installation, puis surveillance de la session affichée pour y tenir un agent.
//! Voir `crate::agent`.

use super::agent::{image, same_path, zero};
use super::setup;
use anyhow::{bail, ensure, Context, Result};
use std::ffi::c_void;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use windows::core::{s, w, Interface, BOOL, PCWSTR, PWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Security::Authorization::{ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1};
use windows::Win32::Security::*;
use windows::Win32::Storage::FileSystem::{CreateDirectoryW, MoveFileExW, MOVEFILE_DELAY_UNTIL_REBOOT};
use windows::Win32::System::Com::*;
use windows::Win32::System::JobObjects::*;
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32};
use windows::Win32::System::Registry::*;
use windows::Win32::System::RemoteDesktop::*;
use windows::Win32::System::Services::*;
use windows::Win32::System::Threading::*;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;

const NAME: PCWSTR = w!("Vifdesk");
/// Nom de la règle de pare-feu.
const RULE: &str = "Vifdesk (accès complet)";
/// Un agent qui s'arrête sans cesse ne doit pas occuper le processeur.
const RETRY: Duration = Duration::from_secs(3);

pub(super) fn folder(id: &windows::core::GUID) -> Result<PathBuf> {
    // SAFETY: la chaîne rendue est copiée puis libérée.
    unsafe {
        let p = SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None)?;
        let s = p.to_string();
        CoTaskMemFree(Some(p.0.cast()));
        Ok(s?.into())
    }
}

/// Dossier du programme installé, où seul un administrateur peut écrire.
fn home() -> Result<PathBuf> {
    Ok(folder(&FOLDERID_ProgramFiles)?.join("Vifdesk"))
}

pub fn program() -> Result<PathBuf> {
    Ok(home()?.join("vifdesk.exe"))
}

/// Réglages de l'agent, que seuls le système et les administrateurs lisent : ils contiennent l'identité du poste.
pub fn settings_dir() -> Result<PathBuf> {
    Ok(home()?.join("poste"))
}

/// Version installée, si l'accès complet est activé.
pub fn installed() -> Option<String> {
    let _service = Scm::open(SC_MANAGER_CONNECT).ok()?.service(SERVICE_QUERY_STATUS).ok()?;
    std::fs::read_to_string(home().ok()?.join("version.txt")).ok()
}

// ---------------------------------------------------------------------------------------------
// Gestionnaire de services

struct Scm(SC_HANDLE);

impl Drop for Scm {
    fn drop(&mut self) {
        // SAFETY: ouvert par le gestionnaire de services, fermé une seule fois.
        let _ = unsafe { CloseServiceHandle(self.0) };
    }
}

impl Scm {
    fn open(access: u32) -> Result<Self> {
        // SAFETY: appel sans pointeur.
        Ok(Self(unsafe { OpenSCManagerW(None, None, access) }.context("gestionnaire de services")?))
    }

    fn service(&self, access: u32) -> Result<Self> {
        // SAFETY: `self` est un gestionnaire ouvert.
        Ok(Self(unsafe { OpenServiceW(self.0, NAME, access) }?))
    }

    fn state(&self) -> Result<SERVICE_STATUS_CURRENT_STATE> {
        let mut s = SERVICE_STATUS::default();
        // SAFETY: `self` est un service ouvert.
        unsafe { QueryServiceStatus(self.0, &mut s) }?;
        Ok(s.dwCurrentState)
    }

    /// Commande que Windows lance pour ce service.
    fn line(&self) -> Result<Vec<u16>> {
        // En mots de 8 octets : la structure rendue contient des pointeurs.
        const WORDS: usize = 1024;
        let mut buf = [0u64; WORDS];
        let config = buf.as_mut_ptr().cast::<QUERY_SERVICE_CONFIGW>();
        let mut needed = 0;
        // SAFETY: `self` est un service ouvert. La chaîne rendue pointe dans `buf`, et est copiée avant qu'il disparaisse.
        unsafe {
            QueryServiceConfigW(self.0, Some(config), (WORDS * 8) as u32, &mut needed)?;
            let mut line = (*config).lpBinaryPathName.as_wide().to_vec();
            line.push(0);
            Ok(line)
        }
    }

    /// Remet une commande rendue par [`Scm::line`], et ne touche pas au reste.
    fn set_line(&self, line: &[u16]) -> Result<()> {
        ensure!(line.last() == Some(&0));
        let same = SERVICE_NO_CHANGE;
        let line = PCWSTR(line.as_ptr());
        // SAFETY: service ouvert avec tous les droits, chaîne terminée par zéro.
        Ok(unsafe { ChangeServiceConfigW(self.0, ENUM_SERVICE_TYPE(same), SERVICE_START_TYPE(same), SERVICE_ERROR(same), line, None, None, None, None, None, None) }?)
    }

    fn wait(&self, wanted: SERVICE_STATUS_CURRENT_STATE) -> Result<()> {
        let end = Instant::now() + Duration::from_secs(20);
        while self.state()? != wanted {
            ensure!(Instant::now() < end, "le service ne répond pas");
            std::thread::sleep(Duration::from_millis(100));
        }
        Ok(())
    }

    fn stop(&self) -> Result<()> {
        if self.state()? != SERVICE_STOPPED {
            let mut s = SERVICE_STATUS::default();
            // SAFETY: `self` est un service ouvert. Il peut s'être arrêté entre-temps : seule compte l'attente.
            let _ = unsafe { ControlService(self.0, SERVICE_CONTROL_STOP, &mut s) };
        }
        self.wait(SERVICE_STOPPED)
    }
}

// ---------------------------------------------------------------------------------------------
// Installation

/// Relance ce programme avec les droits d'administrateur, que Windows fait confirmer, et attend la fin.
pub fn elevate(arguments: &str) -> Result<()> {
    let exe = zero(&std::env::current_exe()?.to_string_lossy());
    let arguments = zero(arguments);
    let mut i = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        // Ce programme tourne déjà : ne pas redemander s'il faut ouvrir un fichier venu d'Internet. La demande d'accord reste.
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC | SEE_MASK_NOZONECHECKS,
        lpVerb: w!("runas"),
        lpFile: PCWSTR(exe.as_ptr()),
        lpParameters: PCWSTR(arguments.as_ptr()),
        nShow: SW_HIDE.0,
        ..Default::default()
    };
    // SAFETY: chaînes vivantes pendant l'appel ; le processus rendu nous appartient.
    unsafe {
        let started = ShellExecuteExW(&mut i);
        if started.as_ref().is_err_and(|e| e.code() == ERROR_CANCELLED.to_hresult()) {
            bail!("Windows n'a pas donné son accord.");
        }
        started?;
        let p = OwnedHandle::from_raw_handle(i.hProcess.0);
        let p = HANDLE(p.as_raw_handle());
        WaitForSingleObject(p, INFINITE);
        let mut code = 1;
        GetExitCodeProcess(p, &mut code)?;
        // La raison a été montrée par le programme lancé.
        ensure!(code == 0, "l'opération n'a pas abouti.");
    }
    Ok(())
}

/// Vifdesk ouverts à ne pas fermer quand le programme installé change.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Spare {
    Nobody,
    /// Celui qui l'a demandé : il se fermera de lui-même.
    One(u32),
    /// Mise à jour : chacun se relancera de lui-même, quand personne ne s'en sert.
    Everyone,
}

const FRESH: &str = "vifdesk.nouveau";

/// Copie `me` dans `dir`, sous un nom d'attente. À faire avant de toucher au reste : un disque plein laisse alors tout en place.
pub(super) fn copy_beside(me: &Path, dir: &Path) -> Result<PathBuf> {
    let fresh = dir.join(FRESH);
    std::fs::copy(me, &fresh).with_context(|| format!("copie dans {}", dir.display()))?;
    // La marque « venu d'Internet » suit la copie : Windows demanderait une confirmation à chaque ouverture.
    let _ = std::fs::remove_file(format!("{}:Zone.Identifier", fresh.display()));
    Ok(fresh)
}

/// Copie le programme à l'abri, crée le service et le démarre. Demande les droits d'administrateur. Pour une mise à jour
/// ([`Spare::Everyone`]), la version d'avant revient si celle-ci ne démarre pas.
pub fn install(version: &str, spare: Spare) -> Result<()> {
    let scm = Scm::open(SC_MANAGER_CONNECT | SC_MANAGER_CREATE_SERVICE).context("droits d'administrateur nécessaires")?;
    let (dir, exe) = (home()?, program()?);
    std::fs::create_dir_all(&dir)?;
    let me = std::env::current_exe()?;
    let moves = !same_path(&me, &exe);
    let fresh = if moves { copy_beside(&me, &dir)? } else { dir.join(FRESH) };
    let old = scm.service(SERVICE_ALL_ACCESS).ok();
    let before = std::fs::read_to_string(dir.join("version.txt")).ok();
    let line = old.as_ref().and_then(|s| s.line().ok());
    let mut aside = None;
    let done = (|| {
        if let Some(s) = &old {
            s.stop()?;
        }
        if moves {
            aside = put_aside(&exe, spare)?;
            std::fs::rename(&fresh, &exe).with_context(|| format!("copie dans {}", dir.display()))?;
        }
        private_dir(&settings_dir()?)?;
        std::fs::write(dir.join("version.txt"), version)?;
        set_up(&scm, &exe)
    })();
    let _ = std::fs::remove_file(&fresh);
    if let (Err(e), Spare::Everyone, Some(s)) = (&done, spare, &old) {
        log::error!("mise à jour annulée : {e:#}");
        let _ = s.stop();
        if let Some(a) = &aside {
            // Celui qui vient d'échouer peut encore être tenu par Windows : écarté plutôt que supprimé.
            let _ = std::fs::rename(&exe, &fresh);
            std::fs::rename(a, &exe).context("retour à la version d'avant")?;
            let _ = std::fs::remove_file(&fresh);
        }
        if let Some(v) = before {
            let _ = std::fs::write(dir.join("version.txt"), v);
        }
        // La nouvelle version a pu en vouloir une autre, que l'ancien programme ne comprendrait pas.
        if let Some(l) = line {
            s.set_line(&l).context("retour à la version d'avant")?;
        }
        // SAFETY: service ouvert.
        unsafe { StartServiceW(s.0, None) }.context("retour à la version d'avant")?;
    }
    done?;
    if let Err(e) = setup::register(HKEY_LOCAL_MACHINE, &exe, version) {
        log::warn!("{e:#}");
    }
    Ok(())
}

/// Crée ou règle le service pour ce programme, puis le démarre.
fn set_up(scm: &Scm, exe: &Path) -> Result<()> {
    let line = zero(&format!("\"{}\" service run", exe.display()));
    let line = PCWSTR(line.as_ptr());
    let label = w!("Vifdesk, accès complet");
    let service = match scm.service(SERVICE_ALL_ACCESS) {
        Ok(s) => {
            let (kind, start) = (SERVICE_WIN32_OWN_PROCESS, SERVICE_AUTO_START);
            // SAFETY: service ouvert avec tous les droits, chaînes vivantes pendant l'appel.
            unsafe { ChangeServiceConfigW(s.0, kind, start, SERVICE_ERROR_NORMAL, line, None, None, None, None, None, label) }?;
            s
        }
        // SAFETY: comme ci-dessus.
        Err(_) => Scm(unsafe {
            CreateServiceW(scm.0, NAME, label, SERVICE_ALL_ACCESS, SERVICE_WIN32_OWN_PROCESS, SERVICE_AUTO_START, SERVICE_ERROR_NORMAL, line, None, None, None, None, None)
        }
        .context("création du service")?),
    };
    let mut about = zero("Permet à Vifdesk de montrer l'écran de connexion et les demandes d'autorisation, et d'y agir.");
    let about = SERVICE_DESCRIPTIONW { lpDescription: PWSTR(about.as_mut_ptr()) };
    let mut again = [SC_ACTION { Type: SC_ACTION_RESTART, Delay: 2000 }];
    let failure = SERVICE_FAILURE_ACTIONSW { dwResetPeriod: 86400, cActions: 1, lpsaActions: again.as_mut_ptr(), ..Default::default() };
    // SAFETY: structures vivantes pendant les appels.
    unsafe {
        ChangeServiceConfig2W(service.0, SERVICE_CONFIG_DESCRIPTION, Some((&raw const about).cast()))?;
        ChangeServiceConfig2W(service.0, SERVICE_CONFIG_FAILURE_ACTIONS, Some((&raw const failure).cast()))?;
    }
    // Personne ne pourra répondre à la question du pare-feu devant un écran de connexion.
    forget_rule();
    let program = format!("program={}", exe.display());
    let name = format!("name={RULE}");
    let rule = ["advfirewall", "firewall", "add", "rule", &name, "dir=in", "action=allow", "protocol=udp", "profile=any", &program];
    if let Err(e) = tool("netsh.exe", &rule) {
        log::warn!("pare-feu : {e:#}");
    }
    if let Err(e) = menu().and_then(|m| shortcut(exe, &m)) {
        log::warn!("menu Démarrer : {e:#}");
    }
    // SAFETY: service ouvert.
    unsafe { StartServiceW(service.0, None) }.context("démarrage du service")?;
    service.wait(SERVICE_RUNNING)
}

/// Retire tout ce que [`install`] a posé.
pub fn remove(spare: Spare) -> Result<()> {
    let scm = Scm::open(SC_MANAGER_CONNECT | SC_MANAGER_CREATE_SERVICE).context("droits d'administrateur nécessaires")?;
    if let Ok(s) = scm.service(SERVICE_ALL_ACCESS) {
        s.stop()?;
        // SAFETY: service ouvert avec tous les droits.
        unsafe { DeleteService(s.0) }?;
    }
    forget_rule();
    let _ = std::fs::remove_file(menu()?);
    setup::unregister(HKEY_LOCAL_MACHINE);
    let dir = home()?;
    put_aside(&program()?, spare)?;
    let _ = std::fs::remove_file(dir.join("version.txt"));
    if settings_dir()?.exists() {
        std::fs::remove_dir_all(settings_dir()?)?;
    }
    if std::fs::remove_dir(&dir).is_err() {
        at_reboot(&dir);
    }
    Ok(())
}

/// Libère la place du programme installé : ferme ceux qui tournent, sauf `spare`, et supprime l'ancien fichier, ou le met de côté
/// et dit où.
pub(super) fn put_aside(exe: &Path, spare: Spare) -> Result<Option<PathBuf>> {
    let Some(dir) = exe.parent() else { return Ok(None) };
    for f in std::fs::read_dir(dir)?.flatten() {
        if f.path().extension().is_some_and(|e| e == "ancien") {
            let _ = std::fs::remove_file(f.path());
        }
    }
    if !exe.exists() {
        return Ok(None);
    }
    let open = if spare == Spare::Everyone { Vec::new() } else { running(exe)? };
    for pid in open {
        if spare == Spare::One(pid) || pid == std::process::id() {
            continue;
        }
        // SAFETY: processus de ce programme, trouvé à l'instant.
        unsafe {
            if let Ok(p) = OpenProcess(PROCESS_TERMINATE | PROCESS_SYNCHRONIZE, false, pid) {
                let p = OwnedHandle::from_raw_handle(p.0);
                let _ = TerminateProcess(HANDLE(p.as_raw_handle()), 0);
                WaitForSingleObject(HANDLE(p.as_raw_handle()), 5000);
            }
        }
    }
    if spare != Spare::Everyone && std::fs::remove_file(exe).is_ok() {
        return Ok(None);
    }
    // Windows ne supprime pas un programme qui tourne, mais accepte de le renommer.
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let aside = dir.join(format!("vifdesk-{stamp}.ancien"));
    std::fs::rename(exe, &aside).context("l'ancien programme est encore utilisé")?;
    at_reboot(&aside);
    Ok(Some(aside))
}

fn at_reboot(p: &Path) {
    let p = zero(&p.to_string_lossy());
    // SAFETY: chaîne terminée par zéro.
    if let Err(e) = unsafe { MoveFileExW(PCWSTR(p.as_ptr()), None, MOVEFILE_DELAY_UNTIL_REBOOT) } {
        log::warn!("suppression au prochain démarrage : {e}");
    }
}

/// Processus de ce programme, dans toutes les sessions.
fn running(exe: &Path) -> Result<Vec<u32>> {
    let (mut list, mut n) = (std::ptr::null_mut(), 0);
    let mut found = Vec::new();
    // SAFETY: la liste rendue compte `n` entrées et est libérée ensuite.
    unsafe {
        WTSEnumerateProcessesW(None, 0, 1, &mut list, &mut n)?;
        for p in std::slice::from_raw_parts(list, n as usize) {
            let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, p.ProcessId) else { continue };
            let h = OwnedHandle::from_raw_handle(h.0);
            if image(HANDLE(h.as_raw_handle())).is_ok_and(|i| same_path(&i, exe)) {
                found.push(p.ProcessId);
            }
        }
        WTSFreeMemory(list.cast());
    }
    Ok(found)
}

fn private_dir(dir: &Path) -> Result<()> {
    if dir.exists() {
        return Ok(());
    }
    let path = zero(&dir.to_string_lossy());
    let mut sd = PSECURITY_DESCRIPTOR::default();
    // SAFETY: chaînes terminées par zéro ; la description est libérée après l'appel qui la copie.
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(w!("D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)"), SDDL_REVISION_1, &mut sd, None)?;
        let sa = SECURITY_ATTRIBUTES { nLength: size_of::<SECURITY_ATTRIBUTES>() as u32, lpSecurityDescriptor: sd.0, bInheritHandle: false.into() };
        let r = CreateDirectoryW(PCWSTR(path.as_ptr()), Some(&sa));
        let _ = LocalFree(Some(HLOCAL(sd.0)));
        r.with_context(|| format!("création de {}", dir.display()))
    }
}

/// Outil de Windows, par son chemin complet : jamais un programme du même nom posé à côté.
fn tool(name: &str, arguments: &[&str]) -> Result<()> {
    use std::os::windows::process::CommandExt;
    let out = Command::new(folder(&FOLDERID_System)?.join(name)).args(arguments).creation_flags(CREATE_NO_WINDOW.0).output()?;
    ensure!(out.status.success(), "{name} : {}", String::from_utf8_lossy(&out.stdout).trim());
    Ok(())
}

fn forget_rule() {
    // Absente, l'outil se plaint : c'est sans importance.
    let _ = tool("netsh.exe", &["advfirewall", "firewall", "delete", "rule", &format!("name={RULE}")]);
}

fn menu() -> Result<PathBuf> {
    Ok(folder(&FOLDERID_CommonPrograms)?.join("Vifdesk.lnk"))
}

/// Pose le raccourci `link`, qui ouvre `exe`.
pub(super) fn shortcut(exe: &Path, link: &Path) -> Result<()> {
    let (exe, link) = (zero(&exe.to_string_lossy()), zero(&link.to_string_lossy()));
    // SAFETY: COM est ouvert pour ce thread, les chaînes vivent pendant les appels.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let l: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
        l.SetPath(PCWSTR(exe.as_ptr()))?;
        l.cast::<IPersistFile>()?.Save(PCWSTR(link.as_ptr()), true)?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Service

/// Événements du service : arrêt et changement de session.
static EVENTS: OnceLock<[isize; 2]> = OnceLock::new();
static UPDATE: OnceLock<fn()> = OnceLock::new();

/// Point d'entrée du service, lancé par Windows. `update` cherche et installe une nouvelle version, sur un thread à part.
pub fn run(update: fn()) -> Result<()> {
    let _ = UPDATE.set(update);
    let mut name = zero("Vifdesk");
    let table = [
        SERVICE_TABLE_ENTRYW { lpServiceName: PWSTR(name.as_mut_ptr()), lpServiceProc: Some(service_main) },
        SERVICE_TABLE_ENTRYW::default(),
    ];
    // SAFETY: table terminée par une entrée vide, vivante pendant tout l'appel.
    unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) }.context("commande réservée au gestionnaire de services de Windows")
}

unsafe extern "system" fn control(code: u32, _: u32, _: *mut c_void, _: *mut c_void) -> u32 {
    let Some([stop, change]) = EVENTS.get() else { return NO_ERROR.0 };
    let event = match code {
        SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => stop,
        SERVICE_CONTROL_SESSIONCHANGE => change,
        SERVICE_CONTROL_INTERROGATE => return NO_ERROR.0,
        _ => return ERROR_CALL_NOT_IMPLEMENTED.0,
    };
    let _ = SetEvent(HANDLE(*event as _));
    NO_ERROR.0
}

unsafe extern "system" fn service_main(_: u32, _: *mut PWSTR) {
    let Ok(status) = RegisterServiceCtrlHandlerExW(NAME, Some(control), None) else { return };
    let say = |state, code: u32| {
        let s = SERVICE_STATUS {
            dwServiceType: SERVICE_WIN32_OWN_PROCESS,
            dwCurrentState: state,
            dwControlsAccepted: SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN | SERVICE_ACCEPT_SESSIONCHANGE,
            dwWin32ExitCode: code,
            ..Default::default()
        };
        // SAFETY: structure complète, vivante pendant l'appel.
        let _ = unsafe { SetServiceStatus(status, &s) };
    };
    match watch(|| say(SERVICE_RUNNING, 0)) {
        Ok(()) => say(SERVICE_STOPPED, 0),
        Err(e) => {
            log::error!("service arrêté : {e:#}");
            say(SERVICE_STOPPED, ERROR_SERVICE_SPECIFIC_ERROR.0);
        }
    }
}

/// S'arrête quand cette valeur est abandonnée, ou si le service disparaît.
struct Agent {
    process: OwnedHandle,
    /// Un groupe par agent : Windows n'y accepte que des processus de la même session.
    _job: OwnedHandle,
    session: u32,
    since: Instant,
}

/// Tient un agent dans la session affichée, jusqu'à l'arrêt du service.
fn watch(ready: impl FnOnce()) -> Result<()> {
    // Transmis à l'agent par héritage, donc sans nom qu'un autre programme pourrait prendre.
    let sa = SECURITY_ATTRIBUTES { nLength: size_of::<SECURITY_ATTRIBUTES>() as u32, bInheritHandle: true.into(), ..Default::default() };
    // SAFETY: événements gardés jusqu'à la fin du processus.
    let (stop, change, keys, update) = unsafe {
        let told = || CreateEventW(Some(&sa), false, false, None);
        (CreateEventW(Some(&sa), true, false, None)?, CreateEventW(None, false, false, None)?, told()?, told()?)
    };
    let _ = EVENTS.set([stop.0 as isize, change.0 as isize]);
    let mut updating: Option<std::thread::JoinHandle<()>> = None;
    ready();
    let mut agent: Option<Agent> = None;
    let mut last: Option<Instant> = None;
    loop {
        // SAFETY: appel sans pointeur.
        let shown = unsafe { WTSGetActiveConsoleSessionId() };
        if let Some(a) = agent.take_if(|a| a.session != shown) {
            // L'agent s'en aperçoit aussi et s'arrête proprement ; au-delà de deux secondes, on l'arrête.
            log::info!("session affichée : {shown}, fin de l'agent de la session {}", a.session);
            finish(&a, 2000);
        }
        let mut wait = INFINITE;
        if agent.is_none() && shown != u32::MAX {
            let pause = last.map_or(Duration::ZERO, |t| RETRY.saturating_sub(t.elapsed()));
            if pause.is_zero() {
                last = Some(Instant::now());
                match launch(shown, [stop, keys, update]) {
                    Ok(a) => {
                        log::info!("agent lancé dans la session {shown}");
                        agent = Some(a);
                    }
                    Err(e) => {
                        log::warn!("agent non lancé dans la session {shown} : {e:#}");
                        wait = RETRY.as_millis() as u32;
                    }
                }
            } else {
                wait = pause.as_millis() as u32 + 1;
            }
        }
        let mut on = vec![stop, change, keys, update];
        on.extend(agent.as_ref().map(|a| HANDLE(a.process.as_raw_handle())));
        // SAFETY: objets ouverts pendant toute l'attente.
        match unsafe { WaitForMultipleObjects(&on, false, wait) }.0 {
            0 => {
                if let Some(a) = &agent {
                    finish(a, 3000);
                }
                return Ok(());
            }
            2 => {
                if let Err(e) = attention() {
                    log::warn!("Ctrl+Alt+Suppr : {e:#}");
                }
            }
            3 if updating.as_ref().is_none_or(|t| t.is_finished()) => updating = UPDATE.get().map(|f| std::thread::spawn(*f)),
            4 => {
                if let Some(a) = agent.take() {
                    log::warn!("l'agent s'est arrêté après {:?}", a.since.elapsed());
                }
            }
            _ => {}
        }
    }
}

fn finish(a: &Agent, wait_ms: u32) {
    let p = HANDLE(a.process.as_raw_handle());
    // SAFETY: processus que ce service a lancé, encore ouvert.
    unsafe {
        if WaitForSingleObject(p, wait_ms) != WAIT_OBJECT_0 {
            let _ = TerminateProcess(p, 1);
        }
    }
}

/// Lance l'agent sous l'identité de ce service, dans la session affichée.
/// `events` : ceux qu'attend [`Leash::new`].
fn launch(session: u32, events: [HANDLE; 3]) -> Result<Agent> {
    let exe = std::env::current_exe()?;
    let [stop, keys, update] = events.map(|e| e.0 as usize);
    let mut line = zero(&format!("\"{}\" service agent {stop} {keys} {update}", exe.display()));
    let mut desktop = zero(r"winsta0\default");
    // SAFETY: jetons, groupe et processus sont fermés par `OwnedHandle`, les chaînes vivent pendant l'appel qui les lit.
    unsafe {
        let job = OwnedHandle::from_raw_handle(CreateJobObjectW(None, None)?.0);
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        SetInformationJobObject(HANDLE(job.as_raw_handle()), JobObjectExtendedLimitInformation, (&raw const limits).cast(), size_of_val(&limits) as u32)?;
        let mut own = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_DUPLICATE | TOKEN_QUERY, &mut own)?;
        let own = OwnedHandle::from_raw_handle(own.0);
        let mut token = HANDLE::default();
        DuplicateTokenEx(HANDLE(own.as_raw_handle()), TOKEN_ALL_ACCESS, None, SecurityIdentification, TokenPrimary, &mut token)?;
        let token = OwnedHandle::from_raw_handle(token.0);
        let token = HANDLE(token.as_raw_handle());
        SetTokenInformation(token, TokenSessionId, (&raw const session).cast(), 4)?;
        let si = STARTUPINFOW { cb: size_of::<STARTUPINFOW>() as u32, lpDesktop: PWSTR(desktop.as_mut_ptr()), ..Default::default() };
        let mut pi = PROCESS_INFORMATION::default();
        CreateProcessAsUserW(Some(token), None, Some(PWSTR(line.as_mut_ptr())), None, None, true, CREATE_SUSPENDED, None, None, &si, &mut pi)?;
        let (process, thread) = (OwnedHandle::from_raw_handle(pi.hProcess.0), OwnedHandle::from_raw_handle(pi.hThread.0));
        if let Err(e) = AssignProcessToJobObject(HANDLE(job.as_raw_handle()), HANDLE(process.as_raw_handle())) {
            // Sinon, il resterait suspendu pour toujours.
            let _ = TerminateProcess(HANDLE(process.as_raw_handle()), 1);
            return Err(e).context("groupe de l'agent");
        }
        ResumeThread(HANDLE(thread.as_raw_handle()));
        Ok(Agent { process, _job: job, session, since: Instant::now() })
    }
}

/// Windows ne laisse un service simuler Ctrl+Alt+Suppr que si un réglage du poste l'y autorise : il l'est le temps de le
/// faire, puis retrouve sa valeur.
fn attention() -> Result<()> {
    const KEY: PCWSTR = w!(r"SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System");
    const VALUE: PCWSTR = w!("SoftwareSASGeneration");
    let set = |v: u32| {
        // SAFETY: valeur de 4 octets, vivante pendant l'appel.
        unsafe { RegSetKeyValueW(HKEY_LOCAL_MACHINE, KEY, VALUE, REG_DWORD.0, Some((&raw const v).cast()), 4) }.ok()
    };
    let (mut before, mut size) = (0u32, 4u32);
    // SAFETY: `before` a la taille annoncée ; la bibliothèque du système reste chargée.
    unsafe {
        let known = RegGetValueW(HKEY_LOCAL_MACHINE, KEY, VALUE, RRF_RT_REG_DWORD, None, Some((&raw mut before).cast()), Some(&mut size)).is_ok();
        let allowed = known && before & 1 == 1;
        if !allowed {
            set(before | 1)?;
        }
        let lib = LoadLibraryExW(w!("sas.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32)?;
        let send = GetProcAddress(lib, s!("SendSAS")).context("sas.dll")?;
        let send: extern "system" fn(BOOL) = std::mem::transmute(send);
        send(false.into());
        if !allowed {
            // La demande est traitée par un autre processus, qui lit ce réglage à son tour.
            std::thread::sleep(Duration::from_millis(300));
            if known {
                set(before)?;
            } else {
                RegDeleteKeyValueW(HKEY_LOCAL_MACHINE, KEY, VALUE).ok()?;
            }
        }
    }
    Ok(())
}

/// Voir `crate::agent::displaced`. Appelé chaque seconde : le service n'est cherché que si notre session n'est pas affichée.
pub fn displaced() -> bool {
    // SAFETY: appel sans pointeur.
    let shown = unsafe { WTSGetActiveConsoleSessionId() };
    // Pendant un changement de session, aucune n'est affichée : attendre de savoir laquelle vient.
    shown != u32::MAX && own_session().is_ok_and(|own| own != shown) && !super::agent::here() && installed().is_some()
}

fn own_session() -> Result<u32> {
    let mut session = 0;
    // SAFETY: `session` est une variable locale.
    unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut session) }?;
    Ok(session)
}

// ---------------------------------------------------------------------------------------------
// Agent

/// Ce que le service a transmis à l'agent.
pub struct Leash {
    stop: isize,
    keys: isize,
    update: isize,
    session: u32,
}

impl Leash {
    /// Arguments donnés par le service.
    pub fn new(stop: &str, keys: &str, update: &str) -> Result<Self> {
        let event = |s: &str| s.parse::<usize>().map(|h| h as isize);
        Ok(Self { stop: event(stop)?, keys: event(keys)?, update: event(update)?, session: own_session()? })
    }

    /// Attend au plus `wait`. Faux quand l'agent doit s'arrêter : fin du service, ou session qui n'est plus affichée.
    pub fn holds(&self, wait: Duration) -> bool {
        // SAFETY: événement hérité du service, ouvert pendant toute la vie de l'agent.
        unsafe { WaitForSingleObject(HANDLE(self.stop as _), wait.as_millis() as u32) == WAIT_TIMEOUT && WTSGetActiveConsoleSessionId() == self.session }
    }

    pub fn attention(&self) {
        // SAFETY: comme ci-dessus.
        let _ = unsafe { SetEvent(HANDLE(self.keys as _)) };
    }

    /// Fait chercher et installer une nouvelle version.
    pub fn update(&self) {
        // SAFETY: comme ci-dessus.
        let _ = unsafe { SetEvent(HANDLE(self.update as _)) };
    }

    /// Quelqu'un a ouvert une session Windows sur l'écran affiché.
    pub fn occupied(&self) -> bool {
        let (mut p, mut n) = (PWSTR::null(), 0);
        // SAFETY: la chaîne rendue est lue puis libérée.
        unsafe {
            if WTSQuerySessionInformationW(None, self.session, WTSUserName, &mut p, &mut n).is_err() {
                return false;
            }
            let some = !p.is_null() && *p.0 != 0;
            WTSFreeMemory(p.0.cast());
            some
        }
    }
}
