//! Accès par Internet sans toucher à la box, ni serveur intermédiaire.
//!
//! Une box laisse entrer les réponses à ce qui vient d'en sortir. Les deux postes s'envoient donc des paquets l'un
//! vers l'autre : chacun passe pour la réponse de l'autre. Il faut pour cela que chacun connaisse l'adresse de
//! l'autre, d'où deux codes, que les personnes se transmettent elles-mêmes.
//!
//! L'invité reprend le port par lequel il est déjà entré. Sa box lui redonne en général la même adresse, et l'hôte se
//! souvient d'elle : les connexions suivantes ne demandent plus de code. Sinon, il prend un port neuf à chaque demande.
//!
//! Si la connexion d'un des deux postes change de port à chaque correspondant, `fan.rs` cherche lequel.
//!
//! Certaines box notent tout paquet inconnu qui leur arrive, parce qu'elles y répondent ou le confient à un appareil (« DMZ »).
//! La place est alors prise : ce que leur poste envoie ensuite à ce correspondant sort par un autre port, et se perd. Un paquet
//! ne doit donc jamais atteindre une box qui ne l'attend pas :
//! - un nouvel invité n'envoie que des paquets arrêtés en chemin. Ils ouvrent sa propre box, et le premier à passer est celui de
//!   l'hôte, une fois le code saisi ;
//! - l'hôte fait de même pour garder sa box ouverte à ceux qui sont déjà venus ;
//! - une demande abandonnée, où l'hôte a frappé pour rien, ne gêne pas la suivante, faite d'un autre port ;
//!
//! Aucune façon de frapper ne convient à toutes les box : certaines jettent justement les paquets de courte portée, et entre deux
//! box voisines ils ne s'arrêtent pas en chemin. L'invité les essaie donc toutes en même temps, chacune entre deux ports qui ne servent
//! qu'à elle : portes de côté de l'hôte ([`SIDES`]), et prises voisines de l'invité ([`BESIDE`]). Ce qu'une façon a gâché ne gêne pas les autres.
//!
//! Ces ports voisins se devinent seulement si la box les garde. Une box qui n'a qu'une partie des ports (adresse partagée entre
//! abonnés) garde ceux de cette partie : [`settle`] y déplace la prise.

use crate::{fan, listen, six, stun};
use anyhow::{bail, ensure, Result};
use serde::{Deserialize, Serialize};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4, SocketAddrV6};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, mpsc, Notify};
use tokio::task::JoinSet;
use vifdesk_core::proto::{self, DeskId};
use vifdesk_core::quic::{self, Bound, Identity};
use vifdesk_core::quinn::Connection;

/// Une box oublie souvent en 30 secondes ce qui est sorti.
const KEEP: Duration = Duration::from_secs(20);
/// Durée pendant laquelle une prise trouvée attend son invité.
const UNUSED: Duration = Duration::from_secs(30);
/// Avec des invités à qui écrire, la box garde déjà la même adresse : la vérifier moins souvent suffit. Mais pas trop peu : une box
/// relancée en donne une autre, et l'invitation affichée ne mènerait plus ici.
const RECHECK: Duration = Duration::from_secs(60);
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
/// Recherches de port (voir `fan.rs`) accordées d'un coup, puis une de plus toutes les deux minutes : chacune envoie 3 000 petits
/// paquets à une adresse que n'importe qui a pu inscrire dans l'annuaire.
const PROBES: f32 = 3.0;
const PROBE_EVERY: Duration = Duration::from_secs(120);
/// Avant de chercher de nouveau pour le même invité.
const PROBE_AGAIN: Duration = Duration::from_secs(12);
/// Portes de côté : la suivante de chaque port de la porte. Dans l'ordre, comment l'invité y frappe.
const SIDES: [Knock; 11] = [
    Knock::Short(2),
    Knock::Short(4),
    Knock::Short(fan::REACH[0]),
    Knock::Short(2),
    Knock::Short(4),
    // Pour les box qui jettent les paquets de courte portée. Si celle de l'hôte note les paquets inconnus, il doit parler le premier :
    // les suivantes attendent donc, le temps que les personnes se transmettent les codes.
    Knock::Loud(0),
    Knock::Loud(10),
    Knock::Loud(30),
    Knock::Loud(60),
    // Le routeur d'un opérateur peut être loin de ses abonnés.
    Knock::Short(fan::REACH[1]),
    Knock::Short(13),
];
/// Celles-ci s'ouvrent après ce délai : l'inverse arrive aussi, quand l'hôte frappe avant que l'invité ne le connaisse.
const LATE: Duration = Duration::from_secs(8);
const LATER: std::ops::Range<usize> = 3..5;

#[derive(Clone, Copy)]
enum Knock {
    /// Paquets arrêtés après ce nombre de machines. Deux suffisent pour sortir de sa box, plus s'il y a un second routeur ou celui
    /// d'un opérateur. Trop court, il ne sort pas ; trop long, il arrive jusqu'à la box d'en face : d'où plusieurs portées.
    Short(u32),
    /// Paquets ordinaires, à partir de cette seconde.
    Loud(u64),
}

/// Prises de l'invité voisines de la sienne, qui frappent à la porte principale : l'une sans attendre, l'autre d'un peu plus loin.
/// Elles servent quand l'hôte n'a pas de portes de côté.
const BESIDE: u16 = 2;
/// Rythme de ces paquets arrêtés en chemin.
const WHISPER: Duration = Duration::from_secs(10);
/// Leur portée vers la porte principale : de quoi sortir de sa box, ou aussi d'un second routeur et de celui d'un opérateur. La
/// seconde peut atteindre un voisin, abonné au même opérateur.
const NEAR: u32 = 2;
const FAR: u32 = 5;
/// Ports de la porte, quand la box les a tous.
const DOORS: std::ops::Range<u16> = 41000..47000;
/// L'invité qui revient frappe d'abord vraiment, puis de temps en temps : la liaison peut avoir été coupée.
const RECALL: Duration = Duration::from_secs(6);
const RECALL_EVERY: Duration = Duration::from_secs(13);
/// Adresses gardées pour un même correspondant.
const SAME: usize = 2;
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
    /// La liaison est faite, il reste le mot de passe.
    Arrived,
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
    ears: broadcast::Receiver<SocketAddr>,
}

/// Porte de l'hôte : une prise à part, car une vieille règle de la box sur le port habituel détournerait les paquets.
pub struct Door {
    main: Mutex<Arc<Bound>>,
    id: DeskId,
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
    /// Second chemin, en IPv6 : adresse et prise.
    six: Mutex<Option<(SocketAddrV6, Arc<Bound>)>>,
    /// Postes déjà entrés par ce chemin : la box leur reste ouverte.
    friends: Mutex<Vec<SocketAddrV6>>,
    /// Invités à qui écrire par ce chemin.
    greeted: Mutex<Vec<(SocketAddrV6, tokio::task::JoinHandle<()>)>>,
    /// Dernier code saisi sur ce poste : adresse, heure, et où en est l'invité.
    asked: Mutex<Option<(SocketAddrV4, Instant, Entry)>>,
    /// Paquets reçus de lui depuis.
    heard: AtomicU32,
    opened: Instant,
}

/// Retient un invité. Son port change à chaque nouvelle demande : ses adresses ne doivent pas chasser celles des autres.
pub fn remember(guests: &mut Vec<SocketAddrV4>, at: SocketAddrV4) {
    guests.retain(|g| *g != at);
    guests.insert(0, at);
    let mut same = 0;
    guests.retain(|g| {
        same += (g.ip() == at.ip()) as usize;
        g.ip() != at.ip() || same <= SAME
    });
    guests.truncate(MAX_GUESTS);
}

impl Door {
    /// Doit être appelé dans un contexte tokio. Des invités peuvent aussi entrer par les prises rendues par le second élément.
    pub fn open(id: DeskId, identity: &Identity, known: &[SocketAddrV4]) -> Result<(Self, mpsc::UnboundedReceiver<Arc<Bound>>)> {
        let net = Arc::new(listen(DOORS.start + (id.number() % DOORS.len() as u32) as u16, Some(identity))?);
        let now = Instant::now();
        let known = known.iter().take(MAX_GUESTS);
        // Ceux qui attendent le retour de ce poste sont repris aussitôt.
        let fast = now + FAST_FOR;
        let guests = known.map(|at| Guest { at: *at, since: now, until: None, fast, called: false, probed: None }).collect();
        let (entries, found) = mpsc::unbounded_channel();
        let door = Self {
            main: Mutex::new(net),
            id,
            identity: identity.clone(),
            guests: Mutex::new(guests),
            changed: Notify::new(),
            shifting: AtomicBool::new(false),
            kept: AtomicBool::new(false),
            probe: Mutex::new(Probe { task: None, left: PROBES, at: now }),
            others: Mutex::default(),
            entries,
            six: Mutex::default(),
            friends: Mutex::default(),
            greeted: Mutex::default(),
            asked: Mutex::default(),
            heard: AtomicU32::new(0),
            opened: now,
        };
        Ok((door, found))
    }

    /// Ce que la box fait du port de ce poste, pour le diagnostic.
    pub fn kind(&self) -> &'static str {
        kind(self.shifting.load(Ordering::Relaxed), self.kept.load(Ordering::Relaxed))
    }

    /// Prise principale. Elle peut changer peu après l'ouverture : la nouvelle passe alors par le second élément d'[`open`](Self::open).
    pub fn net(&self) -> Arc<Bound> {
        self.main.lock().unwrap().clone()
    }

    fn port(&self) -> u16 {
        local(&self.net())
    }

    /// Adresse IPv6 où entrer aussi.
    pub fn six(&self) -> Option<SocketAddrV6> {
        self.six.lock().unwrap().as_ref().map(|s| s.0)
    }

    /// Suit l'adresse IPv6 de ce poste, que Windows renouvelle de lui-même.
    fn follow_six(&self) {
        let here = six::address();
        let mut six = self.six.lock().unwrap();
        if six.as_ref().map(|s| *s.0.ip()) == here {
            return;
        }
        if let Some((_, net)) = six.take() {
            // Ceux qui sont entrés par l'ancienne y restent.
            self.others.lock().unwrap().push(Other { ears: net.knocks.subscribe(), net, seen: Instant::now(), side: None });
        }
        *six = here.and_then(|ip| six::open(ip, self.port(), Some(&self.identity)));
        if let Some((_, net)) = &*six {
            log::info!("accès possible en IPv6 aussi");
            let _ = self.entries.send(net.clone());
        }
    }

    /// Un poste est entré en IPv6 : il pourra revenir sans passer par l'annuaire.
    pub fn entered_six(&self, at: SocketAddrV6) {
        let mut f = self.friends.lock().unwrap();
        f.retain(|a| a.ip() != at.ip());
        f.insert(0, at);
        f.truncate(MAX_GUESTS);
    }

    /// Écrit en IPv6 à un poste qui s'est annoncé dans l'annuaire, comme [`call`](Self::call).
    pub fn call_six(&self, at: SocketAddrV6) {
        let Some(net) = self.six.lock().unwrap().as_ref().map(|s| s.1.clone()) else { return };
        let mut g = self.greeted.lock().unwrap();
        g.retain(|(_, t)| !t.is_finished());
        if g.iter().any(|(a, _)| *a == at) {
            return;
        }
        if g.len() >= MAX_CALLS {
            g.remove(0).1.abort();
        }
        g.push((at, tokio::spawn(six::knock(net, at, CALL_FOR))));
    }

    /// Paquets venus du poste dont le code a été saisi : s'il y en a, seules nos réponses se perdent.
    pub fn heard(&self) -> u32 {
        self.heard.load(Ordering::Relaxed)
    }

    /// Un paquet vient de cette adresse.
    pub fn hear(&self, ip: IpAddr) {
        if self.asked.lock().unwrap().is_some_and(|(at, ..)| *at.ip() == ip) {
            self.heard.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Laisse entrer le poste qui affiche ce code.
    pub fn let_in(&self, code: &str) -> Result<()> {
        let code: Code = code.parse()?;
        ensure!(
            code.side == Side::Guest,
            "Ce code est une invitation : il se saisit dans « Contrôler un autre poste ». Ici, collez celui que l'autre poste affiche ensuite."
        );
        self.keep(code.at, Some(Instant::now() + PATIENCE));
        *self.asked.lock().unwrap() = Some((code.at, Instant::now(), Entry::Waiting));
        self.heard.store(0, Ordering::Relaxed);
        // Une personne le demande : ce n'est pas un inconnu de l'annuaire.
        let mut p = self.probe.lock().unwrap();
        p.left = p.left.max(1.0);
        drop(p);
        self.changed.notify_one();
        Ok(())
    }

    /// Suite donnée au dernier code saisi, et depuis combien de temps.
    pub fn entry(&self) -> Option<(Entry, Duration)> {
        let (_, since, state) = (*self.asked.lock().unwrap())?;
        let late = state == Entry::Waiting && since.elapsed() >= STUCK;
        Some((if late { Entry::Stuck } else { state }, since.elapsed()))
    }

    /// Une liaison vient de cette adresse. Elle n'a pas encore donné de mot de passe.
    pub fn arrived(&self, ip: IpAddr) {
        self.progress(ip, Entry::Arrived);
    }

    fn progress(&self, ip: IpAddr, to: Entry) {
        if let Some((who, _, state)) = &mut *self.asked.lock().unwrap() {
            if *who.ip() == ip && *state != Entry::Entered {
                *state = to;
            }
        }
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
        self.progress((*at.ip()).into(), Entry::Entered);
        let mut g = self.guests.lock().unwrap();
        let before = g.len();
        // Son port aura changé la prochaine fois : l'adresse d'aujourd'hui ne servirait à rien.
        g.retain(|g| !(stun::shifting(g.at) && g.at.ip() == at.ip()));
        let lasting = g.len() == before;
        // Entré par une prise voisine : ne plus frapper à celle de son code.
        g.retain(|g| g.until.is_none() || g.at.ip() != at.ip() || !(1..=BESIDE).contains(&at.port().wrapping_sub(g.at.port())));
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
        let (mut others, mut same) = (0, 0);
        g.retain(|g| {
            // Les invités de passage s'en vont d'eux-mêmes.
            if g.called || stun::shifting(g.at) {
                return true;
            }
            if g.until.is_none() && g.at.ip() == at.ip() {
                same += 1;
                if same > SAME {
                    return false;
                }
            }
            others += 1;
            others <= MAX_GUESTS
        });
    }

    /// Ouvre les portes de côté tant qu'un invité attend, et y frappe pour lui.
    fn flank(&self) {
        let now = Instant::now();
        // Avec quelles portes pour chaque invité.
        let waiting: Vec<(SocketAddrV4, bool)> = {
            let g = self.guests.lock().unwrap();
            let waits = g.iter().filter(|g| g.until.is_some() || now < g.fast);
            waits.map(|g| (g.at, now - g.since >= LATE)).collect()
        };
        if waiting.is_empty() || !self.kept.load(Ordering::Relaxed) {
            return;
        }
        let wants = |w: &(SocketAddrV4, bool), i: usize| w.1 || !LATER.contains(&i);
        let first = self.port();
        let mut others = self.others.lock().unwrap();
        for i in (0..SIDES.len()).filter(|i| waiting.iter().any(|w| wants(w, *i))) {
            if !others.iter().any(|o| o.side == Some(i)) {
                let Some(port) = first.checked_add(1 + i as u16) else { continue };
                // Port pris : les autres portes suffiront.
                let Ok(net) = quic::bind(port, Some(&self.identity)).map(Arc::new) else { continue };
                let _ = self.entries.send(net.clone());
                others.push(Other { ears: net.knocks.subscribe(), net, seen: now, side: Some(i) });
            }
        }
        let knock = proto::punch(&Default::default());
        for o in others.iter_mut() {
            let Some(i) = o.side else { continue };
            o.seen = now;
            for (at, _) in waiting.iter().filter(|w| wants(w, i) && !stun::shifting(w.0)) {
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
        // Ni au démarrage, pour ceux qui sont déjà venus : ils n'attendent peut-être rien.
        let asks = |g: &Guest| now < g.fast && (g.until.is_some() || g.since > self.opened);
        let waits = |g: &&mut Guest| asks(g) && stun::shifting(g.at) != here && g.probed.is_none_or(|t| now - t >= PROBE_AGAIN);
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
        } else if let Ok(raw) = self.net().raw.try_clone() {
            let others = self.others.lock().unwrap();
            let sides = fan::SIDE.map(|n| others.iter().find(|o| o.side == Some(n as usize - 1)).and_then(|o| o.net.raw.try_clone().ok()));
            p.task = Some(tokio::spawn(async move {
                let from: Vec<_> = std::iter::once(&raw).chain(sides.iter().flatten()).collect();
                fan::knock(&from, *at.ip(), fan::BRISK).await
            }));
        }
    }

    /// Cette prise mène à l'invité : lui dire laquelle c'est, et l'écouter.
    fn found(&self, s: std::net::UdpSocket, at: SocketAddrV4) -> Result<()> {
        let net = Arc::new(quic::adopt(s, Some(&self.identity))?);
        self.others.lock().unwrap().push(Other { ears: net.knocks.subscribe(), net: net.clone(), seen: Instant::now(), side: None });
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
        self.greeted.lock().unwrap().drain(..).for_each(|(_, t)| t.abort());
        if let Some((_, net)) = self.six.lock().unwrap().take() {
            net.endpoint.close(code.into(), why.as_bytes());
        }
        self.net().endpoint.close(code.into(), why.as_bytes());
        for o in self.others.lock().unwrap().drain(..) {
            o.net.endpoint.close(code.into(), why.as_bytes());
        }
    }

    /// Garde la porte entrouverte. Au repos : un petit paquet par invité toutes les vingt secondes.
    pub async fn run(self: Arc<Self>, tell: impl Fn(Invite)) {
        let knock = proto::punch(&Default::default());
        let (mut asked, mut last) = (None::<Instant>, None);
        let mut net = self.net();
        let mut ears = net.knocks.subscribe();
        // Adresse où aucun port n'est gardé : inutile de recommencer.
        let mut hopeless = None;
        loop {
            let now = Instant::now();
            let (to, fast) = {
                let mut g = self.guests.lock().unwrap();
                g.retain(|g| g.until.is_none_or(|u| now < u));
                // Adresse, et si l'invité est attendu.
                let to = g.iter().filter(|g| !stun::shifting(g.at));
                let to = to.map(|g| (g.at, g.until.is_some() || now < g.fast, g.until.is_some() && !g.called));
                (to.collect::<Vec<_>>(), g.iter().any(|g| now < g.fast))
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
            for (at, awaited, new) in &to {
                if *awaited {
                    for port in (0..=if *new { BESIDE } else { 0 }).filter_map(|i| at.port().checked_add(i)) {
                        let _ = net.raw.send_to(&knock, SocketAddrV4::new(*at.ip(), port));
                    }
                } else {
                    // Seulement garder notre box ouverte : la sienne ne nous attend peut-être plus.
                    net.whisper(*at, FAR);
                }
            }
            if let Some((_, net)) = &*self.six.lock().unwrap() {
                for at in self.friends.lock().unwrap().iter() {
                    let _ = net.raw.send_to(&knock, at);
                }
            }
            for e in self.others.lock().unwrap().iter_mut().map(|o| &mut o.ears).chain([&mut ears]) {
                loop {
                    match e.try_recv() {
                        Ok(from) => self.hear(from.ip()),
                        Err(broadcast::error::TryRecvError::Lagged(_)) => {}
                        Err(_) => break,
                    }
                }
            }
            let every = if to.is_empty() { Duration::ZERO } else { RECHECK };
            if asked.is_none_or(|t| !fast && t.elapsed() >= every) {
                asked = Some(now);
                self.follow_six();
                let mut at = stun::mapped(&net).await;
                if let Some(seen) = at.as_ref().ok().copied() {
                    // Déplacer la porte ne coupe personne : seulement quand elle est vide.
                    let idle = net.endpoint.open_connections() == 0 && hopeless != Some(*seen.ip());
                    if idle && !kept(&net, seen) && !stun::shifting(seen) {
                        match settle(seen, self.id.number(), Some(&self.identity)).await {
                            Some(new) => {
                                log::info!("porte déplacée dans la partie des ports qu'a la box");
                                at = Ok(SocketAddrV4::new(*seen.ip(), local(&new)));
                                let old = std::mem::replace(&mut net, Arc::new(new));
                                ears = net.knocks.subscribe();
                                *self.main.lock().unwrap() = net.clone();
                                let _ = self.entries.send(net.clone());
                                old.endpoint.close(0u32.into(), b"");
                            }
                            None => hopeless = Some(*seen.ip()),
                        }
                    }
                }
                let state = match at {
                    Ok(at) => {
                        self.shifting.store(stun::shifting(at), Ordering::Relaxed);
                        self.kept.store(at.port() == self.port(), Ordering::Relaxed);
                        Invite::Code(Code { side: Side::Host, at }.to_string())
                    }
                    Err(e) => Invite::Closed(format!("{e:#}")),
                };
                let now = Some((state.clone(), self.six()));
                if last != now {
                    log::info!("invitation : {state:?}");
                    tell(state);
                    last = now;
                }
            }
            let _ = tokio::time::timeout(if fast { FAST } else { KEEP }, self.changed.notified()).await;
        }
    }
}

/// Façon de frapper chez l'hôte.
#[derive(Clone, Copy, Debug)]
pub enum Manner {
    /// Il ne nous attend pas encore : ne pas atteindre sa box avant qu'il ne nous parle. `far` : quand porter plus loin, au cas où
    /// un second routeur nous sépare d'Internet. `loud` : quand frapper quand même.
    New { far: Duration, loud: Duration },
    /// Il garde sa box ouverte pour nous.
    Back,
}

impl Manner {
    /// Des personnes se transmettent les codes : cela prend du temps.
    const CODES: Self = Self::New { far: Duration::from_secs(40), loud: Duration::from_secs(120) };
    /// L'annuaire prévient l'hôte en quelques secondes.
    pub const CALLED: Self = Self::New { far: Duration::from_secs(8), loud: Duration::from_secs(20) };
}

fn kind(shifting: bool, kept: bool) -> &'static str {
    match (shifting, kept) {
        (true, _) => "port différent pour chaque correspondant",
        (_, true) => "port gardé par la box",
        _ => "port changé par la box",
    }
}

fn local(net: &Bound) -> u16 {
    net.raw.local_addr().map_or(0, |a| a.port())
}

/// Vrai si la box montre cette prise sous son propre port : elle garde alors sans doute aussi les ports voisins.
fn kept(net: &Bound, seen: SocketAddrV4) -> bool {
    seen.port() == local(net)
}

/// Ports à essayer chez une box qui montre celui-ci à la place du nôtre : elle n'en a sans doute qu'une partie. D'abord au milieu du
/// quart où il se trouve, comme chez les opérateurs qui partagent une adresse entre quatre abonnés, puis tout près de lui.
fn nearby(seen: u16, pick: u32) -> [u16; 2] {
    [(seen & 0xC000) + 0x2000 + (pick % 4000) as u16, (seen & !0x3FF) + (pick % 1000) as u16]
}

/// Prise dont la box garde le port, quand elle ne l'a pas fait pour une autre, qu'elle montre à l'adresse `seen`. `pick` : choix du
/// port, le même d'une fois sur l'autre pour un hôte.
async fn settle(seen: SocketAddrV4, pick: u32, identity: Option<&Identity>) -> Option<Bound> {
    for port in nearby(seen.port(), pick) {
        let Ok(net) = quic::bind(port, identity) else { continue };
        if stun::mapped(&net).await.is_ok_and(|at| kept(&net, at)) {
            return Some(net);
        }
    }
    None
}

/// Adresse de cette prise d'un invité, vue d'Internet. Une autre la remplace si sa box en garde mieux le port.
pub async fn place(net: Arc<Bound>) -> Result<(Arc<Bound>, SocketAddrV4)> {
    let at = stun::mapped(&net).await?;
    if kept(&net, at) || stun::shifting(at) {
        return Ok((net, at));
    }
    Ok(match settle(at, rand::random(), None).await {
        Some(new) => {
            let at = SocketAddrV4::new(*at.ip(), local(&new));
            (Arc::new(new), at)
        }
        None => (net, at),
    })
}

/// Un essai de liaison. Il garde aussi notre box ouverte aux paquets de l'hôte.
pub async fn dial(net: &Bound, to: SocketAddr) -> Result<Option<Connection>> {
    const TRY: Duration = Duration::from_secs(2);
    let c = tokio::time::timeout(TRY, net.connect(to)?).await;
    if let Ok(Err(e)) = &c {
        log::info!("essai vers l'hôte : {e:#}");
        tokio::time::sleep(FAST).await;
    }
    Ok(c.ok().and_then(Result::ok))
}

/// Rend la main quand `from` a frappé ici.
pub async fn heard(knocks: &mut broadcast::Receiver<SocketAddr>, from: SocketAddr) {
    loop {
        match knocks.recv().await {
            Ok(at) if at == from => return,
            Err(broadcast::error::RecvError::Closed) => std::future::pending().await,
            _ => {}
        }
    }
}

/// Se connecte à l'hôte, dont `to` est l'adresse vue d'Internet ; `mine` est la nôtre, si elle est connue. Recommence tant que
/// l'appelant attend, depuis `since`. La liaison peut aboutir par une autre prise que `net`.
pub async fn reach(
    net: Arc<Bound>,
    mine: Option<SocketAddrV4>,
    to: SocketAddrV4,
    manner: Manner,
    since: Instant,
) -> Result<(Arc<Bound>, Connection)> {
    let (here, there) = (mine.is_some_and(stun::shifting), stun::shifting(to));
    ensure!(!here || !there, BOTH);
    // Écouter avant d'écrire : la réponse peut suivre aussitôt.
    let (knocks, mut called) = (net.knocks.subscribe(), net.knocks.subscribe());
    // Ce poste a aussi des portes de côté, pour frapper chez un hôte dont le port change.
    let first = net.raw.local_addr()?.port();
    let sides = fan::SIDE.into_iter().filter(|_| there).filter_map(|n| quic::bind(first.checked_add(n)?, None).ok().map(Arc::new));
    let sides: Vec<_> = sides.collect();
    let knock = proto::punch(&Default::default());
    let whisper = || {
        // Sans portes de côté pour porter plus loin que la nôtre, la principale doit suffire. C'est le cas des hôtes d'avant la version
        // 0.20 dont la box change les ports ; ceux d'après se placent comme le fait `nearby`.
        let alone = !DOORS.contains(&to.port()) && !(0x2000..0x2000 + 4000).contains(&(to.port() & 0x3FFF));
        let far = alone || matches!(manner, Manner::New { far, .. } if since.elapsed() >= far);
        net.whisper(to, if far { FAR } else { NEAR });
        for (i, how) in SIDES.into_iter().enumerate() {
            let Some(at) = to.port().checked_add(1 + i as u16).map(|p| SocketAddrV4::new(*to.ip(), p)) else { continue };
            match how {
                Knock::Short(hops) => net.whisper(at, hops),
                // Une seconde de marge : la minuterie n'est pas exacte.
                Knock::Loud(from) if since.elapsed().as_secs() + 1 >= from => drop(net.raw.send_to(&knock, at)),
                Knock::Loud(_) => {}
            }
        }
    };
    if !here && !there {
        whisper();
    }
    let prepare = async {
        if there {
            let from: Vec<_> = std::iter::once(&net).chain(&sides).map(|n| &n.raw).collect();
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
                    if let Some(c) = dial(&net, at.into()).await? {
                        return Ok((net, c));
                    }
                }
                Err(broadcast::error::RecvError::Closed) => bail!("prise fermée"),
                _ => {}
            }
        }
    }
    let beside = async {
        match &sides[..] {
            [a, b] => tokio::select! {
                r = answer(a.clone(), a.knocks.subscribe(), to) => r,
                r = answer(b.clone(), b.knocks.subscribe(), to) => r,
            },
            [a] => answer(a.clone(), a.knocks.subscribe(), to).await,
            _ => std::future::pending().await,
        }
    };
    let straight = async {
        // Sans connaître notre port, l'hôte ne peut pas nous parler le premier : seul un hôte relié à Internet sans box répondra.
        let mut open = here || mine.is_none();
        loop {
            let wait = match manner {
                _ if open => Duration::ZERO,
                Manner::New { loud, .. } => loud.saturating_sub(since.elapsed()),
                Manner::Back if since.elapsed() < RECALL => Duration::ZERO,
                Manner::Back => RECALL_EVERY,
            };
            open |= !wait.is_zero() && tokio::time::timeout(wait, heard(&mut called, to.into())).await.is_ok();
            if let Some(c) = dial(&net, to.into()).await? {
                return Ok((net.clone(), c));
            }
        }
    };
    let spread = async {
        loop {
            let (found, at) = fan::open(to).await?;
            let found = Arc::new(quic::adopt(found, None)?);
            for _ in 0..3 {
                if let Some(c) = dial(&found, at.into()).await? {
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

/// Frappe à la porte principale par une prise voisine de l'invité : sans attendre, ou par des paquets d'assez longue portée pour
/// passer un second routeur, jusqu'à ce que l'hôte réponde.
async fn beside(net: Arc<Bound>, to: SocketAddrV4, loud: bool) -> Result<(Arc<Bound>, Connection)> {
    let mut called = net.knocks.subscribe();
    if !loud {
        net.whisper(to, FAR);
        while tokio::time::timeout(WHISPER, heard(&mut called, to.into())).await.is_err() {
            net.whisper(to, FAR);
        }
    }
    loop {
        if let Some(c) = dial(&net, to.into()).await? {
            return Ok((net, c));
        }
    }
}

/// Port que ce poste prenait toujours comme invité, avant la version 0.19.
pub fn first_port(me: DeskId) -> u16 {
    35000 + (me.number() % 6000) as u16
}

/// Prise d'un nouvel invité. Un port déjà pris lors d'une demande sans suite peut rester bloqué par une box.
pub fn fresh() -> Result<Bound> {
    let mut ports = std::iter::repeat_with(|| rand::random_range(35000..41000)).take(8);
    ports.find_map(|p| quic::bind(p, None).ok()).map_or_else(|| quic::bind(0, None), Ok)
}

/// Prise de l'invité qui revient, si ce port est libre.
pub fn usual(port: u16) -> Option<Arc<Bound>> {
    if port == 0 {
        return None;
    }
    let net = listen(port, None).ok()?;
    (net.raw.local_addr().ok()?.port() == port).then(|| Arc::new(net))
}

/// Entre chez l'hôte qui a donné cette invitation. `port` : celui par lequel ce poste y est déjà entré, ou 0. `tell` reçoit le code
/// à lui donner, s'il faut le lui donner, et ce que la box d'ici fait des ports. `heard` compte les paquets venus de l'hôte.
pub async fn enter(
    to: SocketAddrV4,
    port: u16,
    heard: &Arc<AtomicU32>,
    tell: impl Fn(String, &'static str),
) -> Result<(Arc<Bound>, Connection)> {
    let mut back = usual(port);
    let net = match back.take_if(|_| stun::shifting(to)) {
        Some(net) => net,
        None => Arc::new(fresh()?),
    };
    let (net, at) = place(net).await?;
    ensure!(
        at.ip() != to.ip(),
        "Les deux postes sont derrière la même box : saisissez plutôt l'identifiant à 9 chiffres de l'autre poste."
    );
    let row = (1..=BESIDE).filter(|_| kept(&net, at) && !stun::shifting(to)).filter_map(|i| quic::bind(at.port().checked_add(i)?, None).ok());
    let row: Vec<_> = row.map(Arc::new).collect();
    heard.store(0, Ordering::Relaxed);
    let mut ears = JoinSet::new();
    for n in row.iter().chain([&net]).chain(&back) {
        let (mut knocks, heard) = (n.knocks.subscribe(), heard.clone());
        ears.spawn(async move {
            loop {
                match knocks.recv().await {
                    Ok(from) if from.ip() == IpAddr::V4(*to.ip()) => drop(heard.fetch_add(1, Ordering::Relaxed)),
                    Err(broadcast::error::RecvError::Closed) => return,
                    _ => {}
                }
            }
        });
    }
    let what = kind(stun::shifting(at), kept(&net, at));
    let since = Instant::now();
    back = back.filter(|_| !stun::shifting(at));
    let ask = async {
        // Un hôte qui se souvient de nous répond bien avant.
        tokio::time::sleep(if back.is_some() { Duration::from_secs(4) } else { Duration::ZERO }).await;
        tell(Code { side: Side::Guest, at }.to_string(), what);
        std::future::pending::<()>().await
    };
    let again = async {
        match &back {
            Some(net) => reach(net.clone(), Some(at), to, Manner::Back, since).await,
            None => std::future::pending().await,
        }
    };
    let nearby = async {
        let mut tries = JoinSet::new();
        for (i, n) in row.into_iter().enumerate() {
            tries.spawn(beside(n, to, i == 0));
        }
        while let Some(r) = tries.join_next().await {
            if let Ok(Ok(r)) = r {
                return Ok(r);
            }
        }
        std::future::pending().await
    };
    let entry = async {
        tokio::select! {
            r = reach(net, Some(at), to, Manner::CODES, since) => r,
            r = again => r,
            r = nearby => r,
        }
    };
    tokio::select! {
        r = tokio::time::timeout(PATIENCE, entry) => r.unwrap_or_else(|_| {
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

pub fn four(at: &SocketAddr) -> Option<SocketAddrV4> {
    if let SocketAddr::V4(a) = at { Some(*a) } else { None }
}

pub fn six(at: &SocketAddr) -> Option<SocketAddrV6> {
    if let SocketAddr::V6(a) = at { Some(*a) } else { None }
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
        // Une porte dont les ports suivants sont libres : un autre programme peut en tenir un.
        let free = |p: u16| (1..=SIDES.len() as u16).all(|i| std::net::UdpSocket::bind(("0.0.0.0", p + i)).is_ok());
        let open = || Door::open(DeskId::random(), &Identity::generate().unwrap(), &[]).unwrap();
        let (door, mut found) = std::iter::repeat_with(open).find(|(d, _)| free(d.port())).unwrap();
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
        let guest = tokio::spawn(reach(net, Some(me), to, Manner::CODES, Instant::now()));
        tokio::time::sleep(Duration::from_millis(200)).await;
        door.flank();
        let mut sides = Vec::new();
        while let Ok(s) = found.try_recv() {
            sides.push(s);
        }
        // Les autres servent si celles-ci ont été gâchées de la même façon.
        assert_eq!(sides.len(), SIDES.len() - LATER.len());
        let mut all = tokio::task::JoinSet::new();
        for s in sides.clone() {
            all.spawn(async move { s.endpoint.accept().await.unwrap().await.unwrap() });
        }
        let (net, conn) = tokio::time::timeout(Duration::from_secs(5), guest).await.unwrap().unwrap().unwrap();
        assert!(sides.iter().any(|s| s.raw.local_addr().unwrap().port() == conn.remote_address().port()));
        assert_eq!(net.raw.local_addr().unwrap().port(), me.port());

        door.guests.lock().unwrap()[0].since -= LATE;
        door.flank();
        assert_eq!(std::iter::from_fn(|| found.try_recv().ok()).count(), LATER.len());
    }

    /// Une box qui n'a qu'une partie des ports garde ceux de cette partie : les essais doivent y tomber, avec la place des portes de côté.
    #[test]
    fn ports_de_la_box() {
        let room = SIDES.len() as u16;
        for seen in [16384u16, 20000, 32767, 32768, 65535, 2000] {
            for pick in [0, 1, 3999, 123_456_789, u32::MAX] {
                let [quarter, close] = nearby(seen, pick);
                assert_eq!((quarter >> 14, quarter.checked_add(room).unwrap() >> 14), (seen >> 14, seen >> 14));
                assert_eq!((close >> 10, close.checked_add(room).unwrap() >> 10), (seen >> 10, seen >> 10));
                assert!(quarter >= 1024 && nearby(seen, pick) == [quarter, close]);
            }
        }
    }

    /// Ce que l'hôte sait d'un invité qui n'arrive pas, et ce qu'il en garde une fois entré par une prise voisine.
    #[test]
    fn invite_entendu() {
        let rt = crate::runtime().unwrap();
        let _guard = rt.enter();
        let (door, _found) = Door::open(DeskId::random(), &Identity::generate().unwrap(), &[]).unwrap();
        door.hear("90.1.1.1".parse().unwrap());
        door.let_in(&code(Side::Guest, "90.1.1.1:36000").to_string()).unwrap();
        door.hear("90.1.1.2".parse().unwrap());
        assert_eq!(door.heard(), 0);
        door.hear("90.1.1.1".parse().unwrap());
        assert_eq!(door.heard(), 1);
        assert!(door.entered("90.1.1.1:36002".parse().unwrap()));
        let left: Vec<_> = door.guests.lock().unwrap().iter().map(|g| (g.at.port(), g.until.is_none())).collect();
        assert_eq!(left, [(36002, true)]);
    }

    /// Une prise voisine frappe sans attendre, l'autre seulement quand l'hôte lui parle.
    #[tokio::test]
    async fn prises_voisines() {
        for loud in [true, false] {
            let host = quic::bind(0, Some(&Identity::generate().unwrap())).unwrap();
            let to = SocketAddrV4::new(Ipv4Addr::LOCALHOST, local(&host));
            let net = Arc::new(quic::bind(0, None).unwrap());
            let me = SocketAddrV4::new(Ipv4Addr::LOCALHOST, local(&net));
            let guest = tokio::spawn(beside(net, to, loud));
            let come = |t| tokio::time::timeout(Duration::from_millis(t), host.endpoint.accept());
            if !loud {
                assert!(come(600).await.is_err());
                host.raw.send_to(&proto::punch(&Default::default()), me).unwrap();
            }
            let _conn = come(3000).await.unwrap().unwrap().await.unwrap();
            guest.await.unwrap().unwrap();
        }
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
        door.arrived("82.65.9.9".parse().unwrap());
        assert_eq!(door.entry().unwrap().0, Entry::Stuck);
        door.arrived("90.1.1.1".parse().unwrap());
        assert_eq!(door.entry().unwrap().0, Entry::Arrived);
        door.entered("90.1.1.1:23456".parse().unwrap());
        assert_eq!(door.entry().unwrap().0, Entry::Entered);
        // Il revient, ou un autre essai de sa part traîne encore.
        door.arrived("90.1.1.1".parse().unwrap());
        assert_eq!(door.entry().unwrap().0, Entry::Entered);
    }

    /// Un nouvel invité ne tente pas de liaison avant que l'hôte ne lui parle : sa box pourrait lui prendre la place. Celui qui
    /// revient n'attend pas.
    #[tokio::test]
    async fn nouvel_invite_discret() {
        let to = |s: &tokio::net::UdpSocket| SocketAddrV4::new(Ipv4Addr::LOCALHOST, s.local_addr().unwrap().port());
        for (manner, waits) in [(Manner::CODES, true), (Manner::CALLED, true), (Manner::Back, false)] {
            let host = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
            let net = Arc::new(quic::bind(0, None).unwrap());
            let me = SocketAddrV4::new(Ipv4Addr::LOCALHOST, net.raw.local_addr().unwrap().port());
            let guest = tokio::spawn(reach(net, Some(me), to(&host), manner, Instant::now()));
            // Les paquets arrêtés en chemin arrivent quand même, sur une seule machine : seule compte ici la liaison.
            let link = || async {
                let mut b = [0u8; 2048];
                loop {
                    let (n, _) = host.recv_from(&mut b).await.unwrap();
                    if proto::parse_punch(&b[..n]).is_none() {
                        return;
                    }
                }
            };
            let early = tokio::time::timeout(Duration::from_millis(1500), link()).await;
            assert_eq!(early.is_err(), waits, "{manner:?}");
            host.send_to(&proto::punch(&Default::default()), me).await.unwrap();
            assert!(tokio::time::timeout(Duration::from_secs(1), link()).await.is_ok() || !waits, "{manner:?}");
            guest.abort();
        }
    }

    #[test]
    fn invites_retenus() {
        let mut list = Vec::new();
        let at = |s: &str| s.parse::<SocketAddrV4>().unwrap();
        remember(&mut list, at("82.65.1.2:35001"));
        for p in 1..20 {
            remember(&mut list, at(&format!("91.2.3.4:{p}")));
        }
        assert_eq!(list, [at("91.2.3.4:19"), at("91.2.3.4:18"), at("82.65.1.2:35001")]);
        remember(&mut list, at("82.65.1.2:35001"));
        assert_eq!(list[0], at("82.65.1.2:35001"));
        for i in 1..20 {
            remember(&mut list, at(&format!("90.1.1.{i}:5")));
        }
        assert_eq!(list.len(), MAX_GUESTS);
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
