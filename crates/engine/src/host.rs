//! Côté poste contrôlé.

use crate::flow::{Credit, Effort, Flow, Path, Rate};
use crate::hosting::{self, Hosting};
use crate::door::{self, Door, Invite};
use crate::clip::Item;
use crate::directory::{self, Listing, Whereabouts};
use crate::{clip, discovery, files, listen, rendezvous};
use anyhow::{Context, Result};
use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddr, SocketAddrV4};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch};
use vifdesk_core::auth::{self, Secret, Throttle, WrongPassword};
use vifdesk_core::codec::{EncodeParams, Encoder, FrameRef, Half};
use vifdesk_core::proto::{
    self, ClientMsg, DeskId, DisplayInfo, FileAsk, HostMsg, Tool, Verdict, MAX_CLIPBOARD, MAX_CONTROL_MSG, MAX_POINTS, PEN_COLOR,
};
use vifdesk_core::quic::{Bound, Identity};
use vifdesk_core::quinn::{Connection, Incoming, RecvStream, SendStream};
use vifdesk_core::rescue;
use vifdesk_platform::files::downloads;
use vifdesk_platform::{self as platform, board::Board, presence::Presence, Capture, Display, Input};

const MAX_SESSIONS: usize = 4;
const LOGIN_TIMEOUT: Duration = Duration::from_secs(20);
/// Une box qui ouvre le port elle-même répond bien avant. Les autres font attendre dix secondes.
const DOOR_AFTER: Duration = Duration::from_millis(1200);
/// Connexions en cours d'authentification acceptées en même temps.
const MAX_PENDING: usize = 16;

pub struct HostOptions {
    pub name: String,
    pub id: DeskId,
    pub identity: Identity,
    pub port: u16,
    /// Mots de passe acceptés.
    pub secrets: Vec<Secret>,
    pub relay: String,
    pub relay_key: String,
    /// Ouvrir un port sur la box pour être joignable par Internet sans serveur.
    pub internet: bool,
    /// Où noter l'adresse de ce poste que vise la règle de la box.
    pub memo: Option<PathBuf>,
    /// Où retenir des machines de l'annuaire public.
    pub peers: Option<PathBuf>,
    /// Invités déjà venus, qui entrent sans nouveau code.
    pub guests: Vec<SocketAddrV4>,
}

#[derive(Clone, Debug)]
pub enum HostEvent {
    /// Joignable par identifiant via le serveur de mise en relation, ou plus.
    Relay { online: bool, detail: String },
    /// Accès par Internet hébergé par ce poste.
    Internet(Hosting),
    /// L'identifiant suffit pour entrer par Internet, ou non.
    Listing(Listing),
    /// Code à donner pour entrer sans toucher à la box.
    Invite(Invite),
    /// Invité à garder dans [`HostOptions::guests`].
    Guest(SocketAddrV4),
    SessionStarted { session: u32, name: String, addr: SocketAddr },
    /// Fichiers envoyés par le client, rangés dans le dossier de réception.
    Received { session: u32, count: usize, first: PathBuf },
    SessionEnded { session: u32 },
}

type Events = Arc<dyn Fn(HostEvent) + Send + Sync>;

struct OpenDoor {
    door: Arc<Door>,
    tasks: [tokio::task::JoinHandle<()>; 2],
}

struct Shared {
    name: String,
    secrets: RwLock<Vec<Secret>>,
    throttle: Mutex<Throttle>,
    sessions: Mutex<BTreeMap<u32, Connection>>,
    next: AtomicU32,
    pending: AtomicUsize,
    /// Threads d'injection en vie : chacun relâche ses touches avant de finir.
    inputs: Arc<AtomicUsize>,
    local: Arc<Local>,
    hosting: Mutex<Option<hosting::Handle>>,
    /// Tentatives reçues d'Internet, réussies ou non.
    outside: AtomicU32,
    /// Accès par Internet demandé.
    internet: AtomicBool,
    /// La box a ouvert le port : l'invitation est inutile.
    opened: AtomicBool,
    door: Mutex<Option<OpenDoor>>,
    /// Adresses à inscrire dans l'annuaire, et ce qui les y tient à jour.
    places: watch::Sender<Whereabouts>,
    listing: Mutex<Option<tokio::task::JoinHandle<()>>>,
    listed: Mutex<Option<Listing>>,
    /// Invités annoncés par l'annuaire.
    calls: AtomicU32,
    guests: Mutex<Vec<SocketAddrV4>>,
    /// Faux avec un serveur de mise en relation : on peut alors entrer sans port ouvert.
    alone: bool,
    events: Events,
}

/// Hôte en fonctionnement. S'arrête quand la valeur est abandonnée.
pub struct Host {
    shared: Arc<Shared>,
    port: u16,
    /// Port extérieur souhaité, et identifiant pour en choisir un autre s'il est pris.
    wanted: (u16, DeskId),
    /// Empreinte du certificat de ce poste.
    me: [u8; 32],
    memo: Option<PathBuf>,
    peers: Option<PathBuf>,
    id: DeskId,
    identity: Identity,
    rt: tokio::runtime::Handle,
    tasks: Vec<tokio::task::JoinHandle<()>>,
    net: Arc<Bound>,
}

impl Host {
    /// Doit être appelé dans un contexte tokio.
    pub fn start(o: HostOptions, events: impl Fn(HostEvent) + Send + Sync + 'static) -> Result<Self> {
        let net = Arc::new(listen(o.port, Some(&o.identity))?);
        let port = net.endpoint.local_addr()?.port();
        let shared = Arc::new(Shared {
            name: o.name,
            secrets: RwLock::new(o.secrets),
            throttle: Mutex::default(),
            sessions: Mutex::default(),
            next: AtomicU32::new(1),
            pending: AtomicUsize::new(0),
            inputs: Arc::default(),
            local: Arc::default(),
            hosting: Mutex::default(),
            outside: AtomicU32::new(0),
            internet: AtomicBool::new(false),
            opened: AtomicBool::new(false),
            door: Mutex::default(),
            places: watch::Sender::default(),
            listing: Mutex::default(),
            listed: Mutex::default(),
            calls: AtomicU32::new(0),
            guests: Mutex::new(o.guests),
            alone: o.relay.is_empty(),
            events: Arc::new(events),
        });
        let mut tasks = vec![tokio::spawn(accept_loop(net.clone(), shared.clone(), None))];
        let id = o.id;
        tasks.push(tokio::spawn(async move {
            if let Err(e) = discovery::answer(id, port).await {
                log::warn!("recherche locale indisponible : {e:#}");
            }
        }));
        if !o.relay.is_empty() {
            tasks.push(tokio::spawn(relay_loop(net.clone(), shared.clone(), o.relay, o.relay_key, id)));
        }
        let wanted = (if o.port == 0 { port } else { o.port }, id);
        let host = Self { shared, port, wanted, me: o.identity.fingerprint(), memo: o.memo, peers: o.peers, id, identity: o.identity, rt: tokio::runtime::Handle::current(), tasks, net };
        host.set_internet(o.internet);
        Ok(host)
    }

    /// Ouvre ou referme l'accès par Internet, sans interrompre les sessions en cours.
    pub fn set_internet(&self, on: bool) {
        let mut h = self.shared.hosting.lock().unwrap();
        if on != h.is_some() {
            self.shared.internet.store(on, Ordering::Release);
            let (port, id) = self.wanted;
            self.shared.opened.store(false, Ordering::Release);
            if on {
                let (shared, me, identity) = (Arc::downgrade(&self.shared), self.id, self.identity.clone());
                self.rt.spawn(async move {
                    tokio::time::sleep(DOOR_AFTER).await;
                    let Some(shared) = shared.upgrade() else { return };
                    // Un invité déjà venu compte sur son code, même si la box ouvre maintenant le port.
                    if !shared.opened.load(Ordering::Acquire) || !shared.guests.lock().unwrap().is_empty() {
                        open_door(&shared, me, &identity);
                    }
                });
            }
            let (shared, rt, me, identity) = (Arc::downgrade(&self.shared), self.rt.clone(), self.id, self.identity.clone());
            let report = move |s: Hosting| {
                let Some(shared) = shared.upgrade() else { return };
                let open = s.address();
                shared.places.send_if_modified(|p| std::mem::replace(&mut p.open, open) != open);
                match s {
                    Hosting::Opening => {}
                    Hosting::Open(_) => {
                        shared.opened.store(true, Ordering::Release);
                        if shared.guests.lock().unwrap().is_empty() {
                            close_door(&shared);
                        }
                    }
                    Hosting::Unsure { .. } | Hosting::Failed(_) => {
                        shared.opened.store(false, Ordering::Release);
                        let _guard = rt.enter();
                        open_door(&shared, me, &identity);
                    }
                }
                (shared.events)(HostEvent::Internet(s));
            };
            if on {
                let (w, w2) = (Arc::downgrade(&self.shared), Arc::downgrade(&self.shared));
                let call = move |at| {
                    let Some(shared) = w.upgrade() else { return };
                    shared.calls.fetch_add(1, Ordering::Relaxed);
                    let door = shared.door.lock().unwrap().as_ref().map(|d| d.door.clone());
                    if let Some(d) = door {
                        d.call(at);
                    }
                };
                let tell = move |l: Listing| {
                    let Some(shared) = w2.upgrade() else { return };
                    *shared.listed.lock().unwrap() = Some(l.clone());
                    (shared.events)(HostEvent::Listing(l));
                };
                let work = directory::serve(self.id, self.peers.clone(), self.shared.places.subscribe(), call, tell);
                let task = self.rt.spawn(async move {
                    if let Err(e) = work.await {
                        log::warn!("annuaire arrêté : {e:#}");
                    }
                });
                *self.shared.listing.lock().unwrap() = Some(task);
            } else {
                close_door(&self.shared);
                unlist(&self.shared);
            }
            *h = on.then(|| hosting::Handle::start(self.port, port, id.number(), self.me, self.memo.clone(), report));
        }
    }

    /// Laisse entrer le poste qui affiche ce code.
    pub fn let_in(&self, code: &str) -> Result<()> {
        let door = self.shared.door.lock().unwrap().as_ref().map(|d| d.door.clone());
        door.context("L'accès par Internet n'est pas prêt : réessayez dans un instant.")?.let_in(code)
    }

    /// Vérifie tout de suite l'accès par Internet, par exemple après un réglage de la box.
    pub fn check_internet(&self) {
        if let Some(h) = &*self.shared.hosting.lock().unwrap() {
            h.check();
        }
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// Ce qu'il faut savoir pour comprendre pourquoi personne n'entre. Aucun mot de passe.
    pub fn diagnostic(&self) -> String {
        let steps = self.shared.hosting.lock().unwrap().as_ref().map(hosting::Handle::steps).unwrap_or_default();
        format!(
            "port de ce PC : {} (souhaité : {})\ntentatives reçues d'Internet : {}\ninvitation : {}, {} poste(s) déjà venu(s)\n\
             annuaire : {}, {} demande(s) d'entrée\n{}",
            self.port,
            self.wanted.0,
            self.shared.outside.load(Ordering::Relaxed),
            if self.shared.door.lock().unwrap().is_some() { "prête" } else { "non" },
            self.shared.guests.lock().unwrap().len(),
            match &*self.shared.listed.lock().unwrap() {
                Some(Listing::Listed) => "inscrit",
                Some(Listing::Unlisted(why)) => why,
                None => "non",
            },
            self.shared.calls.load(Ordering::Relaxed),
            steps.join("\n"),
        )
    }

    pub fn set_secrets(&self, s: Vec<Secret>) {
        *self.shared.secrets.write().unwrap() = s;
    }

    pub fn disconnect(&self, session: u32) {
        if let Some(c) = self.shared.sessions.lock().unwrap().get(&session) {
            c.close(0u32.into(), "session fermée par l'hôte".as_bytes());
        }
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        self.tasks.iter().for_each(|t| t.abort());
        self.shared.internet.store(false, Ordering::Release);
        close_door(&self.shared);
        unlist(&self.shared);
        self.net.endpoint.close(0u32.into(), "hôte arrêté".as_bytes());
        // Quitter tout de suite laisserait enfoncées les touches tenues par un client.
        let end = Instant::now() + Duration::from_millis(500);
        while self.shared.inputs.load(Ordering::Acquire) > 0 && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(5));
        }
        if let Some(h) = self.shared.hosting.lock().unwrap().take() {
            h.close(Duration::from_secs(1));
        }
    }
}

async fn relay_loop(net: Arc<Bound>, shared: Arc<Shared>, relay: String, key: String, id: DeskId) {
    let mut delay = 2;
    loop {
        let ready = std::sync::atomic::AtomicBool::new(false);
        let on_ready = || {
            ready.store(true, Ordering::Relaxed);
            (shared.events)(HostEvent::Relay { online: true, detail: String::new() });
        };
        let r = rendezvous::serve(&net, &relay, &key, id, on_ready).await;
        let detail = r.err().map(|e| format!("{e:#}")).unwrap_or_default();
        log::warn!("mise en relation : {detail}");
        (shared.events)(HostEvent::Relay { online: false, detail });
        delay = if ready.load(Ordering::Relaxed) { 2 } else { (delay * 2).min(60) };
        tokio::time::sleep(Duration::from_secs(delay)).await;
    }
}

fn open_door(shared: &Arc<Shared>, me: DeskId, identity: &Identity) {
    let mut d = shared.door.lock().unwrap();
    if d.is_some() || !shared.internet.load(Ordering::Acquire) {
        return;
    }
    let guests = shared.guests.lock().unwrap().clone();
    match Door::open(me, identity, &guests) {
        Ok(door) => {
            let door = Arc::new(door);
            let (keeper, events) = (door.clone(), shared.events.clone());
            let weak = Arc::downgrade(shared);
            let keep = tokio::spawn(async move {
                let tell = |i: Invite| {
                    if let Some(shared) = weak.upgrade() {
                        let at = i.address();
                        shared.places.send_if_modified(|p| std::mem::replace(&mut p.door, at) != at);
                    }
                    events(HostEvent::Invite(i));
                };
                keeper.run(tell).await
            });
            let accept = tokio::spawn(accept_loop(door.net.clone(), shared.clone(), Some(door.clone())));
            *d = Some(OpenDoor { door, tasks: [keep, accept] });
        }
        Err(e) => (shared.events)(HostEvent::Invite(Invite::Closed(format!("{e:#}")))),
    }
}

fn close_door(shared: &Shared) {
    if let Some(OpenDoor { door, tasks }) = shared.door.lock().unwrap().take() {
        tasks.iter().for_each(|t| t.abort());
        shared.places.send_if_modified(|p| p.door.take().is_some());
        door.net.endpoint.close(0u32.into(), "accès par Internet arrêté".as_bytes());
    }
}

fn unlist(shared: &Shared) {
    if let Some(t) = shared.listing.lock().unwrap().take() {
        t.abort();
    }
    *shared.listed.lock().unwrap() = None;
    shared.places.send_replace(Whereabouts::default());
}

/// `door` : entrée par invitation, qui ne dit rien de la box.
async fn accept_loop(net: Arc<Bound>, shared: Arc<Shared>, door: Option<Arc<Door>>) {
    while let Some(inc) = net.endpoint.accept().await {
        if shared.pending.load(Ordering::Relaxed) >= MAX_PENDING {
            inc.refuse();
            continue;
        }
        shared.pending.fetch_add(1, Ordering::Relaxed);
        let (shared, door) = (shared.clone(), door.clone());
        tokio::spawn(async move {
            let addr = inc.remote_address();
            let login = tokio::time::timeout(LOGIN_TIMEOUT, admit(inc, &shared, door.is_some())).await;
            shared.pending.fetch_sub(1, Ordering::Relaxed);
            match login {
                Ok(Ok(Some((conn, name, tx, rx)))) => {
                    if let (Some(d), Some(at)) = (door, door::guest_of(&conn)) {
                        d.entered(at);
                        let mut g = shared.guests.lock().unwrap();
                        g.retain(|g| *g != at);
                        g.insert(0, at);
                        g.truncate(door::MAX_GUESTS);
                        drop(g);
                        (shared.events)(HostEvent::Guest(at));
                    }
                    session(conn, name, tx, rx, &shared).await
                }
                Ok(Ok(None)) => {}
                Ok(Err(e)) => log::info!("connexion de {addr} refusée : {e:#}"),
                Err(_) => log::info!("connexion de {addr} abandonnée : délai dépassé"),
            }
        });
    }
}

async fn admit(inc: Incoming, shared: &Shared, by_door: bool) -> Result<Option<(Connection, String, SendStream, RecvStream)>> {
    // Le client doit d'abord prouver qu'il reçoit bien à cette adresse : on ne peut donc pas bloquer
    // quelqu'un d'autre en usurpant la sienne.
    if !inc.remote_address_validated() {
        if !by_door && matches!(inc.remote_address().ip(), IpAddr::V4(ip) if hosting::is_public(ip)) {
            shared.outside.fetch_add(1, Ordering::Relaxed);
        }
        let _ = inc.retry();
        return Ok(None);
    }
    let conn = inc.await?;
    let ip = conn.remote_address().ip();
    if shared.alone && !by_door && matches!(ip, IpAddr::V4(ip) if hosting::is_public(ip)) {
        if let Some(h) = &*shared.hosting.lock().unwrap() {
            h.reached();
        }
    }
    let (mut tx, mut rx) = conn.accept_bi().await?;
    let refuse = {
        let mut t = shared.throttle.lock().unwrap();
        let now = Instant::now();
        let secs = t.wait_secs(ip, now);
        if secs > 0 {
            Some(Verdict::Locked { secs })
        } else if shared.sessions.lock().unwrap().len() >= MAX_SESSIONS {
            Some(Verdict::Busy)
        } else {
            t.attempt(ip, now);
            None
        }
    };
    if let Some(v) = refuse {
        // Le client attend d'abord un défi : on lui en donne un, factice, avant le refus.
        let _: proto::Hello = proto::recv(&mut rx, 4096).await?;
        auth::reject(&mut tx, &mut rx, &shared.name, v.clone()).await?;
        let _ = tokio::time::timeout(Duration::from_secs(2), conn.closed()).await;
        anyhow::bail!("{v:?}");
    }
    let secrets = shared.secrets.read().unwrap().clone();
    match auth::accept(&conn, &mut tx, &mut rx, &shared.name, &secrets).await {
        Ok(name) => {
            shared.throttle.lock().unwrap().success(ip);
            Ok(Some((conn, name, tx, rx)))
        }
        Err(e) => {
            if !e.is::<WrongPassword>() {
                log::debug!("authentification interrompue : {e:#}");
            }
            // Laisse au client le temps de lire le refus.
            let _ = tokio::time::timeout(Duration::from_secs(2), conn.closed()).await;
            Err(e)
        }
    }
}

/// État de la souris partagé entre l'injection et le suivi du curseur.
#[derive(Default)]
struct Pointer {
    /// Écran affiché par le client.
    display: Mutex<Option<Display>>,
    /// Dernière position imposée par le client, et son heure.
    injected: Mutex<Option<((i32, i32), Instant)>>,
}

async fn session(conn: Connection, name: String, mut tx: SendStream, _login: RecvStream, shared: &Arc<Shared>) {
    let session = shared.next.fetch_add(1, Ordering::Relaxed);
    shared.sessions.lock().unwrap().insert(session, conn.clone());
    let addr = conn.remote_address();
    log::info!("session {session} : {name} ({addr})");
    (shared.events)(HostEvent::SessionStarted { session, name, addr });

    let flow = Arc::new(Flow::default());
    let pointer = Arc::new(Pointer::default());
    let (ctl, mut ctl_rx) = mpsc::unbounded_channel::<HostMsg>();
    let (video, video_rx) = mpsc::channel::<Vec<u8>>(1);

    // Fichiers copiés ici, que le client peut demander, et leur numéro.
    let copied = Arc::new(Mutex::new((0u32, Vec::new())));
    let clip = {
        let (ctl, copied) = (ctl.clone(), copied.clone());
        clip::spawn(move |i| {
            let mut c = copied.lock().unwrap();
            let had = !std::mem::take(&mut c.1).is_empty();
            let files = match i {
                Item::Files(f) => {
                    let o = files::offer(c.0 + 1, &f);
                    *c = (o.id, f);
                    Some(o)
                }
                Item::Text(t) => {
                    let _ = ctl.send(HostMsg::Clipboard(t));
                    None
                }
                Item::Other => None,
            };
            if files.is_some() || had {
                let _ = ctl.send(HostMsg::Files(files));
            }
        })
    };
    let screen = {
        let (flow, pointer, ctl, conn) = (flow.clone(), pointer.clone(), ctl.clone(), conn.clone());
        std::thread::Builder::new()
            .name("vifdesk-video".into())
            .spawn(move || {
                let mut s = Screen { flow, pointer, ctl, conn, video };
                if let Err(e) = s.run() {
                    log::error!("capture arrêtée : {e:#}");
                    s.conn.close(1u32.into(), format!("capture d'écran impossible : {e:#}").as_bytes());
                }
            })
            .expect("création de thread")
    };
    let (input, input_rx) = std::sync::mpsc::channel::<Action>();
    {
        let (pointer, ctl, alive, local, tx) =
            (pointer.clone(), ctl.clone(), shared.inputs.clone(), shared.local.clone(), input.clone());
        alive.fetch_add(1, Ordering::AcqRel);
        std::thread::Builder::new()
            .name("vifdesk-input".into())
            .spawn(move || {
                local.join(session, tx);
                input_loop(input_rx, &pointer, &ctl, &local);
                local.leave(session);
                alive.fetch_sub(1, Ordering::AcqRel);
            })
            .expect("création de thread");
    }

    // Le contrôle passe toujours avant l'image.
    let _ = tx.set_priority(10);
    let writer = async {
        while let Some(m) = ctl_rx.recv().await {
            proto::send(&mut tx, &m).await?;
        }
        Ok::<_, anyhow::Error>(())
    };
    let images = async {
        let mut s = rescue::Tx::new(conn.clone(), conn.open_uni().await?);
        let mut rx = video_rx;
        while let Some(p) = rx.recv().await {
            s.send(&p).await?;
        }
        Ok::<_, anyhow::Error>(())
    };
    let reader = async {
        let mut board = None;
        let mut rx = rescue::Rx::new(conn.clone(), conn.accept_uni().await?, MAX_CONTROL_MSG);
        loop {
            match proto::parse(&rx.recv().await?)? {
                ClientMsg::FrameAck { seq } => flow.ack(seq),
                ClientMsg::Settings(s) => flow.set_settings(s),
                ClientMsg::SelectDisplay(n) => {
                    board = None;
                    flow.set_display(n as usize);
                }
                ClientMsg::Draw { tool, start, points } => {
                    if let Err(e) = draw(&mut board, &pointer, tool, start, &points) {
                        let _ = ctl.send(HostMsg::Notice(format!("dessin impossible sur ce poste : {e:#}")));
                    }
                }
                // Fermer la fenêtre de dessin efface tout.
                ClientMsg::ClearDrawing => board = None,
                ClientMsg::Clipboard(t) if t.len() <= MAX_CLIPBOARD => clip.text(t),
                ClientMsg::Clipboard(_) => {}
                // Sans contrôle possible sur ce poste, l'invité peut encore regarder.
                m => drop(input.send(Action::Client(m))),
            }
        }
        #[allow(unreachable_code)]
        Ok::<_, anyhow::Error>(())
    };
    let transfers = async {
        loop {
            let (tx, rx) = conn.accept_bi().await?;
            tokio::spawn(transfer(tx, rx, copied.clone(), clip.clone(), session, shared.clone()));
        }
        #[allow(unreachable_code)]
        Ok::<_, anyhow::Error>(())
    };
    let end = tokio::select! {
        r = writer => r,
        r = images => r,
        r = reader => r,
        r = transfers => r,
    };
    if let Err(e) = end {
        log::info!("session {session} terminée : {}", conn.close_reason().map_or(format!("{e:#}"), |c| c.to_string()));
    }
    conn.close(0u32.into(), b"");
    flow.stop();
    let _ = input.send(Action::Stop);
    shared.sessions.lock().unwrap().remove(&session);
    let _ = tokio::task::spawn_blocking(move || screen.join()).await;
    (shared.events)(HostEvent::SessionEnded { session });
}

/// Un échange de fichiers, sur son propre flux.
async fn transfer(
    mut tx: SendStream,
    mut rx: RecvStream,
    copied: Arc<Mutex<(u32, Vec<PathBuf>)>>,
    clip: clip::Clip,
    session: u32,
    shared: Arc<Shared>,
) {
    let _ = tx.set_priority(files::PRIORITY);
    let work = async {
        match files::get(&mut rx, 64).await? {
            FileAsk::Push => {
                let s = files::receive(&mut tx, &mut rx, downloads(), Default::default(), |_| {}).await?;
                let first = s.paths[0].clone();
                clip.files(s.paths).await;
                files::done(&mut tx).await?;
                log::info!("session {session} : {} fichiers reçus", s.count);
                (shared.events)(HostEvent::Received { session, count: s.count, first });
            }
            FileAsk::Pull { offer } => {
                let paths = {
                    let c = copied.lock().unwrap();
                    if c.0 == offer { c.1.clone() } else { Vec::new() }
                };
                if paths.is_empty() {
                    files::refuse(&mut tx, "ces fichiers ne sont plus copiés sur l'autre poste").await?;
                    return Ok(());
                }
                let s = files::send(&mut tx, &mut rx, paths, |_| {}).await?;
                log::info!("session {session} : {} fichiers envoyés", s.count);
            }
        }
        Ok::<_, anyhow::Error>(())
    };
    if let Err(e) = work.await {
        log::info!("session {session}, échange de fichiers : {e:#}");
    }
    // Laisse partir le dernier message avant de fermer le flux.
    let _ = tx.finish();
}

/// Temps pendant lequel la personne sur place garde la main après son dernier geste.
const LOCAL_HOLD: Duration = Duration::from_secs(3);

/// Ce que reçoit un thread d'injection.
enum Action {
    Client(ClientMsg),
    /// Quelqu'un vient d'agir sur place.
    Local,
    /// La session est finie.
    Stop,
}

/// Priorité à la personne sur place : dès qu'elle touche sa souris ou son clavier, aucun client n'agit.
#[derive(Default)]
struct Local {
    last: Mutex<Option<Instant>>,
    watched: Mutex<Watched>,
}

/// Sessions à prévenir. La surveillance n'existe que s'il y en a.
#[derive(Default)]
struct Watched {
    sessions: BTreeMap<u32, std::sync::mpsc::Sender<Action>>,
    presence: Option<Presence>,
}

impl Local {
    /// Temps restant avant que les clients retrouvent la main.
    fn hold(&self) -> Option<Duration> {
        let last = (*self.last.lock().unwrap())?;
        LOCAL_HOLD.checked_sub(last.elapsed()).filter(|d| !d.is_zero())
    }

    fn acted(&self) {
        let held = self.hold().is_some();
        *self.last.lock().unwrap() = Some(Instant::now());
        if !held {
            self.watched.lock().unwrap().sessions.values().for_each(|s| drop(s.send(Action::Local)));
        }
    }

    fn join(self: &Arc<Self>, session: u32, tx: std::sync::mpsc::Sender<Action>) {
        let mut w = self.watched.lock().unwrap();
        w.sessions.insert(session, tx);
        if w.presence.is_none() {
            let me = Arc::downgrade(self);
            match Presence::watch(move || {
                if let Some(l) = me.upgrade() {
                    l.acted();
                }
            }) {
                Ok(p) => w.presence = Some(p),
                Err(e) => log::warn!("priorité à la personne sur place indisponible : {e:#}"),
            }
        }
    }

    fn leave(&self, session: u32) {
        let mut w = self.watched.lock().unwrap();
        w.sessions.remove(&session);
        if w.sessions.is_empty() {
            w.presence = None;
        }
    }
}

/// Dessine sur l'écran que voit le client. La fenêtre de dessin n'est ouverte qu'au premier trait.
fn draw(board: &mut Option<(Display, Board)>, pointer: &Pointer, tool: Tool, start: bool, points: &[(u16, u16)]) -> Result<()> {
    let Some(d) = pointer.display.lock().unwrap().clone() else { return Ok(()) };
    if board.as_ref().is_none_or(|(on, _)| *on != d) {
        *board = None;
        if tool == Tool::Eraser {
            return Ok(());
        }
        *board = Some((d.clone(), Board::open(&d)?));
    }
    let Some((_, b)) = board else { return Ok(()) };
    let points = points.iter().take(MAX_POINTS).map(|p| (on_screen(p.0, d.width), on_screen(p.1, d.height)));
    b.stroke(start, (tool == Tool::Pen).then_some(PEN_COLOR), tool.width(d.height), points.collect());
    Ok(())
}

/// Position du protocole (0 à 65535) vers un pixel.
fn on_screen(v: u16, size: u32) -> i32 {
    ((v as u64 * (size.max(1) - 1) as u64 + 32767) / 65535) as i32
}

/// Applique les entrées dans l'ordre. En sortant, `Input` relâche tout ce qui était enfoncé.
fn input_loop(rx: std::sync::mpsc::Receiver<Action>, pointer: &Pointer, ctl: &mpsc::UnboundedSender<HostMsg>, local: &Local) {
    use std::sync::mpsc::RecvTimeoutError;
    let mut input = match Input::new() {
        Ok(i) => i,
        Err(e) => {
            let _ = ctl.send(HostMsg::Notice(format!("contrôle impossible sur ce poste : {e:#}")));
            return;
        }
    };
    let mut warned: Option<Instant> = None;
    let mut paused = false;
    let mut next = None;
    loop {
        let action = match (next.take(), paused) {
            (Some(a), _) => a,
            (None, false) => match rx.recv() {
                Ok(a) => a,
                Err(_) => return,
            },
            (None, true) => match rx.recv_timeout(local.hold().unwrap_or_default()) {
                Ok(a) => a,
                Err(RecvTimeoutError::Timeout) => Action::Local,
                Err(RecvTimeoutError::Disconnected) => return,
            },
        };
        if let Action::Stop = action {
            return;
        }
        let hold = local.hold().is_some();
        if hold != paused {
            paused = hold;
            if paused {
                // Rien ne doit rester enfoncé sous les doigts de la personne sur place.
                input.release_all();
            }
            let _ = ctl.send(HostMsg::LocalControl(paused));
        }
        let Action::Client(mut m) = action else { continue };
        if paused {
            continue;
        }
        // Les déplacements en retard sont sautés : seule compte la dernière position avant l'action suivante.
        while let ClientMsg::MouseMove { .. } = m {
            match rx.try_recv() {
                Ok(Action::Client(n @ ClientMsg::MouseMove { .. })) => m = n,
                Ok(n) => {
                    next = Some(n);
                    break;
                }
                Err(_) => break,
            }
        }
        let r = match m {
            ClientMsg::MouseMove { x, y } => {
                let Some(d) = pointer.display.lock().unwrap().clone() else { continue };
                let p = (d.x + on_screen(x, d.width), d.y + on_screen(y, d.height));
                *pointer.injected.lock().unwrap() = Some((p, Instant::now()));
                input.mouse_move(p.0, p.1)
            }
            ClientMsg::MouseButton { button, down } => input.mouse_button(button, down),
            ClientMsg::Wheel { dx, dy } => input.wheel(dx, dy),
            ClientMsg::Key { scancode, down } => input.key(scancode, down),
            ClientMsg::ReleaseAll => {
                input.release_all();
                Ok(())
            }
            _ => Ok(()),
        };
        if let Err(e) = r {
            log::debug!("injection : {e:#}");
            if warned.is_none_or(|t| t.elapsed() > Duration::from_secs(10)) {
                warned = Some(Instant::now());
                let _ = ctl.send(HostMsg::Notice(format!("{e:#}")));
            }
        }
    }
}

struct Screen {
    flow: Arc<Flow>,
    pointer: Arc<Pointer>,
    ctl: mpsc::UnboundedSender<HostMsg>,
    conn: Connection,
    video: mpsc::Sender<Vec<u8>>,
}

fn now_ms(start: Instant) -> u64 {
    // Décalage : le temps 0 signifie « jamais » dans l'encodeur.
    start.elapsed().as_millis() as u64 + 10_000
}

impl Screen {
    fn run(&mut self) -> Result<()> {
        let _awake = platform::KeepAwake::new();
        let _boost = platform::Boost::new();
        let start = Instant::now();
        let mut enc = Encoder::new()?;
        let mut rate = Rate::new();
        let mut effort = Effort::new();
        let mut cursor = platform::cursor().ok();
        let mut failing: Option<Instant> = None;
        let mut noticed = false;
        let mut announced: Option<(Vec<Display>, usize)> = None;
        'capture: loop {
            // (Re)création : début de session, changement d'écran, de résolution ou de bureau.
            let opened = platform::displays().and_then(|list| {
                let n = self.flow.view().0;
                let n = if n < list.len() { n } else { 0 };
                Ok((platform::capture(&list[n])?, list, n))
            });
            let (mut cap, list, index) = match opened {
                Ok(o) => o,
                Err(e) => {
                    let since = *failing.get_or_insert_with(Instant::now);
                    if since.elapsed() > Duration::from_secs(2) && !std::mem::replace(&mut noticed, true) {
                        let _ = self.ctl.send(HostMsg::Notice(format!("écran distant inaccessible : {e:#}")));
                    }
                    if self.flow.wait(Duration::ZERO) == Credit::Stop {
                        return Ok(());
                    }
                    std::thread::sleep(Duration::from_millis(200));
                    continue;
                }
            };
            failing = None;
            noticed = false;
            log::info!("capture de {} ({}x{}) par {}", list[index].name, list[index].width, list[index].height, cap.method());
            let pixels = list[index].width as usize * list[index].height as usize;
            *self.pointer.display.lock().unwrap() = Some(list[index].clone());
            let state = (list, index);
            if announced.as_ref() != Some(&state) {
                let list = state.0.iter().map(|d| DisplayInfo {
                    name: d.name.clone(),
                    width: d.width,
                    height: d.height,
                    primary: d.primary,
                });
                let _ = self.ctl.send(HostMsg::Displays { list: list.collect(), current: index as u8 });
                announced = Some(state);
            }
            let asked = self.flow.view().0;
            // Cadence moyenne, avec une image d'avance : à 60 Hz contre 60 images/s, chaque image part dès
            // qu'elle existe au lieu d'attendre son tour.
            let mut due = Instant::now();
            let mut waited = Duration::ZERO;
            loop {
                let t = Instant::now();
                match self.flow.wait(Duration::from_millis(100)) {
                    Credit::Stop => return Ok(()),
                    Credit::Ready => {
                        rate.blocked(t.elapsed());
                        waited += t.elapsed();
                    }
                    Credit::Blocked => {
                        rate.blocked(t.elapsed());
                        waited += t.elapsed();
                        self.track_cursor(&mut cursor);
                        continue;
                    }
                }
                let (display, settings) = self.flow.view();
                if display != asked {
                    continue 'capture;
                }
                let stats = self.conn.stats().path;
                let path = Path { rtt: stats.rtt, cwnd: stats.cwnd };
                rate.update(&self.flow, &path, settings.max_fps);
                let mut params = rate.params(settings.quality, pixels);
                if effort.half() && params.half == Half::Auto {
                    params.half = Half::Always;
                }
                params.waited_ms = std::mem::take(&mut waited).as_millis() as u64;

                let gap = Duration::from_secs_f64(1.0 / (settings.max_fps.clamp(1, 240) as f64 * 1.05));
                std::thread::sleep((due - gap).saturating_duration_since(Instant::now()));

                let refine = enc.refine_due_in(now_ms(start)).map_or(250, |ms| ms.clamp(1, 250));
                match self.step(&mut *cap, &mut enc, &params, Duration::from_millis(refine), start)? {
                    Step::Sent(at, video) => {
                        due = due.max(at) + gap;
                        if let Some(took) = video {
                            effort.video(at, took, gap);
                        }
                    }
                    Step::Idle => {}
                    Step::Reopen => continue 'capture,
                    Step::Closed => return Ok(()),
                }
                self.track_cursor(&mut cursor);
            }
        }
    }

    fn step(&self, cap: &mut dyn Capture, enc: &mut Encoder, p: &EncodeParams, wait: Duration, start: Instant) -> Result<Step> {
        let mut packet = Ok(None);
        // La cadence se compte d'une capture à l'autre : le temps d'encodage ne doit pas s'y ajouter.
        let mut at = Instant::now();
        let mut encode = |f: &FrameRef| {
            at = Instant::now();
            packet = enc.encode(Some(f), p, now_ms(start));
        };
        match cap.next(wait, &mut encode) {
            Ok(true) => cap.changed(enc.stats().changed_tiles > 0),
            Ok(false) => packet = enc.encode(None, p, now_ms(start)),
            Err(e) => {
                log::info!("capture à rouvrir : {e:#}");
                return Ok(Step::Reopen);
            }
        }
        let Some(packet) = packet? else { return Ok(Step::Idle) };
        let took = at.elapsed();
        self.flow.sent(enc.seq(), packet.len());
        log::debug!(
            "image {} octets, attente {} ms, q{} v{}, fenêtre {} : {:?}",
            packet.len(),
            p.waited_ms,
            p.jpeg_quality,
            p.video_kbps,
            self.conn.stats().path.cwnd,
            enc.stats()
        );
        STATS.frames.fetch_add(1, Ordering::Relaxed);
        STATS.bytes.fetch_add(packet.len() as u64, Ordering::Relaxed);
        let packet = [&(packet.len() as u32).to_le_bytes(), &packet[..]].concat();
        Ok(if self.video.blocking_send(packet).is_ok() { Step::Sent(at, enc.stats().video.then_some(took)) } else { Step::Closed })
    }

    fn track_cursor(&self, cursor: &mut Option<Box<dyn platform::Cursor>>) {
        let Some(c) = cursor else { return };
        let Ok(u) = c.poll() else { return };
        if let Some(shape) = u.shape {
            let _ = self.ctl.send(HostMsg::Cursor(shape));
        }
        let Some(pos) = u.pos else { return };
        let ours = self.pointer.injected.lock().unwrap().is_some_and(|(p, t)| {
            (p.0 - pos.0).abs() <= 2 && (p.1 - pos.1).abs() <= 2 || t.elapsed() < Duration::from_millis(300)
        });
        if ours {
            return;
        }
        if let Some(d) = &*self.pointer.display.lock().unwrap() {
            let to = |v: i32, size: u32| (v.clamp(0, size as i32 - 1) as u64 * 65535 / (size.max(2) - 1) as u64) as u16;
            let _ = self.ctl.send(HostMsg::CursorPos { x: to(pos.0 - d.x, d.width), y: to(pos.1 - d.y, d.height) });
        }
    }
}

enum Step {
    /// Image envoyée, moment où elle a été capturée, et temps d'encodage si elle contient de la vidéo.
    Sent(Instant, Option<Duration>),
    Idle,
    Reopen,
    Closed,
}

/// Compteurs globaux, pour les mesures.
pub struct Stats {
    pub frames: AtomicU64,
    pub bytes: AtomicU64,
}

pub static STATS: Stats = Stats { frames: AtomicU64::new(0), bytes: AtomicU64::new(0) };

#[cfg(test)]
mod tests {
    use super::*;
    use vifdesk_core::quic;

    #[test]
    fn la_personne_sur_place_garde_la_main() {
        let local = Local::default();
        assert!(local.hold().is_none());
        let (tx, rx) = std::sync::mpsc::channel();
        local.watched.lock().unwrap().sessions.insert(1, tx);
        local.acted();
        local.acted();
        assert!(local.hold().is_some_and(|d| d > Duration::from_millis(2900)));
        // Un seul avis, même si la souris bouge sans arrêt.
        assert!(matches!(rx.try_recv(), Ok(Action::Local)));
        assert!(rx.try_recv().is_err());
        *local.last.lock().unwrap() = Instant::now().checked_sub(LOCAL_HOLD);
        assert!(local.hold().is_none());
    }

    #[test]
    fn positions_dans_l_ecran() {
        for size in [1, 2, 1080, 3840] {
            assert_eq!(on_screen(0, size), 0);
            assert_eq!(on_screen(u16::MAX, size), size as i32 - 1);
        }
    }

    /// Enregistrer un réglage relance le partage : la règle posée à la main sur la box vise un port précis.
    #[test]
    fn le_partage_relance_garde_son_port() {
        let rt = crate::runtime().unwrap();
        let _guard = rt.enter();
        let free = std::net::UdpSocket::bind("0.0.0.0:0").unwrap().local_addr().unwrap().port();
        let identity = Identity::generate().unwrap();
        let start = || {
            let o = HostOptions {
                name: "essai".into(),
                id: DeskId::random(),
                identity: Identity { cert: identity.cert.clone(), key: identity.key.clone() },
                port: free,
                secrets: Vec::new(),
                relay: String::new(),
                relay_key: String::new(),
                internet: false,
                memo: None,
                peers: None,
                guests: Vec::new(),
            };
            Host::start(o, |_| {}).unwrap()
        };
        for tour in 0..20 {
            let host = start();
            assert_eq!(host.port(), free, "tour {tour}");
            // Un client est là au moment où le partage s'arrête.
            let guest = quic::bind(0, None).unwrap();
            let conn = rt.block_on(guest.connect((std::net::Ipv4Addr::LOCALHOST, free).into()).unwrap()).unwrap();
            drop(host);
            drop(conn);
        }
    }
}
