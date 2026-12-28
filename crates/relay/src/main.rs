//! Serveur de mise en relation.
//!
//! Il associe un identifiant à une adresse, aide les deux postes à ouvrir une liaison directe et,
//! si leurs box s'y opposent, recopie les paquets. Le trafic reste chiffré de bout en bout : le
//! serveur ne voit ni l'écran, ni les frappes, ni le mot de passe.

use anyhow::{bail, Context, Result};
use std::collections::HashMap;
use std::future::IntoFuture;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use vifdesk_core::proto::{self, DeskId, FromRelay, SessionToken, ToRelay, OLDEST, RELAY_PORT, VERSION};
use vifdesk_core::quic::{self, Identity};
use vifdesk_core::quinn::{Connection, Incoming};

const IDLE: Duration = Duration::from_secs(30);
const MAX_MSG: usize = 4096;
/// Recherches permises par adresse et par minute : freine l'énumération et les essais de mot de passe.
const LOOKUPS_PER_MINUTE: u32 = 20;

struct Args {
    port: u16,
    relay_ports: (u16, u16),
    key: String,
    data: PathBuf,
}

const HELP: &str = "\
vifdesk-relay : serveur de mise en relation

  --port N             port UDP d'écoute (47120)
  --relay-ports A-B    ports UDP des sessions relayées (47200-47299)
  --key SECRET         clé exigée des postes ; fortement conseillée sur Internet
                       (ou variable VIFDESK_RELAY_KEY)
  --data DOSSIER       emplacement du registre (dossier courant)

Ouvrir ces ports en UDP dans le pare-feu du serveur.";

fn args() -> Result<Option<Args>> {
    let mut a = Args {
        port: RELAY_PORT,
        relay_ports: (47200, 47299),
        key: std::env::var("VIFDESK_RELAY_KEY").unwrap_or_default(),
        data: ".".into(),
    };
    let mut it = std::env::args().skip(1);
    while let Some(k) = it.next() {
        let mut v = || it.next().with_context(|| format!("valeur attendue après {k}"));
        match k.as_str() {
            "--port" => a.port = v()?.parse()?,
            "--relay-ports" => {
                let v = v()?;
                let (x, y) = v.split_once('-').context("format attendu : 47200-47299")?;
                a.relay_ports = (x.parse()?, y.parse()?);
                anyhow::ensure!(a.relay_ports.0 <= a.relay_ports.1, "plage de ports vide");
            }
            "--key" => a.key = v()?,
            "--data" => a.data = v()?.into(),
            "-h" | "--help" => {
                println!("{HELP}");
                return Ok(None);
            }
            _ => bail!("option inconnue : {k}\n\n{HELP}"),
        }
    }
    Ok(Some(a))
}

struct Online {
    serial: u64,
    addr: SocketAddr,
    lan: Vec<SocketAddr>,
    tx: mpsc::Sender<FromRelay>,
}

struct State {
    args: Args,
    online: Mutex<HashMap<DeskId, Online>>,
    /// Propriétaire de chaque identifiant : empreinte de son certificat.
    owners: Mutex<HashMap<DeskId, String>>,
    lookups: Mutex<HashMap<IpAddr, (u32, Instant)>>,
    serial: std::sync::atomic::AtomicU64,
}

#[tokio::main]
async fn main() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info,quinn=warn")).init();
    let Some(args) = args()? else { return Ok(()) };
    std::fs::create_dir_all(&args.data)?;
    let identity = load_identity(&args.data)?;
    let owners = load_owners(&args.data)?;
    let net = quic::bind(args.port, Some(&identity))?;
    if args.key.is_empty() {
        log::warn!("aucune clé définie : n'importe qui peut utiliser ce serveur");
    }
    log::info!("à l'écoute sur le port UDP {}, {} identifiants connus", args.port, owners.len());
    let state = Arc::new(State {
        args,
        online: Mutex::default(),
        owners: Mutex::new(owners),
        lookups: Mutex::default(),
        serial: Default::default(),
    });
    loop {
        tokio::select! {
            inc = net.endpoint.accept() => {
                let Some(inc) = inc else { return Ok(()) };
                let state = state.clone();
                tokio::spawn(async move {
                    let from = inc.remote_address();
                    if let Err(e) = serve(inc, &state).await {
                        log::debug!("{from} : {e:#}");
                    }
                });
            }
            _ = tokio::signal::ctrl_c() => {
                net.endpoint.close(0u32.into(), "serveur arrêté".as_bytes());
                net.endpoint.wait_idle().await;
                return Ok(());
            }
        }
    }
}

fn load_identity(dir: &Path) -> Result<Identity> {
    let path = dir.join("relay-identity.json");
    if let Ok(b) = std::fs::read(&path) {
        let (cert, key): (String, String) = serde_json::from_slice(&b).context("relay-identity.json illisible")?;
        return Ok(Identity { cert: hex::decode(cert)?, key: hex::decode(key)? });
    }
    let id = Identity::generate()?;
    write_private(&path, &serde_json::to_vec(&(hex::encode(&id.cert), hex::encode(&id.key)))?)?;
    Ok(id)
}

fn load_owners(dir: &Path) -> Result<HashMap<DeskId, String>> {
    match std::fs::read(dir.join("relay-ids.json")) {
        Ok(b) => {
            let list: Vec<(DeskId, String)> = serde_json::from_slice(&b).context("relay-ids.json illisible")?;
            Ok(list.into_iter().collect())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(HashMap::new()),
        Err(e) => Err(e.into()),
    }
}

fn write_private(path: &Path, data: &[u8]) -> Result<()> {
    use std::io::Write;
    let tmp = path.with_extension("tmp");
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    let mut f = o.open(&tmp)?;
    f.write_all(data)?;
    f.sync_all()?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// Comparaison dont la durée ne dépend pas du contenu.
fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0, |d, (x, y)| d | (x ^ y)) == 0
}

async fn serve(inc: Incoming, st: &Arc<State>) -> Result<()> {
    if !inc.remote_address_validated() {
        inc.retry().ok();
        return Ok(());
    }
    let conn = tokio::time::timeout(Duration::from_secs(10), inc.into_future()).await??;
    let (mut tx, mut rx) = tokio::time::timeout(Duration::from_secs(10), conn.accept_bi()).await??;
    let m: ToRelay = tokio::time::timeout(Duration::from_secs(10), proto::recv(&mut rx, MAX_MSG)).await??;
    let (version, key) = match &m {
        ToRelay::Register { version, key, .. } | ToRelay::Lookup { version, key, .. } => (*version, key),
    };
    let refusal = if version < OLDEST {
        Some(FromRelay::Version { relay: VERSION })
    } else if !same(key, &st.args.key) {
        Some(FromRelay::BadKey)
    } else {
        None
    };
    let answer = match (refusal, m) {
        (Some(r), _) => r,
        (None, ToRelay::Register { id, lan, .. }) => match claim(st, &conn, id)? {
            Some(r) => r,
            None => return host(st, conn, tx, id, lan).await,
        },
        (None, ToRelay::Lookup { id, .. }) => lookup(st, &conn, id).await,
    };
    proto::send(&mut tx, &answer).await?;
    let _ = tx.finish();
    // Le correspondant ferme lui-même après lecture.
    let _ = tokio::time::timeout(Duration::from_secs(20), conn.closed()).await;
    Ok(())
}

/// Premier arrivé, premier servi : l'identifiant reste ensuite lié à ce certificat.
fn claim(st: &State, conn: &Connection, id: DeskId) -> Result<Option<FromRelay>> {
    let print = hex::encode(quic::peer_fingerprint(conn).context("hôte sans certificat")?);
    if !id.is_valid() {
        bail!("identifiant invalide");
    }
    let mut owners = st.owners.lock().unwrap();
    match owners.get(&id) {
        Some(o) if *o == print => Ok(None),
        Some(_) => Ok(Some(FromRelay::IdTaken)),
        None => {
            owners.insert(id, print);
            let list: Vec<_> = owners.iter().collect();
            write_private(&st.args.data.join("relay-ids.json"), &serde_json::to_vec(&list)?)?;
            Ok(None)
        }
    }
}

async fn host(
    st: &State,
    conn: Connection,
    mut out: vifdesk_core::quinn::SendStream,
    id: DeskId,
    mut lan: Vec<SocketAddr>,
) -> Result<()> {
    lan.truncate(8);
    let (tx, mut rx) = mpsc::channel(8);
    let serial = st.serial.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    st.online.lock().unwrap().insert(id, Online { serial, addr: conn.remote_address(), lan, tx });
    log::info!("{id} en ligne depuis {}", conn.remote_address());
    let work = async {
        proto::send(&mut out, &FromRelay::Registered).await?;
        while let Some(m) = rx.recv().await {
            proto::send(&mut out, &m).await?;
        }
        Ok::<_, anyhow::Error>(())
    };
    let r = tokio::select! {
        r = work => r,
        _ = conn.closed() => Ok(()),
    };
    let mut online = st.online.lock().unwrap();
    // Le poste a pu se réinscrire entre-temps par une nouvelle connexion.
    if online.get(&id).is_some_and(|o| o.serial == serial) {
        online.remove(&id);
        log::info!("{id} hors ligne");
    }
    r
}

async fn lookup(st: &Arc<State>, conn: &Connection, id: DeskId) -> FromRelay {
    let from = conn.remote_address();
    {
        let mut l = st.lookups.lock().unwrap();
        let now = Instant::now();
        l.retain(|_, (_, t)| now - *t < Duration::from_secs(60));
        let e = l.entry(from.ip()).or_insert((0, now));
        e.0 += 1;
        if e.0 > LOOKUPS_PER_MINUTE {
            return FromRelay::Overloaded;
        }
    }
    let Some((addr, lan, tx)) =
        st.online.lock().unwrap().get(&id).map(|o| (o.addr, o.lan.clone(), o.tx.clone()))
    else {
        return FromRelay::Offline;
    };
    let Some((sock, relay_port)) = open_relay(st.args.relay_ports).await else {
        return FromRelay::Overloaded;
    };
    let token: SessionToken = rand::random();
    tokio::spawn(relay(sock, token));
    if tx.send(FromRelay::Incoming { client: from, relay_port, token }).await.is_err() {
        return FromRelay::Offline;
    }
    // Les adresses locales ne sont données qu'à un client situé derrière la même box.
    let lan = if from.ip() == addr.ip() { lan } else { Vec::new() };
    FromRelay::Found { host: addr, lan, relay_port, token }
}

async fn open_relay((a, b): (u16, u16)) -> Option<(UdpSocket, u16)> {
    let n = (b - a) as u32 + 1;
    let start = rand::random_range(0..n);
    for i in 0..n {
        let port = a + ((start + i) % n) as u16;
        if let Ok(s) = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, port)).await {
            return Some((s, port));
        }
    }
    None
}

/// Recopie les paquets entre les deux premières adresses qui présentent le jeton de session.
async fn relay(sock: UdpSocket, token: SessionToken) {
    let mut peers: [Option<SocketAddr>; 2] = [None, None];
    let mut buf = vec![0u8; 65536];
    let mut total = 0u64;
    while let Ok(r) = tokio::time::timeout(IDLE, sock.recv_from(&mut buf)).await {
        let Ok((n, from)) = r else { continue };
        if let Some(t) = proto::parse_punch(&buf[..n]) {
            if t == token && !peers.contains(&Some(from)) {
                if let Some(free) = peers.iter_mut().find(|p| p.is_none()) {
                    *free = Some(from);
                }
            }
            continue;
        }
        let to = match peers {
            [Some(a), Some(b)] if from == a => b,
            [Some(a), Some(b)] if from == b => a,
            _ => continue,
        };
        total += n as u64;
        let _ = sock.send_to(&buf[..n], to).await;
    }
    if total > 0 {
        log::info!("session relayée terminée, {} Kio", total / 1024);
    }
}
