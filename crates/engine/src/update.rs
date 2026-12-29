//! Mises à jour : annonce signée de la dernière version, téléchargement, puis remplacement du programme.
//!
//! Rien de ce qui vient du réseau n'est cru : l'annonce porte une signature que seule la publication sait faire, et le
//! programme doit avoir l'empreinte annoncée. Une version ancienne, même signée, est refusée.

use anyhow::{bail, ensure, Context, Result};
use ring::signature::{UnparsedPublicKey, ED25519};
use sha2::{Digest, Sha256};
use std::fmt;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::str::FromStr;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use vifdesk_platform as platform;

/// Publications du dépôt.
const BASE: &str = "https://github.com/synkotlg/vifdesk/releases";
const KEYS: &str = include_str!("../assets/cles-publiques.txt");
/// Première ligne du texte signé : une signature faite pour autre chose ne vaut rien ici.
const HEAD: &str = "vifdesk windows-x64 1";
const MAX_NOTICE: u64 = 4 << 10;
const MAX_PROGRAM: u64 = 128 << 20;
/// Durée laissée au nouveau programme pour dire sa version : un antivirus l'examine d'abord.
const PATIENCE: Duration = Duration::from_secs(60);

/// Numéro de version.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Number([u32; 3]);

impl Number {
    /// Celle de ce programme.
    pub fn ours() -> Self {
        env!("CARGO_PKG_VERSION").parse().unwrap_or(Self([0; 3]))
    }
}

impl FromStr for Number {
    type Err = anyhow::Error;

    /// `0.17.0`, suivi ou non d'une espace et d'autre chose.
    fn from_str(s: &str) -> Result<Self> {
        let mut n = [0; 3];
        let parts: Vec<&str> = s.split_whitespace().next().unwrap_or("").split('.').collect();
        ensure!(parts.len() == 3, "numéro de version illisible");
        for (n, p) in n.iter_mut().zip(parts) {
            ensure!(p.len() <= 6 && p.bytes().all(|b| b.is_ascii_digit()), "numéro de version illisible");
            *n = p.parse()?;
        }
        Ok(Self(n))
    }
}

impl fmt::Display for Number {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let [a, b, c] = self.0;
        write!(f, "{a}.{b}")?;
        if c > 0 { write!(f, ".{c}") } else { Ok(()) }
    }
}

/// Version publiée.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Release {
    pub version: Number,
    size: u64,
    sha256: [u8; 32],
}

impl Release {
    /// Lit une annonce : une signature en hexadécimal, puis le texte signé.
    fn read(notice: &str, keys: &[Vec<u8>]) -> Result<Self> {
        let (signature, text) = notice.split_once('\n').context("annonce illisible")?;
        let signature = hex::decode(signature.trim_end()).context("annonce illisible")?;
        let known = keys.iter().any(|k| UnparsedPublicKey::new(&ED25519, k).verify(text.as_bytes(), &signature).is_ok());
        ensure!(known, "l'annonce de la nouvelle version n'est pas signée par Vifdesk");
        let mut lines = text.lines();
        ensure!(lines.next() == Some(HEAD), "annonce d'un autre format");
        let mut field = |name: &str| {
            let line = lines.next().and_then(|l| l.strip_prefix(name)).and_then(|l| l.strip_prefix(' '));
            line.with_context(|| format!("annonce sans {name}"))
        };
        let version = field("version")?.parse()?;
        let size = field("taille")?.parse()?;
        ensure!((1..=MAX_PROGRAM).contains(&size), "taille annoncée invraisemblable");
        let mut sha256 = [0; 32];
        hex::decode_to_slice(field("sha256")?, &mut sha256).context("empreinte illisible")?;
        Ok(Self { version, size, sha256 })
    }

    fn fits(&self, program: &[u8]) -> bool {
        program.len() as u64 == self.size && Sha256::digest(program)[..] == self.sha256
    }
}

/// Reçoit les octets d'une page, au plus `max`.
type Fetch = fn(url: &str, max: u64, sink: &mut dyn FnMut(&[u8]) -> Result<()>) -> Result<()>;

/// Où chercher les nouvelles versions, et quelles clés croire.
#[derive(Clone)]
pub struct Source {
    base: String,
    keys: Vec<Vec<u8>>,
    fetch: Fetch,
}

impl Source {
    /// `None` si ce programme ne sait pas se mettre à jour : autre système, ou compilé sans clé. `VIFDESK_MAJ`, réservée aux
    /// essais, donne une autre adresse et une autre clé, séparées par une espace.
    pub fn known() -> Option<Self> {
        if !cfg!(windows) {
            return None;
        }
        let test = std::env::var("VIFDESK_MAJ").ok();
        let (base, keys) = match test.as_deref().and_then(|t| t.split_once(' ')) {
            Some((base, key)) => (base, key),
            None => (BASE, KEYS),
        };
        let keys: Vec<_> = keys.lines().filter(|l| !l.starts_with('#')).filter_map(|l| hex::decode(l.trim()).ok()).filter(|k| k.len() == 32).collect();
        (!keys.is_empty()).then(|| Self { base: base.into(), keys, fetch: platform::fetch })
    }

    /// Version plus récente que `ours`, s'il y en a une.
    pub fn newer(&self, ours: Number) -> Result<Option<Release>> {
        let mut notice = Vec::new();
        (self.fetch)(&format!("{}/latest/download/version.txt", self.base), MAX_NOTICE, &mut |b| {
            notice.extend_from_slice(b);
            Ok(())
        })?;
        let r = Release::read(std::str::from_utf8(&notice).context("annonce illisible")?, &self.keys)?;
        Ok(Some(r).filter(|r| r.version > ours))
    }

    /// Télécharge cette version dans `dir`, vidé d'abord. Le programme rendu a la bonne empreinte, et démarre sur ce poste.
    pub fn bring(&self, r: &Release, dir: &Path) -> Result<PathBuf> {
        let _ = std::fs::remove_dir_all(dir);
        std::fs::create_dir_all(dir).with_context(|| format!("création de {}", dir.display()))?;
        let path = dir.join(format!("vifdesk-{}.exe", r.version));
        let done = self.download(r, &path).and_then(|()| starts(&path, r.version));
        if done.is_err() {
            let _ = std::fs::remove_dir_all(dir);
        }
        done.map(|()| path)
    }

    fn download(&self, r: &Release, path: &Path) -> Result<()> {
        let mut body = Vec::with_capacity(r.size as usize);
        (self.fetch)(&format!("{}/download/v{}/vifdesk.exe", self.base, r.version), r.size, &mut |b| {
            body.extend_from_slice(b);
            Ok(())
        })?;
        ensure!(r.fits(&body), "le programme téléchargé n'est pas celui qui a été annoncé");
        std::fs::write(path, body).with_context(|| format!("écriture de {}", path.display()))
    }
}

/// Lance le nouveau programme à l'écart et lui demande sa version : mieux vaut savoir avant de l'installer qu'il démarre ici.
fn starts(program: &Path, version: Number) -> Result<()> {
    #[cfg(unix)]
    std::fs::set_permissions(program, std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
    let end = Instant::now() + PATIENCE;
    let mut c = Command::new(program);
    c.arg("version").stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
    platform::no_window(&mut c);
    let mut child = loop {
        match c.spawn() {
            Ok(c) => break c,
            // Un antivirus garde parfois un fichier neuf quelques instants.
            Err(_) if Instant::now() + PATIENCE * 3 / 4 < end => std::thread::sleep(Duration::from_millis(200)),
            Err(e) => return Err(e).context("la nouvelle version ne démarre pas sur ce PC"),
        }
    };
    let status = loop {
        match child.try_wait()? {
            Some(s) => break s,
            None if Instant::now() > end => {
                let _ = child.kill();
                let _ = child.wait();
                bail!("la nouvelle version ne répond pas sur ce PC");
            }
            None => std::thread::sleep(Duration::from_millis(30)),
        }
    };
    let mut said = String::new();
    if let Some(out) = child.stdout.take() {
        out.take(200).read_to_string(&mut said)?;
    }
    ensure!(status.success() && said.parse::<Number>().is_ok_and(|v| v == version), "la nouvelle version ne démarre pas sur ce PC ({status})");
    Ok(())
}

/// Nom d'une copie du programme : `suffix` s'ajoute à son nom.
fn beside(program: &Path, suffix: &str) -> PathBuf {
    let mut name = program.file_stem().unwrap_or_default().to_owned();
    name.push(suffix);
    program.with_file_name(name)
}

/// Vrai si le programme pourrait être remplacé là où il est.
pub fn replaceable(program: &Path) -> bool {
    let probe = beside(program, ".nouveau");
    let ok = std::fs::write(&probe, b"").is_ok();
    let _ = std::fs::remove_file(probe);
    ok
}

/// Met `new` à la place de `program`, qui peut être en train de tourner : Windows refuse de le supprimer, pas de le renommer.
/// À la même place, il garde sa règle de pare-feu et ses raccourcis. En cas d'échec, rien n'a changé.
pub fn replace(new: &Path, r: &Release, program: &Path) -> Result<()> {
    // Vérifié de nouveau : du temps a passé depuis le téléchargement.
    let body = std::fs::read(new).with_context(|| format!("lecture de {}", new.display()))?;
    ensure!(r.fits(&body), "le programme téléchargé a été modifié");
    let stamp = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis());
    let (fresh, aside) = (beside(program, ".nouveau"), beside(program, &format!("-{stamp}.ancien")));
    let put = || -> Result<()> {
        std::fs::write(&fresh, &body)?;
        #[cfg(unix)]
        std::fs::set_permissions(&fresh, std::os::unix::fs::PermissionsExt::from_mode(0o755))?;
        std::fs::rename(program, &aside)?;
        std::fs::rename(&fresh, program).inspect_err(|_| {
            if let Err(e) = std::fs::rename(&aside, program) {
                log::error!("{} est resté sous le nom {} : {e}", program.display(), aside.display());
            }
        })?;
        Ok(())
    };
    let done = put().with_context(|| format!("remplacement de {}", program.display()));
    let _ = std::fs::remove_file(&fresh);
    done
}

/// Retire ce que [`replace`] a mis de côté. Une copie qui tourne encore attendra la fois suivante.
pub fn tidy(program: &Path) {
    let (Some(dir), Some(stem)) = (program.parent(), program.file_stem().and_then(|s| s.to_str())) else { return };
    for f in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = f.file_name();
        let stamp = name.to_str().and_then(|n| n.strip_prefix(stem)?.strip_prefix('-')?.strip_suffix(".ancien"));
        if stamp.is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())) {
            let _ = std::fs::remove_file(f.path());
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use ring::signature::{Ed25519KeyPair, KeyPair};
    use std::collections::HashMap;
    use std::sync::Mutex;

    /// Faux serveur : pages par adresse.
    static PAGES: Mutex<Option<HashMap<String, Vec<u8>>>> = Mutex::new(None);

    fn page(url: &str, max: u64, sink: &mut dyn FnMut(&[u8]) -> Result<()>) -> Result<()> {
        let b = PAGES.lock().unwrap().as_ref().and_then(|p| p.get(url).cloned()).context("page absente")?;
        ensure!(b.len() as u64 <= max, "réponse trop longue");
        b.chunks(7).try_for_each(sink)
    }

    fn put(url: String, body: impl Into<Vec<u8>>) {
        PAGES.lock().unwrap().get_or_insert_default().insert(url, body.into());
    }

    fn keys(seed: u8) -> Ed25519KeyPair {
        Ed25519KeyPair::from_seed_unchecked(&[seed; 32]).unwrap()
    }

    fn text(version: &str, program: &[u8]) -> String {
        format!("{HEAD}\nversion {version}\ntaille {}\nsha256 {}\n", program.len(), hex::encode(Sha256::digest(program)))
    }

    fn notice(k: &Ed25519KeyPair, text: &str) -> String {
        format!("{}\n{text}", hex::encode(k.sign(text.as_bytes())))
    }

    #[test]
    fn numeros() {
        let n = |s: &str| s.parse::<Number>().unwrap();
        assert!(n("0.17.0") > n("0.9.9") && n("1.0.0") > n("0.17.3") && n("0.17.1") > n("0.17.0 (abcdef0)"));
        assert_eq!((n("0.17.0").to_string(), n("0.17.2").to_string()), ("0.17".into(), "0.17.2".into()));
        assert!(Number::ours() > n("0.0.0"));
        for bad in ["", "0.17", "0.17.0.1", "0.-1.0", "0.+1.0", "a.b.c", "0.9999999999.0", "0..1"] {
            assert!(bad.parse::<Number>().is_err(), "{bad}");
        }
    }

    #[test]
    fn seule_une_annonce_signee_est_crue() {
        let (k, other) = (keys(1), keys(2));
        let trusted = vec![k.public_key().as_ref().to_vec()];
        let read = |n: &str| Release::read(n, &trusted);
        let good = text("0.99.0", b"programme");
        assert_eq!(read(&notice(&k, &good)).unwrap().version.to_string(), "0.99");
        assert!(read(&notice(&other, &good)).unwrap_err().to_string().contains("signée"));
        assert!(read(&notice(&k, &good).replace("0.99.0", "1.99.0")).unwrap_err().to_string().contains("signée"));
        assert!(Release::read(&notice(&k, &good), &[]).is_err(), "aucune clé : rien n'est cru");
        // Bien signées, mais mal formées.
        for bad in [
            good.replace(HEAD, "autre chose 1"),
            good.replace("version 0.99.0", "version 0.99"),
            good.replace("taille 9", "taille 0"),
            good.replace("taille 9", "taille 99999999999"),
            good.replace("sha256 ", "sha256 00"),
            good.replace("sha256", "sha1"),
            String::new(),
        ] {
            assert!(read(&notice(&k, &bad)).is_err(), "{bad}");
        }
        for bad in ["", "\n", "zz\nabc", "00\nabc", &hex::encode([0; 64])] {
            assert!(read(bad).is_err());
        }
    }

    #[test]
    fn du_telechargement_au_remplacement() {
        let tmp = std::env::temp_dir().join(format!("vifdesk-maj-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let k = keys(3);
        let s = Source { base: "essai:".into(), keys: vec![k.public_key().as_ref().to_vec()], fetch: page };
        let ours: Number = "0.17.0".parse().unwrap();
        assert!(s.newer(ours).is_err(), "aucune annonce");
        let say = |version: &str, program: &[u8]| put("essai:/latest/download/version.txt".into(), notice(&k, &text(version, program)));
        let program = b"#!/bin/sh\n[ \"$1\" = version ] && echo '0.18.0 (essai)'\n";
        for old in ["0.16.9", "0.17.0"] {
            say(old, program);
            assert_eq!(s.newer(ours).unwrap(), None, "ni plus ancienne, ni la même");
        }
        say("0.18.0", program);
        let r = s.newer(ours).unwrap().unwrap();
        let (maj, exe) = (tmp.join("maj"), tmp.join("vifdesk.exe"));
        let url = "essai:/download/v0.18/vifdesk.exe";
        assert!(s.bring(&r, &maj).is_err(), "programme absent");
        put(url.into(), &program[..program.len() - 1]);
        assert!(s.bring(&r, &maj).is_err(), "tronqué");
        put(url.into(), [&program[..], b"#"].concat());
        assert!(s.bring(&r, &maj).is_err(), "trop long");
        put(url.into(), String::from_utf8_lossy(program).replace("essai", "piège").into_bytes());
        assert!(s.bring(&r, &maj).is_err(), "modifié");
        assert!(!maj.exists(), "rien ne reste d'un programme refusé");
        put(url.into(), &program[..]);
        let new = s.bring(&r, &maj).unwrap();

        // Un programme qui ne démarre pas, ou d'une autre version que celle annoncée.
        for (version, bad) in [("0.19.0", &b"#!/bin/sh\nexit 3\n"[..]), ("0.20.0", program)] {
            say(version, bad);
            let r = s.newer(ours).unwrap().unwrap();
            put(format!("essai:/download/v{}/vifdesk.exe", r.version), bad);
            assert!(s.bring(&r, &tmp.join("autre")).unwrap_err().to_string().contains("ne démarre pas"));
        }

        std::fs::write(&exe, "ancien").unwrap();
        for other in ["vifdesk-notes.ancien", "autre-12.ancien", "vifdesk-.ancien"] {
            std::fs::write(tmp.join(other), "").unwrap();
        }
        assert!(replaceable(&exe));
        assert!(!replaceable(&tmp.join("absent/vifdesk.exe")));
        replace(&new, &r, &exe).unwrap();
        assert_eq!(std::fs::read(&exe).unwrap(), program);
        let count = || std::fs::read_dir(&tmp).unwrap().count();
        assert_eq!(count(), 6, "le nouveau, l'ancien, les trois fichiers sans rapport et le téléchargement");
        tidy(&exe);
        assert_eq!(count(), 5, "seule l'ancienne version est retirée");

        assert!(replace(&new, &r, &tmp.join("absent.exe")).is_err());
        assert_eq!(count(), 5, "un échec ne laisse rien");
        std::fs::write(&new, "autre chose").unwrap();
        assert!(replace(&new, &r, &exe).unwrap_err().to_string().contains("modifié"));
        assert_eq!(std::fs::read(&exe).unwrap(), program);
        std::fs::remove_dir_all(&tmp).unwrap();
    }
}
