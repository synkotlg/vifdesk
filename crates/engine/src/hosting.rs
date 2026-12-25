//! Hébergement de l'accès par Internet : ce poste ouvre lui-même un port sur sa box (UPnP), sans
//! serveur intermédiaire. Le port est rouvert régulièrement et refermé à l'arrêt.
//!
//! La box ne sait pas toujours dire si l'accès est ouvert : port ouvert à la main, seconde box devant.
//! Ce poste essaie alors de se joindre par son adresse Internet. Un essai réussi prouve que c'est ouvert ;
//! un échec ne prouve rien, car beaucoup de box refusent ce détour depuis l'intérieur.

use crate::stun;
use anyhow::{bail, Context, Result};
use igd_next::{search_gateway, AddPortError, Gateway, PortMappingProtocol::UDP, RequestError, SearchOptions};
use serde::{Deserialize, Serialize};
use std::cell::Cell;
use std::collections::VecDeque;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use vifdesk_core::{proto::HOST_PORT, quic};

/// Durée demandée à la box : après un arrêt brutal, le port se referme de lui-même.
const LEASE: Duration = Duration::from_secs(3600);
const RENEW: Duration = Duration::from_secs(600);
/// Tant que l'accès n'est pas sûr. Court : la personne est peut-être en train de régler sa box.
const RETRY: Duration = Duration::from_secs(60);
/// Un changement de réseau est remarqué dans ce délai.
const WATCH: Duration = Duration::from_secs(60);
/// Une box a le droit de répondre jusqu'à trois secondes après la question.
const SEARCH: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 5 });
/// Durée de l'essai par l'adresse Internet, qui ne quitte pas la box.
const REACH: Duration = Duration::from_secs(2);
/// Tant que le pare-feu de ce poste bloque : la personne est peut-être en train de l'autoriser.
const UNBAR: Duration = Duration::from_millis(if cfg!(test) { 50 } else { 3000 });
/// Étapes gardées pour le diagnostic.
const STEPS: usize = 14;
const BARRED: &str = "Le pare-feu Windows de ce PC n'autorise pas Vifdesk : personne ne peut entrer. Ouvrez « Autoriser une \
     application via le Pare-feu Windows », puis cochez vifdesk en Privé et en Public.";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Hosting {
    Opening,
    /// Adresse à saisir sur l'autre poste, avec le port s'il n'est pas celui par défaut.
    Open(String),
    /// Adresse probable : d'ici, rien ne dit si la box laisse entrer.
    Unsure { address: String, why: String },
    Failed(String),
}

impl Hosting {
    fn found(&self) -> Option<&str> {
        match self {
            Self::Open(a) | Self::Unsure { address: a, .. } => Some(a),
            Self::Opening | Self::Failed(_) => None,
        }
    }

    /// Adresse Internet de ce poste, sûre ou probable.
    pub fn address(&self) -> Option<SocketAddrV4> {
        let a = self.found()?;
        a.parse().ok().or_else(|| Some(SocketAddrV4::new(a.parse().ok()?, HOST_PORT)))
    }
}

/// Comment chercher la box et vérifier l'accès.
struct Net {
    search: SocketAddr,
    /// Adresse de ce poste sur le réseau de la box.
    local: fn() -> Option<Ipv4Addr>,
    /// Adresse de ce poste vue d'Internet.
    public: Box<dyn Fn(Ipv4Addr) -> Option<Ipv4Addr> + Send>,
    /// Vrai si une connexion à cette adresse arrive bien ici.
    reach: Box<dyn Fn(SocketAddrV4) -> bool + Send>,
    /// Vrai si ce poste refuse lui-même les connexions vers ce port local.
    barred: Box<dyn Fn(u16) -> bool + Send>,
    /// Dernières étapes, avec leur heure.
    steps: Steps,
    /// Fichier où est notée l'adresse de ce poste que vise la règle de la box.
    memo: Option<PathBuf>,
}

type Steps = Arc<Mutex<VecDeque<(Instant, String)>>>;

fn say(steps: &Steps, what: String) {
    log::info!("{what}");
    let mut s = steps.lock().unwrap_or_else(|e| e.into_inner());
    if s.len() == STEPS {
        s.pop_front();
    }
    s.push_back((Instant::now(), what));
}

impl Net {
    fn say(&self, what: String) {
        say(&self.steps, what);
    }

    /// Adresse de ce poste quand la règle de la box a été posée, si elle a changé depuis. `works` : la règle
    /// mène bien ici, c'est donc la bonne. Une autre adresse Internet veut dire une autre box.
    fn moved_from(&self, public: Ipv4Addr, local: Ipv4Addr, works: bool) -> Option<Ipv4Addr> {
        let path = self.memo.as_ref()?;
        let noted = std::fs::read_to_string(path).ok().and_then(|t| {
            let (p, l) = t.trim().split_once(' ')?;
            Some((p.parse::<Ipv4Addr>().ok()?, l.parse::<Ipv4Addr>().ok()?))
        });
        match noted {
            Some((p, l)) if p == public && !works => Some(l).filter(|l| *l != local),
            n => {
                if n != Some((public, local)) {
                    if let Err(e) = std::fs::write(path, format!("{public} {local}")) {
                        log::warn!("{} : {e}", path.display());
                    }
                }
                None
            }
        }
    }

    fn real(me: [u8; 32], quit: Arc<AtomicBool>, memo: Option<PathBuf>) -> Self {
        let steps = Steps::default();
        let trace = steps.clone();
        let known = Cell::new(None);
        Self {
            search: SocketAddr::new(IpAddr::V4(Ipv4Addr::new(239, 255, 255, 250)), 1900),
            local: local_ip,
            public: Box::new(move |local| match known.get() {
                // Ne pas déranger le serveur extérieur à chaque essai.
                Some((l, ip, at)) if l == local && Instant::now() < at => Some(ip),
                _ => {
                    let ip = stun::public_ip(local)?;
                    known.set(Some((local, ip, Instant::now() + RENEW / 2)));
                    Some(ip)
                }
            }),
            reach: Box::new(move |at| {
                let r = comes_back(at, me, &quit);
                say(&trace, format!("essai par {at} : {}", r.as_ref().map_or_else(|e| format!("{e:#}"), |_| "ouvert".into())));
                r.is_ok()
            }),
            barred: Box::new(vifdesk_platform::firewall_blocks),
            steps,
            memo,
        }
    }
}

/// Se connecte à `at` et vérifie que c'est ce poste qui répond.
fn comes_back(at: SocketAddrV4, me: [u8; 32], quit: &AtomicBool) -> Result<()> {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    rt.block_on(async {
        let net = quic::bind(0, None)?;
        let stopped = async {
            while !quit.load(Ordering::Relaxed) {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        };
        let conn = tokio::select! {
            c = tokio::time::timeout(REACH, net.connect(at.into())?) => c.context("pas de réponse")??,
            _ = stopped => bail!("arrêt demandé"),
        };
        let same = quic::peer_fingerprint(&conn) == Some(me);
        conn.close(0u32.into(), b"");
        let _ = tokio::time::timeout(Duration::from_millis(200), net.endpoint.wait_idle()).await;
        anyhow::ensure!(same, "un autre poste répond");
        Ok(())
    })
}

/// Adresse de l'interface qui mène à Internet. Aucun paquet n'est envoyé.
fn local_ip() -> Option<Ipv4Addr> {
    let s = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    s.connect((Ipv4Addr::new(192, 0, 2, 1), 9)).ok()?;
    match s.local_addr().ok()?.ip() {
        IpAddr::V4(ip) if !ip.is_unspecified() => Some(ip),
        _ => None,
    }
}

/// Une erreur peut reprendre toute la réponse de la box : n'en garder que le début.
fn short(e: impl std::fmt::Display) -> String {
    e.to_string().chars().filter(|c| !c.is_control()).take(120).collect()
}

/// 100.64.0.0/10 et 192.0.0.0/24 : adresses internes d'un opérateur, partagées entre ses clients.
fn is_shared(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    (a == 100 && (64..128).contains(&b)) || (a, b, c) == (192, 0, 0)
}

pub fn is_public(ip: Ipv4Addr) -> bool {
    let a = ip.octets()[0];
    !(a == 0 || a >= 224 || is_shared(ip) || ip.is_private() || ip.is_loopback() || ip.is_link_local())
}

struct Mapping {
    /// `None` : rien à refermer, le port n'a pas été ouvert par ce programme.
    gateway: Option<Gateway>,
    public: SocketAddrV4,
    local: Ipv4Addr,
    until: Instant,
    /// Ce qui manque pour être sûr que l'accès fonctionne.
    doubt: Option<String>,
    /// Le pare-feu de ce poste bloque, quoi que fasse la box.
    barred: bool,
}

impl Mapping {
    fn address(&self) -> String {
        match self.public.port() {
            HOST_PORT => self.public.ip().to_string(),
            _ => self.public.to_string(),
        }
    }

    fn state(&self) -> Hosting {
        match &self.doubt {
            _ if self.barred => Hosting::Unsure { address: self.address(), why: BARRED.into() },
            None => Hosting::Open(self.address()),
            Some(why) => Hosting::Unsure { address: self.address(), why: why.clone() },
        }
    }

    fn close(&self) {
        if let Some(g) = &self.gateway {
            match g.remove_port(UDP, self.public.port()) {
                Ok(()) => log::info!("port {} refermé sur la box", self.public.port()),
                Err(e) => log::warn!("port {} non refermé sur la box : {}", self.public.port(), short(e)),
            }
        }
    }
}

/// `asked` : port extérieur à ouvrir de préférence ; `wanted` : ports à demander à la box, dans l'ordre.
fn open(net: &Net, port: u16, asked: u16, wanted: &[u16]) -> Result<Mapping> {
    let local = (net.local)().context("aucune connexion réseau")?;
    let until = Instant::now() + LEASE;
    let entry = |gateway, ip, p, doubt| Mapping { gateway, public: SocketAddrV4::new(ip, p), local, until, doubt, barred: false };
    if is_public(local) {
        return Ok(entry(None, local, port, None));
    }
    // Port ouvert à la main, peut-être : l'essayer, et ne jamais affirmer qu'il est fermé.
    let by_hand = |ip| {
        let open = (net.reach)(SocketAddrV4::new(ip, asked));
        let former = net.moved_from(ip, local, open);
        let why = if port != asked {
            format!(
                "Un autre programme de ce PC occupe le port {asked}, sans doute un second Vifdesk : personne ne peut entrer \
                 par la règle de la box. Fermez-le, puis relancez Vifdesk."
            )
        } else if let Some(f) = former {
            format!(
                "Ce PC a changé d'adresse sur la box : {f} avant, {local} maintenant. Dans la box, la règle du port UDP {asked} \
                 doit mener à {local}."
            )
        } else {
            format!(
                "La box n'ouvre pas le port elle-même, tout dépend de votre règle. Elle doit être exactement : UDP, port {asked}, \
                 vers {local}. Cette dernière adresse a pu changer depuis que la règle existe : comparez."
            )
        };
        entry(None, ip, asked, (!open).then_some(why))
    };
    let find = || {
        let mut o = SearchOptions::default();
        // Interface imposée : un réseau virtuel (WSL, VirtualBox) ne doit pas recevoir la recherche.
        o.bind_addr = (local, 0).into();
        o.broadcast_address = net.search;
        o.timeout = Some(SEARCH);
        #[cfg(test)]
        o.allowed_gateway_ips.push(net.search.ip());
        search_gateway(o)
    };
    // Second essai : un paquet de recherche peut se perdre, en Wi-Fi surtout.
    let g = match find().or_else(|_| find()) {
        Ok(g) => g,
        Err(e) => {
            net.say(format!("recherche de la box : {}", short(e)));
            return (net.public)(local).map(by_hand).with_context(|| {
                format!(
                    "Ni la box ni Internet n'ont répondu : vérifiez la connexion. Si le port UDP {asked} est ouvert vers \
                     {local} dans la box, l'accès fonctionne avec son adresse Internet."
                )
            });
        }
    };
    let external = match g.get_external_ip() {
        Ok(IpAddr::V4(ip)) if !ip.is_unspecified() => Some(ip),
        r => {
            net.say(format!("adresse extérieure de la box : {}", r.map_or_else(short, short)));
            None
        }
    };
    if external.is_some_and(is_shared) {
        bail!(
            "L'opérateur partage une même adresse Internet entre plusieurs clients : aucun port ne peut être ouvert. \
             Passez par un VPN ou vifdesk-relay, ou demandez une adresse IPv4 dédiée à l'opérateur."
        );
    }
    let sure = external.filter(|ip| is_public(*ip));
    let ip = sure.or_else(|| (net.public)(local)).context("La box a répondu, mais elle n'a pas accès à Internet.")?;
    for &p in wanted {
        let add = |lease| g.add_port(UDP, p, (local, port).into(), lease, "Vifdesk");
        let r = match add(LEASE.as_secs() as u32) {
            // Certaines box n'acceptent que les ouvertures sans limite de durée.
            Err(AddPortError::OnlyPermanentLeasesSupported | AddPortError::RequestError(RequestError::ErrorCode(..))) => add(0),
            r => r,
        };
        let Err(e) = r else {
            // La box donne une adresse qui n'est pas celle d'Internet : quelque chose se trouve devant elle.
            let doubt = (sure.is_none() && !(net.reach)(SocketAddrV4::new(ip, p))).then(|| {
                let front = external.map_or_else(|| "un autre appareil".into(), |e| format!("un autre appareil, qui l'appelle {e}"));
                format!(
                    "Port ouvert sur la box, mais elle se trouve derrière {front}. Cette adresse fonctionne si le port UDP {p} \
                     y est aussi ouvert. Si c'est l'opérateur (box 4G ou 5G), passez par un VPN ou vifdesk-relay."
                )
            });
            return Ok(entry(Some(g), ip, p, doubt));
        };
        net.say(format!("ouverture du port {p} : {}", short(&e)));
        match e {
            // Peut-être par une règle posée à la main vers ce poste : ne pas y toucher.
            AddPortError::PortInUse if (net.reach)(SocketAddrV4::new(ip, p)) => return Ok(entry(None, ip, p, None)),
            // La box ne répond plus : inutile d'insister.
            AddPortError::RequestError(r) if !matches!(r, RequestError::ErrorCode(..)) => break,
            // Port réservé ou hors de la plage du client : un autre peut convenir.
            _ => {}
        }
    }
    Ok(by_hand(ip))
}

type Report = Box<dyn Fn(Hosting) + Send>;

/// Ports extérieurs à essayer. Les suivants dépendent du poste : son adresse reste la même d'un jour à
/// l'autre quand plusieurs postes partagent une box. Il y en a dans chaque quart de la plage, car un
/// opérateur peut n'en laisser qu'un à son client.
fn candidates(port: u16, id: u32) -> Vec<u16> {
    let pick = |from: u16, count: u32| from + (id % count) as u16;
    vec![port, pick(49152, 16000), pick(33000, 14000), pick(20000, 12000), pick(10000, 6000)]
}

enum Order {
    /// Vérifier tout de suite.
    Check,
    /// Quelqu'un vient d'entrer depuis Internet.
    Reached,
}

fn run(net: &Net, orders: &Receiver<Order>, port: u16, mut wanted: Vec<u16>, report: Report) {
    report(Hosting::Opening);
    if orders.try_recv().is_err_and(|e| e == TryRecvError::Disconnected) {
        return;
    }
    let asked = wanted[0];
    let mut last = Hosting::Opening;
    let mut active: Option<Mapping> = None;
    // Adresses par lesquelles quelqu'un est déjà entré.
    let mut proven = None;
    'run: loop {
        let result = open(net, port, asked, &wanted);
        let held = |m: &Mapping| m.until > Instant::now() && (net.local)() == Some(m.local);
        let failed = match (result, active.take()) {
            // Une ouverture faite par la box tient jusqu'à son terme, même si la box se tait un moment.
            (Ok(Mapping { gateway: None, .. }), Some(a)) if a.gateway.is_some() && held(&a) => {
                active = Some(a);
                None
            }
            (Err(_), Some(a)) if held(&a) => {
                active = Some(a);
                None
            }
            (Ok(mut m), _) => {
                // Au renouvellement, garder le port déjà communiqué.
                let p = m.public.port();
                wanted.sort_by_key(|w| *w != p);
                if proven == Some((m.local, m.public)) {
                    m.doubt = None;
                }
                active = Some(m);
                None
            }
            (Err(e), _) => Some(Hosting::Failed(format!("{e:#}"))),
        };
        if let Some(m) = &mut active {
            m.barred = proven != Some((m.local, m.public)) && (net.barred)(port);
        }
        let state = failed.or_else(|| active.as_ref().map(Mapping::state)).unwrap_or(Hosting::Opening);
        let renewed = active.as_ref().is_some_and(|m| m.doubt.is_none() && !m.barred && m.until > Instant::now() + LEASE - RENEW);
        let mut tell = |s: Hosting| {
            if s != last {
                net.say(match &s {
                    Hosting::Opening => "vérification".into(),
                    s => format!("accès par Internet, depuis {} : {s:?}", (net.local)().map_or("aucun réseau".into(), |l| l.to_string())),
                });
                report(s.clone());
                last = s;
            }
        };
        tell(state);
        let (end, local) = (Instant::now() + if renewed { RENEW } else { RETRY }, (net.local)());
        while Instant::now() < end && (net.local)() == local {
            let left = end.saturating_duration_since(Instant::now());
            let barred = active.as_ref().is_some_and(|m| m.barred);
            match orders.recv_timeout(left.min(if barred { UNBAR } else { WATCH })) {
                Ok(Order::Check) => {
                    tell(Hosting::Opening);
                    break;
                }
                Ok(Order::Reached) => {
                    if let Some(m) = &mut active {
                        proven = Some((m.local, m.public));
                        if m.gateway.is_none() {
                            net.moved_from(*m.public.ip(), m.local, true);
                        }
                        (m.doubt, m.barred) = (None, false);
                        tell(m.state());
                    }
                }
                Err(RecvTimeoutError::Timeout) if barred && !(net.barred)(port) => break,
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break 'run,
            }
        }
    }
    if let Some(m) = active {
        m.close();
    }
}

/// Hébergement en cours. L'abandonner demande la fermeture du port, sans attendre.
pub struct Handle {
    orders: Option<Sender<Order>>,
    /// Interrompt un essai en cours.
    quit: Arc<AtomicBool>,
    steps: Steps,
    thread: Option<JoinHandle<()>>,
}

impl Handle {
    /// `port` : port local ; `wanted` : port extérieur souhaité ; `me` : empreinte du certificat de ce poste.
    /// `memo` : fichier où noter l'adresse de ce poste que vise la règle de la box.
    pub fn start(
        port: u16,
        wanted: u16,
        id: u32,
        me: [u8; 32],
        memo: Option<PathBuf>,
        report: impl Fn(Hosting) + Send + 'static,
    ) -> Self {
        let quit = Arc::<AtomicBool>::default();
        Self::on(Net::real(me, quit.clone(), memo), quit, port, candidates(wanted, id), Box::new(report))
    }

    fn on(net: Net, quit: Arc<AtomicBool>, port: u16, wanted: Vec<u16>, report: Report) -> Self {
        // Chacun son tour : la fermeture demandée juste avant ne doit pas annuler une nouvelle ouverture.
        static TURN: Mutex<()> = Mutex::new(());
        let (orders, rx) = channel();
        let steps = net.steps.clone();
        let work = move || {
            let _turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
            run(&net, &rx, port, wanted, report);
        };
        let thread = std::thread::Builder::new().name("vifdesk-box".into()).spawn(work);
        if let Err(e) = &thread {
            log::error!("hébergement impossible : {e}");
        }
        Self { orders: Some(orders), quit, steps, thread: thread.ok() }
    }

    fn order(&self, o: Order) {
        let _ = self.orders.as_ref().map(|t| t.send(o));
    }

    /// Dernières étapes, de la plus ancienne à la plus récente.
    pub fn steps(&self) -> Vec<String> {
        let s = self.steps.lock().unwrap_or_else(|e| e.into_inner());
        s.iter().map(|(at, what)| format!("il y a {} s : {what}", at.elapsed().as_secs())).collect()
    }

    /// Vérifie l'accès sans attendre le prochain essai.
    pub fn check(&self) {
        self.order(Order::Check);
    }

    /// À appeler quand une connexion est arrivée d'Internet : la box laisse donc entrer.
    pub fn reached(&self) {
        self.order(Order::Reached);
    }

    /// Ferme le port et attend la réponse de la box, dans la limite donnée.
    pub fn close(mut self, limit: Duration) {
        self.stop();
        let end = Instant::now() + limit;
        while self.thread.as_ref().is_some_and(|t| !t.is_finished()) && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn stop(&mut self) {
        self.quit.store(true, Ordering::Relaxed);
        self.orders = None;
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::Arc;

    /// Fausse box : recherche UPnP et requêtes d'ouverture, sur l'adresse locale.
    struct Router {
        search: SocketAddr,
        /// Port extérieur vers « adresse:port » intérieurs et durée.
        ports: Arc<Mutex<BTreeMap<u16, (String, u32)>>>,
    }

    fn tag<'a>(body: &'a str, name: &str) -> &'a str {
        body.split(&format!("<{name}>")).nth(1).and_then(|s| s.split('<').next()).unwrap_or("")
    }

    fn router(external: &'static str, permanent: bool) -> Router {
        let ports = Arc::new(Mutex::new(BTreeMap::new()));
        let http = TcpListener::bind("127.0.0.1:0").unwrap();
        let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
        let (search, at) = (udp.local_addr().unwrap(), http.local_addr().unwrap());
        std::thread::spawn(move || {
            let mut b = [0u8; 1500];
            loop {
                // Windows signale ici les réponses arrivées après la fin d'une recherche.
                let Ok((_, from)) = udp.recv_from(&mut b) else { continue };
                let _ = udp.send_to(format!("HTTP/1.1 200 OK\r\nLOCATION: http://{at}/d.xml\r\n\r\n").as_bytes(), from);
            }
        });
        let table = ports.clone();
        std::thread::spawn(move || {
            const S: &str = "urn:schemas-upnp-org:service:WANIPConnection:1";
            for mut c in http.incoming().flatten() {
                let (mut req, mut b) = (Vec::new(), [0u8; 4096]);
                let body = loop {
                    let n = c.read(&mut b).unwrap_or(0);
                    req.extend_from_slice(&b[..n]);
                    let t = String::from_utf8_lossy(&req).into_owned();
                    let Some((head, body)) = t.split_once("\r\n\r\n") else { continue };
                    let len = head.to_lowercase().split("content-length: ").nth(1).map_or(0, |s| {
                        s.lines().next().unwrap().trim().parse().unwrap()
                    });
                    if body.len() >= len || n == 0 {
                        break t.clone();
                    }
                };
                let soap = |x: String| (200, format!("<s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\"><s:Body>{x}</s:Body></s:Envelope>"));
                let fail = |n: u16| (500, format!("<s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\"><s:Body><s:Fault><faultcode>s:Client</faultcode><faultstring>UPnPError</faultstring><detail><UPnPError xmlns=\"urn:schemas-upnp-org:control-1-0\"><errorCode>{n}</errorCode><errorDescription>refus</errorDescription></UPnPError></detail></s:Fault></s:Body></s:Envelope>"));
                let port = tag(&body, "NewExternalPort").parse().unwrap_or(0);
                let (code, x) = if body.starts_with("GET /d.xml") {
                    (200, format!("<root xmlns=\"urn:schemas-upnp-org:device-1-0\"><device><deviceType>urn:schemas-upnp-org:device:InternetGatewayDevice:1</deviceType><deviceList><device><deviceType>urn:schemas-upnp-org:device:WANDevice:1</deviceType><deviceList><device><deviceType>urn:schemas-upnp-org:device:WANConnectionDevice:1</deviceType><serviceList><service><serviceType>{S}</serviceType><SCPDURL>/s.xml</SCPDURL><controlURL>/c</controlURL></service></serviceList></device></deviceList></device></deviceList></device></root>"))
                } else if body.starts_with("GET") {
                    let action = |name: &str, args: &[&str]| {
                        let args: String = args.iter().map(|a| format!("<argument><name>{a}</name><direction>in</direction></argument>")).collect();
                        format!("<action><name>{name}</name><argumentList>{args}</argumentList></action>")
                    };
                    let add = action("AddPortMapping", &["NewRemoteHost", "NewExternalPort", "NewProtocol", "NewInternalPort", "NewInternalClient", "NewEnabled", "NewPortMappingDescription", "NewLeaseDuration"]);
                    let del = action("DeletePortMapping", &["NewRemoteHost", "NewExternalPort", "NewProtocol"]);
                    (200, format!("<scpd xmlns=\"urn:schemas-upnp-org:service-1-0\"><actionList>{add}{del}</actionList></scpd>"))
                } else if body.contains("GetExternalIPAddress") {
                    soap(format!("<u:GetExternalIPAddressResponse xmlns:u=\"{S}\"><NewExternalIPAddress>{external}</NewExternalIPAddress></u:GetExternalIPAddressResponse>"))
                } else if body.contains("DeletePortMapping") {
                    match table.lock().unwrap().remove(&port) {
                        Some(_) => soap(format!("<u:DeletePortMappingResponse xmlns:u=\"{S}\"/>")),
                        None => fail(714),
                    }
                } else {
                    let lease: u32 = tag(&body, "NewLeaseDuration").parse().unwrap();
                    let to = format!("{}:{}", tag(&body, "NewInternalClient"), tag(&body, "NewInternalPort"));
                    let mut t = table.lock().unwrap();
                    if permanent && lease > 0 {
                        fail(725)
                    } else if t.get(&port).is_some_and(|(o, _): &(String, u32)| *o != to) {
                        fail(718)
                    } else {
                        t.insert(port, (to, lease));
                        soap(format!("<u:AddPortMappingResponse xmlns:u=\"{S}\"/>"))
                    }
                };
                let _ = write!(c, "HTTP/1.1 {code} OK\r\nContent-Type: text/xml\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{x}", x.len());
            }
        });
        Router { search, ports }
    }

    /// `public` : adresse vue d'Internet ; `open` : ports par lesquels ce poste arrive à se joindre.
    fn start(search: SocketAddr, port: u16, public: Option<&str>, open: &'static [u16]) -> (Handle, Receiver<Hosting>) {
        let (tx, rx) = channel();
        let public = public.map(|p| p.parse().unwrap());
        let net = Net {
            search,
            local: || Some(Ipv4Addr::LOCALHOST),
            public: Box::new(move |_| public),
            reach: Box::new(|at| open.contains(&at.port())),
            barred: Box::new(|_| false),
            steps: Steps::default(),
            memo: None,
        };
        let h = Handle::on(net, Arc::default(), port, candidates(HOST_PORT, 123_456_789), Box::new(move |s| drop(tx.send(s))));
        assert_eq!(next(&rx), Hosting::Opening);
        (h, rx)
    }

    fn next(rx: &Receiver<Hosting>) -> Hosting {
        rx.recv_timeout(Duration::from_secs(20)).unwrap()
    }

    fn host(r: &Router, port: u16) -> (Handle, Hosting) {
        let (h, rx) = start(r.search, port, None, &[]);
        let s = next(&rx);
        (h, s)
    }

    #[test]
    fn port_ouvert_puis_referme() {
        let r = router("82.65.1.2", false);
        let (h, s) = host(&r, 5000);
        assert_eq!(s, Hosting::Open("82.65.1.2".into()));
        assert_eq!(r.ports.lock().unwrap()[&HOST_PORT], ("127.0.0.1:5000".into(), 3600));
        h.close(Duration::from_secs(5));
        assert!(r.ports.lock().unwrap().is_empty());
    }

    #[test]
    fn port_pris_par_un_autre_poste() {
        let r = router("82.65.1.2", true);
        r.ports.lock().unwrap().insert(HOST_PORT, ("192.168.1.9:47110".into(), 0));
        let (h, s) = host(&r, 5000);
        let other = candidates(HOST_PORT, 123_456_789)[1];
        assert_eq!(s, Hosting::Open(format!("82.65.1.2:{other}")));
        assert_eq!(r.ports.lock().unwrap()[&other], ("127.0.0.1:5000".into(), 0));
        h.close(Duration::from_secs(5));
        // Le port de l'autre poste n'est pas touché.
        assert_eq!(r.ports.lock().unwrap().keys().collect::<Vec<_>>(), [&HOST_PORT]);
    }

    /// Une règle posée à la main vers ce poste est reconnue, et jamais effacée.
    #[test]
    fn port_ouvert_a_la_main_sur_une_box_upnp() {
        let r = router("82.65.1.2", false);
        r.ports.lock().unwrap().insert(HOST_PORT, ("127.0.0.1:47110".into(), 0));
        let (h, rx) = start(r.search, 5000, None, &[HOST_PORT]);
        assert_eq!(next(&rx), Hosting::Open("82.65.1.2".into()));
        h.close(Duration::from_secs(5));
        assert_eq!(r.ports.lock().unwrap().keys().collect::<Vec<_>>(), [&HOST_PORT]);
    }

    /// Sans UPnP, l'application ne prétend jamais que la box est fermée.
    #[test]
    fn port_ouvert_a_la_main_sans_upnp() {
        // Cette box reçoit la recherche et n'y répond pas.
        let silent = UdpSocket::bind("127.0.0.1:0").unwrap();
        let at = silent.local_addr().unwrap();
        let (a, rx) = start(at, HOST_PORT, Some("82.65.1.2"), &[HOST_PORT]);
        assert_eq!(next(&rx), Hosting::Open("82.65.1.2".into()));
        drop(a);
        let (b, rx) = start(at, HOST_PORT, Some("82.65.1.2"), &[]);
        let Hosting::Unsure { address, why } = next(&rx) else { panic!() };
        assert_eq!(address, "82.65.1.2");
        assert!(why.contains("47110") && why.contains("127.0.0.1"), "{why}");
        // Une entrée depuis Internet lève le doute, et il ne revient pas à la vérification suivante.
        b.reached();
        assert_eq!(next(&rx), Hosting::Open("82.65.1.2".into()));
        b.check();
        assert_eq!(next(&rx), Hosting::Opening);
        assert_eq!(next(&rx), Hosting::Open("82.65.1.2".into()));
    }

    /// La box a tout accepté, mais ce poste refuse les connexions : ne pas annoncer un accès ouvert.
    #[test]
    fn pare_feu_du_poste() {
        let r = router("82.65.1.2", false);
        let blocks = Arc::new(AtomicBool::new(true));
        let (tx, rx) = channel();
        let b = blocks.clone();
        let net = Net {
            search: r.search,
            local: || Some(Ipv4Addr::LOCALHOST),
            public: Box::new(|_| None),
            reach: Box::new(|_| false),
            barred: Box::new(move |port| port == 5000 && b.load(Ordering::Relaxed)),
            steps: Steps::default(),
            memo: None,
        };
        let h = Handle::on(net, Arc::default(), 5000, vec![HOST_PORT], Box::new(move |s| drop(tx.send(s))));
        assert_eq!(next(&rx), Hosting::Opening);
        let Hosting::Unsure { address, why } = next(&rx) else { panic!() };
        assert!(address == "82.65.1.2" && why.contains("pare-feu"), "{why}");
        // L'autorisation est remarquée sans rien demander.
        blocks.store(false, Ordering::Relaxed);
        assert_eq!(next(&rx), Hosting::Open("82.65.1.2".into()));
        // Quelqu'un qui entre a toujours raison contre les réglages lus.
        blocks.store(true, Ordering::Relaxed);
        h.reached();
        h.check();
        assert_eq!(next(&rx), Hosting::Opening);
        assert_eq!(next(&rx), Hosting::Open("82.65.1.2".into()));
        h.close(Duration::from_secs(5));
    }

    /// Sans UPnP, chaque raison connue d'échouer est dite, avec les valeurs à mettre dans la box.
    #[test]
    fn regle_de_la_box_qui_ne_mene_plus_ici() {
        let dir = std::env::temp_dir().join(format!("vifdesk-memo-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let memo = dir.join("box.txt");
        let silent = UdpSocket::bind("127.0.0.1:0").unwrap();
        let at = silent.local_addr().unwrap();
        let net = |works: bool| Net {
            search: at,
            local: || Some(Ipv4Addr::LOCALHOST),
            public: Box::new(|_| Some(Ipv4Addr::new(82, 65, 1, 2))),
            reach: Box::new(move |_| works),
            barred: Box::new(|_| false),
            steps: Steps::default(),
            memo: Some(memo.clone()),
        };
        let go = |port| open(&net(false), port, HOST_PORT, &[HOST_PORT]).unwrap().doubt.unwrap();
        let why = go(HOST_PORT);
        assert!(why.contains("UDP, port 47110, vers 127.0.0.1"), "{why}");
        assert_eq!(std::fs::read_to_string(&memo).unwrap(), "82.65.1.2 127.0.0.1");
        // L'ancienne adresse reste notée tant que rien ne prouve que la règle a été corrigée.
        std::fs::write(&memo, "82.65.1.2 192.168.1.20").unwrap();
        let why = go(HOST_PORT);
        assert!(why.contains("192.168.1.20 avant, 127.0.0.1 maintenant"), "{why}");
        assert!(go(5000).contains("occupe le port 47110"));
        let (box_ip, here) = (Ipv4Addr::new(82, 65, 1, 2), Ipv4Addr::LOCALHOST);
        assert!(net(false).moved_from(box_ip, here, false).is_some());
        assert!(net(false).moved_from(box_ip, here, true).is_none());
        assert!(net(false).moved_from(box_ip, here, false).is_none());
        // Une autre box n'a pas les mêmes règles.
        std::fs::write(&memo, "82.65.9.9 192.168.1.20").unwrap();
        assert!(net(false).moved_from(box_ip, here, false).is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn box_derriere_une_autre_box() {
        let r = router("192.168.1.20", false);
        let (h, rx) = start(r.search, 5000, Some("82.65.1.2"), &[]);
        let Hosting::Unsure { address, why } = next(&rx) else { panic!() };
        assert_eq!(address, "82.65.1.2");
        assert!(why.contains("192.168.1.20"), "{why}");
        assert!(r.ports.lock().unwrap().contains_key(&HOST_PORT));
        h.close(Duration::from_secs(5));
        assert!(r.ports.lock().unwrap().is_empty());
        let (_h, rx) = start(r.search, 5000, Some("82.65.1.2"), &[HOST_PORT]);
        assert_eq!(next(&rx), Hosting::Open("82.65.1.2".into()));
    }

    #[test]
    fn adresse_partagee_par_l_operateur() {
        let r = router("100.72.3.4", false);
        let (_h, s) = host(&r, 5000);
        assert!(matches!(s, Hosting::Failed(m) if m.contains("opérateur")));
        assert!(r.ports.lock().unwrap().is_empty());
    }

    #[test]
    fn box_sans_internet() {
        let r = router("", false);
        let (_h, s) = host(&r, 5000);
        assert!(matches!(s, Hosting::Failed(m) if m.contains("accès à Internet")));
        assert!(r.ports.lock().unwrap().is_empty());
    }

    /// L'essai reconnaît ce poste, et lui seul.
    #[test]
    fn essai_par_l_adresse_internet() {
        let me = quic::Identity::generate().unwrap();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let host = rt.block_on(async { quic::bind(0, Some(&me)) }).unwrap();
        let port = host.endpoint.local_addr().unwrap().port();
        rt.spawn(async move {
            while let Some(c) = host.endpoint.accept().await {
                tokio::spawn(async move { c.await.unwrap().closed().await });
            }
        });
        let at = SocketAddrV4::new(Ipv4Addr::LOCALHOST, port);
        let go = AtomicBool::new(false);
        comes_back(at, me.fingerprint(), &go).unwrap();
        assert!(comes_back(at, [0; 32], &go).is_err());
        let closed = UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        assert!(comes_back(SocketAddrV4::new(Ipv4Addr::LOCALHOST, closed), me.fingerprint(), &go).is_err());
        // Un arrêt n'attend pas la fin de l'essai, ici vers une prise qui ne répond jamais.
        let silent = UdpSocket::bind("127.0.0.1:0").unwrap();
        let at = SocketAddrV4::new(Ipv4Addr::LOCALHOST, silent.local_addr().unwrap().port());
        let t = Instant::now();
        assert!(comes_back(at, me.fingerprint(), &AtomicBool::new(true)).is_err() && t.elapsed() < REACH / 2);
    }

    #[test]
    fn adresses_publiques() {
        for (ip, public) in [
            ("82.65.1.2", true),
            ("100.63.0.1", true),
            ("100.64.0.1", false),
            ("100.127.9.9", false),
            ("192.0.0.2", false),
            ("192.168.1.1", false),
            ("10.0.0.1", false),
            ("0.0.0.0", false),
        ] {
            assert_eq!(is_public(ip.parse().unwrap()), public, "{ip}");
        }
    }
}
