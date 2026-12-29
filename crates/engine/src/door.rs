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

use crate::{fan, listen, stun};
use anyhow::{bail, ensure, Result};
use serde::{Deserialize, Serialize};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, Notify};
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

struct Guest {
    at: SocketAddrV4,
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

/// Porte de l'hôte : une prise à part, car une vieille règle de la box sur le port habituel détournerait les paquets.
pub struct Door {
    pub net: Arc<Bound>,
    identity: Identity,
    guests: Mutex<Vec<Guest>>,
    changed: Notify,
    /// Le port de ce poste change à chaque correspondant.
    shifting: AtomicBool,
    probe: Mutex<Probe>,
    /// Prises trouvées pour des invités, tant qu'elles servent.
    others: Mutex<Vec<(Arc<Bound>, Instant)>>,
    entries: mpsc::UnboundedSender<Arc<Bound>>,
}

impl Door {
    /// Doit être appelé dans un contexte tokio. Des invités peuvent aussi entrer par les prises rendues par le second élément.
    pub fn open(id: DeskId, identity: &Identity, known: &[SocketAddrV4]) -> Result<(Self, mpsc::UnboundedReceiver<Arc<Bound>>)> {
        let net = Arc::new(listen(41000 + (id.number() % 6000) as u16, Some(identity))?);
        let now = Instant::now();
        let guests = known.iter().take(MAX_GUESTS).map(|at| Guest { at: *at, until: None, fast: now, called: false, probed: None }).collect();
        let (entries, found) = mpsc::unbounded_channel();
        let door = Self {
            net,
            identity: identity.clone(),
            guests: Mutex::new(guests),
            changed: Notify::new(),
            shifting: AtomicBool::new(false),
            probe: Mutex::new(Probe { task: None, left: PROBES, at: now }),
            others: Mutex::default(),
            entries,
        };
        Ok((door, found))
    }

    /// Laisse entrer le poste qui affiche ce code.
    pub fn let_in(&self, code: &str) -> Result<()> {
        let code: Code = code.parse()?;
        ensure!(
            code.side == Side::Guest,
            "Ce code est une invitation : il se saisit dans « Contrôler un autre poste ». Ici, collez celui que l'autre poste affiche ensuite."
        );
        self.keep(code.at, Some(Instant::now() + PATIENCE));
        // Une personne le demande : ce n'est pas un inconnu de l'annuaire.
        let mut p = self.probe.lock().unwrap();
        p.left = p.left.max(1.0);
        drop(p);
        self.changed.notify_one();
        Ok(())
    }

    /// Laisse entrer un poste qui s'est annoncé dans l'annuaire. Ne prend jamais la place des autres invités.
    pub fn call(&self, at: SocketAddrV4) {
        let now = Instant::now();
        let mut g = self.guests.lock().unwrap();
        if let Some(g) = g.iter_mut().find(|g| g.at == at) {
            g.fast = now + FAST_FOR;
            g.until = g.until.map(|u| u.max(now + CALL_FOR));
        } else {
            if g.iter().filter(|g| g.called).count() >= MAX_CALLS {
                let oldest = g.iter().position(|g| g.called);
                oldest.map(|i| g.remove(i));
            }
            g.push(Guest { at, until: Some(now + CALL_FOR), fast: now + FAST_FOR, called: true, probed: None });
        }
        drop(g);
        self.changed.notify_one();
    }

    /// Un invité est entré. Vrai s'il faut se souvenir de lui : les prochaines fois, il n'aura plus de code à donner.
    pub fn entered(&self, at: SocketAddrV4) -> bool {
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
        g.insert(0, Guest { at, until: until.filter(|_| !known), fast: if until.is_some() { now + FAST_FOR } else { now }, called: false, probed: None });
        let mut others = 0;
        g.retain(|g| {
            // Les invités de passage s'en vont d'eux-mêmes.
            let passing = g.called || stun::shifting(g.at);
            others += !passing as usize;
            passing || others <= MAX_GUESTS
        });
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
                    Ok(Ok(s)) => drop(door.upgrade().map(|d| d.found(s, at))),
                    Ok(Err(e)) => log::warn!("recherche de port : {e:#}"),
                    Err(_) => log::info!("recherche de port : l'invité n'a pas trouvé"),
                }
            }));
        } else if let Ok(raw) = self.net.raw.try_clone() {
            p.task = Some(tokio::spawn(async move { fan::knock(&raw, *at.ip(), fan::BRISK).await }));
        }
    }

    /// Cette prise mène à l'invité : lui dire laquelle c'est, et l'écouter.
    fn found(&self, s: std::net::UdpSocket, at: SocketAddrV4) -> Result<()> {
        let net = Arc::new(quic::adopt(s, Some(&self.identity))?);
        self.others.lock().unwrap().push((net.clone(), Instant::now()));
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
        for (n, _) in self.others.lock().unwrap().drain(..) {
            n.endpoint.close(code.into(), why.as_bytes());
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
            self.search();
            self.others.lock().unwrap().retain(|(n, since)| {
                let used = n.endpoint.open_connections() > 0 || since.elapsed() < UNUSED;
                if !used {
                    n.endpoint.close(0u32.into(), b"");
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
    async fn dial(net: &Bound, to: SocketAddr) -> Result<Option<Connection>> {
        let c = tokio::time::timeout(TRY, net.connect(to)?).await;
        if let Ok(Err(e)) = &c {
            log::info!("essai vers l'hôte : {e:#}");
            tokio::time::sleep(FAST).await;
        }
        Ok(c.ok().and_then(Result::ok))
    }
    let here = mine.is_some_and(stun::shifting);
    if stun::shifting(to) {
        ensure!(!here, BOTH);
        let mut knocks = net.knocks.lock().await;
        while knocks.try_recv().is_ok() {}
        let ask = async {
            // Vite d'abord, puis plus doucement : avec des codes, l'hôte n'ouvre son éventail qu'une fois le nôtre saisi.
            fan::knock(&net.raw, *to.ip(), fan::BRISK).await;
            loop {
                fan::knock(&net.raw, *to.ip(), fan::CALM).await;
            }
        };
        let answer = async {
            loop {
                match knocks.recv().await {
                    Some(at) if at.ip() == *to.ip() => {
                        if let Some(c) = dial(&net, at).await? {
                            return Ok(c);
                        }
                    }
                    Some(_) => {}
                    None => bail!("prise fermée"),
                }
            }
        };
        let conn: Result<Connection> = tokio::select! {
            c = answer => c,
            () = ask => unreachable!("sans fin"),
        };
        drop(knocks);
        return Ok((net, conn?));
    }
    // Même sans connaître notre port, un hôte relié à Internet sans box répond tout de suite.
    let straight = async {
        loop {
            if let Some(c) = dial(&net, to.into()).await? {
                return Ok((net.clone(), c));
            }
        }
    };
    if !here {
        return straight.await;
    }
    let spread = async {
        loop {
            let found = Arc::new(quic::adopt(fan::open(to).await?, None)?);
            for _ in 0..3 {
                if let Some(c) = dial(&found, to.into()).await? {
                    return Ok((found, c));
                }
            }
        }
    };
    tokio::select! {
        r = straight => r,
        r = spread => r,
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
