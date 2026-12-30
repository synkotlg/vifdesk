//! Côté poste contrôlé.

use crate::flow::{Credit, Effort, Flow, Path, Rate};
use crate::door::{self, Door, Entry, Invite};
use crate::clip::{Copies, Item};
use crate::directory::{self, Listing};
use crate::card::{self, CARD};
use crate::{clip, discovery, files, listen, rendezvous};
use anyhow::{Context, Result};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::net::{IpAddr, Ipv6Addr, SocketAddr, SocketAddrV4};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch};
use vifdesk_core::auth::{self, Secret, Throttle, WrongPassword};
use vifdesk_core::codec::{EncodeParams, Encoder, FrameRef, Half, MAX_DIM, MAX_PIXELS};
use vifdesk_core::proto::{
    self, ClientMsg, DeskId, DisplayInfo, FileAsk, HostMsg, Purpose, Rights, Tool, Verdict, ALL_DISPLAYS, MAX_CLIPBOARD,
    MAX_CONTROL_MSG, MAX_POINTS, PEN_COLOR,
};
use vifdesk_core::quic::{Bound, Identity, RECV_WINDOW};
use vifdesk_core::quinn::{Connection, Incoming, RecvStream, SendStream, VarInt};
use vifdesk_core::rescue;
use vifdesk_platform::files::downloads;
use vifdesk_platform::{self as platform, board::Board, presence::Presence, Capture, Display, Input};

const MAX_SESSIONS: usize = 4;
const LOGIN_TIMEOUT: Duration = Duration::from_secs(20);
/// Connexions en cours d'authentification acceptées en même temps.
const MAX_PENDING: usize = 32;
/// Connexions d'une même adresse qui n'ont pas encore ouvert leur flux. Un client en fait plusieurs à la fois, par autant de
/// chemins, et n'en garde qu'une : au-delà de ce nombre, la plus ancienne est fermée.
const MAX_SILENT_PER_IP: usize = 12;
/// Le client ouvre son flux dès la liaison faite : passé ce délai, la connexion ne sert plus à rien. Le même vaut pour
/// attendre la réponse d'un refusé.
const STREAM_TIMEOUT: Duration = Duration::from_secs(8);
/// Authentifications menées en même temps par une même adresse : sans cela, une seule retiendrait toutes les places.
const MAX_LOGINS_PER_IP: u32 = 4;

/// Regroupe une adresse IPv6 par préfixe /48, comme [`vifdesk_core::auth::Throttle`] : un même abonné n'a qu'une poignée de places.
fn group(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(a) => Ipv6Addr::from_bits(a.to_bits() >> 80 << 80).into(),
        v4 => v4,
    }
}

/// Connexions établies qui n'ont pas encore ouvert leur flux, par adresse, de la plus ancienne à la plus récente.
type Silent = Mutex<HashMap<IpAddr, VecDeque<Connection>>>;

/// Inscrit une connexion parmi les muettes de son adresse, jusqu'à l'ouverture de son flux.
struct Waiting<'a> {
    map: &'a Silent,
    ip: IpAddr,
    id: usize,
}

impl<'a> Waiting<'a> {
    fn enter(map: &'a Silent, ip: IpAddr, conn: &Connection) -> Self {
        let ip = group(ip);
        let mut m = map.lock().unwrap();
        let all = m.entry(ip).or_default();
        // La plus ancienne part : c'est celle qui a le plus de chances d'avoir perdu la course.
        while all.len() >= MAX_SILENT_PER_IP {
            let Some(old) = all.pop_front() else { break };
            old.close(0u32.into(), b"trop de liaisons en attente");
        }
        all.push_back(conn.clone());
        Self { map, ip, id: conn.stable_id() }
    }
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        let mut m = self.map.lock().unwrap();
        if let Some(all) = m.get_mut(&self.ip) {
            all.retain(|c| c.stable_id() != self.id);
            if all.is_empty() {
                m.remove(&self.ip);
            }
        }
    }
}

/// Place tenue par une adresse pendant son authentification, rendue dès que celle-ci se termine.
struct PendingSlot<'a> {
    map: &'a Mutex<HashMap<IpAddr, u32>>,
    ip: IpAddr,
}

impl<'a> PendingSlot<'a> {
    /// Prend une place, ou `None` si l'adresse en occupe déjà le maximum.
    fn take(map: &'a Mutex<HashMap<IpAddr, u32>>, ip: IpAddr) -> Option<Self> {
        let ip = group(ip);
        let mut m = map.lock().unwrap();
        let n = m.entry(ip).or_insert(0);
        if *n >= MAX_LOGINS_PER_IP {
            return None;
        }
        *n += 1;
        Some(Self { map, ip })
    }
}

impl Drop for PendingSlot<'_> {
    fn drop(&mut self) {
        let mut m = self.map.lock().unwrap();
        if let Some(n) = m.get_mut(&self.ip) {
            *n -= 1;
            if *n == 0 {
                m.remove(&self.ip);
            }
        }
    }
}

pub struct HostOptions {
    pub name: String,
    pub id: DeskId,
    pub identity: Identity,
    pub port: u16,
    /// Mots de passe acceptés.
    pub secrets: Vec<Secret>,
    pub relay: String,
    pub relay_key: String,
    /// Laisser entrer par Internet, sans serveur : par l'annuaire public, ou avec une invitation.
    pub internet: bool,
    /// Où retenir des machines de l'annuaire public.
    pub peers: Option<PathBuf>,
    /// Invités déjà venus, qui entrent sans nouveau code.
    pub guests: Vec<SocketAddrV4>,
    /// Ce qui est permis au début de chaque session.
    pub rights: Rights,
}

#[derive(Clone, Debug)]
pub enum HostEvent {
    /// Joignable par identifiant via le serveur de mise en relation, ou plus.
    Relay { online: bool, detail: String },
    /// L'identifiant suffit pour entrer par Internet, ou non.
    Listing(Listing),
    /// Code à donner pour entrer sans passer par l'annuaire.
    Invite(Invite),
    /// Invité à garder dans [`HostOptions::guests`].
    Guest(SocketAddrV4),
    /// `control` : faux pour une session de fichiers, qui ne voit pas l'écran.
    SessionStarted { session: u32, name: String, addr: SocketAddr, control: bool },
    /// Une session de fichiers demande maintenant l'écran.
    Control { session: u32 },
    /// Fichiers envoyés par le client, rangés dans le dossier de réception.
    Received { session: u32, count: usize, first: PathBuf },
    SessionEnded { session: u32 },
    /// Un poste au Vifdesk plus récent a voulu entrer. N'importe qui peut le prétendre.
    Newer,
}

type Events = Arc<dyn Fn(HostEvent) + Send + Sync>;

struct OpenDoor {
    door: Arc<Door>,
    tasks: [tokio::task::JoinHandle<()>; 3],
}

struct Shared {
    name: String,
    secrets: RwLock<Vec<Secret>>,
    throttle: Mutex<Throttle>,
    sessions: Mutex<BTreeMap<u32, Open>>,
    rights: RwLock<Rights>,
    next: AtomicU32,
    pending: AtomicUsize,
    /// Authentifications en cours, par adresse : empêche une seule de retenir toutes les places.
    pending_by_ip: Mutex<HashMap<IpAddr, u32>>,
    silent: Silent,
    /// Threads d'injection en vie : chacun relâche ses touches avant de finir.
    inputs: Arc<AtomicUsize>,
    local: Arc<Local>,
    /// Accès par Internet demandé.
    internet: AtomicBool,
    door: Mutex<Option<OpenDoor>>,
    /// Adresse de la porte à inscrire dans l'annuaire, et ce qui l'y tient à jour.
    place: watch::Sender<Vec<SocketAddr>>,
    listing: Mutex<Option<tokio::task::JoinHandle<()>>>,
    listed: Mutex<Option<Listing>>,
    /// Invités annoncés par l'annuaire.
    calls: AtomicU32,
    guests: Mutex<Vec<SocketAddrV4>>,
    events: Events,
}

impl Shared {
    /// Porte ouverte vers Internet. Copiée, pour ne pas garder son verrou.
    fn door(&self) -> Option<Arc<Door>> {
        self.door.lock().unwrap().as_ref().map(|d| d.door.clone())
    }
}

/// Code de fermeture : l'hôte change de programme, revenir tout de suite.
pub const HANDED_OVER: u32 = 3;
const CLOSED: (u32, &str) = (0, "accès par Internet arrêté");

/// Hôte en fonctionnement. S'arrête quand la valeur est abandonnée.
pub struct Host {
    shared: Arc<Shared>,
    port: u16,
    peers: Option<PathBuf>,
    id: DeskId,
    identity: Identity,
    rt: tokio::runtime::Handle,
    tasks: Vec<tokio::task::JoinHandle<()>>,
    net: Arc<Bound>,
    /// Raison donnée aux clients à l'arrêt.
    end: (u32, &'static str),
}

impl Host {
    /// Doit être appelé dans un contexte tokio.
    pub fn start(o: HostOptions, events: impl Fn(HostEvent) + Send + Sync + 'static) -> Result<Self> {
        let net = Arc::new(listen(o.port, Some(&o.identity))?);
        let port = net.endpoint.local_addr()?.port();
        let shared = Arc::new(Shared {
            name: o.name,
            secrets: RwLock::new(o.secrets),
            rights: RwLock::new(o.rights),
            throttle: Mutex::default(),
            sessions: Mutex::default(),
            next: AtomicU32::new(1),
            pending: AtomicUsize::new(0),
            pending_by_ip: Mutex::default(),
            silent: Mutex::default(),
            inputs: Arc::default(),
            local: Arc::default(),
            internet: AtomicBool::new(false),
            door: Mutex::default(),
            place: watch::Sender::default(),
            listing: Mutex::default(),
            listed: Mutex::default(),
            calls: AtomicU32::new(0),
            guests: Mutex::new(o.guests),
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
        let host = Self {
            shared,
            port,
            peers: o.peers,
            id,
            identity: o.identity,
            rt: tokio::runtime::Handle::current(),
            tasks,
            net,
            end: (0, "hôte arrêté"),
        };
        host.set_internet(o.internet);
        Ok(host)
    }

    /// Ouvre ou referme l'accès par Internet, sans interrompre les sessions venues du réseau local.
    pub fn set_internet(&self, on: bool) {
        if self.shared.internet.swap(on, Ordering::AcqRel) == on {
            return;
        }
        if !on {
            close_door(&self.shared, CLOSED);
            unlist(&self.shared);
            return;
        }
        let _guard = self.rt.enter();
        open_door(&self.shared, self.id, &self.identity);
        let (w, w2) = (Arc::downgrade(&self.shared), Arc::downgrade(&self.shared));
        let call = move |at: &[SocketAddr]| {
            let Some(shared) = w.upgrade() else { return };
            shared.calls.fetch_add(1, Ordering::Relaxed);
            let Some(door) = shared.door() else { return };
            // Une adresse de chaque sorte au plus : c'est celle d'un seul poste.
            if let Some(a) = at.iter().find_map(door::four) {
                door.call(a);
            }
            if let Some(a) = at.iter().find_map(door::six) {
                door.call_six(a);
            }
        };
        let tell = move |l: Listing| {
            let Some(shared) = w2.upgrade() else { return };
            *shared.listed.lock().unwrap() = Some(l.clone());
            (shared.events)(HostEvent::Listing(l));
        };
        let work = directory::serve(self.id, self.peers.clone(), self.shared.place.subscribe(), call, tell);
        let task = tokio::spawn(async move {
            if let Err(e) = work.await {
                log::warn!("annuaire arrêté : {e:#}");
            }
        });
        *self.shared.listing.lock().unwrap() = Some(task);
    }

    /// Laisse entrer le poste qui affiche ce code.
    pub fn let_in(&self, code: &str) -> Result<()> {
        self.shared.door().context("L'accès par Internet n'est pas prêt : réessayez dans un instant.")?.let_in(code)
    }

    /// Suite donnée au dernier code laissé entrer, et depuis combien de temps.
    pub fn entry(&self) -> Option<(Entry, Duration)> {
        self.shared.door()?.entry()
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// Un poste est connecté à celui-ci, ou en train d'entrer.
    pub fn busy(&self) -> bool {
        !self.shared.sessions.lock().unwrap().is_empty() || self.shared.pending.load(Ordering::Relaxed) > 0
    }

    /// Ce qu'il faut savoir pour comprendre pourquoi personne n'entre. Aucun mot de passe.
    pub fn diagnostic(&self) -> String {
        // Rien ne se verrouille dans `format!`, qui garde ses verrous jusqu'au bout.
        let door = self.shared.door();
        let heard = door.as_ref().map_or(0, |d| d.heard());
        let kind = door.as_ref().map_or("non", |d| d.kind());
        let six = if door.as_ref().is_some_and(|d| d.six().is_some()) { "oui" } else { "non" };
        let guests = self.shared.guests.lock().unwrap().len();
        let listed = self.shared.listed.lock().unwrap().clone();
        format!(
            "côté contrôlé, port de ce PC : {}\npare-feu Windows : {}\naccès par Internet : {}, IPv6 : {}, {} poste(s) déjà venu(s)\n\
             code de l'autre poste : {}\nannuaire : {}, {} demande(s) d'entrée\ncarte graphique : {}",
            self.port,
            if platform::firewall_blocks(self.port) { "bloque les postes du réseau local" } else { "aucun blocage trouvé" },
            kind,
            six,
            guests,
            match self.entry() {
                None => "aucun".into(),
                Some((Entry::Entered, _)) => "saisi, le poste est entré".into(),
                Some((Entry::Arrived, _)) => "saisi, le poste est arrivé, sans mot de passe accepté".into(),
                Some((_, since)) => format!("saisi il y a {} s, pas de liaison, {} paquet(s) reçu(s) de lui", since.as_secs(), heard),
            },
            match &listed {
                Some(Listing::Listed) => "inscrit",
                Some(Listing::Unlisted(why)) => why,
                None => "non",
            },
            self.shared.calls.load(Ordering::Relaxed),
            Some(CARD.verdict()).filter(|v| !v.is_empty()).unwrap_or("pas encore essayée".into()),
        )
    }

    pub fn set_secrets(&self, s: Vec<Secret>) {
        *self.shared.secrets.write().unwrap() = s;
    }

    /// Ce qui est permis au début des prochaines sessions.
    pub fn set_default_rights(&self, r: Rights) {
        *self.shared.rights.write().unwrap() = r;
    }

    /// Change tout de suite ce qui est permis dans une session.
    pub fn set_rights(&self, session: u32, r: Rights) {
        if let Some(s) = self.shared.sessions.lock().unwrap().get(&session) {
            s.permit.send_modify(|p| p.rights = r);
        }
    }

    /// S'arrête en disant aux clients de revenir : un autre programme partage ce poste à partir de maintenant. Au retour, les
    /// clients sont prévenus et le port est libre ; sans cette attente, le suivant en prendrait un autre.
    pub fn hand_over(mut self) {
        self.end = (HANDED_OVER, "le poste change de session Windows");
        let port = self.port;
        drop(self);
        let end = Instant::now() + crate::PORT_WAIT;
        while std::net::UdpSocket::bind(("0.0.0.0", port)).is_err() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    pub fn disconnect(&self, session: u32) {
        if let Some(s) = self.shared.sessions.lock().unwrap().get(&session) {
            s.conn.close(0u32.into(), "session fermée par l'hôte".as_bytes());
        }
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        self.tasks.iter().for_each(|t| t.abort());
        self.shared.internet.store(false, Ordering::Release);
        close_door(&self.shared, self.end);
        unlist(&self.shared);
        self.net.endpoint.close(self.end.0.into(), self.end.1.as_bytes());
        // Quitter tout de suite laisserait enfoncées les touches tenues par un client.
        let end = Instant::now() + Duration::from_millis(500);
        while self.shared.inputs.load(Ordering::Acquire) > 0 && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(5));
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
        Ok((door, mut found)) => {
            let door = Arc::new(door);
            let (keeper, events) = (door.clone(), shared.events.clone());
            let (weak, six) = (Arc::downgrade(shared), door.clone());
            let keep = tokio::spawn(async move {
                let tell = |i: Invite| {
                    if let Some(shared) = weak.upgrade() {
                        let mut at: Vec<SocketAddr> = i.address().into_iter().map(Into::into).collect();
                        if !at.is_empty() {
                            at.extend(six.six().map(SocketAddr::from));
                        }
                        shared.place.send_if_modified(|p| std::mem::replace(p, at.clone()) != at);
                    }
                    events(HostEvent::Invite(i));
                };
                keeper.run(tell).await
            });
            let accept = tokio::spawn(accept_loop(door.net(), shared.clone(), Some(door.clone())));
            let (weak, by) = (Arc::downgrade(shared), door.clone());
            let more = tokio::spawn(async move {
                while let Some(net) = found.recv().await {
                    let Some(shared) = weak.upgrade() else { return };
                    // S'arrête quand la porte ferme cette prise.
                    tokio::spawn(accept_loop(net, shared, Some(by.clone())));
                }
            });
            *d = Some(OpenDoor { door, tasks: [keep, accept, more] });
        }
        Err(e) => (shared.events)(HostEvent::Invite(Invite::Closed(format!("{e:#}")))),
    }
}

fn close_door(shared: &Shared, (code, why): (u32, &str)) {
    if let Some(OpenDoor { door, tasks }) = shared.door.lock().unwrap().take() {
        tasks.iter().for_each(|t| t.abort());
        shared.place.send_replace(Vec::new());
        door.close(code, why);
    }
}

fn unlist(shared: &Shared) {
    if let Some(t) = shared.listing.lock().unwrap().take() {
        t.abort();
    }
    *shared.listed.lock().unwrap() = None;
}

/// `door` : pour les invités venus d'Internet.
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
            let login = tokio::time::timeout(LOGIN_TIMEOUT, admit(inc, &shared, door.as_deref())).await;
            shared.pending.fetch_sub(1, Ordering::Relaxed);
            match login {
                Ok(Ok(Some((conn, guest, tx, rx)))) => {
                    if let (Some(d), Some(at)) = (&door, door::six(&conn.remote_address())) {
                        d.entered_six(at);
                    }
                    if let (Some(d), Some(at)) = (door, door::guest_of(&conn)) {
                        if d.entered(at) {
                            let mut g = shared.guests.lock().unwrap();
                            door::remember(&mut g, at);
                            drop(g);
                            (shared.events)(HostEvent::Guest(at));
                        }
                    }
                    session(conn, guest, tx, rx, &shared).await
                }
                Ok(Ok(None)) => {}
                Ok(Err(e)) => log::info!("connexion de {addr} refusée : {e:#}"),
                Err(_) => log::info!("connexion de {addr} abandonnée : délai dépassé"),
            }
        });
    }
}

async fn admit(inc: Incoming, shared: &Shared, door: Option<&Door>) -> Result<Option<(Connection, Guest, SendStream, RecvStream)>> {
    if let Some(d) = door {
        d.hear(inc.remote_address().ip());
    }
    // Le client doit d'abord prouver qu'il reçoit bien à cette adresse : on ne peut donc pas bloquer
    // quelqu'un d'autre en usurpant la sienne.
    if !inc.remote_address_validated() {
        let _ = inc.retry();
        return Ok(None);
    }
    let conn = inc.await?;
    let ip = conn.remote_address().ip();
    if let Some(d) = door {
        d.arrived(ip);
    }
    let waiting = Waiting::enter(&shared.silent, ip, &conn);
    let (mut tx, mut rx) = tokio::time::timeout(STREAM_TIMEOUT, conn.accept_bi()).await.context("aucun flux ouvert")??;
    drop(waiting);
    // Tenue jusqu'au bout de l'authentification. Au-delà, on ferme sans rien attendre : attendre retiendrait la place.
    let Some(_slot) = PendingSlot::take(&shared.pending_by_ip, ip) else {
        conn.close(0u32.into(), b"trop de connexions en cours");
        anyhow::bail!("trop d'authentifications en même temps depuis cette adresse");
    };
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
        let refusal = async {
            let _: proto::Hello = proto::recv(&mut rx, 4096).await?;
            auth::reject(&mut tx, &mut rx, v.clone()).await
        };
        tokio::time::timeout(STREAM_TIMEOUT, refusal).await.context("aucune réponse au refus")??;
        let _ = tokio::time::timeout(Duration::from_secs(2), conn.closed()).await;
        anyhow::bail!("{v:?}");
    }
    let secrets = shared.secrets.read().unwrap().clone();
    let version = |v| {
        if v > proto::VERSION {
            (shared.events)(HostEvent::Newer);
        }
    };
    match auth::accept(&conn, &mut tx, &mut rx, &shared.name, &secrets, version).await {
        Ok((name, purpose)) => {
            shared.throttle.lock().unwrap().success(ip);
            // Le mot de passe est prouvé : la liaison peut désormais utiliser toute sa mémoire (envoi de fichiers, grande image).
            conn.set_receive_window(VarInt::from_u32(RECV_WINDOW));
            Ok(Some((conn, Guest { name, purpose }, tx, rx)))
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

struct Guest {
    name: String,
    purpose: Purpose,
}

/// État de la souris partagé entre l'injection et le suivi du curseur.
#[derive(Default)]
struct Pointer {
    /// Écran affiché par le client.
    display: Mutex<Option<Display>>,
    /// Dernière position imposée par le client, et son heure.
    injected: Mutex<Option<((i32, i32), Instant)>>,
    aim: Mutex<Aim>,
}

/// Où va le pointeur : sa vitesse des derniers instants dit quelle partie de l'écran sera regardée quand l'image arrivera.
#[derive(Default)]
struct Aim(VecDeque<((i32, i32), Instant)>);

impl Aim {
    /// Durée sur laquelle se mesure la vitesse. Plus court, un seul déplacement en retard la fausserait.
    const MEMORY: Duration = Duration::from_millis(80);

    fn moved(&mut self, p: (i32, i32), now: Instant) {
        // Au-delà de cet arrêt, c'est un nouveau geste.
        if self.0.back().is_some_and(|(_, t)| now - *t > Self::MEMORY) {
            self.0.clear();
        }
        while self.0.front().is_some_and(|(_, t)| now - *t > Self::MEMORY) {
            self.0.pop_front();
        }
        self.0.push_back((p, now));
    }

    /// Position attendue dans `ahead`, ou la dernière connue si le pointeur est arrêté.
    fn at(&self, now: Instant, ahead: Duration) -> Option<(i32, i32)> {
        let (&(from, start), &(last, end)) = (self.0.front()?, self.0.back()?);
        let ms = |a: Instant, b: Instant| b.saturating_duration_since(a).as_secs_f64() * 1000.0;
        let half = start + (end - start) / 2;
        let (mid, turn) = *self.0.iter().min_by_key(|(_, t)| if *t > half { *t - half } else { half - *t })?;
        let (first, second) = (ms(start, turn), ms(turn, end));
        if now.saturating_duration_since(end) > Self::MEMORY || first < 4.0 || second < 4.0 {
            return Some(last);
        }
        let ahead = ms(end, now + ahead);
        let go = |a: i32, m: i32, b: i32| {
            let (before, speed) = ((m - a) as f64 / first, (b - m) as f64 / second);
            let gain = (speed - before) / ((first + second) / 2.0);
            let far = if before * speed <= 0.0 {
                0.0
            } else if speed.abs() < before.abs() {
                // La main freine : elle s'arrêtera là où sa vitesse tombe à zéro.
                let t = ahead.min(-speed / gain);
                speed * t + gain * t * t / 2.0
            } else {
                speed * ahead * 0.7
            };
            // Jamais plus loin que ce qu'elle vient de parcourir : un geste court ne doit pas viser l'autre bord.
            let most = (b - a).abs() as f64;
            b.saturating_add(far.clamp(-most, most) as i32)
        };
        Some((go(from.0, mid.0, last.0), go(from.1, mid.1, last.1)))
    }
}

/// Ce qui est permis dans une session, et si le client a demandé à voir l'écran.
#[derive(Clone, Copy)]
struct Permit {
    rights: Rights,
    control: bool,
}

impl Permit {
    fn now(&self) -> Rights {
        self.rights.during(self.control)
    }
}

/// Session ouverte.
struct Open {
    conn: Connection,
    permit: Arc<watch::Sender<Permit>>,
}

/// Ce qui est copié sur ce poste et que le client peut demander.
#[derive(Default)]
struct Shelf {
    /// Change à chaque nouvelle copie.
    id: u32,
    files: Vec<PathBuf>,
    /// Image compressée.
    image: Option<Arc<Vec<u8>>>,
}

type Copied = Arc<Mutex<Shelf>>;

/// Ce qui ne tourne que pour un contrôle : capture et injection.
struct Control {
    session: u32,
    screen: Screen,
    actions: std::sync::mpsc::Receiver<Action>,
    input: std::sync::mpsc::Sender<Action>,
    alive: Arc<AtomicUsize>,
    local: Arc<Local>,
}

impl Control {
    fn start(self) -> std::thread::JoinHandle<()> {
        let Self { session, mut screen, actions, input, alive, local } = self;
        let (pointer, ctl) = (screen.pointer.clone(), screen.ctl.clone());
        crate::sound::send(screen.conn.clone(), screen.flow.clone());
        alive.fetch_add(1, Ordering::AcqRel);
        std::thread::Builder::new()
            .name("vifdesk-input".into())
            .spawn(move || {
                local.join(session, input);
                input_loop(actions, &pointer, &ctl, &local);
                local.leave(session);
                alive.fetch_sub(1, Ordering::AcqRel);
            })
            .expect("création de thread");
        std::thread::Builder::new()
            .name("vifdesk-video".into())
            .spawn(move || {
                if let Err(e) = screen.run() {
                    log::error!("capture arrêtée : {e:#}");
                    screen.conn.close(1u32.into(), format!("capture d'écran impossible : {e:#}").as_bytes());
                }
            })
            .expect("création de thread")
    }
}

async fn session(conn: Connection, guest: Guest, mut tx: SendStream, _login: RecvStream, shared: &Arc<Shared>) {
    let session = shared.next.fetch_add(1, Ordering::Relaxed);
    let addr = conn.remote_address();
    let control = guest.purpose != Purpose::Files;
    let (permit, mut changes) = watch::channel(Permit { rights: *shared.rights.read().unwrap(), control });
    let permit = Arc::new(permit);
    shared.sessions.lock().unwrap().insert(session, Open { conn: conn.clone(), permit: permit.clone() });
    log::info!("session {session} : {} ({addr}), {:?}", guest.name, guest.purpose);
    (shared.events)(HostEvent::SessionStarted { session, name: guest.name, addr, control });
    // Sous Windows, les envois espacés de QUIC demandent des minuteries précises, même pour de simples fichiers.
    let _boost = platform::Boost::new();

    let flow = Arc::new(Flow::default());
    flow.set_rights(permit.borrow().now());
    if let Purpose::Control { display } = guest.purpose {
        flow.set_display(display);
    }
    let pointer = Arc::new(Pointer::default());
    let (ctl, mut ctl_rx) = mpsc::unbounded_channel::<HostMsg>();
    let (video, video_rx) = mpsc::channel::<Vec<u8>>(1);
    let _ = ctl.send(HostMsg::Rights(permit.borrow().rights));
    {
        // Sous Windows, l'agent de l'accès complet peut mettre un instant à répondre.
        let ctl = ctl.clone();
        tokio::task::spawn_blocking(move || {
            let _ = ctl.send(HostMsg::Cards(platform::network_cards()));
            platform::agent::present().then(|| ctl.send(HostMsg::Secure(true)))
        });
    }

    let copied = Copied::default();
    let copies = Copies::default();
    let clip = {
        let (ctl, copied, permit, copies) = (ctl.clone(), copied.clone(), permit.clone(), copies.clone());
        clip::spawn(move |i| {
            let may = permit.borrow().now();
            copies.another();
            let image = match &i {
                Item::Image(p) if may.clipboard => p.pack().inspect_err(|e| log::info!("{p:?} non partagée : {e:#}")).ok(),
                _ => None,
            };
            let mut c = copied.lock().unwrap();
            let had = !c.files.is_empty();
            *c = Shelf { id: c.id + 1, files: Vec::new(), image: image.map(Arc::new) };
            if c.image.is_some() {
                let _ = ctl.send(HostMsg::Image(c.id));
            }
            let files = match i {
                Item::Files(f) => {
                    c.files = f;
                    may.files.then(|| files::offer(c.id, &c.files))
                }
                Item::Text(t) => {
                    if may.clipboard {
                        let _ = ctl.send(HostMsg::Clipboard(t));
                    }
                    None
                }
                Item::Image(_) | Item::Other => None,
            };
            if files.is_some() || had {
                let _ = ctl.send(HostMsg::Files(files));
            }
        })
    };
    let (input, actions) = std::sync::mpsc::channel::<Action>();
    let _ = input.send(Action::Rights(permit.borrow().now()));
    let mut parts = Some(Control {
        session,
        screen: Screen { flow: flow.clone(), pointer: pointer.clone(), ctl: ctl.clone(), conn: conn.clone(), video },
        actions,
        input: input.clone(),
        alive: shared.inputs.clone(),
        local: shared.local.clone(),
    });
    let mut screen = None;
    if control {
        screen = parts.take().map(Control::start);
    }
    // Fermer la fenêtre de dessin efface tout.
    let board = Mutex::new(None);

    // Le contrôle passe toujours avant l'image.
    let _ = tx.set_priority(10);
    let writer = async {
        while let Some(m) = ctl_rx.recv().await {
            proto::send(&mut tx, &m).await?;
        }
        Ok::<_, anyhow::Error>(())
    };
    let images = async {
        let mut rx = video_rx;
        let mut s = rescue::Tx::new(conn.clone(), conn.open_uni().await?);
        while let Some(p) = rx.recv().await {
            s.send(&p).await?;
        }
        Ok::<_, anyhow::Error>(())
    };
    let rights = async {
        let mut was = changes.borrow_and_update().now();
        while changes.changed().await.is_ok() {
            let p = *changes.borrow_and_update();
            let now = p.now();
            let _ = ctl.send(HostMsg::Rights(p.rights));
            let _ = input.send(Action::Rights(now));
            flow.set_rights(now);
            if !now.drawing {
                *board.lock().unwrap() = None;
            }
            if now.files != was.files {
                let c = copied.lock().unwrap();
                let offer = (now.files && !c.files.is_empty()).then(|| files::offer(c.id, &c.files));
                let _ = ctl.send(HostMsg::Files(offer));
            }
            was = now;
        }
        Ok::<_, anyhow::Error>(())
    };
    let reader = async {
        let mut rx = rescue::Rx::new(conn.clone(), MAX_CONTROL_MSG);
        loop {
            let m = match proto::parse(&rx.recv().await?) {
                Ok(m) => m,
                Err(e) => {
                    // Sans doute un client plus récent.
                    log::debug!("message inconnu : {e:#}");
                    continue;
                }
            };
            let may = permit.borrow().now();
            match m {
                ClientMsg::FrameAck { seq } => flow.ack(seq),
                ClientMsg::Settings(s) => flow.set_settings(s),
                ClientMsg::SelectDisplay(n) => {
                    *board.lock().unwrap() = None;
                    flow.set_display(n);
                }
                ClientMsg::Draw { tool, start, points } if may.drawing => {
                    if let Err(e) = draw(&mut board.lock().unwrap(), &pointer, tool, start, &points) {
                        let _ = ctl.send(HostMsg::Notice(format!("dessin impossible sur ce poste : {e:#}")));
                    }
                }
                ClientMsg::ClearDrawing => *board.lock().unwrap() = None,
                ClientMsg::Clipboard(t) if may.clipboard && t.len() <= MAX_CLIPBOARD => {
                    copies.another();
                    clip.text(t);
                }
                ClientMsg::Draw { .. } | ClientMsg::Clipboard(_) => {}
                ClientMsg::Control => {
                    let Some(c) = parts.take() else { continue };
                    screen = Some(c.start());
                    permit.send_modify(|p| p.control = true);
                    log::info!("session {session} : demande l'écran");
                    (shared.events)(HostEvent::Control { session });
                }
                ClientMsg::SecureAttention => {
                    if may.keyboard {
                        let ctl = ctl.clone();
                        tokio::task::spawn_blocking(move || {
                            if let Err(e) = platform::agent::attention() {
                                let _ = ctl.send(HostMsg::Notice(format!("{e:#}")));
                            }
                        });
                    }
                }
                // Sans contrôle possible sur ce poste, l'invité peut encore regarder.
                m if may.mouse || may.keyboard => drop(input.send(Action::Client(m))),
                _ => {}
            }
        }
        #[allow(unreachable_code)]
        Ok::<_, anyhow::Error>(())
    };
    let transfers = async {
        loop {
            let (tx, rx) = conn.accept_bi().await?;
            tokio::spawn(transfer(tx, rx, copied.clone(), copies.clone(), clip.clone(), session, permit.subscribe(), shared.clone()));
        }
        #[allow(unreachable_code)]
        Ok::<_, anyhow::Error>(())
    };
    let end = tokio::select! {
        r = writer => r,
        r = images => r,
        r = rights => r,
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
    if let Some(t) = screen {
        let _ = tokio::task::spawn_blocking(move || t.join()).await;
    }
    (shared.events)(HostEvent::SessionEnded { session });
}

/// Un échange de fichiers, ou une image copiée, sur son propre flux.
#[allow(clippy::too_many_arguments)]
async fn transfer(
    mut tx: SendStream,
    mut rx: RecvStream,
    copied: Copied,
    copies: Copies,
    clip: clip::Clip,
    session: u32,
    permit: watch::Receiver<Permit>,
    shared: Arc<Shared>,
) {
    let _ = tx.set_priority(files::PRIORITY);
    let discard = Arc::new(AtomicBool::new(false));
    let Ok(ask) = files::get::<FileAsk>(&mut rx, 64).await else { return };
    let image = matches!(ask, FileAsk::PushImage | FileAsk::PullImage(_));
    let work = async {
        match ask {
            FileAsk::PushImage => {
                let mine = copies.another();
                let p = tokio::select! {
                    p = files::take_image(&mut rx) => p?,
                    () = mine.replaced() => return Ok(()),
                };
                log::info!("session {session} : {p:?} reçue");
                clip.image(p);
            }
            FileAsk::PullImage(id) => {
                let image = Some(copied.lock().unwrap()).filter(|c| c.id == id).and_then(|c| c.image.clone());
                files::give_image(&mut tx, &image.context("image déjà remplacée")?).await?;
            }
            FileAsk::Push => {
                let s = files::receive(&mut tx, &mut rx, downloads(), discard.clone(), |_| {}).await?;
                let first = s.paths[0].clone();
                // Prêts à coller, sauf si le client n'a pas à toucher au presse-papiers.
                if permit.borrow().now().clipboard {
                    clip.files(s.paths).await;
                }
                files::done(&mut tx).await?;
                log::info!("session {session} : {} fichiers reçus", s.count);
                (shared.events)(HostEvent::Received { session, count: s.count, first });
            }
            FileAsk::Pull { offer } => {
                let paths = {
                    let c = copied.lock().unwrap();
                    if c.id == offer { c.files.clone() } else { Vec::new() }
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
    let mut watched = permit.clone();
    let withdrawn = async {
        if watched.wait_for(|p| if image { !p.now().clipboard } else { !p.now().files }).await.is_err() {
            std::future::pending::<()>().await;
        }
    };
    let end = tokio::select! {
        biased;
        () = withdrawn => None,
        r = work => Some(r),
    };
    match end {
        Some(Ok(())) => {}
        Some(Err(e)) => log::info!("session {session}, échange : {e:#}"),
        None => {
            // Rien ne reste de ce qui n'est plus permis.
            discard.store(true, Ordering::Release);
            log::info!("session {session} : échange refusé");
            let _ = tx.reset(files::REFUSED);
            let _ = rx.stop(files::REFUSED);
        }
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
    /// Ce qui est permis à partir de maintenant.
    Rights(Rights),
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
    let mut may = Rights::default();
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
        match action {
            Action::Stop => return,
            Action::Rights(r) => {
                // Une touche tenue le resterait : le client ne peut plus la relâcher.
                if may.mouse && !r.mouse || may.keyboard && !r.keyboard {
                    input.release_all();
                }
                may = r;
                continue;
            }
            _ => {}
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
        let allowed = match m {
            ClientMsg::MouseMove { .. } | ClientMsg::MouseButton { .. } | ClientMsg::Wheel { .. } => may.mouse,
            ClientMsg::Key { .. } => may.keyboard,
            _ => true,
        };
        if paused || !allowed {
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
                let now = Instant::now();
                *pointer.injected.lock().unwrap() = Some((p, now));
                pointer.aim.lock().unwrap().moved(p, now);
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
        let r = match r {
            Ok(()) if crate::platform::guard::refused() => Err(anyhow::anyhow!("la fenêtre Vifdesk de ce poste n'obéit qu'à la personne sur place")),
            r => r,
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

/// L'encodeur accepte une image de cette taille.
fn encodable(d: &Display) -> bool {
    let (w, h) = (d.width as usize, d.height as usize);
    w <= MAX_DIM && h <= MAX_DIM && w * h <= MAX_PIXELS
}

fn now_ms(start: Instant) -> u64 {
    // Décalage : le temps 0 signifie « jamais » dans l'encodeur.
    start.elapsed().as_millis() as u64 + 10_000
}

impl Screen {
    fn run(&mut self) -> Result<()> {
        let _awake = platform::KeepAwake::new();
        let start = Instant::now();
        let mut enc = Encoder::new()?;
        let mut card = false;
        let mut rate = Rate::new();
        let mut effort = Effort::new();
        let mut cursor = platform::cursor().ok();
        let mut failing: Option<Instant> = None;
        let mut noticed = false;
        let mut announced: Option<(Vec<Display>, u8)> = None;
        'capture: loop {
            if !self.flow.shown() {
                return Ok(());
            }
            // (Re)création : début de session, changement d'écran, de résolution ou de bureau.
            let opened = platform::displays().and_then(|list| {
                let all = platform::whole(&list).filter(|_| list.len() > 1).filter(encodable);
                Ok(match (self.flow.view().0, &all) {
                    (ALL_DISPLAYS, Some(d)) => (platform::capture_all(&list)?, d.clone(), ALL_DISPLAYS, list, all),
                    (n, _) => {
                        let n = if (n as usize) < list.len() { n } else { 0 };
                        let d = &list[n as usize];
                        (platform::capture(d)?, d.clone(), n, list, all)
                    }
                })
            });
            let (mut cap, shown, index, list, all) = match opened {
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
            log::info!("capture de {} ({}x{}) par {}", shown.name, shown.width, shown.height, cap.method());
            let pixels = shown.width as usize * shown.height as usize;
            *self.pointer.display.lock().unwrap() = Some(shown);
            let state = (list, index);
            if announced.as_ref() != Some(&state) {
                let list = state.0.iter().map(|d| DisplayInfo {
                    name: d.name.clone(),
                    width: d.width,
                    height: d.height,
                    primary: d.primary,
                });
                let _ = self.ctl.send(HostMsg::Displays { list: list.collect(), current: index, all: all.map(|d| (d.width, d.height)) });
                announced = Some(state);
            }
            let asked = self.flow.view().0;
            // Cadence moyenne, avec une image d'avance : à 60 Hz contre 60 images/s, chaque image part dès
            // qu'elle existe au lieu d'attendre son tour.
            let mut due = Instant::now();
            let mut waited = Duration::ZERO;
            let mut filming = false;
            loop {
                let t = Instant::now();
                match self.flow.wait(Duration::from_millis(100)) {
                    Credit::Stop => return Ok(()),
                    // La capture se ferme : rien n'est lu de l'écran tant qu'il n'est pas montré.
                    Credit::Hidden => continue 'capture,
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
                params.focus = self.focus(path.rtt);
                let allowed = CARD.allowed();
                if std::mem::replace(&mut card, allowed) != allowed {
                    enc.use_hardware(card::cards());
                }
                if let Some(v) = enc.verdict() {
                    CARD.report(v);
                }

                // Un écran rapide sert aux gestes et au texte, qui coûtent peu. En vidéo, il ferait perdre la pleine définition.
                let fps = settings.max_fps.clamp(1, if filming { 60 } else { 240 });
                let gap = Duration::from_secs_f64(1.0 / (fps as f64 * 1.05));
                std::thread::sleep((due - gap).saturating_duration_since(Instant::now()));

                let refine = enc.refine_due_in(now_ms(start)).map_or(250, |ms| ms.clamp(1, 250));
                match self.step(&mut *cap, &mut enc, &params, Duration::from_millis(refine), start)? {
                    Step::Sent(at, video) => {
                        // La suite d'une grande image n'attend que la liaison.
                        if enc.stats().late_tiles == 0 {
                            due = due.max(at) + gap;
                        }
                        filming = video.is_some();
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

    /// Point de l'écran vers lequel va le pointeur, au moment où l'image préparée maintenant sera vue.
    fn focus(&self, rtt: Duration) -> (usize, usize) {
        let ahead = (rtt + Duration::from_millis(100)).min(Duration::from_millis(400));
        let aim = self.pointer.aim.lock().unwrap().at(Instant::now(), ahead);
        let display = self.pointer.display.lock().unwrap();
        let (Some(p), Some(d)) = (aim, &*display) else { return (0, 0) };
        let to = |v: i32, size: u32| v.clamp(0, size.max(1) as i32 - 1) as usize;
        (to(p.0.saturating_sub(d.x), d.width), to(p.1.saturating_sub(d.y), d.height))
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

    /// Gestes de la main vers une cible, accélérés puis freinés, avec les retards du réseau : viser vaut mieux que suivre.
    #[test]
    fn le_pointeur_est_devance() {
        let zero = Instant::now();
        assert_eq!(Aim::default().at(zero, Duration::ZERO), None);
        let (mut follow, mut guess) = (0.0, 0.0);
        for (goal, time) in [(200.0, 200.0), (600.0, 300.0), (1200.0, 400.0), (1500.0, 700.0)] {
            let path = |ms: u64| {
                let t = (ms as f64 / time).min(1.0);
                (goal * t.powi(3) * (10.0 - 15.0 * t + 6.0 * t * t)) as i32
            };
            let mut aim = Aim::default();
            for ms in (0..time as u64).step_by(8) {
                let now = zero + Duration::from_millis(ms + ms * 7 % 11);
                aim.moved((path(ms), 500 - path(ms) / 3), now);
                let (x, y) = aim.at(now, Duration::from_millis(150)).unwrap();
                assert!(x as f64 <= goal * 1.7 && y <= 500, "{x} {y} à {ms} ms");
                // Position réelle quand l'image sera vue.
                let real = path(ms + 150) as f64;
                follow += (real - path(ms) as f64).abs() / goal;
                guess += (real - x as f64).abs() / goal;
            }
            // Pointeur arrêté depuis un moment : la zone est celle où il se trouve.
            let end = path(time as u64 / 8 * 8);
            aim.moved((end, 0), zero + Duration::from_millis(900));
            assert_eq!(aim.at(zero + Duration::from_millis(1200), Duration::from_millis(150)), Some((end, 0)));
        }
        assert!(guess < follow * 0.75, "écart {guess}, contre {follow} sans viser");
    }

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

    /// Hôte d'essai, sans accès par Internet ni relais, qui ne partage que des fichiers.
    fn essai_hote() -> Host {
        let o = HostOptions {
            name: "essai".into(),
            id: DeskId::random(),
            identity: Identity::generate().unwrap(),
            port: 0,
            secrets: vec![Secret::new("mot de passe")],
            relay: String::new(),
            relay_key: String::new(),
            internet: false,
            peers: None,
            guests: Vec::new(),
            rights: Rights::default(),
        };
        Host::start(o, |_| {}).unwrap()
    }

    /// Un client essaie plusieurs chemins à la fois : les connexions qui perdent la course, restées sans flux, ne doivent
    /// pas lui coûter sa place.
    #[test]
    fn des_chemins_en_parallele_n_empechent_pas_d_entrer() {
        let rt = crate::runtime().unwrap();
        let _guard = rt.enter();
        let host = essai_hote();
        rt.block_on(async {
            let net = quic::bind(0, None).unwrap();
            let addr = (std::net::Ipv4Addr::LOCALHOST, host.port()).into();
            let mut spare = Vec::new();
            for _ in 0..14 {
                spare.push(net.connect(addr).unwrap().await.unwrap());
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
            let conn = net.connect(addr).unwrap().await.unwrap();
            let (mut tx, mut rx) = conn.open_bi().await.unwrap();
            let password = auth::Credential::Password("mot de passe".into());
            let r = auth::login(&conn, &mut tx, &mut rx, "invité", password, Purpose::Files).await;
            assert!(r.is_ok(), "{:?}", r.err());
        });
    }

    /// Une seule adresse ne doit pas retenir toutes les places : ni avec des connexions muettes, ni avec des flux
    /// commencés et jamais finis.
    #[test]
    fn une_adresse_ne_retient_pas_toutes_les_places() {
        let rt = crate::runtime().unwrap();
        let _guard = rt.enter();
        let host = essai_hote();
        let shared = host.shared.clone();
        rt.block_on(async {
            let net = quic::bind(0, None).unwrap();
            let addr = (std::net::Ipv4Addr::LOCALHOST, host.port()).into();
            let mut held = Vec::new();
            for _ in 0..60 {
                let Ok(conn) = net.connect(addr).unwrap().await else { continue };
                // Un octet annonce le flux, puis plus rien.
                if let Ok((mut tx, rx)) = conn.open_bi().await {
                    let _ = tx.write_all(&[1]).await;
                    held.push((conn, tx, rx));
                }
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
            let n = shared.pending.load(Ordering::Acquire);
            assert!(n <= MAX_PENDING / 2, "{n} places sur {MAX_PENDING} retenues par une seule adresse");
        });
    }

    /// Enregistrer un réglage relance le partage : le port ne doit pas changer pour autant.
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
                peers: None,
                guests: Vec::new(),
                rights: Rights::default(),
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

    /// Avec l'accès par Internet, copier le diagnostic a figé toute la fenêtre (0.18 et 0.19) : un verrou y était pris deux fois.
    #[test]
    fn diagnostic_sans_blocage() {
        let rt = crate::runtime().unwrap();
        let _guard = rt.enter();
        let o = HostOptions {
            name: "essai".into(),
            id: DeskId::random(),
            identity: Identity::generate().unwrap(),
            port: 0,
            secrets: Vec::new(),
            relay: String::new(),
            relay_key: String::new(),
            internet: true,
            peers: None,
            guests: Vec::new(),
            rights: Rights::default(),
        };
        let host = Host::start(o, |_| {}).unwrap();
        assert!(host.shared.door().is_some());
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for code in [None, Some("RR90-62CP-1V5M")] {
                if let Some(c) = code {
                    host.let_in(c).unwrap();
                }
                tx.send(host.diagnostic()).unwrap();
            }
        });
        for text in ["code de l'autre poste : aucun", "0 paquet(s) reçu(s) de lui"] {
            let d = rx.recv_timeout(std::time::Duration::from_secs(20)).expect("diagnostic bloqué");
            assert!(d.contains(text), "{d}");
        }
    }

    /// L'invité apprend qu'il doit revenir, et retrouve le suivant au même endroit.
    #[test]
    fn passage_de_relais() {
        use crate::client::{self, Event, Target};
        let rt = crate::runtime().unwrap();
        let _guard = rt.enter();
        let start = |port| {
            let o = HostOptions {
                name: "essai".into(),
                id: DeskId::random(),
                identity: Identity::generate().unwrap(),
                port,
                secrets: vec![Secret::new("mot de passe")],
                relay: String::new(),
                relay_key: String::new(),
                internet: false,
                peers: None,
                guests: Vec::new(),
                rights: Rights::default(),
            };
            Host::start(o, |_| {}).unwrap()
        };
        let enter = |port: u16| {
            let (tx, events) = std::sync::mpsc::channel();
            let tx = Mutex::new(tx);
            let s = rt.block_on(async {
                let me = client::Me::default();
                let link = client::dial(&Target::Addr(format!("127.0.0.1:{port}")), &Default::default(), me, |_| {}).await.unwrap();
                let password = auth::Credential::Password("mot de passe".into());
                link.login("invité", password, Purpose::Files, move |e| drop(tx.lock().unwrap().send(e))).await.ok().unwrap()
            });
            (s, events)
        };
        let end = |events: std::sync::mpsc::Receiver<Event>| loop {
            if let Event::Closed { lost, .. } = events.recv_timeout(Duration::from_secs(5)).unwrap() {
                break lost;
            }
        };
        let first = start(0);
        let port = first.port();
        let (_s, events) = enter(port);
        let begun = Instant::now();
        first.hand_over();
        assert!(begun.elapsed() < Duration::from_secs(1), "{:?}", begun.elapsed());
        let second = start(port);
        assert_eq!(second.port(), port);
        assert!(end(events), "l'invité doit revenir");
        let (_s, events) = enter(port);
        drop(second);
        assert!(!end(events), "un arrêt voulu n'invite pas à revenir");
    }

    /// Une session de fichiers n'ouvre ni l'écran ni les commandes, et l'hôte peut lui retirer les fichiers à tout moment.
    #[test]
    fn fichiers_sans_controle_et_autorisations() {
        use crate::client::{self, Event, Step, Target};
        let rt = crate::runtime().unwrap();
        let _guard = rt.enter();
        let tmp = std::env::temp_dir().join(format!("vifdesk-droits-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join("recus")).unwrap();
        std::env::set_var("VIFDESK_RECUS", tmp.join("recus"));
        std::fs::write(tmp.join("note.txt"), "bonjour").unwrap();
        // Assez gros pour être encore en route quand l'autorisation est retirée.
        std::fs::File::create(tmp.join("gros.bin")).unwrap().set_len(8 << 30).unwrap();
        let o = HostOptions {
            name: "essai".into(),
            id: DeskId::random(),
            identity: Identity::generate().unwrap(),
            port: 0,
            secrets: vec![Secret::new("mot de passe")],
            relay: String::new(),
            relay_key: String::new(),
            internet: false,
            peers: None,
            guests: Vec::new(),
            rights: Rights { drawing: false, ..Default::default() },
        };
        let (tx, host_events) = std::sync::mpsc::channel();
        let tx = Mutex::new(tx);
        let host = Host::start(o, move |e| drop(tx.lock().unwrap().send(e))).unwrap();
        let (tx, events) = std::sync::mpsc::channel();
        let tx = Mutex::new(tx);
        let wait = Duration::from_secs(20);
        let s = rt.block_on(async {
            let me = client::Me::default();
            let link = client::dial(&Target::Addr(format!("127.0.0.1:{}", host.port())), &Default::default(), me, |_| {}).await.unwrap();
            let password = auth::Credential::Password("mot de passe".into());
            let events = move |e| drop(tx.lock().unwrap().send(e));
            link.login("invité", password, Purpose::Files, events).await.ok().unwrap()
        });
        let session = loop {
            match host_events.recv_timeout(wait).unwrap() {
                HostEvent::SessionStarted { session, control, .. } => {
                    assert!(!control);
                    break session;
                }
                _ => continue,
            }
        };
        let next = |what: &str| loop {
            match events.recv_timeout(wait).unwrap_or_else(|_| panic!("{what} : rien")) {
                Event::Frame | Event::Displays { .. } | Event::LocalControl(_) | Event::Cursor(_) => panic!("{what} : écran ouvert"),
                Event::Closed { why, .. } => panic!("{what} : fermé, {why}"),
                Event::Rights(r) => return Err(r),
                Event::Transfer { step: Step::Done(_), .. } => return Ok(None),
                Event::Transfer { step: Step::Failed(why), .. } => return Ok(Some(why)),
                _ => {}
            }
        };
        assert!(!next("droits").unwrap_err().drawing);
        s.push(vec![tmp.join("note.txt")]);
        assert_eq!(next("envoi"), Ok(None));
        assert_eq!(std::fs::read(tmp.join("recus/note.txt")).unwrap(), b"bonjour");
        // Retirés en plein envoi : il s'arrête et rien n'en reste.
        s.push(vec![tmp.join("gros.bin")]);
        loop {
            if let Event::Transfer { step: Step::Running(p), .. } = events.recv_timeout(wait).unwrap() {
                if p.done > 0 {
                    break;
                }
            }
        }
        let none = Rights { files: false, ..Default::default() };
        host.set_rights(session, none);
        let mut seen = [next("retrait"), next("retrait")];
        seen.sort_by_key(Result::is_ok);
        assert_eq!(seen[0], Err(none));
        assert!(seen[1].as_ref().unwrap().as_ref().unwrap().contains("n'autorise pas"), "{:?}", seen[1]);
        s.push(vec![tmp.join("note.txt")]);
        assert!(next("refus").unwrap().unwrap().contains("n'autorise pas"));
        let left = || std::fs::read_dir(tmp.join("recus")).unwrap().count();
        let end = Instant::now() + Duration::from_secs(5);
        while left() > 1 && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(left(), 1);
        host.set_rights(session, Rights::default());
        assert_eq!(next("rendus"), Err(Rights::default()));
        s.push(vec![tmp.join("note.txt")]);
        assert_eq!(next("de nouveau"), Ok(None));
        drop(s);
        drop(host);
        std::fs::remove_dir_all(&tmp).unwrap();
    }
}
