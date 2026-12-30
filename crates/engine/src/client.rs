//! Côté poste qui prend le contrôle.

use crate::clip::{Clip, Copies, Copy, Item};
use crate::files::{self, Progress, Summary};
use crate::sound::Ear;
use crate::directory::{Ports, Way};
use crate::{clip, directory, discovery, door, rendezvous};
use anyhow::{anyhow, bail, ensure, Result};
use std::collections::HashMap;
use std::net::{SocketAddr, SocketAddrV4};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot, Semaphore};
use tokio::task::JoinSet;
use vifdesk_core::auth::{self, Credential, LoginError, Secret};
use vifdesk_core::codec::{Decoder, Rect};
use vifdesk_core::picture::Picture;
use vifdesk_core::proto::{
    self, Card, ClientMsg, CursorShape, DeskId, DisplayInfo, FileAsk, HostMsg, Offer, Purpose, Rights, HOST_PORT, MAX_CARDS,
    MAX_CLIPBOARD, MAX_CONTROL_MSG, MAX_VIDEO_MSG,
};
use vifdesk_core::quic::{self, Bound};
use vifdesk_core::quinn::{Connection, RecvStream, SendStream};
use vifdesk_core::rescue;
use vifdesk_platform::files::downloads;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    Id(DeskId),
    Addr(String),
    /// Invitation donnée par un hôte.
    Invite(SocketAddrV4),
}

impl std::str::FromStr for Target {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        let s = s.trim();
        if let Ok(id) = s.parse() {
            return Ok(Self::Id(id));
        }
        ensure!(!s.is_empty(), "entrer un identifiant, une adresse ou un code d'invitation");
        if door::looks_like_code(s) || s.parse::<door::Code>().is_ok() {
            let c: door::Code = s.parse()?;
            ensure!(
                c.side == door::Side::Host,
                "Ce code vient du poste qui veut prendre le contrôle : collez-le dans la case « Code de l'autre poste » du PC à contrôler."
            );
            return Ok(Self::Invite(c.at));
        }
        ensure!(!s.contains(char::is_whitespace), "un identifiant comporte 9 chiffres, par exemple 123 456 789");
        ensure!(!s.chars().all(|c| c.is_ascii_digit()), "un identifiant comporte 9 chiffres, par exemple 123 456 789");
        Ok(Self::Addr(s.into()))
    }
}

impl std::fmt::Display for Target {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            Self::Id(id) => id.fmt(f),
            Self::Addr(a) => f.write_str(a),
            Self::Invite(at) => door::Code { side: door::Side::Host, at: *at }.fmt(f),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Via {
    Direct,
    Relay,
}

/// Liaison chiffrée établie, pas encore authentifiée.
pub struct Link {
    conn: Connection,
    pub via: Via,
    pub addr: SocketAddr,
    _net: Arc<Bound>,
}

#[derive(Clone, Default)]
pub struct RelayConfig {
    pub host: String,
    pub key: String,
}

/// Ce poste, pour la mise en relation.
#[derive(Clone, Default)]
pub struct Me {
    /// Où retenir des machines de l'annuaire public.
    pub peers: Option<PathBuf>,
    /// Par où on est déjà entré par Internet chez ce poste (voir [`Config::way_to`](crate::config::Config::way_to)). Mis à jour à
    /// chaque liaison.
    pub way: Arc<Mutex<Way>>,
    /// Paquets reçus de l'hôte pendant une entrée par code, pour le diagnostic.
    pub heard: Arc<AtomicU32>,
}

/// Ce qu'il faut montrer pendant la mise en relation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Hint {
    /// Code à donner à l'hôte, pour une invitation, et ce que la box de ce poste fait des ports.
    GiveCode(String, &'static str),
    /// Le poste n'est pas sur le réseau local : recherche par Internet, quelques secondes.
    Internet,
}

/// Établit la liaison par le chemin le plus rapide : réseau local, direct à travers les box, relais.
pub async fn dial(target: &Target, relay: &RelayConfig, me: Me, tell: impl Fn(Hint)) -> Result<Link> {
    if let Target::Invite(to) = target {
        let port = me.way.lock().unwrap().port;
        let (net, conn) = door::enter(*to, port, &me.heard, |c, what| tell(Hint::GiveCode(c, what))).await?;
        me.way.lock().unwrap().port = net.raw.local_addr()?.port();
        return Ok(Link { addr: conn.remote_address(), conn, via: Via::Direct, _net: net });
    }
    let net = Arc::new(quic::bind(0, None)?);
    let (conn, via) = match target {
        Target::Addr(a) => {
            let addr = rendezvous::resolve(a, HOST_PORT).await?;
            let c = tokio::time::timeout(Duration::from_secs(8), net.connect(addr)?).await;
            let c = c.map_err(|_| anyhow!(
                "aucune réponse de {addr}. Saisissez plutôt l'identifiant à 9 chiffres de l'autre poste : il suffit sur un même réseau, \
                 et par Internet si « Accès par Internet » y est activé."
            ))?;
            (c?, Via::Direct)
        }
        Target::Id(id) if relay.host.is_empty() => {
            let way = *me.way.lock().unwrap();
            let ports = Ports::open(&way);
            // La recherche locale dure une seconde, mais un poste du même réseau répond presque toujours aussitôt.
            let far = async {
                let lan = async { by_id(&net, *id, relay).await.map(|(conn, _)| (net.clone(), conn, way)) };
                let far = async {
                    tokio::time::sleep(LAN_ALONE).await;
                    tell(Hint::Internet);
                    directory::enter(*id, me.peers, &ports, way).await
                };
                tokio::pin!(lan, far);
                tokio::select! {
                    r = &mut lan => match r {
                        Err(e) if e.is::<NotOnLan>() => far.await,
                        r => r,
                    },
                    r = &mut far => match r {
                        Err(e) => lan.await.map_err(|_| e),
                        r => r,
                    },
                }
            };
            let (net, conn, way) = tokio::select! {
                r = far => r?,
                r = directory::again(&ports, way) => r,
            };
            *me.way.lock().unwrap() = way;
            return Ok(Link { addr: conn.remote_address(), conn, via: Via::Direct, _net: net });
        }
        Target::Id(id) => by_id(&net, *id, relay).await?,
        Target::Invite(_) => unreachable!("traité plus haut"),
    };
    Ok(Link { addr: conn.remote_address(), conn, via, _net: net })
}

/// Avance de la recherche sur le réseau local.
const LAN_ALONE: Duration = Duration::from_millis(300);

#[derive(Debug)]
struct NotOnLan;

impl std::fmt::Display for NotOnLan {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("poste absent du réseau local")
    }
}

impl std::error::Error for NotOnLan {}

async fn by_id(net: &Arc<Bound>, id: DeskId, relay: &RelayConfig) -> Result<(Connection, Via)> {
    let mut tries: JoinSet<Result<(Connection, Via)>> = JoinSet::new();
    let n = net.clone();
    tries.spawn(async move {
        let addr = discovery::find(id).await?.ok_or(NotOnLan)?;
        Ok((n.connect(addr)?.await?, Via::Direct))
    });
    if !relay.host.is_empty() {
        let (n, relay) = (net.clone(), relay.clone());
        tries.spawn(async move { through_relay(n, id, relay).await });
    }
    let mut why = anyhow!("poste {id} introuvable");
    let all = async {
        while let Some(r) = tries.join_next().await {
            match r {
                Ok(Ok(found)) => return Ok(found),
                Ok(Err(e)) => {
                    log::info!("tentative : {e:#}");
                    // Avec un serveur configuré, c'est sa réponse qui explique l'échec, pas
                    // l'absence du poste sur le réseau local.
                    if !e.is::<NotOnLan>() {
                        why = e;
                    }
                }
                Err(e) => log::warn!("tentative interrompue : {e}"),
            }
        }
        if relay.host.is_empty() {
            bail!(NotOnLan);
        }
        Err(why)
    };
    match tokio::time::timeout(Duration::from_secs(12), all).await {
        Ok(r) => r,
        Err(_) => bail!("le poste {id} ne répond pas"),
    }
}

async fn through_relay(net: Arc<Bound>, id: DeskId, relay: RelayConfig) -> Result<(Connection, Via)> {
    let route = rendezvous::lookup(&net, &relay.host, &relay.key, id).await?;
    let mut tries: JoinSet<Result<(Connection, Via)>> = JoinSet::new();
    for a in route.direct.iter().copied() {
        let net = net.clone();
        tries.spawn(async move { Ok((net.connect(a)?.await?, Via::Direct)) });
    }
    // Le relais part avec un léger retard : à liaison possible, le chemin direct gagne.
    let (n, to, token) = (net.clone(), route.relay, route.token);
    tries.spawn(async move {
        tokio::time::sleep(Duration::from_millis(700)).await;
        tokio::spawn(rendezvous::punch(n.raw.try_clone()?, vec![to], token));
        tokio::time::sleep(Duration::from_millis(60)).await;
        Ok((n.connect(to)?.await?, Via::Relay))
    });
    let mut why = anyhow!("aucun chemin vers le poste");
    while let Some(r) = tries.join_next().await {
        match r? {
            Ok(found) => return Ok(found),
            Err(e) => why = e,
        }
    }
    Err(why)
}

/// Écran distant reconstruit, partagé avec l'affichage.
pub struct Screen {
    dec: Decoder,
    dirty: Vec<Rect>,
    resized: bool,
    pub stats: ScreenStats,
}

#[derive(Clone, Copy, Default, Debug)]
pub struct ScreenStats {
    pub frames: u64,
    pub bytes: u64,
    pub decode: Duration,
}

pub struct Update {
    pub dirty: Vec<Rect>,
    pub resized: bool,
}

impl Screen {
    pub fn size(&self) -> (usize, usize) {
        self.dec.size()
    }
    pub fn pixels(&self) -> &[u8] {
        self.dec.pixels()
    }
    /// Zones modifiées depuis le dernier appel.
    pub fn take_update(&mut self) -> Update {
        Update { dirty: std::mem::take(&mut self.dirty), resized: std::mem::take(&mut self.resized) }
    }
}

pub enum Event {
    /// Une nouvelle image est prête dans [`Session::screen`].
    Frame,
    /// `all` : taille de l'image de tous les écrans réunis, que l'on demande par [`proto::ALL_DISPLAYS`].
    Displays { list: Vec<DisplayInfo>, current: u8, all: Option<(u32, u32)> },
    Cursor(Option<CursorShape>),
    CursorPos { x: u16, y: u16 },
    /// La personne sur place a pris la main, ou l'a rendue.
    LocalControl(bool),
    /// Ce que l'hôte permet, au début puis à chaque changement.
    Rights(Rights),
    /// L'hôte sait montrer l'écran de connexion et transmettre Ctrl+Alt+Suppr.
    Secure(bool),
    /// Cartes réseau de l'hôte, pour le rallumer plus tard par [`discovery::wake`].
    Cards(Vec<Card>),
    Notice(String),
    /// Fichiers copiés sur l'hôte, à demander par [`Session::pull`]. `None` : ils n'y sont plus.
    Offer(Option<Offer>),
    /// Avancée d'un échange lancé par [`Session::push`] ou [`Session::pull`].
    Transfer { id: u32, step: Step },
    /// Fin de session, avec la raison à montrer. `lost` : la liaison a coupé, personne n'y a mis fin.
    Closed { why: String, lost: bool },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Step {
    /// Un autre échange se termine d'abord.
    Waiting,
    Running(Progress),
    Done(Summary),
    Cancelled,
    /// La liaison a coupé : le même échange, relancé, reprendra là où il en était.
    Interrupted,
    Failed(String),
}

enum What {
    Push(Vec<PathBuf>),
    Pull(u32),
}

/// Échanges de fichiers d'une session, l'un après l'autre : à plusieurs, ils iraient moins vite et occuperaient les
/// tampons réservés à l'image.
struct Transfers {
    conn: Connection,
    events: Events,
    clip: Clip,
    turn: Semaphore,
    stops: Mutex<HashMap<u32, oneshot::Sender<()>>>,
}

impl Transfers {
    async fn run(self: Arc<Self>, id: u32, what: What, stop: oneshot::Receiver<()>) {
        let tell = |step| (self.events)(Event::Transfer { id, step });
        let discard = Arc::new(AtomicBool::new(false));
        let work = async {
            let _turn = match self.turn.try_acquire() {
                Ok(t) => t,
                Err(_) => {
                    tell(Step::Waiting);
                    self.turn.acquire().await?
                }
            };
            let (mut tx, mut rx) = self.conn.open_bi().await?;
            let _ = tx.set_priority(files::PRIORITY);
            let show = |p| tell(Step::Running(p));
            let mut cancel = Cancel(&mut tx, &mut rx, true);
            let (tx, rx) = (&mut *cancel.0, &mut *cancel.1);
            let done = match what {
                What::Push(paths) => {
                    files::put(tx, &FileAsk::Push).await?;
                    files::send(tx, rx, paths, show).await?
                }
                What::Pull(offer) => {
                    files::put(tx, &FileAsk::Pull { offer }).await?;
                    let s = files::receive(tx, rx, downloads(), discard.clone(), show).await?;
                    files::done(tx).await?;
                    self.clip.files(s.paths.clone()).await;
                    s
                }
            };
            cancel.2 = false;
            let _ = cancel.0.finish();
            Ok::<_, anyhow::Error>(done)
        };
        let stopped = async {
            if stop.await.is_err() {
                // La session se ferme : l'échange s'arrête de lui-même, comme après une coupure.
                std::future::pending::<()>().await;
            }
            discard.store(true, Ordering::Release);
        };
        let step = tokio::select! {
            r = work => match r {
                Ok(s) => Step::Done(s),
                Err(_) if self.conn.close_reason().is_some() => Step::Interrupted,
                Err(e) if files::refused(&e) => Step::Failed("l'autre poste n'autorise pas l'échange de fichiers".into()),
                Err(e) => Step::Failed(format!("{e:#}")),
            },
            () = stopped => Step::Cancelled,
        };
        self.stops.lock().unwrap().remove(&id);
        tell(step);
    }
}

/// Envoie l'image qui vient d'être copiée ici, sauf si autre chose est copié entre-temps.
async fn push_image(conn: Connection, p: Arc<Picture>, copy: Copy) {
    let work = async {
        let packed = tokio::task::spawn_blocking(move || p.pack()).await??;
        let (mut tx, mut rx) = conn.open_bi().await?;
        let _ = tx.set_priority(files::PRIORITY);
        let mut cancel = Cancel(&mut tx, &mut rx, true);
        files::put(cancel.0, &FileAsk::PushImage).await?;
        files::give_image(cancel.0, &packed).await?;
        cancel.0.finish()?;
        cancel.2 = cancel.0.stopped().await?.is_some();
        Ok::<_, anyhow::Error>(())
    };
    tokio::select! {
        r = work => if let Err(e) = r { log::info!("image non envoyée : {e:#}") },
        () = copy.replaced() => {}
    }
}

/// Récupère l'image qui vient d'être copiée sur l'hôte.
async fn pull_image(conn: Connection, id: u32, clip: Clip, copy: Copy) {
    let work = async {
        let (mut tx, mut rx) = conn.open_bi().await?;
        let mut cancel = Cancel(&mut tx, &mut rx, true);
        files::put(cancel.0, &FileAsk::PullImage(id)).await?;
        let p = files::take_image(cancel.1).await?;
        cancel.2 = false;
        log::info!("{p:?} reçue");
        clip.image(p);
        Ok::<_, anyhow::Error>(())
    };
    tokio::select! {
        r = work => if let Err(e) = r { log::info!("image non reçue : {e:#}") },
        () = copy.replaced() => {}
    }
}

/// Un échange abandonné le dit à l'autre poste, qui efface alors ce qu'il a reçu.
struct Cancel<'a>(&'a mut SendStream, &'a mut RecvStream, bool);

impl Drop for Cancel<'_> {
    fn drop(&mut self) {
        if self.2 {
            let _ = self.0.reset(1u32.into());
            let _ = self.1.stop(1u32.into());
        }
    }
}

/// Le texte copié sur ce poste ne part que pendant un contrôle, et si l'hôte en veut.
#[derive(Default)]
struct Share {
    control: AtomicBool,
    clipboard: AtomicBool,
}

/// Session authentifiée. Se ferme quand la valeur est abandonnée.
pub struct Session {
    pub host_name: String,
    /// Secret accepté par l'hôte, à mémoriser si l'utilisateur le demande.
    pub secret: Secret,
    pub via: Via,
    pub addr: SocketAddr,
    conn: Connection,
    tx: mpsc::UnboundedSender<ClientMsg>,
    screen: Arc<Mutex<Screen>>,
    transfers: Arc<Transfers>,
    /// Derniers fichiers copiés sur ce poste, tant que rien d'autre n'a été copié d'un côté ou de l'autre.
    copied: Arc<Mutex<Option<Vec<PathBuf>>>>,
    share: Arc<Share>,
    ear: Ear,
    rt: tokio::runtime::Handle,
    _net: Arc<Bound>,
}

impl Session {
    /// Envoie des fichiers dans le dossier de réception de l'hôte, prêts à y être collés. Rend le numéro de l'échange.
    pub fn push(&self, paths: Vec<PathBuf>) -> u32 {
        self.transfer(What::Push(paths))
    }

    /// Récupère les fichiers d'une [`Offer`] dans le dossier de réception de ce poste, prêts à être collés.
    pub fn pull(&self, offer: u32) -> u32 {
        self.transfer(What::Pull(offer))
    }

    fn transfer(&self, what: What) -> u32 {
        // Unique dans le programme : une session relancée ne doit pas reprendre le numéro d'un échange interrompu.
        static NEXT: AtomicU32 = AtomicU32::new(1);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let (tx, stop) = oneshot::channel();
        self.transfers.stops.lock().unwrap().insert(id, tx);
        self.rt.spawn(self.transfers.clone().run(id, what, stop));
        id
    }

    pub fn cancel(&self, id: u32) {
        if let Some(stop) = self.transfers.stops.lock().unwrap().remove(&id) {
            let _ = stop.send(());
        }
    }

    /// Fichiers copiés sur ce poste et pas encore envoyés. Ne les rend qu'une fois.
    pub fn take_copied(&self) -> Option<Vec<PathBuf>> {
        self.copied.lock().unwrap().take()
    }

    /// Paquets de son reçus, et retard ajouté pour absorber les irrégularités du réseau, en ms.
    pub fn sound(&self) -> (u64, usize) {
        self.ear.stats()
    }

    /// Demande l'écran, dans une session ouverte pour des fichiers.
    pub fn take_control(&self) {
        self.share.control.store(true, Ordering::Relaxed);
        self.send(ClientMsg::Control);
    }

    pub fn send(&self, m: ClientMsg) {
        let _ = self.tx.send(m);
    }

    pub fn screen(&self) -> MutexGuard<'_, Screen> {
        self.screen.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn rtt(&self) -> Duration {
        self.conn.rtt()
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.conn.close(0u32.into(), b"");
    }
}

impl Link {
    /// Authentifie puis démarre la session. `events` est appelé depuis des threads internes.
    pub async fn login(
        self,
        name: &str,
        credential: Credential,
        purpose: Purpose,
        events: impl Fn(Event) + Send + Sync + 'static,
    ) -> Result<Session, LoginError> {
        let (mut tx, mut rx) = self.conn.open_bi().await?;
        let (host_name, secret) = auth::login(&self.conn, &mut tx, &mut rx, name, credential, purpose).await?;
        let events: Arc<dyn Fn(Event) + Send + Sync> = Arc::new(events);
        let (out, out_rx) = mpsc::unbounded_channel();
        let dec = Decoder::new()?;
        let screen =
            Arc::new(Mutex::new(Screen { dec, dirty: Vec::new(), resized: false, stats: ScreenStats::default() }));
        let copied = Arc::new(Mutex::new(None));
        let share = Arc::new(Share::default());
        let ear = Ear::default();
        let copies = Copies::default();
        share.control.store(purpose != Purpose::Files, Ordering::Relaxed);
        let clip = {
            let (out, copied, share, copies) = (out.downgrade(), copied.clone(), share.clone(), copies.clone());
            let (conn, rt) = (self.conn.clone(), tokio::runtime::Handle::current());
            clip::spawn(move |i| {
                let copy = copies.another();
                *copied.lock().unwrap() = None;
                let may = share.control.load(Ordering::Relaxed) && share.clipboard.load(Ordering::Relaxed);
                match i {
                    Item::Files(f) => *copied.lock().unwrap() = Some(f),
                    Item::Text(t) if may => {
                        if let Some(out) = out.upgrade() {
                            let _ = out.send(ClientMsg::Clipboard(t));
                        }
                    }
                    Item::Image(p) if may => drop(rt.spawn(push_image(conn.clone(), p, copy))),
                    Item::Text(_) | Item::Image(_) | Item::Other => {}
                }
            })
        };
        let transfers = Arc::new(Transfers {
            conn: self.conn.clone(),
            events: events.clone(),
            clip: clip.clone(),
            turn: Semaphore::new(1),
            stops: Default::default(),
        });
        tokio::spawn(run(self.conn.clone(), tx, rx, out.clone(), out_rx, screen.clone(), events, clip, copied.clone(), copies, share.clone(), ear.clone()));
        Ok(Session {
            host_name,
            secret,
            via: self.via,
            addr: self.addr,
            conn: self.conn,
            tx: out,
            screen,
            transfers,
            copied,
            share,
            ear,
            rt: tokio::runtime::Handle::current(),
            _net: self._net,
        })
    }
}

type Events = Arc<dyn Fn(Event) + Send + Sync>;

#[allow(clippy::too_many_arguments)]
async fn run(
    conn: Connection,
    _login: SendStream,
    mut rx: RecvStream,
    out: mpsc::UnboundedSender<ClientMsg>,
    mut out_rx: mpsc::UnboundedReceiver<ClientMsg>,
    screen: Arc<Mutex<Screen>>,
    events: Events,
    clip: Clip,
    copied: Arc<Mutex<Option<Vec<PathBuf>>>>,
    copies: Copies,
    share: Arc<Share>,
    ear: Ear,
) {
    let _boost = vifdesk_platform::Boost::new();
    let (packets, packets_rx) = std::sync::mpsc::channel::<Vec<u8>>();
    let decoder = {
        let (screen, events, out) = (screen, events.clone(), out.clone());
        std::thread::Builder::new()
            .name("vifdesk-decode".into())
            .spawn(move || decode_loop(packets_rx, &screen, &events, &out))
            .expect("création de thread")
    };
    drop(out);
    let writer = async {
        // Touches, gestes et accusés de réception ont leur propre flux, protégé des pertes comme les images.
        let mut tx = rescue::Tx::new(conn.clone(), conn.open_uni().await?);
        let mut batch = Vec::new();
        while let Some(m) = out_rx.recv().await {
            batch.push(m);
            while let Ok(m) = out_rx.try_recv() {
                batch.push(m);
            }
            let mut buf = Vec::new();
            for (i, m) in batch.iter().enumerate() {
                // Deux déplacements de souris consécutifs : seul le dernier compte.
                let skip = matches!((m, batch.get(i + 1)), (ClientMsg::MouseMove { .. }, Some(ClientMsg::MouseMove { .. })));
                if !skip {
                    buf.extend_from_slice(&proto::frame(m)?);
                }
            }
            batch.clear();
            tx.send(&buf).await?;
        }
        Ok::<_, anyhow::Error>(())
    };
    let images = async {
        let player = ear.clone();
        let mut s = rescue::Rx::new(conn.clone(), MAX_VIDEO_MSG).on_aside(move |p| player.packet(p));
        loop {
            if packets.send(s.recv().await?).is_err() {
                bail!("image illisible");
            }
        }
        #[allow(unreachable_code)]
        Ok::<_, anyhow::Error>(())
    };
    let reader = async {
        loop {
            let m = match proto::parse(&proto::recv_bytes(&mut rx, MAX_CONTROL_MSG).await?) {
                Ok(m) => m,
                Err(e) => {
                    // Sans doute un hôte plus récent.
                    log::debug!("message inconnu : {e:#}");
                    continue;
                }
            };
            match m {
                HostMsg::Displays { list, current, all } => events(Event::Displays { list, current, all }),
                HostMsg::Cursor(s) => events(Event::Cursor(s.filter(CursorShape::is_valid))),
                HostMsg::CursorPos { x, y } => events(Event::CursorPos { x, y }),
                HostMsg::Clipboard(t) if t.len() <= MAX_CLIPBOARD => {
                    *copied.lock().unwrap() = None;
                    copies.another();
                    clip.text(t);
                }
                HostMsg::Clipboard(_) => {}
                HostMsg::Image(id) => {
                    *copied.lock().unwrap() = None;
                    tokio::spawn(pull_image(conn.clone(), id, clip.clone(), copies.another()));
                }
                HostMsg::Files(o) => {
                    *copied.lock().unwrap() = None;
                    let shown = |n: &String| n.chars().filter(|c| !c.is_control()).take(100).collect();
                    events(Event::Offer(o.map(|o| Offer { names: o.names.iter().take(3).map(shown).collect(), ..o })));
                }
                HostMsg::LocalControl(on) => events(Event::LocalControl(on)),
                HostMsg::Rights(r) => {
                    share.clipboard.store(r.clipboard, Ordering::Relaxed);
                    events(Event::Rights(r));
                }
                HostMsg::Secure(on) => events(Event::Secure(on)),
                HostMsg::Cards(mut c) => {
                    c.truncate(MAX_CARDS);
                    events(Event::Cards(c));
                }
                HostMsg::Notice(t) => events(Event::Notice(t.chars().filter(|c| !c.is_control()).take(300).collect())),
            }
        }
        #[allow(unreachable_code)]
        Ok::<_, anyhow::Error>(())
    };
    let end = tokio::select! {
        r = writer => r,
        r = images => r,
        r = reader => r,
    };
    use vifdesk_core::quinn::ConnectionError as E;
    let reason = conn.close_reason();
    let moved = |c: u64| c == crate::host::HANDED_OVER as u64;
    let lost = matches!(&reason, Some(E::TimedOut | E::Reset))
        || matches!(&reason, Some(E::ApplicationClosed(c)) if moved(c.error_code.into_inner()));
    let why = match reason {
        Some(E::ApplicationClosed(c)) if !c.reason.is_empty() => String::from_utf8_lossy(&c.reason).into_owned(),
        Some(E::ApplicationClosed(_)) => "session terminée par le poste distant".into(),
        Some(E::TimedOut) => "le poste distant ne répond plus".into(),
        Some(E::LocallyClosed) => String::new(),
        Some(e) => e.to_string(),
        None => end.err().map(|e| format!("{e:#}")).unwrap_or_default(),
    };
    conn.close(0u32.into(), b"");
    ear.stop();
    drop(packets);
    let _ = tokio::task::spawn_blocking(move || decoder.join()).await;
    events(Event::Closed { why, lost });
}

fn decode_loop(
    rx: std::sync::mpsc::Receiver<Vec<u8>>,
    screen: &Mutex<Screen>,
    events: &Events,
    out: &mpsc::UnboundedSender<ClientMsg>,
) {
    for p in rx {
        let t = std::time::Instant::now();
        let mut s = screen.lock().unwrap_or_else(|e| e.into_inner());
        match s.dec.decode(&p) {
            Ok(d) => {
                s.stats.frames += 1;
                s.stats.bytes += p.len() as u64;
                s.stats.decode += t.elapsed();
                s.resized |= d.resized;
                s.dirty.extend(d.dirty);
                if s.dirty.len() > 2048 {
                    // L'affichage est en pause (fenêtre réduite) : on ne garde qu'un rectangle global.
                    let all = s.dirty.iter().fold(Rect::new(0, 0, 0, 0), |a, r| a.union(r));
                    s.dirty = vec![all];
                }
                drop(s);
                let _ = out.send(ClientMsg::FrameAck { seq: d.seq });
                events(Event::Frame);
            }
            Err(e) => {
                log::error!("image illisible : {e:#}");
                return;
            }
        }
    }
}
