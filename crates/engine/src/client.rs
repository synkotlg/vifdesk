//! Côté poste qui prend le contrôle.

use crate::{clip, discovery, door, rendezvous};
use anyhow::{anyhow, bail, ensure, Result};
use std::net::{SocketAddr, SocketAddrV4};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use vifdesk_core::auth::{self, Credential, LoginError, Secret};
use vifdesk_core::codec::{Decoder, Rect};
use vifdesk_core::proto::{
    self, ClientMsg, CursorShape, DeskId, DisplayInfo, HostMsg, HOST_PORT, MAX_CLIPBOARD, MAX_CONTROL_MSG, MAX_VIDEO_MSG,
};
use vifdesk_core::quic::{self, Bound};
use vifdesk_core::quinn::{Connection, RecvStream, SendStream};
use vifdesk_core::rescue;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    Id(DeskId),
    Addr(String),
    /// Invitation donnée par un hôte qui n'a rien ouvert sur sa box.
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

/// Établit la liaison par le chemin le plus rapide : réseau local, direct à travers les box, relais.
/// `me` : identifiant de ce poste ; `tell` reçoit le code à donner à l'hôte, si une invitation en demande un.
pub async fn dial(target: &Target, relay: &RelayConfig, me: DeskId, tell: impl Fn(String)) -> Result<Link> {
    if let Target::Invite(to) = target {
        let (net, conn) = door::enter(me, *to, tell).await?;
        return Ok(Link { addr: conn.remote_address(), conn, via: Via::Direct, _net: net });
    }
    let net = Arc::new(quic::bind(0, None)?);
    let (conn, via) = match target {
        Target::Addr(a) => {
            let addr = rendezvous::resolve(a, HOST_PORT).await?;
            let c = tokio::time::timeout(Duration::from_secs(8), net.connect(addr)?).await;
            let c = c.map_err(|_| anyhow!(
                "aucune réponse de {addr}. Sur l'autre poste, Vifdesk doit être ouvert et afficher cette même adresse, port compris. \
                 Sinon, y cocher « Héberger l'accès par Internet » et saisir ici son code d'invitation, qui ne demande rien à la box. \
                 Si les deux postes sont derrière la même box, utiliser son identifiant à 9 chiffres."
            ))?;
            (c?, Via::Direct)
        }
        Target::Id(id) => by_id(&net, *id, relay).await?,
        Target::Invite(_) => unreachable!("traité plus haut"),
    };
    Ok(Link { addr: conn.remote_address(), conn, via, _net: net })
}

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
            bail!("poste {id} introuvable sur le réseau local ; pour l'atteindre par Internet, saisir son code d'invitation");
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
    Displays { list: Vec<DisplayInfo>, current: usize },
    Cursor(Option<CursorShape>),
    CursorPos { x: u16, y: u16 },
    /// La personne sur place a pris la main, ou l'a rendue.
    LocalControl(bool),
    Notice(String),
    /// Fin de session, avec la raison à montrer.
    Closed(String),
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
    _net: Arc<Bound>,
}

impl Session {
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
        events: impl Fn(Event) + Send + Sync + 'static,
    ) -> Result<Session, LoginError> {
        let (mut tx, mut rx) = self.conn.open_bi().await?;
        let (host_name, secret) = auth::login(&self.conn, &mut tx, &mut rx, name, credential).await?;
        let events: Arc<dyn Fn(Event) + Send + Sync> = Arc::new(events);
        let (out, out_rx) = mpsc::unbounded_channel();
        let dec = Decoder::new()?;
        let screen =
            Arc::new(Mutex::new(Screen { dec, dirty: Vec::new(), resized: false, stats: ScreenStats::default() }));
        tokio::spawn(run(self.conn.clone(), tx, rx, out.clone(), out_rx, screen.clone(), events));
        Ok(Session { host_name, secret, via: self.via, addr: self.addr, conn: self.conn, tx: out, screen, _net: self._net })
    }
}

type Events = Arc<dyn Fn(Event) + Send + Sync>;

async fn run(
    conn: Connection,
    _login: SendStream,
    mut rx: RecvStream,
    out: mpsc::UnboundedSender<ClientMsg>,
    mut out_rx: mpsc::UnboundedReceiver<ClientMsg>,
    screen: Arc<Mutex<Screen>>,
    events: Events,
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
    let clip = {
        let out = out.downgrade();
        clip::spawn(move |t| {
            if let Some(out) = out.upgrade() {
                let _ = out.send(ClientMsg::Clipboard(t));
            }
        })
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
        let mut s = rescue::Rx::new(conn.clone(), conn.accept_uni().await?, MAX_VIDEO_MSG);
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
            match proto::recv::<HostMsg>(&mut rx, MAX_CONTROL_MSG).await? {
                HostMsg::Displays { list, current } => events(Event::Displays { list, current: current as usize }),
                HostMsg::Cursor(s) => events(Event::Cursor(s.filter(CursorShape::is_valid))),
                HostMsg::CursorPos { x, y } => events(Event::CursorPos { x, y }),
                HostMsg::Clipboard(t) if t.len() <= MAX_CLIPBOARD => drop(clip.send(t)),
                HostMsg::Clipboard(_) => {}
                HostMsg::LocalControl(on) => events(Event::LocalControl(on)),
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
    let why = match conn.close_reason() {
        Some(E::ApplicationClosed(c)) if !c.reason.is_empty() => String::from_utf8_lossy(&c.reason).into_owned(),
        Some(E::ApplicationClosed(_)) => "session terminée par le poste distant".into(),
        Some(E::TimedOut) => "le poste distant ne répond plus".into(),
        Some(E::LocallyClosed) => String::new(),
        Some(e) => e.to_string(),
        None => end.err().map(|e| format!("{e:#}")).unwrap_or_default(),
    };
    conn.close(0u32.into(), b"");
    drop(packets);
    let _ = tokio::task::spawn_blocking(move || decoder.join()).await;
    events(Event::Closed(why));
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
