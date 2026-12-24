//! Dossier des fichiers reçus, choix de fichiers et ouverture d'un dossier.

use anyhow::Result;
use std::path::{Path, PathBuf};

/// Dossier « Téléchargements » de la personne. `VIFDESK_RECUS` le remplace, pour les essais.
pub fn downloads() -> Result<PathBuf> {
    match std::env::var_os("VIFDESK_RECUS") {
        Some(d) => Ok(d.into()),
        None => sys::downloads(),
    }
}

/// Demande des fichiers à la personne. Attend sa réponse : à appeler hors du thread de la fenêtre. Liste vide si elle
/// renonce.
pub fn pick() -> Result<Vec<PathBuf>> {
    sys::pick()
}

/// Montre un fichier reçu dans son dossier.
pub fn reveal(path: &Path) {
    match sys::reveal(path).spawn() {
        // Attendu à part, pour ne pas laisser de zombie sous Linux.
        Ok(mut child) => drop(std::thread::spawn(move || child.wait())),
        Err(e) => log::warn!("ouverture du dossier : {e}"),
    }
}

/// Place libre sur le disque de ce dossier, si le système la donne.
pub fn free_space(dir: &Path) -> Option<u64> {
    sys::free_space(dir)
}

#[cfg(windows)]
mod sys {
    use anyhow::Result;
    use std::os::windows::process::CommandExt;
    use std::path::{Path, PathBuf};
    use windows::core::{HSTRING, PWSTR};
    use windows::Win32::Foundation::ERROR_CANCELLED;
    use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED,
    };
    use windows::Win32::UI::Shell::{
        FOLDERID_Downloads, FileOpenDialog, IFileOpenDialog, SHGetKnownFolderPath, FOS_ALLOWMULTISELECT, FOS_FILEMUSTEXIST,
        FOS_FORCEFILESYSTEM, KF_FLAG_DEFAULT, SIGDN_FILESYSPATH,
    };

    /// Texte rendu par le système, qu'il faut libérer.
    fn take(s: PWSTR) -> Result<PathBuf> {
        // SAFETY: chaîne terminée par un zéro, allouée par le système pour l'appelant.
        unsafe {
            let text = s.to_string();
            CoTaskMemFree(Some(s.0 as *const _));
            Ok(text?.into())
        }
    }

    pub fn downloads() -> Result<PathBuf> {
        // SAFETY: l'identifiant est une constante du système.
        take(unsafe { SHGetKnownFolderPath(&FOLDERID_Downloads, KF_FLAG_DEFAULT, None)? })
    }

    pub fn pick() -> Result<Vec<PathBuf>> {
        // SAFETY: COM est initialisé sur ce thread pendant toute la durée des appels.
        unsafe {
            CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
            let r = ask();
            CoUninitialize();
            r
        }
    }

    /// # Safety
    /// COM doit être initialisé sur ce thread.
    unsafe fn ask() -> Result<Vec<PathBuf>> {
        let d: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
        d.SetOptions(d.GetOptions()? | FOS_ALLOWMULTISELECT | FOS_FORCEFILESYSTEM | FOS_FILEMUSTEXIST)?;
        d.SetTitle(&HSTRING::from("Envoyer des fichiers au poste distant"))?;
        match d.Show(None) {
            Err(e) if e.code() == ERROR_CANCELLED.to_hresult() => return Ok(Vec::new()),
            r => r?,
        }
        let items = d.GetResults()?;
        (0..items.GetCount()?).map(|i| take(items.GetItemAt(i)?.GetDisplayName(SIGDN_FILESYSPATH)?)).collect()
    }

    pub fn reveal(path: &Path) -> std::process::Command {
        let mut c = std::process::Command::new("explorer.exe");
        // L'explorateur lit sa ligne de commande à sa façon : les guillemets n'entourent que le chemin.
        c.raw_arg(format!("/select,\"{}\"", path.display()));
        c
    }

    pub fn free_space(dir: &Path) -> Option<u64> {
        let mut free = 0;
        // SAFETY: `free` vit pendant l'appel.
        unsafe { GetDiskFreeSpaceExW(&HSTRING::from(dir), Some(&mut free), None, None) }.ok()?;
        Some(free)
    }
}

#[cfg(target_os = "linux")]
mod sys {
    use anyhow::{bail, Context, Result};
    use std::os::unix::ffi::OsStrExt;
    use std::path::{Path, PathBuf};
    use std::process::Command;

    pub fn downloads() -> Result<PathBuf> {
        let home = PathBuf::from(std::env::var_os("HOME").context("dossier personnel introuvable")?);
        let told = Command::new("xdg-user-dir").arg("DOWNLOAD").output().ok();
        let told = told.map(|o| PathBuf::from(String::from_utf8_lossy(&o.stdout).trim_end()));
        // Sans dossier défini, cette commande rend le dossier personnel.
        Ok(told.filter(|p| p.is_absolute() && *p != home).unwrap_or_else(|| home.join("Downloads")))
    }

    pub fn pick() -> Result<Vec<PathBuf>> {
        let title = "Envoyer des fichiers au poste distant";
        let mut zenity = Command::new("zenity");
        zenity.args(["--file-selection", "--multiple", "--separator=\n", "--title", title]);
        let mut kdialog = Command::new("kdialog");
        kdialog.args(["--multiple", "--separate-output", "--title", title, "--getopenfilename", "."]);
        for c in [&mut zenity, &mut kdialog] {
            if let Ok(o) = c.output() {
                return Ok(String::from_utf8_lossy(&o.stdout).lines().filter(|l| !l.is_empty()).map(PathBuf::from).collect());
            }
        }
        bail!("glissez les fichiers dans cette fenêtre, ou installez zenity pour les choisir dans une liste")
    }

    pub fn reveal(path: &Path) -> Command {
        let mut c = Command::new("xdg-open");
        c.arg(path.parent().unwrap_or(path));
        c
    }

    pub fn free_space(dir: &Path) -> Option<u64> {
        let dir = std::ffi::CString::new(dir.as_os_str().as_bytes()).ok()?;
        // SAFETY: chaîne terminée par un zéro, structure remplie par l'appel avant d'être lue.
        unsafe {
            let mut s: libc::statvfs = std::mem::zeroed();
            (libc::statvfs(dir.as_ptr(), &mut s) == 0).then_some(s.f_bavail as u64 * s.f_frsize as u64)
        }
    }
}
