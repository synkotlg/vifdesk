//! Accès par Internet sans toucher à la box, ni serveur intermédiaire.
//!
//! Une box laisse entrer les réponses à ce qui vient d'en sortir. Les deux postes s'envoient donc des paquets l'un
//! vers l'autre : chacun passe pour la réponse de l'autre. Il faut pour cela que chacun connaisse l'adresse de
//! l'autre, d'où deux codes, que les personnes se transmettent elles-mêmes.
//!
//! L'invité reprend toujours le même port. Sa box lui redonne en général la même adresse, et l'hôte se souvient
//! d'elle : les connexions suivantes ne demandent plus de code.

use crate::{hosting, listen, stun};
use anyhow::{bail, ensure, Result};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::Notify;
use vifdesk_core::proto::{self, DeskId};
use vifdesk_core::quic::{Bound, Identity};
use vifdesk_core::quinn::Connection;

/// Une box oublie souvent en 30 secondes ce qui est sorti.
const KEEP: Duration = Duration::from_secs(20);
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
        ensure!(hosting::is_public(*at.ip()) && at.port() != 0, WRONG);
        Ok(Self { side: if data & 1 == 1 { Side::Guest } else { Side::Host }, at })
    }
}

/// Vrai pour un texte qui a la forme d'un code, même mal recopié.
pub fn looks_like_code(s: &str) -> bool {
    let groups: Vec<&str> = s.trim().split('-').collect();
    groups.len() == 3 && groups.iter().all(|g| g.len() == 4 && g.bytes().all(|b| b.is_ascii_alphanumeric()))
}

#[derive(Clone, Debug, PartialEq, Eq)]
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
}

/// Porte de l'hôte : une prise à part, car une règle de la box sur le port habituel détournerait les paquets.
pub struct Door {
    pub net: Arc<Bound>,
    guests: Mutex<Vec<Guest>>,
    changed: Notify,
}

impl Door {
    /// Doit être appelé dans un contexte tokio.
    pub fn open(id: DeskId, identity: &Identity, known: &[SocketAddrV4]) -> Result<Self> {
        let net = Arc::new(listen(41000 + (id.number() % 6000) as u16, Some(identity))?);
        let now = Instant::now();
        let guests = known.iter().take(MAX_GUESTS).map(|at| Guest { at: *at, until: None, fast: now, called: false }).collect();
        Ok(Self { net, guests: Mutex::new(guests), changed: Notify::new() })
    }

    /// Laisse entrer le poste qui affiche ce code.
    pub fn let_in(&self, code: &str) -> Result<()> {
        let code: Code = code.parse()?;
        ensure!(
            code.side == Side::Guest,
            "Ce code est une invitation : il se saisit dans « Contrôler un autre poste ». Ici, collez celui que l'autre poste affiche ensuite."
        );
        self.keep(code.at, Some(Instant::now() + PATIENCE));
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
            g.push(Guest { at, until: Some(now + CALL_FOR), fast: now + FAST_FOR, called: true });
        }
        drop(g);
        self.changed.notify_one();
    }

    /// Un invité est entré : les prochaines fois, il n'aura plus de code à donner.
    pub fn entered(&self, at: SocketAddrV4) {
        self.keep(at, None);
    }

    fn keep(&self, at: SocketAddrV4, until: Option<Instant>) {
        let now = Instant::now();
        let mut g = self.guests.lock().unwrap();
        let known = g.iter().any(|g| g.at == at && g.until.is_none());
        g.retain(|g| g.at != at);
        g.insert(0, Guest { at, until: until.filter(|_| !known), fast: if until.is_some() { now + FAST_FOR } else { now }, called: false });
        let mut others = 0;
        g.retain(|g| {
            others += !g.called as usize;
            g.called || others <= MAX_GUESTS
        });
    }

    /// Garde la porte entrouverte. Au repos : un petit paquet par invité toutes les vingt secondes.
    pub async fn run(&self, tell: impl Fn(Invite)) {
        let knock = proto::punch(&Default::default());
        let (mut asked, mut last) = (None::<Instant>, None);
        loop {
            let now = Instant::now();
            let (to, fast) = {
                let mut g = self.guests.lock().unwrap();
                g.retain(|g| g.until.is_none_or(|u| now < u));
                (g.iter().map(|g| g.at).collect::<Vec<_>>(), g.iter().any(|g| now < g.fast))
            };
            for at in &to {
                let _ = self.net.raw.send_to(&knock, at);
            }
            let every = if to.is_empty() { Duration::ZERO } else { RECHECK };
            if !fast && asked.is_none_or(|t| t.elapsed() >= every) {
                asked = Some(now);
                let state = match stun::mapped(&self.net).await {
                    Ok(at) => Invite::Code(Code { side: Side::Host, at }.to_string()),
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

/// Entre chez l'hôte qui a donné cette invitation. `tell` reçoit le code à lui donner, s'il faut le lui donner.
pub async fn enter(me: DeskId, to: SocketAddrV4, tell: impl Fn(String)) -> Result<(Arc<Bound>, Connection)> {
    const TRY: Duration = Duration::from_secs(2);
    let net = Arc::new(listen(35000 + (me.number() % 6000) as u16, None)?);
    let at = stun::mapped(&net).await?;
    ensure!(
        at.ip() != to.ip(),
        "Les deux postes sont derrière la même box : saisissez plutôt l'identifiant à 9 chiffres de l'autre poste."
    );
    let start = Instant::now();
    let mut told = false;
    while start.elapsed() < PATIENCE {
        // Chaque essai garde aussi notre box ouverte aux paquets de l'hôte.
        if let Ok(c) = tokio::time::timeout(TRY, net.connect(SocketAddr::V4(to))?).await {
            return Ok((net, c?));
        }
        if !told && start.elapsed() >= 2 * TRY {
            told = true;
            tell(Code { side: Side::Guest, at }.to_string());
        }
    }
    bail!("Personne n'a saisi le code sur l'autre poste. Vérifiez aussi que l'invitation affichée là-bas est toujours la même.")
}

/// Ferme la prise quand la porte n'est plus utile.
impl Drop for Door {
    fn drop(&mut self) {
        self.net.endpoint.close(0u32.into(), "hôte arrêté".as_bytes());
    }
}

/// Adresse d'un correspondant venu par la porte.
pub fn guest_of(conn: &Connection) -> Option<SocketAddrV4> {
    match conn.remote_address() {
        SocketAddr::V4(a) if hosting::is_public(*a.ip()) => Some(a),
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
        let door = Door::open(DeskId::random(), &id, &[known]).unwrap();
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
        door.entered("91.2.3.4:19".parse().unwrap());
        assert_eq!(list()[0], ("91.2.3.4:19".parse().unwrap(), true));
    }
}
