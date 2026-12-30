//! Échange de fichiers entre les deux postes.
//!
//! Disque, compression et réseau avancent en même temps, chacun de son côté : c'est ce qui permet d'envoyer des
//! gigaoctets à la vitesse de la liaison. Celui qui reçoit range tout dans un dossier provisoire : rien n'apparaît à
//! moitié dans « Téléchargements ». Si la liaison coupe, ce dossier est gardé et le même envoi repart de là.

use anyhow::{anyhow, bail, ensure, Context, Result};
use serde::de::DeserializeOwned;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, File};
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, UNIX_EPOCH};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, watch, Notify};
use vifdesk_core::congestion::Bulk;
use vifdesk_core::proto::{self, FileAck, FileEntry, FileList, Offer, MAX_CONTROL_MSG};
use vifdesk_core::picture::{self, Picture};
use vifdesk_core::quinn::{ReadError, RecvStream, SendStream, VarInt, WriteError};
use vifdesk_platform::files::free_space;

const MAX_ENTRIES: usize = 20_000;
const MAX_DEPTH: usize = 64;
/// Taille d'un bloc avant compression.
const CHUNK: usize = 256 << 10;
/// Blocs d'avance entre deux étapes.
const AHEAD: usize = 8;
/// Bit de l'en-tête d'un bloc compressé.
const PACKED: u32 = 1 << 31;
/// En-tête suivi de la raison pour laquelle l'envoi s'arrête.
const BROKEN: u32 = u32::MAX;
/// Place à laisser sur le disque : un système sans place libre ne marche plus.
const SPARE: u64 = 500 << 20;
/// Priorité des flux de fichiers : ils ne prennent que la place laissée par l'image et les commandes.
pub const PRIORITY: i32 = -10;
/// Code de fermeture d'un échange que l'hôte n'autorise pas, ou plus.
pub const REFUSED: VarInt = VarInt::from_u32(2);
/// Âge des restes d'échanges que personne ne reprendra.
const STALE: Duration = Duration::from_secs(7 * 24 * 3600);
const CURRENT: &str = "Vifdesk en cours ";
const PARKED: &str = "Vifdesk interrompu ";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Progress {
    pub name: String,
    /// Rang du fichier en cours, à partir de 1, et nombre de fichiers.
    pub index: usize,
    pub count: usize,
    pub done: u64,
    pub total: u64,
    /// Octets par seconde, sur les dernières secondes.
    pub speed: u64,
}

/// Échange terminé.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Summary {
    /// Chez celui qui reçoit : ce qui vient d'apparaître dans le dossier de réception.
    pub paths: Vec<PathBuf>,
    pub count: usize,
    pub bytes: u64,
}

// ---------------------------------------------------------------------------------------------
// Commun aux deux côtés

pub async fn put<T: Serialize>(w: &mut (impl AsyncWrite + Unpin), m: &T) -> Result<()> {
    Ok(w.write_all(&proto::frame(m)?).await?)
}

pub async fn get<T: DeserializeOwned>(r: &mut (impl AsyncRead + Unpin), max: usize) -> Result<T> {
    let len = r.read_u32_le().await? as usize;
    ensure!(len <= max, "message de {len} octets refusé");
    let mut buf = Vec::new();
    r.take(len as u64).read_to_end(&mut buf).await?;
    ensure!(buf.len() == len, "message interrompu");
    proto::parse(&buf)
}

struct Block {
    entry: usize,
    at: u64,
    len: usize,
}

/// Contenu des fichiers à la suite, découpé en blocs, à partir de l'octet `from`. Identique des deux côtés.
fn blocks(entries: &[FileEntry], from: u64) -> impl Iterator<Item = Block> + '_ {
    let mut skip = from;
    entries.iter().enumerate().flat_map(move |(entry, e)| {
        let size = e.size.unwrap_or(0);
        let start = skip.min(size);
        skip -= start;
        (0..(size - start).div_ceil(CHUNK as u64)).map(move |i| {
            let at = start + i * CHUNK as u64;
            Block { entry, at, len: (size - at).min(CHUNK as u64) as usize }
        })
    })
}

/// Raison venue de l'autre poste, avant de la montrer.
fn told(why: String) -> anyhow::Error {
    anyhow!(why.chars().filter(|c| !c.is_control()).take(300).collect::<String>())
}

/// « photo.jpg » devient « photo (2).jpg ».
fn vary(name: &str, n: usize) -> String {
    match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() && !ext.contains('/') => format!("{stem} ({n}).{ext}"),
        _ => format!("{name} ({n})"),
    }
}

/// Nom libre dans `taken`, sans tenir compte des majuscules, que Windows ne distingue pas.
fn unique(taken: &mut HashSet<String>, name: &str) -> String {
    let mut free = name.to_owned();
    for n in 2.. {
        if taken.insert(free.to_lowercase()) {
            break;
        }
        free = vary(name, n);
    }
    free
}

/// Tient le compte pour l'affichage.
struct Meter<'a> {
    entries: &'a [FileEntry],
    count: usize,
    total: u64,
    seen: VecDeque<(Instant, u64)>,
}

impl<'a> Meter<'a> {
    fn new(entries: &'a [FileEntry]) -> Self {
        let sizes = || entries.iter().filter_map(|e| e.size);
        Self { entries, count: sizes().count(), total: sizes().sum(), seen: VecDeque::new() }
    }

    fn at(&mut self, done: u64) -> Progress {
        let now = Instant::now();
        self.seen.push_back((now, done));
        while self.seen.len() > 2 && now - self.seen[1].0 > Duration::from_secs(3) {
            self.seen.pop_front();
        }
        let (since, before) = self.seen[0];
        let speed = done.saturating_sub(before) as f64 / (now - since).as_secs_f64().max(0.1);
        let (mut index, mut end, mut name) = (0, 0, "");
        for e in self.entries {
            let Some(size) = e.size else { continue };
            (index, end, name) = (index + 1, end + size, &e.path);
            if done < end {
                break;
            }
        }
        let name = name.rsplit('/').next().unwrap_or(name);
        let name = name.chars().filter(|c| !c.is_control()).take(100).collect();
        Progress { name, index, count: self.count, done: done.min(self.total), total: self.total, speed: speed as u64 }
    }
}

// ---------------------------------------------------------------------------------------------
// Envoi

/// Fichiers à envoyer, dans l'ordre de la liste.
struct Tree {
    entries: Vec<FileEntry>,
    sources: Vec<PathBuf>,
}

fn walk(paths: &[PathBuf]) -> Result<Tree> {
    let mut t = Tree { entries: Vec::new(), sources: Vec::new() };
    let mut names = HashSet::new();
    let mut todo = Vec::new();
    for p in paths {
        let name = p.file_name().with_context(|| format!("{} ne peut pas être envoyé", p.display()))?;
        // Deux fichiers de même nom, pris dans deux dossiers.
        todo.push((unique(&mut names, &name.to_string_lossy()), p.clone(), 1));
    }
    todo.reverse();
    while let Some((path, source, depth)) = todo.pop() {
        // Un lien n'est suivi que s'il a été choisi lui-même : à l'intérieur d'un dossier, il pourrait tourner en rond.
        let m = if depth == 1 { source.metadata() } else { source.symlink_metadata() };
        let m = m.with_context(|| format!("{path} est illisible"))?;
        if !m.is_file() && !m.is_dir() {
            continue;
        }
        ensure!(t.entries.len() < MAX_ENTRIES && depth <= MAX_DEPTH, "trop de fichiers à la fois : compressez d'abord le dossier");
        let modified = m.modified().ok().and_then(|d| d.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_secs());
        if m.is_dir() {
            let mut inside = Vec::new();
            for e in source.read_dir().with_context(|| format!("{path} est illisible"))? {
                let e = e?;
                inside.push((format!("{path}/{}", e.file_name().to_string_lossy()), e.path(), depth + 1));
            }
            inside.sort_by(|a, b| b.0.cmp(&a.0));
            todo.extend(inside);
        }
        t.entries.push(FileEntry { path, size: m.is_file().then_some(m.len()), modified });
        t.sources.push(source);
    }
    ensure!(!t.entries.is_empty(), "rien à envoyer");
    Ok(t)
}

/// Annonce de fichiers copiés, sans parcourir les dossiers.
pub fn offer(id: u32, paths: &[PathBuf]) -> Offer {
    let name = |p: &PathBuf| p.file_name().map(|n| n.to_string_lossy().chars().take(100).collect());
    let size = |p: &PathBuf| p.metadata().ok().filter(|m| m.is_file()).map(|m| m.len());
    Offer { id, names: paths.iter().filter_map(name).take(3).collect(), count: paths.len() as u32, bytes: paths.iter().map(size).sum() }
}

/// Compresse ce qui en vaut la peine. Une vidéo ou une archive ne se réduit pas : après chaque essai inutile, le
/// prochain attend plus longtemps.
#[derive(Default)]
struct Packer {
    rest: u32,
    misses: u32,
}

impl Packer {
    fn pack(&mut self, raw: &[u8]) -> Vec<u8> {
        if self.rest == 0 {
            match zstd::bulk::compress(raw, 1) {
                Ok(z) if z.len() < raw.len() / 10 * 9 => {
                    self.misses = 0;
                    return [&(z.len() as u32 | PACKED).to_le_bytes(), &z[..]].concat();
                }
                _ => {
                    self.misses = (self.misses + 1).min(5);
                    self.rest = 1 << self.misses;
                }
            }
        } else {
            self.rest -= 1;
        }
        [&(raw.len() as u32).to_le_bytes(), raw].concat()
    }
}

/// Lit et compresse, sur son propre thread. S'arrête quand plus personne n'écoute.
fn read_blocks(tree: &Tree, from: u64, out: &mpsc::Sender<Vec<u8>>) -> Result<()> {
    let mut packer = Packer::default();
    let mut raw = vec![0; CHUNK];
    let mut open: Option<(usize, File)> = None;
    for b in blocks(&tree.entries, from) {
        let name = &tree.entries[b.entry].path;
        let unread = || format!("{name} est illisible");
        if open.as_ref().is_none_or(|(i, _)| *i != b.entry) {
            let mut f = File::open(&tree.sources[b.entry]).with_context(unread)?;
            f.seek(SeekFrom::Start(b.at)).with_context(unread)?;
            open = Some((b.entry, f));
        }
        let Some((_, f)) = &mut open else { continue };
        match f.read_exact(&mut raw[..b.len]) {
            Err(e) if e.kind() == ErrorKind::UnexpectedEof => bail!("{name} a changé pendant l'envoi"),
            r => r.with_context(unread)?,
        }
        if out.blocking_send(packer.pack(&raw[..b.len])).is_err() {
            break;
        }
    }
    Ok(())
}

/// Vrai si l'échange s'est arrêté parce que l'hôte ne l'autorise pas.
pub fn refused(e: &anyhow::Error) -> bool {
    let io = e.chain().find_map(|c| c.downcast_ref::<std::io::Error>());
    let Some(cause) = io.and_then(|e| e.get_ref()) else { return false };
    // Selon ce qui arrive en premier, c'est la lecture ou l'écriture qui l'apprend.
    matches!(cause.downcast_ref::<ReadError>(), Some(ReadError::Reset(c)) if *c == REFUSED)
        || matches!(cause.downcast_ref::<WriteError>(), Some(WriteError::Stopped(c)) if *c == REFUSED)
}

/// Envoie une image du presse-papiers déjà compressée.
pub async fn give_image(tx: &mut SendStream, packed: &[u8]) -> Result<()> {
    tx.write_all(&(packed.len() as u32).to_le_bytes()).await?;
    Ok(tx.write_all(packed).await?)
}

pub async fn take_image(rx: &mut RecvStream) -> Result<Picture> {
    let packed = proto::recv_bytes(rx, picture::MAX_PACKED).await?;
    tokio::task::spawn_blocking(move || Picture::unpack(&packed)).await?
}

/// Répond à une demande qu'on ne peut pas satisfaire.
pub async fn refuse(tx: &mut (impl AsyncWrite + Unpin), why: &str) -> Result<()> {
    put::<FileList>(tx, &Err(why.into())).await
}

/// Envoie `paths` et attend que l'autre poste ait tout rangé.
pub async fn send(
    tx: &mut (impl AsyncWrite + Unpin),
    rx: &mut (impl AsyncRead + Unpin),
    paths: Vec<PathBuf>,
    tell: impl Fn(Progress),
) -> Result<Summary> {
    let tree = match tokio::task::spawn_blocking(move || walk(&paths)).await? {
        Ok(t) => Arc::new(t),
        Err(e) => {
            put::<FileList>(tx, &Err(format!("{e:#}"))).await?;
            return Err(e);
        }
    };
    put::<FileList>(tx, &Ok(tree.entries.clone())).await?;
    let mut meter = Meter::new(&tree.entries);
    let (count, total) = (meter.count, meter.total);
    let lost = "l'autre poste a interrompu l'échange";
    let from = match get(rx, 4096).await.context(lost)? {
        FileAck::Start(n) if n <= total => n,
        FileAck::Failed(why) => return Err(told(why)),
        _ => bail!("réponse inattendue de l'autre poste"),
    };
    tell(meter.at(from));

    let _bulk = Bulk::new();
    let (q, mut ready) = mpsc::channel(AHEAD);
    let reader = {
        let tree = tree.clone();
        tokio::task::spawn_blocking(move || read_blocks(&tree, from, &q))
    };
    let data = async {
        while let Some(b) = ready.recv().await {
            tx.write_all(&b).await?;
        }
        if let Err(e) = reader.await? {
            tx.write_all(&BROKEN.to_le_bytes()).await?;
            put(tx, &format!("{e:#}")).await?;
            tx.flush().await?;
            return Err(e);
        }
        Ok::<_, anyhow::Error>(tx.flush().await?)
    };
    let acks = async {
        loop {
            match get(rx, 4096).await.context(lost)? {
                FileAck::Got(n) => tell(meter.at(n)),
                FileAck::Done => return Ok(Summary { paths: Vec::new(), count, bytes: total }),
                FileAck::Failed(why) => return Err(told(why)),
                FileAck::Start(_) => bail!("réponse inattendue de l'autre poste"),
            }
        }
    };
    tokio::pin!(acks);
    let sent = tokio::select! {
        r = &mut acks => return r,
        r = data => r,
    };
    match sent {
        Ok(()) => acks.await,
        // L'autre poste a pu dire pourquoi il a cessé de lire.
        Err(e) if e.is::<std::io::Error>() => match tokio::time::timeout(Duration::from_secs(1), acks).await {
            Ok(Err(why)) => Err(why),
            _ => Err(e),
        },
        Err(e) => Err(e),
    }
}

// ---------------------------------------------------------------------------------------------
// Réception

/// Reçoit des fichiers dans `dir`. `discard`, mis à vrai avant l'abandon, efface aussi ce qui était déjà reçu.
pub async fn receive(
    tx: &mut (impl AsyncWrite + Unpin),
    rx: &mut (impl AsyncRead + Unpin),
    dir: Result<PathBuf>,
    discard: Arc<AtomicBool>,
    tell: impl Fn(Progress),
) -> Result<Summary> {
    let r = store(tx, rx, dir, discard, tell).await;
    if let Err(e) = &r {
        let _ = put(tx, &FileAck::Failed(format!("{e:#}"))).await;
    }
    r
}

/// Dit au poste qui envoie que tout est rangé.
pub async fn done(tx: &mut (impl AsyncWrite + Unpin)) -> Result<()> {
    put(tx, &FileAck::Done).await
}

async fn store(
    tx: &mut (impl AsyncWrite + Unpin),
    rx: &mut (impl AsyncRead + Unpin),
    dir: Result<PathBuf>,
    discard: Arc<AtomicBool>,
    tell: impl Fn(Progress),
) -> Result<Summary> {
    let cut = "échange interrompu";
    let entries = get::<FileList>(rx, MAX_CONTROL_MSG).await.context(cut)?.map_err(told)?;
    let plan = Arc::new(Plan::new(entries, dir?)?);
    let turn = Turn::take(plan.parked()?).await?;
    let (stage, from) = {
        let plan = plan.clone();
        tokio::task::spawn_blocking(move || Stage::open(&plan)).await??
    };
    put(tx, &FileAck::Start(from)).await?;

    let (q, todo) = mpsc::channel(AHEAD);
    let (written, mut seen) = watch::channel(from);
    let writer = {
        let (plan, discard) = (plan.clone(), discard.clone());
        tokio::task::spawn_blocking(move || write_blocks(stage, &plan, from, todo, &written, &discard))
    };
    let net = async {
        // Rend la file en sortant : le thread qui écrit sait alors que rien d'autre ne viendra.
        let q = q;
        for b in blocks(&plan.entries, from) {
            let head = rx.read_u32_le().await?;
            if head == BROKEN {
                discard.store(true, Ordering::Release);
                return Err(told(get(rx, 4096).await?));
            }
            let (packed, len) = (head & PACKED != 0, (head & !PACKED) as usize);
            if len > b.len || !packed && len != b.len {
                discard.store(true, Ordering::Release);
                bail!("bloc de {len} octets refusé");
            }
            let mut data = vec![0; len];
            rx.read_exact(&mut data).await?;
            if q.send((packed, data)).await.is_err() {
                break;
            }
        }
        Ok(())
    };
    let net = async {
        let r = tokio::select! {
            r = net => r,
            () = turn.taken.notified() => Err(anyhow!("repris par une autre connexion")),
        };
        r.inspect_err(|e| {
            // Annulé par l'autre poste, et non coupé : rien à garder.
            if e.downcast_ref::<std::io::Error>().is_some_and(|e| e.kind() == ErrorKind::ConnectionReset) {
                discard.store(true, Ordering::Release);
            }
        })
    };
    let mut meter = Meter::new(&plan.entries);
    let (count, bytes) = (meter.count, meter.total);
    let acks = async {
        tell(meter.at(from));
        while seen.changed().await.is_ok() {
            let n = *seen.borrow_and_update();
            tell(meter.at(n));
            if put(tx, &FileAck::Got(n)).await.is_err() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    };
    let (net, (), stored) = tokio::join!(net, acks, writer);
    match stored?? {
        Some(paths) => Ok(Summary { paths, count, bytes }),
        None => Err(match net {
            Err(e) if e.is::<std::io::Error>() => e.context(cut),
            Err(e) => e,
            Ok(()) => anyhow!(cut),
        }),
    }
}

/// Réceptions en cours, par place réservée à leurs restes.
static ACTIVE: Mutex<Option<HashMap<PathBuf, Arc<Notify>>>> = Mutex::new(None);

/// Droit de recevoir une liste. Après une coupure, ce poste peut mettre plus de temps que l'autre à s'en apercevoir :
/// le même envoi, relancé, prend alors la suite de celui qui attend encore.
struct Turn {
    key: PathBuf,
    taken: Arc<Notify>,
}

impl Turn {
    async fn take(key: PathBuf) -> Result<Self> {
        for _ in 0..100 {
            {
                let mut active = ACTIVE.lock().unwrap();
                let active = active.get_or_insert_default();
                match active.get(&key) {
                    Some(other) => other.notify_one(),
                    None => {
                        let taken = Arc::new(Notify::new());
                        active.insert(key.clone(), taken.clone());
                        return Ok(Self { key, taken });
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        bail!("ces fichiers sont déjà en cours de réception")
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        if let Some(active) = ACTIVE.lock().unwrap().as_mut() {
            active.remove(&self.key);
        }
    }
}

/// Liste reçue, vérifiée, et sa destination.
struct Plan {
    entries: Vec<FileEntry>,
    /// Chemins sûrs, relatifs au dossier de réception, dans le même ordre.
    paths: Vec<PathBuf>,
    total: u64,
    dir: PathBuf,
}

impl Plan {
    /// La liste vient du réseau : aucun chemin ne doit sortir du dossier, ni en désigner un autre deux fois.
    fn new(entries: Vec<FileEntry>, dir: PathBuf) -> Result<Self> {
        ensure!((1..=MAX_ENTRIES).contains(&entries.len()), "liste de fichiers refusée");
        let mut taken = HashSet::new();
        let mut paths = Vec::new();
        for e in &entries {
            let parts: Vec<&str> = e.path.split('/').collect();
            ensure!(parts.len() <= MAX_DEPTH && parts.iter().all(|p| !matches!(*p, "" | "." | "..")), "nom de fichier refusé");
            let path = parts.into_iter().map(clean).collect::<Vec<_>>().join("/");
            if e.size.is_none() {
                taken.insert(path.to_lowercase());
                paths.push(path.into());
            } else {
                paths.push(unique(&mut taken, &path).into());
            }
        }
        let total = entries.iter().filter_map(|e| e.size).try_fold(0u64, u64::checked_add).context("taille annoncée absurde")?;
        Ok(Self { entries, paths, total, dir })
    }

    /// Reconnaît un envoi déjà commencé : mêmes noms, mêmes tailles, mêmes dates.
    fn parked(&self) -> Result<PathBuf> {
        let hash = Sha256::digest(proto::frame(&self.entries)?);
        Ok(self.dir.join(format!("{PARKED}{}", hex::encode(&hash[..8]))))
    }
}

/// Nom accepté par Windows comme par Linux. Un deux-points y désignerait un flux caché, « CON » un périphérique.
fn clean(name: &str) -> String {
    let bad = |c: char| c.is_control() || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|');
    let mut s: String = name.chars().map(|c| if bad(c) { '_' } else { c }).collect();
    s.truncate(s.trim_end_matches(['.', ' ']).len());
    if s.len() > 230 {
        let ext = s.rsplit_once('.').map(|(_, e)| e).filter(|e| e.len() <= 16).map(|e| format!(".{e}")).unwrap_or_default();
        s.truncate(s.floor_char_boundary(210));
        s += &ext;
    }
    let stem = s.split('.').next().unwrap_or("").trim_end().to_ascii_uppercase();
    let port = |p| stem.strip_prefix(p).is_some_and(|n: &str| n.chars().count() == 1 && !n.starts_with('0'));
    if s.is_empty() || matches!(&stem[..], "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$") || port("COM") || port("LPT") {
        s.insert(0, '_');
    }
    s
}

/// Dossier provisoire, effacé quand la valeur disparaît, sauf mise de côté.
struct Stage(PathBuf);

impl Stage {
    /// Prépare le dossier et rend ce qu'un échange interrompu y avait déjà laissé.
    fn open(plan: &Plan) -> Result<(Self, u64)> {
        let closed = || format!("dossier {} indisponible", plan.dir.display());
        fs::create_dir_all(&plan.dir).with_context(closed)?;
        sweep(&plan.dir);
        let stage = Self(plan.dir.join(format!("{CURRENT}{:08x}", rand::random::<u32>())));
        let mut have = 0;
        if fs::rename(plan.parked()?, &stage.0).is_ok() {
            for (e, p) in plan.entries.iter().zip(&plan.paths) {
                let Some(size) = e.size else { continue };
                let len = stage.0.join(p).metadata().map_or(0, |m| m.len());
                have += len.min(size);
                if len != size {
                    break;
                }
            }
        } else {
            fs::create_dir(&stage.0).with_context(closed)?;
        }
        if let Some(free) = free_space(&stage.0) {
            if (plan.total - have).saturating_add(SPARE) > free {
                if have > 0 {
                    stage.park(plan)?;
                }
                bail!("pas assez de place sur le disque de destination");
            }
        }
        for (e, p) in plan.entries.iter().zip(&plan.paths) {
            let to = stage.0.join(p);
            let folder = if e.size.is_none() { &to } else { to.parent().unwrap_or(&stage.0) };
            fs::create_dir_all(folder).map_err(|e| disk(e, p))?;
            // Un fichier vide n'a aucun bloc.
            if e.size == Some(0) {
                File::create(&to).map_err(|e| disk(e, p))?;
            }
        }
        Ok((stage, have))
    }

    /// Garde ce qui est reçu, pour reprendre plus tard.
    fn park(self, plan: &Plan) -> Result<()> {
        let to = plan.parked()?;
        // Le même envoi a pu être lancé deux fois : un seul reste est gardé.
        let _ = fs::remove_dir_all(&to);
        fs::rename(&self.0, &to)?;
        std::mem::forget(self);
        Ok(())
    }

    /// Sort les fichiers du dossier provisoire, sans jamais en remplacer un.
    fn keep(self, dir: &Path) -> Result<Vec<PathBuf>> {
        let mut names = self.0.read_dir()?.map(|e| Ok(e?.file_name())).collect::<Result<Vec<_>>>()?;
        names.sort();
        let mut kept = Vec::new();
        for name in names {
            let text = name.to_string_lossy();
            let mut to = dir.join(&name);
            for n in 2.. {
                if to.symlink_metadata().is_err() {
                    break;
                }
                to = dir.join(vary(&text, n));
            }
            fs::rename(self.0.join(&name), &to).with_context(|| format!("rangement de {text} impossible"))?;
            kept.push(to);
        }
        Ok(kept)
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        match fs::remove_dir_all(&self.0) {
            Err(e) if e.kind() != ErrorKind::NotFound => log::warn!("dossier provisoire {} non effacé : {e}", self.0.display()),
            _ => {}
        }
    }
}

/// Efface les restes que plus personne ne reprendra.
fn sweep(dir: &Path) {
    for e in dir.read_dir().into_iter().flatten().flatten() {
        let name = e.file_name();
        let name = name.to_string_lossy();
        let ours = |prefix, len| name.strip_prefix(prefix).is_some_and(|id: &str| id.len() == len && id.bytes().all(|b| b.is_ascii_hexdigit()));
        let old = || e.metadata().and_then(|m| m.modified()).is_ok_and(|t| t.elapsed().is_ok_and(|t| t > STALE));
        if (ours(CURRENT, 8) || ours(PARKED, 16)) && old() {
            log::info!("reste d'échange effacé : {name}");
            let _ = fs::remove_dir_all(e.path());
        }
    }
}

/// Décompresse et écrit, sur son propre thread. `None` si la suite n'est jamais venue : le début est gardé, sauf abandon
/// volontaire.
fn write_blocks(
    stage: Stage,
    plan: &Plan,
    from: u64,
    mut todo: mpsc::Receiver<(bool, Vec<u8>)>,
    written: &watch::Sender<u64>,
    discard: &AtomicBool,
) -> Result<Option<Vec<PathBuf>>> {
    let mut raw = vec![0; CHUNK];
    let mut open: Option<(usize, File)> = None;
    for b in blocks(&plan.entries, from) {
        let Some((packed, data)) = todo.blocking_recv() else {
            drop(open);
            if !discard.load(Ordering::Acquire) {
                stage.park(plan)?;
            }
            return Ok(None);
        };
        let (entry, path) = (&plan.entries[b.entry], &plan.paths[b.entry]);
        if open.as_ref().is_none_or(|(i, _)| *i != b.entry) {
            let f = File::options().write(true).create(true).truncate(b.at == 0).open(stage.0.join(path));
            let mut f = f.map_err(|e| disk(e, path))?;
            f.seek(SeekFrom::Start(b.at))?;
            open = Some((b.entry, f));
        }
        let Some((_, f)) = &mut open else { continue };
        let bytes = if packed {
            let n = zstd::bulk::decompress_to_buffer(&data, &mut raw[..b.len]).context("bloc illisible")?;
            ensure!(n == b.len, "bloc illisible");
            &raw[..n]
        } else {
            &data[..]
        };
        f.write_all(bytes).map_err(|e| disk(e, path))?;
        if Some(b.at + b.len as u64) == entry.size {
            if let Some(at) = entry.modified.and_then(|s| UNIX_EPOCH.checked_add(Duration::from_secs(s))) {
                // Une date refusée ne vaut pas un échec.
                let _ = f.set_modified(at);
            }
        }
        written.send_modify(|n| *n += b.len as u64);
    }
    drop(open);
    stage.keep(&plan.dir).map(Some)
}

fn disk(e: std::io::Error, path: &Path) -> anyhow::Error {
    if e.kind() == ErrorKind::StorageFull {
        return anyhow!("le disque de destination est plein");
    }
    anyhow!("écriture de {} impossible : {e}", path.display())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Dir(PathBuf);
    impl Dir {
        fn new(name: &str) -> Self {
            let d = std::env::temp_dir().join(format!("vifdesk-essai-{name}-{:08x}", rand::random::<u32>()));
            fs::create_dir_all(&d).unwrap();
            Self(d)
        }
    }
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn names(d: &Path) -> Vec<String> {
        let mut v: Vec<String> = d.read_dir().unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        v.sort();
        v
    }

    fn noise(len: usize) -> Vec<u8> {
        let mut x = 1u32;
        std::iter::repeat_with(|| {
            x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (x >> 24) as u8
        })
        .take(len)
        .collect()
    }

    /// Échange complet entre deux postes simulés. Au bout de `cut` octets, la liaison tombe.
    async fn swap(paths: Vec<PathBuf>, to: &Path, cut: Option<u64>) -> (Result<Summary>, Result<Summary>, Vec<u64>) {
        let (a, b) = tokio::io::duplex(64 << 10);
        let ((mut ar, mut aw), (mut br, mut bw)) = (tokio::io::split(a), tokio::io::split(b));
        let seen = std::sync::Mutex::new(Vec::new());
        let (sent, got) = tokio::join!(
            async move { send(&mut aw, &mut ar, paths, |_| {}).await },
            async {
                let tell = |p: Progress| {
                    assert!(p.done <= p.total && p.index <= p.count);
                    seen.lock().unwrap().push(p.done);
                };
                let mut limited = (&mut br).take(cut.unwrap_or(u64::MAX));
                let r = receive(&mut bw, &mut limited, Ok(to.into()), Default::default(), tell).await;
                if r.is_ok() {
                    done(&mut bw).await.unwrap();
                }
                drop((br, bw));
                r
            }
        );
        (sent, got, seen.into_inner().unwrap())
    }

    #[tokio::test]
    async fn dossier_et_doublons() {
        let (from, to) = (Dir::new("de"), Dir::new("vers"));
        let (big, text) = (noise(6_000_001), "la même ligne\n".repeat(100_000));
        fs::create_dir_all(from.0.join("photos/été/vide")).unwrap();
        fs::create_dir(from.0.join("autre")).unwrap();
        fs::write(from.0.join("photos/été/plage.jpg"), &big).unwrap();
        fs::write(from.0.join("photos/journal.txt"), &text).unwrap();
        fs::write(from.0.join("photos/rien.txt"), b"").unwrap();
        fs::write(from.0.join("note.txt"), b"un").unwrap();
        fs::write(from.0.join("autre/note.txt"), b"deux").unwrap();
        // Un fichier du même nom est déjà là : il ne doit pas être remplacé.
        fs::write(to.0.join("note.txt"), b"ancien").unwrap();
        let old = UNIX_EPOCH + Duration::from_secs(1_000_000_000);
        File::options().write(true).open(from.0.join("photos/journal.txt")).unwrap().set_modified(old).unwrap();

        let all = ["photos", "note.txt", "autre/note.txt"].map(|p| from.0.join(p)).to_vec();
        let (sent, got, _) = swap(all, &to.0, None).await;
        assert_eq!(sent.unwrap().count, 5);
        let got = got.unwrap();
        assert_eq!((got.count, got.paths.len()), (5, 3));
        assert_eq!(names(&to.0), ["note (2).txt", "note (3).txt", "note.txt", "photos"].map(String::from));
        assert!(fs::read(to.0.join("photos/été/plage.jpg")).unwrap() == big);
        assert!(fs::read_to_string(to.0.join("photos/journal.txt")).unwrap() == text);
        assert_eq!(to.0.join("photos/journal.txt").metadata().unwrap().modified().unwrap(), old);
        assert!(to.0.join("photos/été/vide").is_dir());
        assert_eq!(fs::read(to.0.join("photos/rien.txt")).unwrap(), b"");
        for (name, text) in [("note.txt", "ancien"), ("note (2).txt", "deux"), ("note (3).txt", "un")] {
            assert_eq!(fs::read_to_string(to.0.join(name)).unwrap(), text);
        }
    }

    #[tokio::test]
    async fn reprise_apres_coupure() {
        let (from, to) = (Dir::new("de"), Dir::new("vers"));
        let (a, b) = (noise(3_000_000), noise(5_000_000));
        fs::write(from.0.join("a.bin"), &a).unwrap();
        fs::write(from.0.join("b.bin"), &b).unwrap();
        let all = ["a.bin", "b.bin"].map(|p| from.0.join(p)).to_vec();
        for cut in [2_000_000, 3_000_000] {
            let (sent, got, _) = swap(all.clone(), &to.0, Some(cut)).await;
            assert!(sent.is_err());
            assert_eq!(got.unwrap_err().to_string(), "échange interrompu");
            let left = names(&to.0);
            assert!(left.len() == 1 && left[0].starts_with(PARKED), "{left:?}");
        }
        let (sent, got, seen) = swap(all.clone(), &to.0, None).await;
        assert!(sent.is_ok() && got.is_ok());
        // Les deux premières parties n'ont pas été renvoyées.
        assert!(seen[0] > 4_000_000, "{}", seen[0]);
        assert_eq!(names(&to.0), ["a.bin", "b.bin"].map(String::from));
        assert!(fs::read(to.0.join("a.bin")).unwrap() == a && fs::read(to.0.join("b.bin")).unwrap() == b);

        // Un fichier modifié entre-temps repart de zéro.
        let (_, _, _) = swap(vec![all[1].clone()], &to.0, Some(2_000_000)).await;
        fs::write(&all[1], &b[1..]).unwrap();
        let (_, got, seen) = swap(vec![all[1].clone()], &to.0, None).await;
        assert_eq!(seen[0], 0);
        assert!(fs::read(&got.unwrap().paths[0]).unwrap() == b[1..]);
    }

    /// L'envoi est relancé alors que ce poste croit encore le premier en cours.
    #[tokio::test]
    async fn relance_avant_la_fin_de_la_coupure() {
        let (from, to) = (Dir::new("de"), Dir::new("vers"));
        let data = noise(3_000_000);
        fs::write(from.0.join("a.bin"), &data).unwrap();
        let all = vec![from.0.join("a.bin")];
        let (a, b) = tokio::io::duplex(64 << 10);
        let ((_ar, mut aw), (mut br, mut bw)) = (tokio::io::split(a), tokio::io::split(b));
        let first = {
            let to = to.0.clone();
            tokio::spawn(async move { receive(&mut bw, &mut br, Ok(to), Default::default(), |_| {}).await })
        };
        // Le premier envoi se tait après quatre blocs.
        let tree = walk(&all).unwrap();
        put::<FileList>(&mut aw, &Ok(tree.entries)).await.unwrap();
        for b in data[..4 * CHUNK].chunks(CHUNK) {
            aw.write_all(&(CHUNK as u32).to_le_bytes()).await.unwrap();
            aw.write_all(b).await.unwrap();
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        let (sent, got, seen) = swap(all, &to.0, None).await;
        assert!(sent.is_ok() && got.is_ok());
        assert_eq!(seen[0], 4 * CHUNK as u64);
        assert_eq!(first.await.unwrap().unwrap_err().to_string(), "repris par une autre connexion");
        assert_eq!(names(&to.0), ["a.bin"]);
        assert!(fs::read(to.0.join("a.bin")).unwrap() == data);
    }

    #[tokio::test]
    async fn echecs_expliques_sans_trace() {
        let (from, to) = (Dir::new("de"), Dir::new("vers"));
        let (sent, got, _) = swap(vec![from.0.join("absent.txt")], &to.0, None).await;
        assert!(format!("{:#}", sent.unwrap_err()).contains("absent.txt est illisible"));
        assert!(format!("{:#}", got.unwrap_err()).contains("absent.txt est illisible"));

        // Dossier de réception impossible : l'envoi en apprend la raison.
        fs::write(from.0.join("a.bin"), vec![1; 9_000_000]).unwrap();
        fs::write(to.0.join("fichier"), b"").unwrap();
        let (sent, _, _) = swap(vec![from.0.join("a.bin")], &to.0.join("fichier"), None).await;
        assert!(format!("{:#}", sent.unwrap_err()).contains("indisponible"));

        // Abandon volontaire en route : rien ne reste.
        let (a, b) = tokio::io::duplex(64 << 10);
        let ((_ar, mut aw), (mut br, mut bw)) = (tokio::io::split(a), tokio::io::split(b));
        let entry = FileEntry { path: "gros.bin".into(), size: Some(1 << 20), modified: None };
        put::<FileList>(&mut aw, &Ok(vec![entry])).await.unwrap();
        aw.write_all(&(CHUNK as u32).to_le_bytes()).await.unwrap();
        aw.write_all(&[0; 1000]).await.unwrap();
        aw.shutdown().await.unwrap();
        let r = receive(&mut bw, &mut br, Ok(to.0.clone()), Arc::new(true.into()), |_| {}).await;
        assert_eq!(r.unwrap_err().to_string(), "échange interrompu");
        assert_eq!(names(&to.0), ["fichier"]);
    }

    #[tokio::test]
    async fn fichier_raccourci_en_route() {
        let (from, to) = (Dir::new("de"), Dir::new("vers"));
        let path = from.0.join("a.bin");
        fs::write(&path, vec![7; 100]).unwrap();
        let tree = walk(std::slice::from_ref(&path)).unwrap();
        fs::write(&path, b"").unwrap();
        let (q, _rx) = mpsc::channel(1);
        let r = tokio::task::spawn_blocking(move || read_blocks(&tree, 0, &q)).await.unwrap();
        assert_eq!(r.unwrap_err().to_string(), "a.bin a changé pendant l'envoi");

        // La raison arrive à celui qui reçoit.
        let (a, b) = tokio::io::duplex(64 << 10);
        let ((_ar, mut aw), (mut br, mut bw)) = (tokio::io::split(a), tokio::io::split(b));
        let entry = FileEntry { path: "a.bin".into(), size: Some(100), modified: None };
        put::<FileList>(&mut aw, &Ok(vec![entry])).await.unwrap();
        aw.write_all(&BROKEN.to_le_bytes()).await.unwrap();
        put(&mut aw, &"a.bin a changé".to_string()).await.unwrap();
        let r = receive(&mut bw, &mut br, Ok(to.0.clone()), Default::default(), |_| {}).await;
        assert_eq!(r.unwrap_err().to_string(), "a.bin a changé");
        assert!(names(&to.0).is_empty());
    }

    #[test]
    fn noms_hostiles() {
        let list = |p: &[&str]| p.iter().map(|p| FileEntry { path: p.to_string(), size: Some(0), modified: None }).collect::<Vec<_>>();
        let plan = |p: &[&str]| Plan::new(list(p), "/tmp".into());
        for bad in ["", "..", "a/../b", "/etc/passwd", "a//b", "./a", "a/"] {
            assert!(plan(&[bad]).is_err(), "{bad:?}");
        }
        for (name, want) in [
            ("..\\..\\x.exe", ".._.._x.exe"),
            ("C:\\Windows\\x", "C__Windows_x"),
            ("a.txt:cache", "a.txt_cache"),
            ("nul.txt", "_nul.txt"),
            ("Com1", "_Com1"),
            ("compte.txt", "compte.txt"),
            ("fin. . ", "fin"),
            ("...", "_"),
            ("a\u{0}b\n", "a_b_"),
            ("été 2024.jpg", "été 2024.jpg"),
        ] {
            assert_eq!(clean(name), want, "{name:?}");
        }
        let long = clean(&("é".repeat(400) + ".jpeg"));
        assert!(long.len() <= 230 && long.ends_with(".jpeg"));
        assert!(plan(&[]).is_err());
        assert!(plan(&[&vec!["a"; MAX_DEPTH + 1].join("/")]).is_err());
        // Des noms distincts sous Linux ne doivent pas s'écraser sous Windows.
        let p = plan(&["d/Note.txt", "d/note.txt", "d/no:te", "d/no_te"]).unwrap();
        assert_eq!(p.paths, ["d/Note.txt", "d/note (2).txt", "d/no_te", "d/no_te (2)"].map(PathBuf::from));
    }

    #[tokio::test]
    async fn donnees_absurdes_refusees() {
        let to = Dir::new("vers");
        let entry = |(i, s)| FileEntry { path: format!("{i}"), size: Some(s), modified: Some(u64::MAX) };
        let list = |sizes: Vec<u64>| -> FileList { Ok(sizes.into_iter().enumerate().map(entry).collect()) };
        let mut bomb = zstd::bulk::compress(&vec![0; 50 << 20], 1).unwrap();
        bomb.splice(0..0, (bomb.len() as u32 | PACKED).to_le_bytes());
        for (sizes, data) in [
            (vec![u64::MAX, 2], vec![]),
            (vec![1 << 60], vec![]),
            (vec![100], (CHUNK as u32).to_le_bytes().to_vec()),
            (vec![100], (50u32).to_le_bytes().to_vec()),
            (vec![60_000], bomb),
        ] {
            let (a, b) = tokio::io::duplex(64 << 10);
            let ((_ar, mut aw), (mut br, mut bw)) = (tokio::io::split(a), tokio::io::split(b));
            put(&mut aw, &list(sizes)).await.unwrap();
            aw.write_all(&data).await.unwrap();
            assert!(receive(&mut bw, &mut br, Ok(to.0.clone()), Default::default(), |_| {}).await.is_err());
            assert!(names(&to.0).is_empty(), "{:?}", names(&to.0));
        }
    }

    #[test]
    fn restes_anciens_effaces() {
        let d = Dir::new("restes");
        let old = std::time::SystemTime::now() - STALE * 2;
        for name in ["Vifdesk interrompu 0123456789abcdef", "Vifdesk en cours 01234567", "Vifdesk interrompu notes", "Vifdesk en cours 89abcdef"] {
            fs::create_dir(d.0.join(name)).unwrap();
            if !name.ends_with("89abcdef") || name.contains("interrompu") {
                let mut open = File::options();
                open.read(true);
                // Windows n'ouvre un dossier, et n'en change la date, que si on le demande explicitement.
                #[cfg(windows)]
                std::os::windows::fs::OpenOptionsExt::custom_flags(
                    std::os::windows::fs::OpenOptionsExt::access_mode(&mut open, 0x100),
                    0x0200_0000,
                );
                open.open(d.0.join(name)).unwrap().set_modified(old).unwrap();
            }
        }
        sweep(&d.0);
        assert_eq!(names(&d.0), ["Vifdesk en cours 89abcdef", "Vifdesk interrompu notes"].map(String::from));
    }
}
