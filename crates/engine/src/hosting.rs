//! Hébergement de l'accès par Internet : ce poste ouvre lui-même un port sur sa box (UPnP), sans
//! serveur intermédiaire. Le port est rouvert régulièrement et refermé à l'arrêt.

use anyhow::{bail, Context, Result};
use igd_next::{search_gateway, AddPortError, Gateway, PortMappingProtocol::UDP, RequestError, SearchOptions};
use serde::{Deserialize, Serialize};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::Mutex;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use vifdesk_core::proto::HOST_PORT;

/// Durée demandée à la box : après un arrêt brutal, le port se referme de lui-même.
const LEASE: Duration = Duration::from_secs(3600);
const RENEW: Duration = Duration::from_secs(600);
const FIRST_RETRY: Duration = Duration::from_secs(30);
/// Un changement de réseau est remarqué dans ce délai.
const WATCH: Duration = Duration::from_secs(60);
/// Une box a le droit de répondre jusqu'à trois secondes après la question.
const SEARCH: Duration = Duration::from_secs(5);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Hosting {
    Opening,
    /// Adresse à saisir sur l'autre poste, avec le port s'il n'est pas celui par défaut.
    Open(String),
    Failed(String),
}

/// Où chercher la box, et l'adresse de ce poste sur son réseau.
struct Net {
    search: SocketAddr,
    local: fn() -> Option<Ipv4Addr>,
}

const NET: Net = Net { search: SocketAddr::new(IpAddr::V4(Ipv4Addr::new(239, 255, 255, 250)), 1900), local: local_ip };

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

fn is_public(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    // 100.64.0.0/10 et 192.0.0.0/24 : adresses internes d'un opérateur, partagées entre ses clients.
    let shared = (a == 100 && (64..128).contains(&b)) || (a, b, c) == (192, 0, 0);
    !(a == 0 || a >= 224 || shared || ip.is_private() || ip.is_loopback() || ip.is_link_local())
}

struct Mapping {
    /// `None` : ce poste a sa propre adresse publique, il n'y a rien à ouvrir.
    gateway: Option<Gateway>,
    public: SocketAddrV4,
    local: Ipv4Addr,
    until: Instant,
}

impl Mapping {
    fn address(&self) -> String {
        match self.public.port() {
            HOST_PORT => self.public.ip().to_string(),
            _ => self.public.to_string(),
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

fn open(net: &Net, port: u16, wanted: &[u16]) -> Result<Mapping> {
    let local = (net.local)().context("aucune connexion réseau")?;
    let until = Instant::now() + LEASE;
    if is_public(local) {
        return Ok(Mapping { gateway: None, public: SocketAddrV4::new(local, port), local, until });
    }
    let manual = format!("Vous pouvez ouvrir vous-même le port UDP {port} vers {local} dans les réglages de la box.");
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
            log::info!("recherche de la box : {}", short(e));
            bail!("La box n'a pas répondu : l'ouverture automatique (UPnP) y est absente ou désactivée. {manual}");
        }
    };
    let ip = match g.get_external_ip() {
        Ok(IpAddr::V4(ip)) if is_public(ip) => ip,
        // Derrière une adresse partagée, certaines box donnent une adresse privée, d'autres aucune.
        r => {
            log::info!("adresse extérieure de la box : {}", r.map_or_else(short, short));
            bail!(
                "La box n'a pas d'adresse Internet à elle : elle est hors ligne, son opérateur partage une adresse \
                 entre plusieurs clients, ou une autre box se trouve devant. Sauf panne, passez par un VPN ou vifdesk-relay."
            );
        }
    };
    let mut lease = LEASE.as_secs() as u32;
    let mut wanted = wanted.iter();
    let mut next = wanted.next();
    while let Some(&p) = next {
        match g.add_port(UDP, p, (local, port).into(), lease, "Vifdesk") {
            Ok(()) => return Ok(Mapping { gateway: Some(g), public: SocketAddrV4::new(ip, p), local, until }),
            // Certaines box n'acceptent que les ouvertures sans limite de durée.
            Err(AddPortError::OnlyPermanentLeasesSupported | AddPortError::RequestError(RequestError::ErrorCode(..)))
                if lease > 0 =>
            {
                lease = 0
            }
            Err(AddPortError::PortInUse) => next = wanted.next(),
            Err(e) => {
                log::info!("ouverture du port {p} : {}", short(e));
                bail!("La box refuse d'ouvrir le port. {manual}");
            }
        }
    }
    bail!("Les ports essayés sont déjà pris sur la box par un autre appareil. {manual}")
}

type Report = Box<dyn Fn(Hosting) + Send>;

/// Ports extérieurs à essayer. Le second dépend du poste : son adresse reste la même d'un jour à l'autre
/// quand plusieurs postes partagent une box.
fn candidates(port: u16, id: u32) -> Vec<u16> {
    vec![port, 49152 + (id % 16000) as u16, 49152 + (id / 16000 % 16000) as u16]
}

fn run(net: &Net, stop: &Receiver<()>, port: u16, mut wanted: Vec<u16>, report: Report) {
    report(Hosting::Opening);
    let mut last = Hosting::Opening;
    let mut active: Option<Mapping> = None;
    let mut retry = FIRST_RETRY;
    while stop.try_recv() == Err(TryRecvError::Empty) {
        let result = open(net, port, &wanted);
        let mut wait = RENEW;
        let state = match (result, &active) {
            (Ok(m), _) => {
                retry = FIRST_RETRY;
                // Au renouvellement, garder le port déjà communiqué.
                let p = m.public.port();
                wanted.sort_by_key(|w| *w != p);
                let s = Hosting::Open(m.address());
                active = Some(m);
                s
            }
            (Err(e), a) => {
                wait = retry;
                retry = (retry * 2).min(RENEW);
                match a {
                    // Renouvellement manqué : l'ouverture précédente tient encore.
                    Some(m) if m.until > Instant::now() && (net.local)() == Some(m.local) => last.clone(),
                    _ => {
                        active = None;
                        Hosting::Failed(format!("{e:#}"))
                    }
                }
            }
        };
        if state != last {
            log::info!("accès par Internet : {state:?}");
            report(state.clone());
            last = state;
        }
        let (end, local) = (Instant::now() + wait, (net.local)());
        while Instant::now() < end && (net.local)() == local {
            let left = end.saturating_duration_since(Instant::now());
            if stop.recv_timeout(left.min(WATCH)) != Err(RecvTimeoutError::Timeout) {
                break;
            }
        }
    }
    if let Some(m) = active {
        m.close();
    }
}

/// Hébergement en cours. L'abandonner demande la fermeture du port, sans attendre.
pub struct Handle {
    stop: Option<Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl Handle {
    /// `port` : port local ; `wanted` : port extérieur souhaité.
    pub fn start(port: u16, wanted: u16, id: u32, report: impl Fn(Hosting) + Send + 'static) -> Self {
        Self::on(NET, port, candidates(wanted, id), Box::new(report))
    }

    fn on(net: Net, port: u16, wanted: Vec<u16>, report: Report) -> Self {
        // Chacun son tour : la fermeture demandée juste avant ne doit pas annuler une nouvelle ouverture.
        static TURN: Mutex<()> = Mutex::new(());
        let (stop, rx) = channel();
        let work = move || {
            let _turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
            run(&net, &rx, port, wanted, report);
        };
        let thread = std::thread::Builder::new().name("vifdesk-box".into()).spawn(work);
        if let Err(e) = &thread {
            log::error!("hébergement impossible : {e}");
        }
        Self { stop: Some(stop), thread: thread.ok() }
    }

    /// Ferme le port et attend la réponse de la box, dans la limite donnée.
    pub fn close(mut self, limit: Duration) {
        self.stop = None;
        let end = Instant::now() + limit;
        while self.thread.as_ref().is_some_and(|t| !t.is_finished()) && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(5));
        }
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

    fn host(r: &Router, port: u16) -> (Handle, Hosting) {
        let (tx, rx) = channel();
        let net = Net { search: r.search, local: || Some(Ipv4Addr::LOCALHOST) };
        let h = Handle::on(net, port, candidates(HOST_PORT, 123_456_789), Box::new(move |s| drop(tx.send(s))));
        assert_eq!(rx.recv_timeout(Duration::from_secs(20)).unwrap(), Hosting::Opening);
        let s = rx.recv_timeout(Duration::from_secs(20)).unwrap();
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

    #[test]
    fn adresse_partagee_par_l_operateur() {
        for external in ["100.72.3.4", ""] {
            let r = router(external, false);
            let (_h, s) = host(&r, 5000);
            assert!(matches!(s, Hosting::Failed(m) if m.contains("opérateur")));
            assert!(r.ports.lock().unwrap().is_empty());
        }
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
