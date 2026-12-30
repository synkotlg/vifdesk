//! Trouver un poste par Internet avec son seul identifiant, sans serveur à nous.
//!
//! L'annuaire est le réseau public DHT de BitTorrent (BEP 5 et 44) : des millions de machines qui gardent deux heures
//! de petites fiches signées. L'hôte y dépose l'adresse de sa porte ; l'invité la lit, puis dépose la sienne, que l'hôte
//! guette. Chacun écrit alors à l'autre, comme avec deux codes d'invitation.
//!
//! Les fiches sont chiffrées et signées par une clé tirée de l'identifiant. Qui connaît l'identifiant peut donc lire
//! l'adresse, ou déposer une fausse fiche : cela empêche d'entrer, mais ne donne ni accès ni mot de passe, vérifié ensuite
//! dans la connexion chiffrée. Le mot de passe ne sert jamais ici : une fiche permettrait de l'essayer hors ligne.

use crate::door::{self, Manner};
use crate::{six, stun};
use anyhow::{anyhow, bail, ensure, Context, Result};
use ring::signature::{Ed25519KeyPair, KeyPair, UnparsedPublicKey, ED25519};
use ring::{aead, digest};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6};
#[cfg(not(test))]
use std::net::ToSocketAddrs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};
use tokio::net::UdpSocket;
use tokio::sync::watch;
use tokio::task::JoinSet;
use vifdesk_core::auth::Secret;
use vifdesk_core::proto::DeskId;
use vifdesk_core::quic::Bound;
use vifdesk_core::quinn::Connection;

/// Points d'entrée connus du réseau, quand aucune machine n'a été retenue de la fois d'avant.
#[cfg(not(test))]
const ENTRIES: [&str; 4] =
    ["router.bittorrent.com:6881", "dht.transmissionbt.com:6881", "router.utorrent.com:6881", "dht.libtorrent.org:25401"];
/// Une fiche est gardée par les machines les plus proches de sa clé.
const NEAR: usize = 8;
/// Cherchée et déposée plus largement : hôte et invité n'aboutissent pas exactement aux mêmes machines. Une recherche qui se
/// contente des `NEAR` premières s'arrête parfois dans un coin d'où rien ne montre les plus proches.
const COPIES: usize = 16;
const PARALLEL: usize = 16;
/// Une machine lente laisse sa place à une autre, puis n'est plus attendue pour conclure, puis est abandonnée.
/// Plus de la moitié des machines annoncées par le vrai réseau ne répondent plus.
const SLOW: Duration = Duration::from_millis(300);
const PATIENCE: Duration = Duration::from_millis(800);
const DEAD: Duration = Duration::from_millis(1500);
const SEARCH: Duration = Duration::from_secs(10);
/// Élargissements d'une recherche qui tombe dans une impasse.
const DETOURS: u32 = 5;
/// Questions par élargissement, au moins : au départ, une seule machine a répondu, et toutes celles d'une même réponse peuvent
/// être muettes.
const ASKS: usize = 4;
const MAX_PEERS: usize = 400;
/// Adresses IPv4 d'une fiche. Suit une adresse IPv6, ou des zéros : les versions d'avant la 0.20 s'arrêtent avant elle.
const MAX_ADDRS: usize = 2;
const KEPT: usize = 40;

/// Les fiches s'effacent au bout de deux heures.
const REPUBLISH: Duration = Duration::from_secs(40 * 60);
/// Relectures avant de renoncer à se dire trouvable.
const PROOFS: usize = 3;
const REFRESH: Duration = Duration::from_secs(15 * 60);
/// L'hôte guette les invités : deux questions d'une centaine d'octets à la fois.
const POLL: Duration = Duration::from_secs(2);
const POLLED: usize = 2;
/// Écart toléré entre les horloges des deux postes.
const FRESH: Duration = Duration::from_secs(600);

type Id = [u8; 20];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Topic {
    /// Adresses où joindre l'hôte.
    Host,
    /// Adresse du dernier invité.
    Guest,
}

impl Topic {
    fn salt(self) -> &'static [u8] {
        match self {
            Self::Host => b"hote",
            Self::Guest => b"invite",
        }
    }
}

/// Clés des fiches d'un poste, tirées de son identifiant. Leur calcul est volontairement coûteux (18 ms mesurées), ce qui freine
/// qui voudrait parcourir tous les identifiants sans l'empêcher : six mois pour un cœur, quelques jours pour une grosse machine.
/// Seul le mot de passe protège l'accès.
struct Key {
    sign: Ed25519KeyPair,
    seal: aead::LessSafeKey,
}

impl Key {
    async fn new(id: DeskId) -> Result<Self> {
        let k = tokio::task::spawn_blocking(move || Secret::derive(&id.number().to_string(), *b"vifdesk-annuaire").key).await?;
        let part = |what: &[u8]| Sha256::new().chain_update(k).chain_update(what).finalize();
        Ok(Self {
            sign: Ed25519KeyPair::from_seed_unchecked(&part(b"signature")).map_err(|_| anyhow!("clé de signature refusée"))?,
            seal: aead::LessSafeKey::new(
                aead::UnboundKey::new(&aead::CHACHA20_POLY1305, &part(b"chiffrement")).map_err(|_| anyhow!("clé de chiffrement refusée"))?,
            ),
        })
    }

    fn public(&self) -> &[u8] {
        self.sign.public_key().as_ref()
    }

    fn target(&self, t: Topic) -> Id {
        let d = digest::digest(&digest::SHA1_FOR_LEGACY_USE_ONLY, &[self.public(), t.salt()].concat());
        d.as_ref().try_into().expect("SHA-1 fait 20 octets")
    }

    fn write(&self, t: Topic, seq: i64, at: &[SocketAddr]) -> Result<Item> {
        // Longueur constante : la fiche ne dit pas combien d'adresses elle porte.
        let mut v = vec![0u8; 6 * MAX_ADDRS + 18];
        let (four, six) = v.split_at_mut(6 * MAX_ADDRS);
        for (b, a) in four.chunks_exact_mut(6).zip(at.iter().filter_map(door::four)) {
            b.copy_from_slice(&compact(a));
        }
        if let Some(a) = at.iter().find_map(door::six) {
            six[..16].copy_from_slice(&a.ip().octets());
            six[16..].copy_from_slice(&a.port().to_be_bytes());
        }
        let nonce: [u8; 12] = rand::random();
        let bound = aead::Aad::from([t.salt(), &seq.to_be_bytes()].concat());
        self.seal
            .seal_in_place_append_tag(aead::Nonce::assume_unique_for_key(nonce), bound, &mut v)
            .map_err(|_| anyhow!("chiffrement impossible"))?;
        let v = [&nonce[..], &v].concat();
        let sig = self.sign.sign(&signed(t, seq, &v)).as_ref().to_vec();
        Ok(Item { seq, sig, v })
    }

    fn read(&self, t: Topic, i: &Item) -> Option<Vec<SocketAddr>> {
        UnparsedPublicKey::new(&ED25519, self.public()).verify(&signed(t, i.seq, &i.v), &i.sig).ok()?;
        let (nonce, sealed) = i.v.split_first_chunk::<12>()?;
        let bound = aead::Aad::from([t.salt(), &i.seq.to_be_bytes()].concat());
        let mut b = sealed.to_vec();
        let plain = self.seal.open_in_place(aead::Nonce::assume_unique_for_key(*nonce), bound, &mut b).ok()?;
        let (four, more) = plain.split_at_checked(6 * MAX_ADDRS)?;
        let mut all: Vec<SocketAddr> = four.as_chunks::<6>().0.iter().map(expand).filter(reachable).map(Into::into).collect();
        if let Some((ip, port)) = more.first_chunk::<18>().and_then(|m| m.split_first_chunk::<16>()) {
            let (ip, port) = (Ipv6Addr::from(*ip), u16::from_be_bytes([port[0], port[1]]));
            if six::is_public(ip) && port != 0 {
                all.push(SocketAddrV6::new(ip, port, 0, 0).into());
            }
        }
        Some(all)
    }
}

/// Fiche telle que le réseau la garde.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Item {
    seq: i64,
    sig: Vec<u8>,
    v: Vec<u8>,
}

/// Texte que couvre la signature (BEP 44).
fn signed(t: Topic, seq: i64, v: &[u8]) -> Vec<u8> {
    let mut b = b"4:salt".to_vec();
    text(&mut b, t.salt());
    b.extend_from_slice(format!("3:seqi{seq}e1:v").as_bytes());
    text(&mut b, v);
    b
}

fn compact(a: SocketAddrV4) -> [u8; 6] {
    let ([a, b, c, d], [p, q]) = (a.ip().octets(), a.port().to_be_bytes());
    [a, b, c, d, p, q]
}

fn expand(b: &[u8; 6]) -> SocketAddrV4 {
    SocketAddrV4::new(Ipv4Addr::new(b[0], b[1], b[2], b[3]), u16::from_be_bytes([b[4], b[5]]))
}

/// Une adresse lue dans l'annuaire ne doit jamais faire écrire sur le réseau local.
fn reachable(a: &SocketAddrV4) -> bool {
    stun::is_public(*a.ip()) || cfg!(test) && a.ip().is_loopback()
}

/// Machine de l'annuaire. Seul un poste peut avoir un port inconnu (voir `fan.rs`).
fn usable(a: &SocketAddrV4) -> bool {
    a.port() != 0 && reachable(a)
}

fn now() -> i64 {
    SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}

// ---------------------------------------------------------------------------------------------
// Messages du réseau (bencode).

fn text(out: &mut Vec<u8>, b: &[u8]) {
    out.extend_from_slice(format!("{}:", b.len()).as_bytes());
    out.extend_from_slice(b);
}

enum Value<'a> {
    Int(i64),
    Text(&'a [u8]),
    Dict(Vec<(&'a [u8], Value<'a>)>),
    Other,
}

impl<'a> Value<'a> {
    /// Lit une valeur au début de `b` et avance. `depth` borne l'imbrication, un paquet borne le reste.
    fn read(b: &mut &'a [u8], depth: u8) -> Option<Self> {
        let first = *b.first()?;
        if first.is_ascii_digit() {
            return Self::text(b).map(Self::Text);
        }
        *b = &b[1..];
        let deeper = depth.checked_sub(1);
        match first {
            b'i' => {
                let end = b.iter().position(|c| *c == b'e')?;
                let n = std::str::from_utf8(&b[..end]).ok()?.parse().ok()?;
                *b = &b[end + 1..];
                Some(Self::Int(n))
            }
            b'l' => {
                while *b.first()? != b'e' {
                    Self::read(b, deeper?)?;
                }
                *b = &b[1..];
                Some(Self::Other)
            }
            b'd' => {
                let mut d = Vec::new();
                while *b.first()? != b'e' {
                    d.push((Self::text(b)?, Self::read(b, deeper?)?));
                }
                *b = &b[1..];
                Some(Self::Dict(d))
            }
            _ => None,
        }
    }

    fn text(b: &mut &'a [u8]) -> Option<&'a [u8]> {
        let colon = b.iter().take(6).position(|c| *c == b':')?;
        let n: usize = std::str::from_utf8(&b[..colon]).ok()?.parse().ok()?;
        let t = b.get(colon + 1..)?.get(..n)?;
        *b = &b[colon + 1 + n..];
        Some(t)
    }

    fn get(&self, k: &str) -> Option<&Self> {
        match self {
            Self::Dict(d) => d.iter().find(|(n, _)| *n == k.as_bytes()).map(|(_, v)| v),
            _ => None,
        }
    }

    fn bytes(&self, k: &str) -> Option<&'a [u8]> {
        match self.get(k)? {
            Self::Text(t) => Some(t),
            _ => None,
        }
    }
}

/// Réponse d'une machine du réseau.
#[derive(Default)]
struct Reply {
    ticket: u16,
    /// Faux pour un refus.
    ok: bool,
    id: Id,
    token: Option<Vec<u8>>,
    nodes: Vec<(Id, SocketAddrV4)>,
    item: Option<Item>,
}

impl Reply {
    fn parse(mut b: &[u8]) -> Option<Self> {
        let m = Value::read(&mut b, 4)?;
        let ticket = u16::from_be_bytes(m.bytes("t")?.try_into().ok()?);
        let Some(r) = m.get("r") else { return Some(Self { ticket, ..Self::default() }) };
        let nodes = r.bytes("nodes").unwrap_or_default().as_chunks::<26>().0.iter().take(16);
        let item = || {
            let Value::Int(seq) = r.get("seq")? else { return None };
            Some(Item { seq: *seq, sig: r.bytes("sig")?.to_vec(), v: r.bytes("v")?.to_vec() })
        };
        Some(Self {
            ticket,
            ok: true,
            id: r.bytes("id")?.try_into().ok()?,
            token: r.bytes("token").filter(|t| t.len() <= 64).map(<[u8]>::to_vec),
            nodes: nodes.filter_map(|n| Some((*n.first_chunk()?, expand(n.last_chunk()?)))).filter(|(_, a)| usable(a)).collect(),
            item: item(),
        })
    }
}

#[derive(Clone, Copy, PartialEq)]
enum State {
    New,
    Asked(Instant),
    Answered,
    Dead,
}

struct Peer {
    id: Id,
    at: SocketAddrV4,
    state: State,
    ticket: u16,
    token: Option<Vec<u8>>,
    held: Option<i64>,
}

impl Peer {
    /// Peut garder une fiche.
    fn keeps(&self) -> bool {
        self.state == State::Answered && self.token.is_some()
    }
}

/// Machine qui garde, ou peut garder, une fiche.
struct Keeper {
    at: SocketAddrV4,
    token: Vec<u8>,
    /// Numéro de la fiche qu'elle avait, valable ou non.
    held: Option<i64>,
}

struct Net {
    sock: UdpSocket,
    me: Id,
    ticket: u16,
    /// Machines par où entrer dans le réseau, et fichier où les retenir.
    known: Vec<SocketAddrV4>,
    memo: Option<PathBuf>,
}

impl Net {
    async fn open(memo: Option<&Path>) -> Result<Self> {
        let text = memo.and_then(|p| std::fs::read_to_string(p).ok()).unwrap_or_default();
        let known = text.lines().filter_map(|l| l.parse().ok()).filter(usable).take(KEPT).collect();
        let sock = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await?;
        Ok(Self { sock, me: rand::random(), ticket: rand::random(), known, memo: memo.map(Into::into) })
    }

    /// Envoie une question et rend son numéro. `args` : arguments après `id`, déjà dans l'ordre alphabétique.
    async fn ask(&mut self, to: SocketAddrV4, what: &str, args: &[u8]) -> u16 {
        self.ticket = self.ticket.wrapping_add(1);
        let mut b = b"d1:ad2:id".to_vec();
        text(&mut b, &self.me);
        b.extend_from_slice(args);
        b.extend_from_slice(b"e1:q");
        text(&mut b, what.as_bytes());
        // `ro` : ce poste interroge le réseau sans en faire partie, personne ne lui écrira de lui-même.
        b.extend_from_slice(b"2:roi1e1:t");
        text(&mut b, &self.ticket.to_be_bytes());
        b.extend_from_slice(b"1:y1:qe");
        let _ = self.sock.send_to(&b, to).await;
        self.ticket
    }

    async fn get(&mut self, to: SocketAddrV4, target: &Id) -> u16 {
        let mut args = b"6:target".to_vec();
        text(&mut args, target);
        self.ask(to, "get", &args).await
    }

    async fn reply(&self, until: Instant) -> Option<(SocketAddrV4, Reply)> {
        let mut b = [0u8; 2048];
        tokio::time::timeout_at(until.into(), async {
            loop {
                match self.sock.recv_from(&mut b).await {
                    Ok((n, SocketAddr::V4(from))) => {
                        if let Some(r) = Reply::parse(&b[..n]) {
                            return (from, r);
                        }
                    }
                    Ok(_) => {}
                    // Windows signale ici les réponses ICMP d'envois précédents : sans gravité.
                    Err(_) => tokio::time::sleep(Duration::from_millis(5)).await,
                }
            }
        })
        .await
        .ok()
    }

    /// Avance de proche en proche jusqu'aux machines qui gardent la fiche. Rend la fiche la plus récente et ses gardiens.
    async fn search(&mut self, key: &Key, t: Topic) -> Result<(Option<(i64, Vec<SocketAddr>)>, Vec<Keeper>)> {
        let target = key.target(t);
        let far: Id = target.map(|b| !b);
        let distance = |id: &Id| -> Id { std::array::from_fn(|i| id[i] ^ target[i]) };
        let new = |id, at| Peer { id, at, state: State::New, ticket: 0, token: None, held: None };
        let mut peers: Vec<Peer> = self.known.iter().map(|a| new(far, *a)).collect();
        let (start, mut entered) = (Instant::now(), false);
        let mut best: Option<(i64, Vec<SocketAddr>)> = None;
        let (mut detours, mut aside, mut aside_until) = (0, Vec::new(), start);
        while start.elapsed() < SEARCH {
            let now = Instant::now();
            for p in &mut peers {
                if matches!(p.state, State::Asked(at) if now - at >= DEAD) {
                    p.state = State::Dead;
                }
            }
            let answered = peers.iter().filter(|p| p.state == State::Answered).count();
            if !entered && answered == 0 && (peers.iter().all(|p| p.state == State::Dead) || start.elapsed() >= DEAD) {
                // Les machines retenues la dernière fois ont disparu, ou il n'y en avait pas.
                entered = true;
                peers.extend(entries().await.into_iter().map(|a| new(far, a)));
            }
            // Relue ici : trouver les points d'entrée peut prendre des secondes.
            let now = Instant::now();
            peers.sort_by_key(|p| distance(&p.id));
            peers.truncate(MAX_PEERS);
            // Tout ce qui est plus proche que les `COPIES` meilleurs gardiens doit avoir été essayé, sans que les machines
            // muettes prennent leur place : hôte et invité doivent aboutir aux mêmes gardiens.
            let mut held = 0;
            let full = |p: &Peer| {
                held += p.keeps() as usize;
                held == COPIES
            };
            let end = peers.iter().position(full).unwrap_or(peers.len());
            let since = |p: &Peer, d| matches!(p.state, State::Asked(at) if now - at < d);
            if (answered > 0 || entered) && !peers[..end].iter().any(|p| p.state == State::New || since(p, PATIENCE)) {
                if end < peers.len() || held >= NEAR || (detours == DETOURS && now >= aside_until) {
                    break;
                }
                // Impasse : toutes les voisines indiquées sont muettes. Demander ailleurs que près de la fiche en fait
                // connaître d'autres, par où repartir.
                if !entered {
                    entered = true;
                    peers.extend(entries().await.into_iter().filter(|a| peers.iter().all(|p| p.at != *a)).map(|a| new(far, a)).collect::<Vec<_>>());
                    continue;
                }
                if now >= aside_until {
                    detours += 1;
                    aside_until = now + PATIENCE;
                    let from: Vec<_> = peers.iter().filter(|p| p.state == State::Answered).take(PARALLEL / 2).map(|p| p.at).collect();
                    for at in from.iter().cycle().take(from.len().max(ASKS)) {
                        aside.push((*at, self.get(*at, &rand::random()).await));
                    }
                }
            }
            let busy = peers.iter().filter(|p| since(p, SLOW)).count();
            let next: Vec<usize> = (0..end).filter(|i| peers[*i].state == State::New).take(PARALLEL.saturating_sub(busy)).collect();
            for i in next {
                peers[i].ticket = self.get(peers[i].at, &target).await;
                peers[i].state = State::Asked(now);
            }
            let Some((from, r)) = self.reply(now + Duration::from_millis(100)).await else { continue };
            let asked = peers.iter_mut().find(|p| p.at == from && p.ticket == r.ticket && p.state != State::New);
            let Some(p) = asked else {
                // Réponse à un détour : seules ses voisines comptent, son jeton vaut pour une autre fiche.
                if aside.contains(&(from, r.ticket)) {
                    aside.retain(|a| *a != (from, r.ticket));
                    for (id, at) in r.nodes {
                        if peers.iter().all(|p| p.at != at) {
                            peers.push(new(id, at));
                        }
                    }
                }
                continue;
            };
            if !r.ok {
                p.state = State::Dead;
                continue;
            }
            (p.state, p.id, p.token, p.held) = (State::Answered, r.id, r.token, r.item.as_ref().map(|i| i.seq));
            if let Some(i) = r.item.filter(|i| best.as_ref().is_none_or(|b| i.seq > b.0)) {
                if let Some(at) = key.read(t, &i) {
                    best = Some((i.seq, at));
                }
            }
            for (id, at) in r.nodes {
                if peers.iter().all(|p| p.at != at) {
                    peers.push(new(id, at));
                }
            }
        }
        let alive: Vec<Peer> = peers.into_iter().filter(|p| p.state == State::Answered).collect();
        ensure!(!alive.is_empty(), "l'annuaire public ne répond pas : ce réseau le bloque peut-être, ou Internet est coupé");
        log::debug!("annuaire : {t:?}, {} réponses en {} ms, fiche : {}", alive.len(), start.elapsed().as_millis(), best.is_some());
        self.remember(alive.iter().map(|p| p.at));
        Ok((best, alive.into_iter().filter_map(|p| Some(Keeper { at: p.at, token: p.token?, held: p.held })).take(COPIES).collect()))
    }

    fn remember(&mut self, seen: impl Iterator<Item = SocketAddrV4>) {
        let mut all: Vec<_> = seen.take(KEPT).collect();
        all.extend(self.known.iter().copied().filter(|a| !all.contains(a)).collect::<Vec<_>>());
        all.truncate(KEPT);
        self.known = all;
        if let Some(p) = &self.memo {
            let text: String = self.known.iter().map(|a| format!("{a}\n")).collect();
            if let Err(e) = std::fs::write(p, text) {
                log::debug!("annuaire : machines non retenues : {e}");
            }
        }
    }

    /// Dépose une fiche. Rend ses gardiens.
    async fn publish(&mut self, key: &Key, t: Topic, at: &[SocketAddr]) -> Result<Vec<Keeper>> {
        let (old, keepers) = self.search(key, t).await?;
        // Une fiche ne remplace que plus ancienne qu'elle.
        let item = key.write(t, now().max(old.map_or(0, |o| o.0.saturating_add(1))), at)?;
        self.put(key, t, &item, &keepers).await?;
        Ok(keepers)
    }

    /// Dépose la fiche de l'hôte par ses machines retenues et par l'entrée du réseau, d'où partent les invités : ces deux chemins
    /// finissent parfois ailleurs, et une ancienne adresse resterait sur l'un d'eux. Puis la cherche comme le fera un invité.
    /// Tant qu'elle manque là où il arriverait, la dépose là aussi : « prêt » doit être prouvé.
    async fn post(&mut self, key: &Key, at: &[SocketAddr]) -> Result<()> {
        let t = Topic::Host;
        let mut entry = Self::open(None).await?;
        let (known, new) = tokio::join!(self.search(key, t), entry.search(key, t));
        let old = [&known, &new].into_iter().flatten().filter_map(|(seen, _)| seen.as_ref().map(|s| s.0)).max();
        let item = key.write(t, now().max(old.map_or(0, |o| o.saturating_add(1))), at)?;
        let (known, new) = tokio::join!(
            async { self.put(key, t, &item, &known?.1).await },
            async { entry.put(key, t, &item, &new?.1).await }
        );
        // Un seul des deux suffit pour l'instant : la relecture dira s'il manque quelque part.
        if let (Err(e), Err(_)) = (known, new) {
            return Err(e);
        }
        for _ in 0..PROOFS {
            let mut guest = Self::open(None).await?;
            let (seen, keepers) = match guest.search(key, t).await {
                Ok(r) => r,
                // Entrées du réseau injoignables pour l'instant : au moins vérifier le dépôt par le chemin connu.
                Err(_) => {
                    let seen = self.search(key, t).await?.0;
                    ensure!(seen.is_some_and(|(seq, _)| seq >= item.seq), "l'annuaire public garde mal l'adresse de ce poste");
                    return Ok(());
                }
            };
            let late: Vec<_> = keepers.into_iter().filter(|k| k.held.is_none_or(|seq| seq < item.seq)).collect();
            if !late.is_empty() {
                log::debug!("annuaire : fiche absente ou ancienne chez {} machines du chemin d'un invité, déposée là aussi", late.len());
                if let Err(e) = guest.put(key, t, &item, &late).await {
                    log::debug!("annuaire : {e:#}");
                }
            }
            if seen.is_some_and(|(seq, _)| seq >= item.seq) {
                return Ok(());
            }
        }
        bail!("l'annuaire public garde mal l'adresse de ce poste")
    }

    async fn put(&mut self, key: &Key, t: Topic, item: &Item, keepers: &[Keeper]) -> Result<()> {
        let mut waiting = Vec::new();
        for k in keepers {
            let mut a = b"1:k".to_vec();
            text(&mut a, key.public());
            a.extend_from_slice(b"4:salt");
            text(&mut a, t.salt());
            a.extend_from_slice(format!("3:seqi{}e3:sig", item.seq).as_bytes());
            text(&mut a, &item.sig);
            a.extend_from_slice(b"5:token");
            text(&mut a, &k.token);
            a.extend_from_slice(b"1:v");
            text(&mut a, &item.v);
            waiting.push((k.at, self.ask(k.at, "put", &a).await));
        }
        let (end, mut stored) = (Instant::now() + DEAD, 0);
        while !waiting.is_empty() && stored < NEAR {
            let Some((from, r)) = self.reply(end).await else { break };
            let before = waiting.len();
            waiting.retain(|w| *w != (from, r.ticket));
            stored += (r.ok && waiting.len() < before) as usize;
        }
        ensure!(stored > 0, "l'annuaire public n'a pas gardé l'adresse de ce poste");
        log::debug!("annuaire : {t:?} déposé chez {stored} machines au moins, sur {}", keepers.len());
        Ok(())
    }

    /// Redemande une fiche à quelques gardiens. `None` si aucun ne répond.
    async fn peek(&mut self, key: &Key, t: Topic, at: &[SocketAddrV4]) -> Option<Option<(i64, Vec<SocketAddr>)>> {
        let target = key.target(t);
        let mut waiting = Vec::new();
        for a in at {
            waiting.push((*a, self.get(*a, &target).await));
        }
        let (end, mut heard, mut best) = (Instant::now() + DEAD, false, None);
        while !waiting.is_empty() {
            let Some((from, r)) = self.reply(end).await else { break };
            if !waiting.contains(&(from, r.ticket)) {
                continue;
            }
            waiting.retain(|w| *w != (from, r.ticket));
            heard = true;
            if let Some(i) = r.item.filter(|i| best.as_ref().is_none_or(|(s, _)| i.seq > *s)) {
                best = key.read(t, &i).map(|at| (i.seq, at)).or(best);
            }
        }
        heard.then_some(best)
    }
}

async fn entries() -> Vec<SocketAddrV4> {
    #[cfg(test)]
    return tests::entries();
    #[cfg(not(test))]
    {
        // Sur des threads à part : un nom introuvable peut prendre dix secondes, et l'exécuteur les attendrait à l'arrêt.
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<SocketAddrV4>>();
        for e in ENTRIES {
            let tx = tx.clone();
            let ask = move || {
                let v4 = |a| if let SocketAddr::V4(a) = a { Some(a) } else { None };
                let _ = tx.send(e.to_socket_addrs().into_iter().flatten().filter_map(v4).filter(usable).take(2).collect());
            };
            let _ = std::thread::Builder::new().name("vifdesk-noms".into()).spawn(ask);
        }
        drop(tx);
        // Un nom qui tarde ne retient pas les autres.
        let mut all = Vec::new();
        let mut end = Instant::now() + Duration::from_secs(4);
        while let Ok(Some(r)) = tokio::time::timeout_at(end.into(), rx.recv()).await {
            all.extend(r);
            if !all.is_empty() {
                end = end.min(Instant::now() + Duration::from_millis(150));
            }
        }
        all
    }
}

// ---------------------------------------------------------------------------------------------
// Côté hôte.

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Listing {
    /// L'identifiant suffit pour trouver ce poste.
    Listed,
    Unlisted(String),
}

/// Cherche les machines où guetter les invités : celles où mènent les machines retenues, et celles où arrive un invité, qui part
/// de l'entrée du réseau. Un seul des deux chemins finit parfois ailleurs que lui, et toujours au même endroit : il aurait beau
/// rappeler, l'hôte ne l'entendrait pas.
async fn lookout(net: &mut Net, key: &Key) -> Result<(Option<(i64, Vec<SocketAddr>)>, Vec<SocketAddrV4>)> {
    let entry = async { Net::open(None).await?.search(key, Topic::Guest).await };
    let (mut best, mut keepers, mut failed) = (None, Vec::new(), None);
    let (known, entry) = tokio::join!(net.search(key, Topic::Guest), entry);
    for r in [known, entry] {
        match r {
            Ok((seen, k)) => {
                best = best.max(seen);
                for k in k.iter().take(NEAR) {
                    if !keepers.contains(&k.at) {
                        keepers.push(k.at);
                    }
                }
            }
            Err(e) => failed = Some(e),
        }
    }
    match failed {
        Some(e) if keepers.is_empty() => Err(e),
        _ => Ok((best, keepers)),
    }
}

/// Tient la fiche à jour et signale les invités par `call`, jusqu'à son abandon. `door` : adresses de la porte des invités, ou rien
/// tant qu'elle est fermée.
pub async fn serve(
    id: DeskId,
    memo: Option<PathBuf>,
    mut door: watch::Receiver<Vec<SocketAddr>>,
    call: impl Fn(&[SocketAddr]),
    tell: impl Fn(Listing),
) -> Result<()> {
    let key = Key::new(id).await?;
    let mut net = Net::open(memo.as_deref()).await?;
    let mut published: Option<(Vec<SocketAddr>, SystemTime)> = None;
    let mut keepers: Vec<SocketAddrV4> = Vec::new();
    let (mut found_at, mut turn, mut silent, mut last) = (SystemTime::UNIX_EPOCH, 0, 0, 0);
    // L'horloge du système avance aussi pendant la veille : au réveil, tout est refait si besoin.
    let past = |t: SystemTime, d| t.elapsed().map_or(true, |e| e >= d);
    let mut retry = Duration::from_secs(5);
    loop {
        let at = door.borrow_and_update().clone();
        if at.is_empty() {
            door.changed().await?;
            continue;
        }
        if published.as_ref().is_none_or(|(p, t)| *p != at || past(*t, REPUBLISH)) {
            match net.post(&key, &at).await {
                Ok(()) => {
                    published = Some((at, SystemTime::now()));
                    retry = Duration::from_secs(5);
                    tell(Listing::Listed);
                }
                Err(e) => {
                    log::info!("annuaire : {e:#}");
                    // Une fiche encore valable ne disparaît pas parce que son renouvellement a échoué.
                    if published.as_ref().is_none_or(|(p, t)| *p != at || past(*t, 2 * REPUBLISH)) {
                        tell(Listing::Unlisted(format!("{e:#}")));
                    }
                    let _ = tokio::time::timeout(retry, door.changed()).await;
                    retry = (retry * 2).min(Duration::from_secs(120));
                    continue;
                }
            }
        }
        let seen = if keepers.is_empty() || silent >= 5 || past(found_at, REFRESH) {
            match lookout(&mut net, &key).await {
                Ok((seen, k)) => {
                    keepers = k;
                    (found_at, silent) = (SystemTime::now(), 0);
                    seen
                }
                Err(_) => None,
            }
        } else {
            let some: Vec<_> = (0..POLLED.min(keepers.len())).map(|i| keepers[(turn + i) % keepers.len()]).collect();
            turn = (turn + POLLED) % keepers.len();
            let r = net.peek(&key, Topic::Guest, &some).await;
            silent = if r.is_some() { 0 } else { silent + 1 };
            r.flatten()
        };
        if let Some((seq, guests)) = seen.filter(|(seq, _)| *seq > last && now().abs_diff(*seq) < FRESH.as_millis() as u64) {
            last = seq;
            if !guests.is_empty() {
                log::info!("annuaire : un invité demande à entrer");
                call(&guests);
            }
        }
        let _ = tokio::time::timeout(POLL, door.changed()).await;
    }
}

// ---------------------------------------------------------------------------------------------
// Côté invité.

/// Durée des essais une fois l'hôte trouvé, plus longue quand il faut chercher un port.
const KNOCK: Duration = Duration::from_secs(40);
const PROBE: Duration = Duration::from_secs(75);
/// Recherches avant de conclure que l'hôte n'est pas dans l'annuaire.
const LOOKS: u32 = 3;

/// Cherche l'hôte jusqu'à son abandon, et tient `found` à jour : son adresse a pu changer depuis la fiche trouvée d'abord.
async fn look(key: &Key, to: DeskId, memo: Option<&Path>, found: &watch::Sender<Vec<SocketAddr>>) -> Result<()> {
    let (mut dir, mut last) = (Net::open(memo).await?, 0);
    for n in 0.. {
        match dir.search(key, Topic::Host).await {
            // Certaines machines gardent encore une fiche plus ancienne que celle déjà lue.
            Ok((Some((seq, at)), _)) if !at.is_empty() => {
                if seq > last {
                    last = seq;
                    found.send_if_modified(|f| std::mem::replace(f, at.clone()) != at);
                }
            }
            Ok(_) => ensure!(
                n + 1 < LOOKS || !found.borrow().is_empty(),
                "poste {to} introuvable. Sur ce poste, Vifdesk doit être ouvert, « Accès par Internet » activé, \
                 et indiquer « Prêt pour Internet »"
            ),
            Err(e) if n + 1 >= LOOKS && found.borrow().is_empty() => return Err(e),
            Err(_) => {}
        }
        // Le même chemin mènerait aux mêmes machines, peut-être au mauvais endroit : repartir de l'entrée du réseau.
        dir = Net::open(None).await?;
        tokio::time::sleep(Duration::from_secs(if found.borrow().is_empty() || n == 0 { 1 } else { 10 })).await;
    }
    Ok(())
}

/// Par où ce poste est entré chez un hôte la dernière fois, pour y revenir sans redonner de code ni relire l'annuaire.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Way {
    /// Port d'ici, ou 0.
    pub port: u16,
    /// Adresse de l'hôte.
    #[serde(default)]
    pub four: Option<SocketAddrV4>,
    /// Port d'ici et adresse de l'hôte, en IPv6.
    #[serde(default)]
    pub six: Option<(u16, SocketAddrV6)>,
}

/// Prises de l'invité.
pub struct Ports {
    back: Option<Arc<Bound>>,
    six: Option<(SocketAddrV6, Arc<Bound>)>,
}

impl Ports {
    pub fn open(way: &Way) -> Self {
        let port = way.six.map_or_else(|| rand::random_range(35000..41000), |s| s.0);
        Self { back: door::usual(way.port), six: six::address().and_then(|ip| six::open(ip, port, None)) }
    }
}

/// Le réseau local répond avant : il doit gagner.
const HEAD_START: Duration = Duration::from_millis(150);
/// Un hôte toujours là répond aussitôt ; sinon, son adresse a changé et l'annuaire dira laquelle.
const RECALL: Duration = Duration::from_secs(6);

/// Revient chez un hôte par le chemin de la dernière fois, qu'il garde ouvert. Ne rend jamais la main s'il n'y mène plus.
pub async fn again(ports: &Ports, way: Way) -> (Arc<Bound>, Connection, Way) {
    let mut tries = JoinSet::new();
    let first = async {
        tokio::time::sleep(HEAD_START).await;
        if let (Some(net), Some(at)) = (&ports.back, way.four) {
            tries.spawn(door::reach(net.clone(), None, at, Manner::Back, Instant::now()));
        }
        if let (Some((_, net)), Some((_, at))) = (&ports.six, way.six) {
            tries.spawn(six::reach(net.clone(), at));
        }
        while let Some(r) = tries.join_next().await {
            if let Ok(Ok(r)) = r {
                return Some(r);
            }
        }
        None
    };
    match tokio::time::timeout(RECALL, first).await {
        Ok(Some((net, conn))) => (net, conn, way),
        _ => std::future::pending().await,
    }
}

/// Entre chez l'hôte qui porte cet identifiant.
pub async fn enter(to: DeskId, memo: Option<PathBuf>, ports: &Ports, way: Way) -> Result<(Arc<Bound>, Connection, Way)> {
    let key = Key::new(to).await?;
    let Ports { back, six } = ports;
    let mut net = Arc::new(door::fresh()?);
    let mine = door::place(net.clone()).await.map(|(n, at)| {
        net = n;
        at
    });
    let card: Vec<SocketAddr> = mine.iter().map(|a| (*a).into()).chain(six.iter().map(|s| s.0.into())).collect();
    let (found, mut hosts) = watch::channel(Vec::<SocketAddr>::new());
    let look = look(&key, to, memo.as_deref(), &found);
    let call = async {
        if !card.is_empty() {
            let mut dir = Net::open(memo.as_deref()).await?;
            for rest in [2].into_iter().chain(std::iter::repeat(8)) {
                if let Err(e) = dir.publish(&key, Topic::Guest, &card).await {
                    log::info!("annuaire : {e:#}");
                }
                // Un autre chemin à chaque fois : l'hôte guette peut-être d'autres machines. S'il a entendu, tout est fini en deux secondes.
                dir = Net::open(None).await?;
                tokio::time::sleep(Duration::from_secs(rest)).await;
            }
        }
        std::future::pending::<Result<()>>().await
    };
    let knock = async {
        hosts.wait_for(|h| !h.is_empty()).await?;
        // Sans adresse à donner, seul un hôte relié à Internet sans box peut répondre : inutile d'insister.
        let mut limit = if !card.is_empty() { KNOCK } else { KNOCK / 5 };
        let start = Instant::now();
        while let Some(left) = limit.checked_sub(start.elapsed()) {
            let found = hosts.borrow_and_update().clone();
            let pair = six.as_ref().zip(found.iter().find_map(door::six));
            let all: Vec<_> = found.iter().filter_map(door::four).collect();
            if let Ok(at) = &mine {
                ensure!(
                    pair.is_some() || all.iter().any(|h| h.ip() != at.ip()) || cfg!(test),
                    "les deux postes sont derrière la même box, mais ne se voient pas sur le réseau local. Vérifiez qu'ils sont \
                     sur le même Wi-Fi, pas sur un réseau « invité », et que leur pare-feu autorise Vifdesk en Privé et en Public"
                );
                if all.iter().chain([at]).any(|a| stun::shifting(*a)) {
                    limit = PROBE;
                }
            }
            let mut tries = JoinSet::new();
            if let Some(((_, net), to)) = pair {
                tries.spawn(six::reach(net.clone(), to));
            }
            for h in all {
                let mine = mine.as_ref().ok().copied();
                tries.spawn(door::reach(net.clone(), mine, h, Manner::CALLED, start));
                // Un hôte qui se souvient de nous répond sans attendre l'annonce.
                if let Some(b) = back.as_ref().filter(|_| !mine.into_iter().chain([h]).any(stun::shifting)) {
                    tries.spawn(door::reach(b.clone(), mine, h, Manner::Back, start));
                }
            }
            // Une adresse plus récente relance tout : l'ancienne ne mène peut-être plus à l'hôte.
            let first = async {
                let mut why = None;
                while let Some(r) = tries.join_next().await {
                    match r? {
                        // L'autre chemin peut encore aboutir.
                        Err(e) => why = Some(e),
                        ok => return ok,
                    }
                }
                Err(why.context("aucune adresse à essayer")?)
            };
            tokio::select! {
                r = first => return r,
                r = hosts.changed() => r?,
                () = tokio::time::sleep(left) => {}
            }
        }
        let why = match &mine {
            Ok(_) => "une des deux box, ou un pare-feu, bloque la liaison".into(),
            Err(e) => format!("{e:#}"),
        };
        bail!("poste {to} trouvé, mais impossible à joindre : {}", why.trim_end_matches('.'))
    };
    let (net, conn) = tokio::select! {
        c = knock => c?,
        r = look => Err(r.err().context("recherche interrompue")?)?,
        r = call => Err(r.err().context("appel interrompu")?)?,
    };
    let way = match (net.raw.local_addr()?, conn.remote_address()) {
        // L'adresse de sa porte, même s'il a répondu par une autre : c'est elle qu'il nous garde ouverte.
        (SocketAddr::V4(at), _) => Way { port: at.port(), four: hosts.borrow().iter().find_map(door::four), ..way },
        (SocketAddr::V6(at), SocketAddr::V6(host)) => Way { six: Some((at.port(), host)), ..way },
        _ => way,
    };
    Ok((net, conn, way))
}

#[cfg(test)]
#[path = "../examples/annuaire.rs"]
mod network;

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Mutex, OnceLock};

    /// Réseau commun à tous les tests, sur cette machine.
    pub fn entries() -> Vec<SocketAddrV4> {
        static NET: OnceLock<Vec<SocketAddrV4>> = OnceLock::new();
        NET.get_or_init(|| network::launch(Ipv4Addr::LOCALHOST, 0, 400).unwrap().0)[..1].to_vec()
    }

    fn at(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }

    #[tokio::test]
    async fn fiche_deposee_puis_retrouvee() {
        let (key, other) = (Key::new(DeskId::random()).await.unwrap(), Key::new(DeskId::random()).await.unwrap());
        let addrs = [at("82.65.1.2:41000"), at("82.65.1.2:47110")];
        let memo = std::env::temp_dir().join(format!("vifdesk-annuaire-{}.txt", rand::random::<u32>()));
        let mut a = Net::open(Some(&memo)).await.unwrap();
        let keepers = a.publish(&key, Topic::Host, &addrs[..1]).await.unwrap();
        assert!(keepers.len() >= NEAR / 2, "{}", keepers.len());
        a.publish(&key, Topic::Host, &addrs).await.unwrap();
        // Un autre poste, qui ne connaît que l'identifiant.
        let mut b = Net::open(None).await.unwrap();
        assert_eq!(b.search(&key, Topic::Host).await.unwrap().0.unwrap().1, addrs);
        assert!(b.search(&key, Topic::Guest).await.unwrap().0.is_none());
        assert!(b.search(&other, Topic::Host).await.unwrap().0.is_none());
        let some: Vec<_> = keepers.iter().map(|k| k.at).take(POLLED).collect();
        assert_eq!(b.peek(&key, Topic::Host, &some).await.unwrap().unwrap().1, addrs);
        // Des machines sont retenues pour la fois suivante.
        assert!(Net::open(Some(&memo)).await.unwrap().known.len() >= NEAR);
        let _ = std::fs::remove_file(memo);
    }

    /// Chaque poste part de l'entrée du réseau : le dépôt et la lecture doivent aboutir au même endroit, et vite.
    #[tokio::test]
    async fn retrouvee_malgre_les_machines_muettes() {
        let mut times = Vec::new();
        for i in 0..6 {
            let key = Key::new(DeskId::random()).await.unwrap();
            let addr = [at("82.65.1.2:41000")];
            let t = Instant::now();
            Net::open(None).await.unwrap().publish(&key, Topic::Host, &addr).await.unwrap();
            let stored = t.elapsed();
            let t = Instant::now();
            let found = Net::open(None).await.unwrap().search(&key, Topic::Host).await.unwrap().0;
            println!("{i} : déposée en {stored:?}, lue en {:?} : {}", t.elapsed(), found.is_some());
            assert_eq!(found.unwrap().1, addr);
            times.extend([stored, t.elapsed()]);
        }
        // Une recherche peut tomber dans un coin où presque tout est muet : c'est le cas courant qui doit être rapide.
        times.sort();
        assert!(times[times.len() / 2] < Duration::from_secs(5) && times[times.len() - 1] < Duration::from_secs(10), "{times:?}");
    }

    /// L'hôte guette là où l'invité écrit, même quand une recherche tombe dans une impasse. Une recherche qui se perd coûte à
    /// l'invité un second appel, jamais un troisième : il ne doit pas se perdre toujours au même endroit.
    #[tokio::test]
    async fn hote_et_invite_partagent_des_machines() {
        entries();
        let mut all = JoinSet::new();
        for i in 0..40u64 {
            all.spawn(async move {
                tokio::time::sleep(Duration::from_millis(i * 150)).await;
                let key = Key::new(DeskId::random()).await.unwrap();
                let mut host = Net::open(None).await.unwrap();
                let watched = lookout(&mut host, &key).await.unwrap().1;
                assert!(watched.len() >= NEAR, "{}", watched.len());
                let mut shared = [0; 2];
                for n in &mut shared {
                    let guest = Net::open(None).await.unwrap().search(&key, Topic::Guest).await.unwrap().1;
                    assert!(guest.len() >= NEAR, "{}", guest.len());
                    *n = guest.iter().filter(|g| watched.contains(&g.at)).count();
                }
                shared
            });
        }
        let shared = all.join_all().await;
        println!("en commun, aux deux appels : {shared:?}");
        assert!(shared.iter().all(|n| n.iter().sum::<usize>() > 0), "{shared:?}");
        assert!(shared.iter().flatten().filter(|n| **n == 0).count() <= 2, "{shared:?}");
    }

    #[tokio::test]
    async fn l_hote_entend_l_invite() {
        // Avec `RUST_LOG=vifdesk_engine=debug`, un échec montre le journal des recherches.
        let _ = env_logger::builder().is_test(true).try_init();
        let id = DeskId::random();
        let (where_, seen) = watch::channel(vec![at("82.65.1.2:41000")]);
        let (calls, listed) = (Arc::new(Mutex::new(Vec::new())), Arc::new(Mutex::new(Vec::new())));
        let (c, l) = (calls.clone(), listed.clone());
        let host = tokio::spawn(serve(id, None, seen, move |g| c.lock().unwrap().extend_from_slice(g), move |s| l.lock().unwrap().push(s)));
        let key = Key::new(id).await.unwrap();
        let until = |what: &'static str, f: Box<dyn Fn() -> bool>| async move {
            let start = Instant::now();
            while !f() {
                assert!(start.elapsed() < Duration::from_secs(30), "{what}");
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        };
        let l = listed.clone();
        until("inscrit", Box::new(move || !l.lock().unwrap().is_empty())).await;
        assert_eq!(*listed.lock().unwrap(), [Listing::Listed]);
        for (n, g) in ["90.1.2.3:35001", "90.1.2.4:35002"].into_iter().enumerate() {
            // Comme dans `enter`, l'invité recommence par un autre chemin : l'hôte guette parfois d'autres machines.
            let ring = async {
                loop {
                    let _ = Net::open(None).await.unwrap().publish(&key, Topic::Guest, &[at(g)]).await;
                    tokio::time::sleep(Duration::from_secs(8)).await;
                }
            };
            let c = calls.clone();
            tokio::select! {
                () = ring => {}
                () = until(g, Box::new(move || c.lock().unwrap().contains(&at(g)))) => {}
            }
            assert!(calls.lock().unwrap().iter().all(|c| *c == at(g) || n == 1), "{g}");
        }
        // L'adresse de l'hôte change : la fiche suit.
        where_.send(vec![at("82.65.1.3:41000")]).unwrap();
        let l = listed.clone();
        until("réinscrit", Box::new(move || l.lock().unwrap().iter().filter(|l| **l == Listing::Listed).count() == 2)).await;
        // Un invité finit par la trouver, même si l'ancienne lui est donnée d'abord.
        let (found, mut hosts) = watch::channel(Vec::new());
        let new = hosts.wait_for(|h| *h == [at("82.65.1.3:41000")]);
        tokio::select! {
            r = look(&key, id, None, &found) => panic!("{r:?}"),
            r = tokio::time::timeout(Duration::from_secs(40), new) => {
                assert!(r.is_ok(), "nouvelle adresse : lu {:?}, annonces {:?}", found.borrow(), listed.lock().unwrap());
            }
        }
        host.abort();
    }

    #[tokio::test]
    async fn fiches_falsifiees_refusees() {
        let (key, other) = (Key::new(DeskId::random()).await.unwrap(), Key::new(DeskId::random()).await.unwrap());
        let good = key.write(Topic::Host, 5, &[at("82.65.1.2:41000")]).unwrap();
        assert_eq!(key.read(Topic::Host, &good).unwrap(), [at("82.65.1.2:41000")]);
        assert!(key.read(Topic::Guest, &good).is_none());
        assert!(key.read(Topic::Host, &Item { seq: 6, ..good.clone() }).is_none());
        assert!(other.read(Topic::Host, &good).is_none());
        for i in 0..good.v.len() {
            let mut bad = good.clone();
            bad.v[i] ^= 1;
            assert!(key.read(Topic::Host, &bad).is_none());
        }
        // Un port nul est celui d'un poste dont le port change ; aucune machine de l'annuaire n'en a.
        let shifting = key.write(Topic::Guest, 5, &[at("82.65.1.2:0")]).unwrap();
        assert_eq!(key.read(Topic::Guest, &shifting).unwrap(), [at("82.65.1.2:0")]);
        assert!(!usable(&"82.65.1.2:0".parse().unwrap()));
        // L'adresse IPv6 suit, sans changer la longueur de la fiche. Les versions d'avant la 0.20 ne lisent que ce qui la précède.
        let both = [at("82.65.1.2:41000"), at("[2a01:e0a::7]:41000")];
        let six = key.write(Topic::Host, 5, &both).unwrap();
        assert_eq!((key.read(Topic::Host, &six).unwrap(), six.v.len()), (both.to_vec(), good.v.len()));
        for inside in ["[fe80::1]:80", "[fd00::1]:80", "[::1]:80", "[2a01:e0a::7]:0"] {
            assert!(key.read(Topic::Host, &key.write(Topic::Host, 5, &[at(inside)]).unwrap()).unwrap().is_empty(), "{inside}");
        }
        // Une adresse interne ferait envoyer des paquets sur le réseau local.
        let inside = key.write(Topic::Guest, 5, &[at("192.168.1.1:80"), at("10.0.0.1:53")]).unwrap();
        assert!(key.read(Topic::Guest, &inside).unwrap().is_empty());
    }

    /// Exemple de la norme (BEP 44) : même texte signé, même emplacement.
    #[test]
    fn conforme_a_la_norme() {
        let mut b = b"4:salt".to_vec();
        text(&mut b, b"foobar");
        b.extend_from_slice(b"3:seqi1e1:v");
        text(&mut b, b"Hello World!");
        assert_eq!(b, b"4:salt6:foobar3:seqi1e1:v12:Hello World!");
        assert_eq!(signed(Topic::Host, 1, b"Hello World!"), b"4:salt4:hote3:seqi1e1:v12:Hello World!");
        let k = hex::decode("77ff84905a91936367c01360803104f92432fcd904a43511876df5cdf3e7e548").unwrap();
        let sig = hex::decode("6834284b6b24c3204eb2fea824d82f88883a3d95e8b4a21b8c0ded553d17d17ddf9a8a7104b1258f30bed3787e6cb896fca78c58f8e03b5f18f14951a87d9a08").unwrap();
        UnparsedPublicKey::new(&ED25519, &k).verify(&b, &sig).unwrap();
        let d = digest::digest(&digest::SHA1_FOR_LEGACY_USE_ONLY, &[&k[..], b"foobar"].concat());
        assert_eq!(hex::encode(d), "411eba73b6f087ca51a3795d9c8c938d365e32c1");
    }

    #[test]
    fn paquets_hostiles() {
        let good = b"d1:rd2:id20:abcdefghij01234567895:nodes26:abcdefghij0123456789\x52\x41\x01\x02\x1a\xe15:token4:abcde1:t2:xy1:y1:re";
        let r = Reply::parse(good).unwrap();
        assert!(r.ok && r.ticket == u16::from_be_bytes(*b"xy") && r.token.as_deref() == Some(b"abcd"));
        assert_eq!(r.nodes, [(*b"abcdefghij0123456789", "82.65.1.2:6881".parse().unwrap())]);
        for n in 0..good.len() {
            assert!(Reply::parse(&good[..n]).is_none(), "{n}");
        }
        for b in [&b"d1:t2:xy1:y1:ee"[..], b"d1:eli204e6:refusee1:t2:xy1:y1:ee"] {
            assert!(!Reply::parse(b).unwrap().ok);
        }
        let deep = [b"d1:t2:xy1:r".as_slice(), &[b'l'; 2000]].concat();
        for b in [&deep[..], b"d99999:", b"i999999999999999999999e", b"d1:t2:xy1:rd2:id3:abcee", b"-1:", b"d1:t0:e", b"ie", b"4294967295:a"] {
            assert!(Reply::parse(b).is_none());
        }
        for _ in 0..20_000 {
            let mut b = good.to_vec();
            for _ in 0..rand::random_range(1..6) {
                let i = rand::random_range(0..b.len());
                b[i] = rand::random();
            }
            let _ = Reply::parse(&b);
        }
    }
}
