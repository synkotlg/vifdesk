//! Installation ordinaire : pour la personne qui a ouvert cette session, sans droits d'administrateur. Celle de l'accès complet est
//! dans `service.rs`, et s'annonce à Windows par la même fiche.

use super::agent::{same_path, zero};
use super::service::{copy_beside, folder, put_aside, shortcut, Spare};
use anyhow::{Context, Result};
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::process::Command;
use windows::core::PCWSTR;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::Registry::*;
use windows::Win32::System::Threading::WaitForInputIdle;
use windows::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow;
use windows::Win32::UI::Shell::{FOLDERID_Desktop, FOLDERID_LocalAppData, FOLDERID_Programs};

/// Fiche lue par « Applications installées », dans les réglages de Windows.
const CARD: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\Vifdesk";
const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
/// Ce que la personne a coupé dans le Gestionnaire des tâches.
const HELD: &str = r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run";
const NAME: &str = "Vifdesk";

fn home() -> Result<PathBuf> {
    Ok(folder(&FOLDERID_LocalAppData)?.join("Programs").join(NAME))
}

pub fn program() -> Result<PathBuf> {
    Ok(home()?.join("vifdesk.exe"))
}

/// Numéro de la version installée ainsi, s'il y en a une.
pub fn installed() -> Option<String> {
    program().ok()?.exists().then(|| read(HKEY_CURRENT_USER, CARD, "DisplayVersion"))?
}

/// Copie ce programme dans le dossier de la personne, avec son raccourci et sa fiche. `version` : celle de ce programme. Les Vifdesk
/// déjà ouverts depuis ce dossier sont fermés.
pub fn install(version: &str) -> Result<PathBuf> {
    let (dir, exe) = (home()?, program()?);
    std::fs::create_dir_all(&dir).with_context(|| format!("création de {}", dir.display()))?;
    let me = std::env::current_exe()?;
    if !same_path(&me, &exe) {
        let fresh = copy_beside(&me, &dir)?;
        put_aside(&exe, Spare::One(std::process::id()))?;
        std::fs::rename(&fresh, &exe).with_context(|| format!("copie dans {}", dir.display()))?;
    }
    shortcut(&exe, &menu()?).context("menu Démarrer")?;
    register(HKEY_CURRENT_USER, &exe, version)?;
    Ok(exe)
}

/// Retire ce que [`install`] a posé. Ce programme peut être celui qu'on retire.
pub fn remove() -> Result<()> {
    let (dir, exe) = (home()?, program()?);
    let _ = std::fs::remove_file(menu()?);
    unregister(HKEY_CURRENT_USER);
    if !dir.exists() {
        return Ok(());
    }
    put_aside(&exe, Spare::One(std::process::id()))?;
    for f in std::fs::read_dir(&dir)?.flatten().filter(|f| f.path().extension().is_some_and(|e| e == "ancien")) {
        // Un programme qui tourne ne se supprime pas, mais se déplace : Windows vide un jour son dossier temporaire.
        if std::fs::remove_file(f.path()).is_err() {
            let _ = std::fs::rename(f.path(), std::env::temp_dir().join(f.file_name()));
        }
    }
    let _ = std::fs::remove_dir(&dir);
    Ok(())
}

/// Lance `program` pour qu'il prenne la suite de celui-ci, et attend que sa fenêtre soit là : si la nôtre se fermait avant, Windows
/// passerait à un autre programme, et la nouvelle s'ouvrirait derrière.
pub fn launch(program: &Path, arguments: &[&str]) -> Result<()> {
    let child = Command::new(program).args(arguments).spawn().with_context(|| format!("lancement de {}", program.display()))?;
    // SAFETY: `child` garde le processus ouvert pendant les appels.
    unsafe {
        let _ = AllowSetForegroundWindow(child.id());
        WaitForInputIdle(HANDLE(child.as_raw_handle()), 8000);
    }
    Ok(())
}

fn menu() -> Result<PathBuf> {
    Ok(folder(&FOLDERID_Programs)?.join("Vifdesk.lnk"))
}

fn icon() -> Result<PathBuf> {
    Ok(folder(&FOLDERID_Desktop)?.join("Vifdesk.lnk"))
}

/// Il y a une icône sur le bureau.
pub fn on_desktop() -> bool {
    icon().is_ok_and(|p| p.exists())
}

/// Pose sur le bureau une icône qui ouvre `program`, ou la retire.
pub fn set_desktop(program: Option<&Path>) -> Result<()> {
    let icon = icon()?;
    match program {
        Some(p) => shortcut(p, &icon).context("icône sur le bureau"),
        None if icon.exists() => std::fs::remove_file(&icon).context("icône sur le bureau"),
        None => Ok(()),
    }
}

/// Vifdesk s'ouvre en même temps que la session.
pub fn at_startup() -> bool {
    read(HKEY_CURRENT_USER, RUN, NAME).is_some()
}

/// Commande lancée à l'ouverture de la session, ou aucune.
pub fn set_startup(line: Option<&str>) -> Result<()> {
    let r = match line {
        Some(l) => {
            erase(HKEY_CURRENT_USER, HELD, NAME);
            write(HKEY_CURRENT_USER, RUN, NAME, l)
        }
        None => {
            erase(HKEY_CURRENT_USER, RUN, NAME);
            Ok(())
        }
    };
    r.context("ouverture au démarrage de Windows")
}

/// Inscrit le programme parmi les applications installées, avec de quoi le retirer.
pub fn register(root: HKEY, exe: &Path, version: &str) -> Result<()> {
    let program = exe.display();
    let dir = exe.parent().unwrap_or(exe).display().to_string();
    for (name, value) in [
        ("DisplayName", NAME.to_owned()),
        ("DisplayVersion", version.split(' ').next().unwrap_or(version).to_owned()),
        ("Publisher", NAME.to_owned()),
        ("DisplayIcon", program.to_string()),
        ("InstallLocation", dir),
        ("UninstallString", format!("\"{program}\" desinstaller")),
        ("QuietUninstallString", format!("\"{program}\" desinstaller oui")),
        ("URLInfoAbout", "https://github.com/synkotlg/vifdesk".to_owned()),
    ] {
        write(root, CARD, name, &value).context("liste des applications installées")?;
    }
    let size = std::fs::metadata(exe).map_or(0, |m| (m.len() >> 10) as u32);
    for (name, value) in [("NoModify", 1), ("NoRepair", 1), ("EstimatedSize", size)] {
        write_number(root, CARD, name, value)?;
    }
    Ok(())
}

pub fn unregister(root: HKEY) {
    let key = zero(CARD);
    // SAFETY: chaîne terminée par zéro. Absente, la fiche n'a pas à être retirée.
    let _ = unsafe { RegDeleteTreeW(root, PCWSTR(key.as_ptr())) };
}

// ---------------------------------------------------------------------------------------------
// Registre

fn read(root: HKEY, key: &str, name: &str) -> Option<String> {
    let (key, name) = (zero(key), zero(name));
    let mut b = [0u16; 1024];
    let mut size = size_of_val(&b) as u32;
    // SAFETY: `size` annonce la place disponible dans `b`, en octets ; Windows garantit le zéro final.
    unsafe { RegGetValueW(root, PCWSTR(key.as_ptr()), PCWSTR(name.as_ptr()), RRF_RT_REG_SZ, None, Some(b.as_mut_ptr().cast()), Some(&mut size)) }.ok().ok()?;
    let n = b.iter().position(|&c| c == 0)?;
    Some(String::from_utf16_lossy(&b[..n]))
}

fn write(root: HKEY, key: &str, name: &str, value: &str) -> Result<()> {
    let (key, name, value) = (zero(key), zero(name), zero(value));
    let size = size_of_val(&value[..]) as u32;
    // SAFETY: chaînes terminées par zéro, vivantes pendant l'appel ; `size` compte les octets de `value`.
    Ok(unsafe { RegSetKeyValueW(root, PCWSTR(key.as_ptr()), PCWSTR(name.as_ptr()), REG_SZ.0, Some(value.as_ptr().cast()), size) }.ok()?)
}

fn write_number(root: HKEY, key: &str, name: &str, value: u32) -> Result<()> {
    let (key, name) = (zero(key), zero(name));
    // SAFETY: comme ci-dessus, pour un nombre de 4 octets.
    Ok(unsafe { RegSetKeyValueW(root, PCWSTR(key.as_ptr()), PCWSTR(name.as_ptr()), REG_DWORD.0, Some((&raw const value).cast()), 4) }.ok()?)
}

fn erase(root: HKEY, key: &str, name: &str) {
    let (key, name) = (zero(key), zero(name));
    // SAFETY: chaînes terminées par zéro. Absente, la valeur n'a pas à être retirée.
    let _ = unsafe { RegDeleteKeyValueW(root, PCWSTR(key.as_ptr()), PCWSTR(name.as_ptr())) };
}
