//! Accès par Internet sans toucher à la box, ni serveur intermédiaire.
//!
//! Une box laisse entrer les réponses à ce qui vient d'en sortir. Les deux postes s'envoient donc des paquets l'un
//! vers l'autre : chacun passe pour la réponse de l'autre. Il faut pour cela que chacun connaisse l'adresse de
//! l'autre, d'où deux codes, que les personnes se transmettent elles-mêmes.
//!
//! L'invité reprend toujours le même port. Sa box lui redonne en général la même adresse, et l'hôte se souvient
//! d'elle : les connexions suivantes ne demandent plus de code.
//!
//! Si la connexion d'un des deux postes change de port à chaque correspondant, `fan.rs` cherche lequel.
//!
//! Certaines box notent tout paquet inconnu qui leur arrive, parce qu'elles y répondent ou le confient à un appareil (« DMZ »).
//! L'invité frappe avant que l'hôte ne soit prêt : sa place est alors prise dans la box de l'hôte, dont la réponse sort par un autre
//! port et se perd. L'hôte ouvre donc aussi des portes de côté ([`SIDES`]), où l'invité n'envoie que des paquets arrêtés en chemin :
//! ils ouvrent sa propre box, et le premier paquet à passer est celui de l'hôte.

use crate::{fan, listen, stun};
use anyhow::{bail, ensure, Result};
use serde::{Deserialize, Serialize};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, mpsc, Notify};
use vifdesk_core::proto::{self, DeskId};
use vifdesk_core::quic::{self, Bound, Identity};
use vifdesk_core::quinn::Connection;

/// Une box oublie souvent en 30 secondes ce qui est sorti.
const KEEP: Duration = Duration::from_secs(20);
/// Durée pendant laquelle une prise trouvée attend son invité.
const UNUSED: Duration = Duration::from_secs(30);
/// Avec des invités à qui écrire, la box garde déjà la même adresse : la vérifier moins souvent suffit.
const RECHECK: Duration = Duration::from_secs(300);
/// Rythme et durée des premiers envois vers un nouvel invité.
const FAST: Duration = Duration::from_millis(250);
const FAST_FOR: Duration = Duration::from_secs(15);
/// Temps laissé aux personnes pour se transmettre les codes.
pub const PATIENCE: Duration = Duration::from_secs(600);
/// Invités dont l'hôte se souvient.
pub const MAX_GUESTS: usize = 8;
/// Invités annoncés par l'annuaire : n'importe qui peut s'y annoncer, ils ont donc peu de place et peu de temps.
const MAX_CALLS: usize = 3;
const CALL_FOR: Duration = Duration::from_secs(45);
/// Recherches de port (voir `fan.rs`) accordées d'un coup, puis une de plus toutes les deux minutes : chacune envoie 2 000 petits
/// paquets à une adresse que n'importe qui a pu inscrire dans l'annuaire.
const PROBES: f32 = 3.0;
const PROBE_EVERY: Duration = Duration::from_secs(120);
/// Avant de chercher de nouveau pour le même invité.
const PROBE_AGAIN: Duration = Duration::from_secs(12);
/// Portes de côté : la suivante de chaque port de la porte, et le nombre de machines que passent les paquets de l'invité. Deux
/// suffisent pour sortir de sa box, plus s'il y a un second routeur ou celui d'un opérateur.
const SIDES: [u32; 6] = [2, 4, 7, 2, 4, 7];
/// Les trois dernières s'ouvrent après ce délai : l'inverse arrive aussi, quand l'hôte frappe avant que l'invité ne le connaisse.
const LATE: Duration = Duration::from_secs(8);
/// Rythme de ces paquets arrêtés en chemin.
const WHISPER: Duration = Duration::from_secs(10);
/// Au-delà, l'hôte dit que la liaison ne se fait pas.
const STUCK: Duration = Duration::from_secs(30);
const BOTH: &str = "Les deux connexions changent de port à chaque correspondant (4G ou réseau d'entreprise des deux côtés) : elles ne \
     peuvent pas se joindre directement. Mettez l'un des deux postes sur une autre connexion.";

/// À qui appartient l'adresse que porte un code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    Host,
    Guest,
}

/// Adresse et port en 12 caractères faciles à dicter, avec de quoi repérer une faute de frappe.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Code {
    pub side: Side,
    pub at: SocketAddrV4,
}

/// Sans I, L, O ni U, trop faciles à confondre.
const LETTERS: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
const CHECK_BITS: u32 = 11;

fn check(v: u64) -> u64 {
    // FNV-1a : une lettre fausse change le contrôle.
    let h = v.to_be_bytes().iter().fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ *b as u64).wrapping_mul(0x100_0000_01b3));
    (h ^ h >> 23 ^ h >> 47) & ((1 << CHECK_BITS) - 1)
}

impl std::fmt::Display for Code {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        let v = (u32::from(*self.at.ip()) as u64) << 17 | (self.at.port() as u64) << 1 | (self.side == Side::Guest) as u64;
        let v = v << CHECK_BITS | check(v);
        for i in 0..12 {
            if i > 0 && i % 4 == 0 {
                f.write_str("-")?;
            }
            write!(f, "{}", LETTERS[(v >> (55 - 5 * i) & 31) as usize] as char)?;
        }
        Ok(())
    }
}

impl std::str::FromStr for Code {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        const WRONG: &str = "Ce code est mal recopié : il comporte 12 lettres ou chiffres, comme K7QF-2M9X-ABCD.";
        let (mut v, mut n) = (0u64, 0);
        for c in s.chars().filter(|c| !c.is_whitespace() && *c != '-') {
            let c = match c.to_ascii_uppercase() {
                'O' => '0',
                'I' | 'L' => '1',
                c => c,
            };
            let Some(d) = LETTERS.iter().position(|l| *l as char == c) else { bail!(WRONG) };
            n += 1;
            ensure!(n <= 12, WRONG);
            v = v << 5 | d as u64;
        }
        let data = v >> CHECK_BITS;
        ensure!(n == 12 && check(data) == v & ((1 << CHECK_BITS) - 1), WRONG);
        let at = SocketAddrV4::new(Ipv4Addr::from((data >> 17) as u32), (data >> 1) as u16);
        ensure!(stun::is_public(*at.ip()), WRONG);
        Ok(Self { side: if data & 1 == 1 { Side::Guest } else { Side::Host }, at })
    }
}

/// Vrai pour un texte qui a la forme d'un code, même mal recopié.
pub fn looks_like_code(s: &str) -> bool {
    let groups: Vec<&str> = s.trim().split('-').collect();
    groups.len() == 3 && groups.iter().all(|g| g.len() == 4 && g.bytes().all(|b| b.is_ascii_alphanumeric()))
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Invite {
    /// Code à saisir sur l'autre poste.
    Code(String),
    /// Ce moyen ne marche pas ici, avec la raison.
    Closed(String),
}

impl Invite {
    /// Adresse que porte le code.
    pub fn address(&self) -> Option<SocketAddrV4> {
        match self {
            Self::Code(c) => c.parse().ok().map(|c: Code| c.at),
            Self::Closed(_) => None,
        }
    }
}

/// Ce qu'est devenu l'invité dont la personne sur place a saisi le code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Entry {
    Waiting,
    Entered,
    /// Rien n'est arrivé depuis [`STUCK`].
    Stuck,
}

struct Guest {
    at: SocketAddrV4,
    /// Début de cette demande.
    since: Instant,
    /// Fin de l'attente ; `None` pour qui est déjà entré.
    until: Option<Instant>,
    fast: Instant,
    /// Annoncé par l'annuaire, pas encore entré.
    called: bool,
    /// Dernière recherche de port pour cet invité.
    probed: Option<Instant>,
}

/// Recherche de port en cours, et ce qu'il en reste à accorder.
struct Probe {
    task: Option<tokio::task::JoinHandle<()>>,
    left: f32,
    at: Instant,
}

/// Prise ouverte pour des invités, en plus de la porte.
struct Other {
    net: Arc<Bound>,
    /// Dernière fois qu'elle a pu servir.
    seen: Instant,
    /// Rang dans [`SIDES`], pour une porte de côté.
    side: Option<usize>,
}

/// Porte de l'hôte : une prise à part, car une vieille règle de la box sur le port habituel détournerait les paquets.
pub struct Door {
    pub net: Arc<Bound>,
    identity: Identity,
    guests: Mutex<Vec<Guest>>,
    changed: Notify,
    /// Le port de ce poste change à chaque correspondant.
    shifting: AtomicBool,
    /// La box montre le port de la porte tel quel, donc aussi ceux des portes de côté.
    kept: AtomicBool,
    probe: Mutex<Probe>,
    others: Mutex<Vec<Other>>,
    entries: mpsc::UnboundedSender<Arc<Bound>>,
    /// Dernier code saisi sur ce poste : adresse, heure, et si l'invité est entré.
    asked: Mutex<Option<(SocketAddrV4, Instant, bool)>>,
}

impl Door {
    /// Doit être appelé dans un contexte tokio. Des invités peuvent aussi entrer par les prises rendues par le second élément.
    pub fn open(id: DeskId, identity: &Identity, known: &[SocketAddrV4]) -> Result<(Self, mpsc::UnboundedReceiver<Arc<Bound>>)> {
        let net = Arc::new(listen(41000 + (id.number() % 6000) as u16, Some(identity))?);
        let now = Instant::now();
        let known = known.iter().take(MAX_GUESTS);
        let guests = known.map(|at| Guest { at: *at, since: now, until: None, fast: now, called: false, probed: None }).collect();
        let (entries, found) = mpsc::unbounded_channel();
        let door = Self {
            net,
            identity: identity.clone(),
            guests: Mutex::new(guests),
            changed: Notify::new(),
            shifting: AtomicBool::new(false),
            kept: AtomicBool::new(false),
            probe: Mutex::new(Probe { task: None, left: PROBES, at: now }),
            others: Mutex::default(),
            entries,
            asked: Mutex::default(),
        };
        Ok((door, found))
    }

    /// Ce que la box fait du port de ce poste, pour le diagnostic.
    pub fn kind(&self) -> &'static str {
        match (self.shifting.load(Ordering::Relaxed), self.kept.load(Ordering::Relaxed)) {
            (true, _) => "prête, port différent pour chaque correspondant",
            (_, true) => "prête, port gardé par la box",
            _ => "prête, port changé par la box",
        }
    }

    fn port(&self) -> u16 {
        self.net.raw.local_addr().map_or(0, |a| a.port())
    }

    /// Laisse entrer le poste qui affiche ce code.
    pub fn let_in(&self, code: &str) -> Result<()> {
        let code: Code = code.parse()?;
        ensure!(
            code.side == Side::Guest,
            "Ce code est une invitation : il se saisit dans « Contrôler un autre poste ». Ici, collez celui que l'autre poste affiche ensuite."
        );
        self.keep(code.at, Some(Instant::now() + PATIENCE));
        *self.asked.lock().unwrap() = Some((code.at, Instant::now(), false));
        // Une personne le demande : ce n'est pas un inconnu de l'annuaire.
        let mut p = self.probe.lock().unwrap();
        p.left = p.left.max(1.0);
        drop(p);
        self.changed.notify_one();
        Ok(())
    }

    /// Suite donnée au dernier code saisi, et depuis combien de temps.
    pub fn entry(&self) -> Option<(Entry, Duration)> {
        let (_, since, entered) = (*self.asked.lock().unwrap())?;
        let state = match since.elapsed() {
            _ if entered => Entry::Entered,
            t if t < STUCK => Entry::Waiting,
            _ => Entry::Stuck,
        };
        Some((state, since.elapsed()))
    }

    /// Laisse entrer un poste qui s'est annoncé dans l'annuaire. Ne prend jamais la place des autres invités.
    pub fn call(&self, at: SocketAddrV4) {
        let now = Instant::now();
        let mut g = self.guests.lock().unwrap();
        if let Some(g) = g.iter_mut().find(|g| g.at == at) {
            // Un invité déjà venu, qui revient.
            if g.until.is_none() && now >= g.fast {
                g.since = now;
            }
            g.fast = now + FAST_FOR;
            g.until = g.until.map(|u| u.max(now + CALL_FOR));
        } else {
            if g.iter().filter(|g| g.called).count() >= MAX_CALLS {
                let oldest = g.iter().position(|g| g.called);
                oldest.map(|i| g.remove(i));
            }
            g.push(Guest { at, since: now, until: Some(now + CALL_FOR), fast: now + FAST_FOR, called: true, probed: None });
        }
        drop(g);
        self.changed.notify_one();
    }

    /// Un invité est entré. Vrai s'il faut se souvenir de lui : les prochaines fois, il n'aura plus de code à donner.
    pub fn entered(&self, at: SocketAddrV4) -> bool {
        if let Some((who, _, entered)) = &mut *self.asked.lock().unwrap() {
            *entered |= who.ip() == at.ip();
        }
        let mut g = self.guests.lock().unwrap();
        let before = g.len();
        // Son port aura changé la prochaine fois : l'adresse d'aujourd'hui ne servirait à rien.
        g.retain(|g| !(stun::shifting(g.at) && g.at.ip() == at.ip()));
        let lasting = g.len() == before;
        drop(g);
        // Il avait le mot de passe : les recherches faites pour lui ne comptent pas.
        let mut p = self.probe.lock().unwrap();
        p.left = PROBES;
        if lasting {
            drop(p);
            self.keep(at, None);
        } else if let Some(t) = p.task.take() {
            t.abort();
        }
        lasting
    }

    fn keep(&self, at: SocketAddrV4, until: Option<Instant>) {
        let now = Instant::now();
        let mut g = self.guests.lock().unwrap();
        let known = g.iter().any(|g| g.at == at && g.until.is_none());
        g.retain(|g| g.at != at);
        let fast = if until.is_some() { now + FAST_FOR } else { now };
        g.insert(0, Guest { at, since: now, until: until.filter(|_| !known), fast, called: false, probed: None });
        let mut others = 0;
        g.retain(|g| {
            // Les invités de passage s'en vont d'eux-mêmes.
            let passing = g.called || stun::shifting(g.at);
            others += !passing as usize;
            passing || others <= MAX_GUESTS
        });
    }

    /// Ouvre les portes de côté tant qu'un invité attend, et y frappe pour lui.
    fn flank(&self) {
        let now = Instant::now();
        // Combien de portes pour chaque invité.
        let waiting: Vec<(SocketAddrV4, usize)> = {
            let g = self.guests.lock().unwrap();
            let waits = g.iter().filter(|g| g.until.is_some() || now < g.fast);
            waits.map(|g| (g.at, if now - g.since < LATE { SIDES.len() / 2 } else { SIDES.len() })).collect()
        };
        let Some(most) = waiting.iter().map(|w| w.1).max().filter(|_| self.kept.load(Ordering::Relaxed)) else { return };
        let first = self.port();
        let mut others = self.others.lock().unwrap();
        for i in 0..most {
            if !others.iter().any(|o| o.side == Some(i)) {
                let Some(port) = first.checked_add(1 + i as u16) else { continue };
                // Port pris : les autres portes suffiront.
                let Ok(net) = quic::bind(port, Some(&self.identity)).map(Arc::new) else { continue };
                let _ = self.entries.send(net.clone());
                others.push(Other { net, seen: now, side: Some(i) });
            }
        }
        let knock = proto::punch(&Default::default());
        for o in others.iter_mut() {
            let Some(i) = o.side else { continue };
            o.seen = now;
            for (at, _) in waiting.iter().filter(|w| i < w.1 && !stun::shifting(w.0)) {
                let _ = o.net.raw.send_to(&knock, at);
            }
        }
    }

    /// Lance une recherche de port pour un invité qui l'attend, s'il y en a un.
    fn search(self: &Arc<Self>) {
        let (now, here) = (Instant::now(), self.shifting.load(Ordering::Relaxed));
        let mut p = self.probe.lock().unwrap();
        p.left = PROBES.min(p.left + (now - p.at).as_secs_f32() / PROBE_EVERY.as_secs_f32());
        p.at = now;
        if p.left < 1.0 || p.task.as_ref().is_some_and(|t| !t.is_finished()) {
            return;
        }
        let mut g = self.guests.lock().unwrap();
        // Si les deux postes sont dans ce cas, chercher ne mènerait à rien : l'invité le sait aussi, et le dit.
        let waits = |g: &&mut Guest| now < g.fast && stun::shifting(g.at) != here && g.probed.is_none_or(|t| now - t >= PROBE_AGAIN);
        let Some(g) = g.iter_mut().find(waits) else { return };
        g.probed = Some(now);
        let at = g.at;
        p.left -= 1.0;
        log::info!("recherche du port {} pour un invité", if here { "de ce poste" } else { "de l'autre poste" });
        let door = Arc::downgrade(self);
        if here {
            p.task = Some(tokio::spawn(async move {
                match tokio::time::timeout(CALL_FOR, fan::open(at)).await {
                    Ok(Ok((s, at))) => drop(door.upgrade().map(|d| d.found(s, at))),
                    Ok(Err(e)) => log::warn!("recherche de port : {e:#}"),
                    Err(_) => log::info!("recherche de port : l'invité n'a pas trouvé"),
                }
            }));
        } else if let Ok(raw) = self.net.raw.try_clone() {
            let others = self.others.lock().unwrap();
            let side = others.iter().find(|o| o.side == Some(fan::SIDE as usize - 1)).and_then(|o| o.net.raw.try_clone().ok());
            p.task = Some(tokio::spawn(async move {
                let from: Vec<_> = [Some(&raw), side.as_ref()].into_iter().flatten().collect();
                fan::knock(&from, *at.ip(), fan::BRISK).await
            }));
        }
    }

    /// Cette prise mène à l'invité : lui dire laquelle c'est, et l'écouter.
    fn found(&self, s: std::net::UdpSocket, at: SocketAddrV4) -> Result<()> {
        let net = Arc::new(quic::adopt(s, Some(&self.identity))?);
        self.others.lock().unwrap().push(Other { net: net.clone(), seen: Instant::now(), side: None });
        let _ = self.entries.send(net.clone());
        tokio::spawn(async move {
            for _ in 0..8 {
                let _ = net.raw.send_to(&proto::punch(&Default::default()), at);
                tokio::time::sleep(FAST).await;
            }
        });
        Ok(())
    }

    /// Ferme la porte et les prises trouvées, en disant pourquoi.
    pub fn close(&self, code: u32, why: &str) {
        if let Some(t) = self.probe.lock().unwrap().task.take() {
            t.abort();
        }
        self.net.endpoint.close(code.into(), why.as_bytes());
        for o in self.others.lock().unwrap().drain(..) {
            o.net.endpoint.close(code.into(), why.as_bytes());
        }
    }

    /// Garde la porte entrouverte. Au repos : un petit paquet par invité toutes les vingt secondes.
    pub async fn run(self: Arc<Self>, tell: impl Fn(Invite)) {
        let knock = proto::punch(&Default::default());
        let (mut asked, mut last) = (None::<Instant>, None);
        loop {
            let now = Instant::now();
            let (to, fast) = {
                let mut g = self.guests.lock().unwrap();
                g.retain(|g| g.until.is_none_or(|u| now < u));
                (g.iter().map(|g| g.at).filter(|at| !stun::shifting(*at)).collect::<Vec<_>>(), g.iter().any(|g| now < g.fast))
            };
            self.flank();
            self.search();
            self.others.lock().unwrap().retain(|o| {
                let used = o.net.endpoint.open_connections() > 0 || o.seen.elapsed() < UNUSED;
                if !used {
                    o.net.endpoint.close(0u32.into(), b"");
                }
                used
            });
            for at in &to {
                let _ = self.net.raw.send_to(&knock, at);
            }
            let every = if to.is_empty() { Duration::ZERO } else { RECHECK };
            if !fast && asked.is_none_or(|t| t.elapsed() >= every) {
                asked = Some(now);
                let state = match stun::mapped(&self.net).await {
                    Ok(at) => {
                        self.shifting.store(stun::shifting(at), Ordering::Relaxed);
                        self.kept.store(at.port() == self.port(), Ordering::Relaxed);
                        Invite::Code(Code { side: Side::Host, at }.to_string())
                    }
                    Err(e) => Invite::Closed(format!("{e:#}")),
                };
                if last.as_ref() != Some(&state) {
                    log::info!("invitation : {state:?}");
                    tell(state.clone());
                    last = Some(state);
                }
            }
            let _ = tokio::time::timeout(if fast { FAST } else { KEEP }, self.changed.notified()).await;
        }
    }
}

/// Se connecte à l'hôte, dont `to` est l'adresse vue d'Internet ; `mine` est celle de `net`, si elle est connue. Recommence tant que
/// l'appelant attend. La liaison peut aboutir par une autre prise que `net`.
pub async fn reach(net: Arc<Bound>, mine: Option<SocketAddrV4>, to: SocketAddrV4) -> Result<(Arc<Bound>, Connection)> {
    const TRY: Duration = Duration::from_secs(2);
    // Chaque essai garde aussi notre box ouverte aux paquets de l'hôte.
    async fn dial(net: &Bound, to: SocketAddrV4) -> Result<Option<Connection>> {
        let c = tokio::time::timeout(TRY, net.connect(to.into())?).await;
        if let Ok(Err(e)) = &c {
            log::info!("essai vers l'hôte : {e:#}");
            tokio::time::sleep(FAST).await;
        }
        Ok(c.ok().and_then(Result::ok))
    }
    let (here, there) = (mine.is_some_and(stun::shifting), stun::shifting(to));
    ensure!(!here || !there, BOTH);
    // Écouter avant d'écrire : la réponse peut suivre aussitôt.
    let knocks = net.knocks.subscribe();
    // Ce poste a aussi une porte de côté, pour frapper chez un hôte dont le port change.
    let side = match net.raw.local_addr()?.port().checked_add(fan::SIDE) {
        Some(p) if there => quic::bind(p, None).ok().map(Arc::new),
        _ => None,
    };
    let whisper = || {
        for (i, hops) in SIDES.into_iter().enumerate() {
            if let Some(port) = to.port().checked_add(1 + i as u16) {
                net.whisper(SocketAddrV4::new(*to.ip(), port), hops);
            }
        }
    };
    if !here && !there {
        whisper();
    }
    let prepare = async {
        if there {
            let from: Vec<_> = [Some(&net), side.as_ref()].into_iter().flatten().map(|n| &n.raw).collect();
            // Vite d'abord, puis plus doucement : avec des codes, l'hôte n'ouvre son éventail qu'une fois le nôtre saisi.
            fan::knock(&from, *to.ip(), fan::BRISK).await;
            loop {
                fan::knock(&from, *to.ip(), fan::CALM).await;
            }
        }
        if here {
            std::future::pending::<()>().await;
        }
        loop {
            tokio::time::sleep(WHISPER).await;
            whisper();
        }
    };
    // L'hôte a frappé, par un autre port que celui de son code.
    async fn answer(net: Arc<Bound>, mut knocks: broadcast::Receiver<SocketAddr>, to: SocketAddrV4) -> Result<(Arc<Bound>, Connection)> {
        loop {
            match knocks.recv().await {
                Ok(SocketAddr::V4(at)) if at.ip() == to.ip() && at != to => {
                    if let Some(c) = dial(&net, at).await? {
                        return Ok((net, c));
                    }
                }
                Err(broadcast::error::RecvError::Closed) => bail!("prise fermée"),
                _ => {}
            }
        }
    }
    let beside = async {
        match &side {
            Some(s) => answer(s.clone(), s.knocks.subscribe(), to).await,
            None => std::future::pending().await,
        }
    };
    // Même sans connaître notre port, un hôte relié à Internet sans box répond tout de suite.
    let straight = async {
        loop {
            if let Some(c) = dial(&net, to).await? {
                return Ok((net.clone(), c));
            }
        }
    };
    let spread = async {
        loop {
            let (found, at) = fan::open(to).await?;
            let found = Arc::new(quic::adopt(found, None)?);
            for _ in 0..3 {
                if let Some(c) = dial(&found, at).await? {
                    return Ok((found, c));
                }
            }
        }
    };
    tokio::select! {
        r = answer(net.clone(), knocks, to) => r,
        r = beside => r,
        r = straight, if !there => r,
        r = spread, if here => r,
        () = prepare => unreachable!("sans fin"),
    }
}

/// Entre chez l'hôte qui a donné cette invitation. `tell` reçoit le code à lui donner, s'il faut le lui donner.
pub async fn enter(me: DeskId, to: SocketAddrV4, tell: impl Fn(String)) -> Result<(Arc<Bound>, Connection)> {
    let net = Arc::new(listen(35000 + (me.number() % 6000) as u16, None)?);
    let at = stun::mapped(&net).await?;
    ensure!(
        at.ip() != to.ip(),
        "Les deux postes sont derrière la même box : saisissez plutôt l'identifiant à 9 chiffres de l'autre poste."
    );
    let ask = async {
        // Un hôte qui se souvient de nous répond bien avant.
        tokio::time::sleep(Duration::from_secs(4)).await;
        tell(Code { side: Side::Guest, at }.to_string());
        std::future::pending::<()>().await
    };
    tokio::select! {
        r = tokio::time::timeout(PATIENCE, reach(net, Some(at), to)) => r.unwrap_or_else(|_| {
            bail!("Personne n'a saisi le code sur l'autre poste. Vérifiez aussi que l'invitation affichée là-bas est toujours la même.")
        }),
        () = ask => unreachable!("sans fin"),
    }
}

/// Ferme la prise quand la porte n'est plus utile.
impl Drop for Door {
    fn drop(&mut self) {
        self.close(0, "hôte arrêté");
    }
}

/// Adresse d'un correspondant venu par la porte.
pub fn guest_of(conn: &Connection) -> Option<SocketAddrV4> {
    match conn.remote_address() {
        SocketAddr::V4(a) if stun::is_public(*a.ip()) => Some(a),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code(side: Side, at: &str) -> Code {
        Code { side, at: at.parse().unwrap() }
    }

    #[test]
    fn code_aller_retour() {
        for side in [Side::Host, Side::Guest] {
            for at in ["82.65.1.2:47110", "1.0.0.1:1", "223.255.255.254:65535", "203.0.113.3:35123"] {
                let c = code(side, at);
                let t = c.to_string();
                assert_eq!(t.len(), 14);
                assert!(looks_like_code(&t), "{t}");
                assert_eq!(t.parse::<Code>().unwrap(), c);
                // Dicté, recopié en minuscules, avec des espaces et des lettres confondues.
                let loose = t.to_lowercase().replace('-', " ").replace('0', "o").replace('1', "l");
                assert_eq!(loose.parse::<Code>().unwrap(), c);
            }
        }
    }

    #[test]
    fn code_mal_recopie() {
        let t = code(Side::Host, "82.65.1.2:47110").to_string();
        let mut missed = 0;
        for i in (0..14).filter(|i| t.as_bytes()[*i] != b'-') {
            for l in LETTERS.iter().filter(|l| **l != t.as_bytes()[i]) {
                let mut b = t.clone().into_bytes();
                b[i] = *l;
                missed += String::from_utf8(b).unwrap().parse::<Code>().is_ok() as u32;
            }
        }
        // 11 bits de contrôle : une faute sur 2 000 environ peut passer, sur les 372 possibles ici.
        assert!(missed <= 2, "{missed}");
        for s in ["", "K7QF", "K7QF-2M9X-ABC!", "123 456 789", "K7QF-2M9X-ABCD-EFGH"] {
            assert!(s.parse::<Code>().is_err(), "{s}");
        }
        // Une adresse interne n'a rien à faire dans un code : il ferait envoyer des paquets sur le réseau local.
        for at in ["192.168.1.1:80", "127.0.0.1:47110", "100.64.0.1:5"] {
            assert!(code(Side::Guest, at).to_string().parse::<Code>().is_err(), "{at}");
        }
    }

    #[test]
    fn invites_connus() {
        let rt = crate::runtime().unwrap();
        let _guard = rt.enter();
        let id = Identity::generate().unwrap();
        let known: SocketAddrV4 = "82.65.1.2:35001".parse().unwrap();
        let (door, _found) = Door::open(DeskId::random(), &id, &[known]).unwrap();
        let list = || door.guests.lock().unwrap().iter().map(|g| (g.at, g.until.is_none())).collect::<Vec<_>>();
        assert!(door.let_in(&code(Side::Host, "82.65.1.9:41000").to_string()).is_err());
        let new = code(Side::Guest, "82.65.1.9:35002");
        door.let_in(&new.to_string()).unwrap();
        assert_eq!(list(), [(new.at, false), (known, true)]);
        door.entered(new.at);
        // Redonner le code d'un invité connu ne le fait pas oublier.
        door.let_in(&code(Side::Guest, "82.65.1.2:35001").to_string()).unwrap();
        assert_eq!(list(), [(known, true), (new.at, true)]);
        for p in 1..20 {
            door.let_in(&code(Side::Guest, &format!("82.65.7.7:{p}")).to_string()).unwrap();
        }
        assert_eq!(list().len(), MAX_GUESTS);
        // L'annuaire ne chasse personne, et ne grossit pas la liste sans fin.
        let before = list();
        for p in 1..20 {
            door.call(format!("91.2.3.4:{p}").parse().unwrap());
        }
        assert_eq!(list()[..MAX_GUESTS], before);
        assert_eq!(list()[MAX_GUESTS..].iter().map(|g| g.0.port()).collect::<Vec<_>>(), [17, 18, 19]);
        assert!(door.entered("91.2.3.4:19".parse().unwrap()));
        assert_eq!(list()[0], ("91.2.3.4:19".parse().unwrap(), true));
        // Un invité dont le port change à chaque fois entre sans prendre la place de personne.
        let before = list();
        door.let_in(&code(Side::Guest, "90.1.1.1:0").to_string()).unwrap();
        assert_eq!(list()[0], ("90.1.1.1:0".parse().unwrap(), false));
        assert!(!door.entered("90.1.1.1:23456".parse().unwrap()));
        assert_eq!(list(), before);
    }

    /// Une box qui note tout paquet inconnu ferme la porte principale pour un invité : seules les portes de côté mènent alors à l'hôte.
    #[tokio::test]
    async fn porte_de_cote() {
        let (door, mut found) = Door::open(DeskId::random(), &Identity::generate().unwrap(), &[]).unwrap();
        let door = Arc::new(door);
        // Rien à ouvrir sans invité, ni quand la box ne garde pas les ports.
        door.kept.store(true, Ordering::Relaxed);
        door.flank();
        door.kept.store(false, Ordering::Relaxed);
        let net = Arc::new(quic::bind(0, None).unwrap());
        let me = SocketAddrV4::new(Ipv4Addr::LOCALHOST, net.raw.local_addr().unwrap().port());
        door.call(me);
        door.flank();
        assert!(found.try_recv().is_err());
        door.kept.store(true, Ordering::Relaxed);

        // La porte principale n'accepte personne ici. Un poste muet tient lieu de box fermée.
        let shut = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let to = SocketAddrV4::new(Ipv4Addr::LOCALHOST, shut.local_addr().unwrap().port());
        let guest = tokio::spawn(reach(net, Some(me), to));
        tokio::time::sleep(Duration::from_millis(200)).await;
        door.flank();
        let mut sides = Vec::new();
        while let Ok(s) = found.try_recv() {
            sides.push(s);
        }
        // D'abord la moitié des portes : les autres servent si celles-ci ont été gâchées de la même façon.
        assert_eq!(sides.len(), SIDES.len() / 2);
        let mut all = tokio::task::JoinSet::new();
        for s in sides.clone() {
            all.spawn(async move { s.endpoint.accept().await.unwrap().await.unwrap() });
        }
        let (net, conn) = tokio::time::timeout(Duration::from_secs(5), guest).await.unwrap().unwrap().unwrap();
        assert!(sides.iter().any(|s| s.raw.local_addr().unwrap().port() == conn.remote_address().port()));
        assert_eq!(net.raw.local_addr().unwrap().port(), me.port());

        door.guests.lock().unwrap()[0].since -= LATE;
        door.flank();
        assert_eq!(std::iter::from_fn(|| found.try_recv().ok()).count(), SIDES.len() / 2);
    }

    /// L'accueil ne dit « entré » que si quelqu'un l'est vraiment.
    #[test]
    fn suite_du_code() {
        let rt = crate::runtime().unwrap();
        let _guard = rt.enter();
        let (door, _found) = Door::open(DeskId::random(), &Identity::generate().unwrap(), &[]).unwrap();
        assert!(door.let_in("K7QF-2M9X-ABCD").is_err());
        assert_eq!(door.entry(), None);
        door.let_in(&code(Side::Guest, "90.1.1.1:0").to_string()).unwrap();
        assert_eq!(door.entry().unwrap().0, Entry::Waiting);
        door.entered("82.65.9.9:35001".parse().unwrap());
        assert_eq!(door.entry().unwrap().0, Entry::Waiting);
        door.asked.lock().unwrap().as_mut().unwrap().1 -= STUCK;
        assert_eq!(door.entry().unwrap().0, Entry::Stuck);
        door.entered("90.1.1.1:23456".parse().unwrap());
        assert_eq!(door.entry().unwrap().0, Entry::Entered);
    }

    /// N'importe qui peut s'inscrire dans l'annuaire : l'hôte ne doit pas arroser une adresse de paquets à sa demande.
    #[test]
    fn recherches_de_port_comptees() {
        let rt = crate::runtime().unwrap();
        let _guard = rt.enter();
        let (door, _found) = Door::open(DeskId::random(), &Identity::generate().unwrap(), &[]).unwrap();
        let door = Arc::new(door);
        let mut started = 0;
        for i in 0..10 {
            door.call(format!("198.51.100.{i}:0").parse().unwrap());
            door.search();
            started += door.probe.lock().unwrap().task.take().map(|t| t.abort()).is_some() as u32;
        }
        assert_eq!(started, PROBES as u32);
        // Quelqu'un qui a le mot de passe, ou un code saisi sur place, n'a pas à attendre.
        door.let_in(&code(Side::Guest, "90.1.1.1:0").to_string()).unwrap();
        door.search();
        assert!(door.probe.lock().unwrap().task.take().map(|t| t.abort()).is_some());
        // Les deux ports changent : inutile de chercher.
        door.shifting.store(true, Ordering::Relaxed);
        door.probe.lock().unwrap().left = PROBES;
        door.search();
        assert!(door.probe.lock().unwrap().task.is_none());
    }
}
