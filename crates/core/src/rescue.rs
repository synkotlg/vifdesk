//! Morceaux de secours : une image, une touche ou un geste arrive à temps même si des paquets se perdent.
//!
//! Tout passe par des flux fiables, où un paquet perdu bloque tout ce qui le suit le temps d'un renvoi : à
//! l'écran, un arrêt de 50 à 100 ms. L'émetteur joint donc à chaque image quelques morceaux calculés (code de
//! Reed-Solomon, matrice de Cauchy) : `m` morceaux de secours remplacent n'importe quels `m` morceaux manquants.
//! Le flux reste la référence : s'il manque trop de morceaux, le renvoi habituel termine le travail.

use anyhow::{ensure, Context, Result};
use quinn::{Connection, RecvStream, SendStream};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

/// Morceaux par bloc. Une grande image compte plusieurs blocs.
const MAX_PARTS: usize = 64;
const MAX_SPARES: usize = 16;
/// Au-delà, l'image prend de toute façon plusieurs dixièmes de seconde : le secours n'y changerait rien.
const MAX_LEN: usize = 256 << 10;
const HEADER: usize = 14;
/// Bornes du destinataire : données en avance sur le premier trou, et blocs en attente.
const MAX_AHEAD: usize = 24 << 20;
const MAX_BLOCKS: usize = 64;
/// Dernier octet de chaque datagramme : ce qu'il porte.
const SPARE: u8 = 0;
const ASIDE: u8 = 1;

/// Logarithmes et puissances du corps à 256 éléments (polynôme 0x11D).
const TABLES: ([u8; 256], [u8; 512]) = {
    let (mut log, mut exp) = ([0u8; 256], [0u8; 512]);
    let (mut x, mut i) = (1usize, 0);
    while i < 255 {
        exp[i] = x as u8;
        exp[i + 255] = x as u8;
        log[x] = i as u8;
        x <<= 1;
        if x > 255 {
            x ^= 0x11D;
        }
        i += 1;
    }
    (log, exp)
};

fn mul(a: u8, b: u8) -> u8 {
    if a == 0 || b == 0 {
        return 0;
    }
    TABLES.1[TABLES.0[a as usize] as usize + TABLES.0[b as usize] as usize]
}

fn inv(a: u8) -> u8 {
    TABLES.1[255 - TABLES.0[a as usize] as usize]
}

/// Poids du morceau `part` dans le secours `spare`. Toute sous-matrice carrée de Cauchy est inversible.
fn weight(spare: usize, part: usize) -> u8 {
    inv((255 - spare) as u8 ^ part as u8)
}

/// `out += k * src`
fn add(out: &mut [u8], src: &[u8], k: u8) {
    let mut row = [0u8; 256];
    for (i, r) in row.iter_mut().enumerate() {
        *r = mul(k, i as u8);
    }
    for (o, s) in out.iter_mut().zip(src) {
        *o ^= row[*s as usize];
    }
}

/// Nombre de morceaux de secours pour `parts` morceaux, selon la part de paquets perdus.
///
/// Un paquet du flux chevauche presque toujours deux morceaux : il en faut deux pour en remplacer un.
fn spares(parts: usize, loss: f64) -> usize {
    let n = match parts {
        0 => 0,
        1 => 1,
        // Sans perte connue, seules les petites images sont doublées : c'est presque gratuit, et ce sont elles qui
        // répondent à une touche ou à un clic.
        2..=4 if loss < 1e-4 => 2,
        _ if loss < 1e-4 => 0,
        n => 2 + (n as f64 * loss * 4.0).ceil() as usize,
    };
    n.min(parts).min(MAX_SPARES)
}

/// Datagrammes de secours de `data`, placé à l'octet `start` du flux. `room` : taille maximale d'un datagramme.
fn protect(data: &[u8], start: u64, room: usize, loss: f64) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    if data.is_empty() || data.len() > MAX_LEN || room < HEADER + 256 {
        return out;
    }
    let total = data.len().div_ceil(room - HEADER);
    let blocks = total.div_ceil(MAX_PARTS);
    for (b, block) in data.chunks(data.len().div_ceil(blocks)).enumerate() {
        let at = start + (b * data.len().div_ceil(blocks)) as u64;
        let parts = block.len().div_ceil(room - HEADER);
        let size = block.len().div_ceil(parts);
        for spare in 0..spares(parts, loss) {
            let mut d = Vec::with_capacity(HEADER + size);
            d.extend_from_slice(&at.to_le_bytes());
            d.extend_from_slice(&(block.len() as u32).to_le_bytes());
            d.extend_from_slice(&[parts as u8, spare as u8]);
            d.resize(HEADER + size, 0);
            for (i, p) in block.chunks(size).enumerate() {
                add(&mut d[HEADER..], p, weight(spare, i));
            }
            out.push(d);
        }
    }
    out
}

/// Part de paquets perdus sur une liaison, retenue assez longtemps pour rester protégé entre deux pertes.
#[derive(Default)]
pub struct Loss {
    seen: Option<(Instant, u64, u64)>,
    rate: f64,
}

impl Loss {
    pub fn of(&mut self, conn: &Connection) -> f64 {
        let path = conn.stats().path;
        self.update(Instant::now(), path.sent_packets, path.lost_packets)
    }

    /// `sent` et `lost` : paquets depuis le début de la connexion.
    fn update(&mut self, now: Instant, sent: u64, lost: u64) -> f64 {
        const SPAN: Duration = Duration::from_millis(500);
        /// Une perte isolée reste en mémoire environ une minute.
        const FADE: f64 = 15.0;
        let (at, s, l) = *self.seen.get_or_insert((now, sent, lost));
        let dt = now - at;
        if dt >= SPAN && sent >= s + 50 {
            let rate = (lost.saturating_sub(l) as f64 / (sent - s) as f64).min(0.3);
            self.rate = rate.max(self.rate * (-dt.as_secs_f64() / FADE).exp());
            self.seen = Some((now, sent, lost));
        }
        self.rate
    }
}

/// Côté émetteur d'un flux protégé. Un seul par connexion et par sens, car les datagrammes ne disent pas leur flux.
pub struct Tx {
    conn: Connection,
    stream: SendStream,
    at: u64,
    loss: Loss,
}

impl Tx {
    pub fn new(conn: Connection, stream: SendStream) -> Self {
        Self { conn, stream, at: 0, loss: Loss::default() }
    }

    /// Envoie des messages déjà précédés de leur longueur.
    pub async fn send(&mut self, data: &[u8]) -> Result<()> {
        /// Un petit message et son secours partiraient sinon dans le même paquet, et se perdraient ensemble.
        const LATER: Duration = Duration::from_millis(4);
        self.stream.write_all(data).await?;
        let loss = self.loss.of(&self.conn);
        let room = self.conn.max_datagram_size().unwrap_or(1) - 1;
        let spares = protect(data, self.at, room, loss);
        self.at += data.len() as u64;
        // Un secours refusé ne coûte rien : le flux reste fiable sans lui.
        let conn = self.conn.clone();
        let go = move || spares.into_iter().for_each(|d| datagram(&conn, d, SPARE));
        if data.len() < room {
            tokio::spawn(async move {
                tokio::time::sleep(LATER).await;
                go();
            });
        } else {
            go();
        }
        Ok(())
    }
}

fn datagram(conn: &Connection, mut data: Vec<u8>, kind: u8) {
    data.push(kind);
    let _ = conn.send_datagram(data.into());
}

type Aside = Box<dyn FnMut(&[u8]) + Send>;

/// Envoie ce qui ne vaut que tout de suite, le son : jamais renvoyé, perdu si la liaison est pleine.
pub fn aside(conn: &Connection, data: Vec<u8>) {
    datagram(conn, data, ASIDE);
}

/// Côté destinataire d'un flux protégé.
pub struct Rx {
    conn: Connection,
    /// Absent tant que l'autre poste n'y a rien envoyé.
    stream: Option<RecvStream>,
    join: Joiner,
    aside: Aside,
}

impl Rx {
    pub fn new(conn: Connection, max_message: usize) -> Self {
        Self { conn, stream: None, join: Joiner::new(max_message), aside: Box::new(|_| {}) }
    }

    /// `f` reçoit ce qu'envoie [`aside`], pendant l'attente du message suivant.
    pub fn on_aside(mut self, f: impl FnMut(&[u8]) + Send + 'static) -> Self {
        self.aside = Box::new(f);
        self
    }

    /// Message suivant. Le flux est lu dans le désordre : un paquet perdu ne retient pas ce qui permet de le remplacer.
    pub async fn recv(&mut self) -> Result<Vec<u8>> {
        loop {
            if let Some(m) = self.join.message()? {
                return Ok(m);
            }
            tokio::select! {
                s = self.conn.accept_uni(), if self.stream.is_none() => self.stream = Some(s?),
                c = async { self.stream.as_mut().expect("flux ouvert").read_chunk(64 << 10, false).await }, if self.stream.is_some() => {
                    let c = c?.context("connexion fermée")?;
                    self.join.data(c.offset, &c.bytes)?;
                }
                d = self.conn.read_datagram() => match d?.split_last() {
                    Some((&SPARE, d)) => self.join.spare(d)?,
                    Some((&ASIDE, d)) => (self.aside)(d),
                    _ => {}
                },
            }
        }
    }
}

struct Block {
    start: u64,
    len: usize,
    parts: usize,
    spares: Vec<(u8, Vec<u8>)>,
}

impl Block {
    fn size(&self) -> usize {
        self.len.div_ceil(self.parts)
    }
    fn part(&self, i: usize) -> (u64, u64) {
        let at = |i: usize| self.start + (i * self.size()).min(self.len) as u64;
        (at(i), at(i + 1))
    }
}

/// Remet en ordre un flux lu dans le désordre et bouche ses trous avec les morceaux de secours. Les messages y sont
/// précédés de leur longueur, sur quatre octets.
struct Joiner {
    /// Position dans le flux du premier octet de `buf`.
    base: u64,
    buf: Vec<u8>,
    /// Intervalles reçus, disjoints : début et fin.
    have: BTreeMap<u64, u64>,
    blocks: Vec<Block>,
    max: usize,
}

impl Joiner {
    fn new(max_message: usize) -> Self {
        Self { base: 0, buf: Vec::new(), have: BTreeMap::new(), blocks: Vec::new(), max: max_message }
    }

    fn covers(&self, (from, to): (u64, u64)) -> bool {
        self.have.range(..=from).next_back().is_some_and(|(_, end)| *end >= to)
    }

    fn put(&mut self, at: u64, data: &[u8]) -> Result<()> {
        let skip = self.base.saturating_sub(at).min(data.len() as u64);
        let (at, data) = (at + skip, &data[skip as usize..]);
        if data.is_empty() {
            return Ok(());
        }
        let from = usize::try_from(at - self.base)?;
        let end = from.saturating_add(data.len());
        ensure!(end <= self.max + MAX_AHEAD, "flux d'images démesuré");
        if end > self.buf.len() {
            self.buf.resize(end, 0);
        }
        self.buf[from..end].copy_from_slice(data);
        // Fusion avec les intervalles voisins.
        let (mut a, mut b) = (at, at + data.len() as u64);
        while let Some((s, e)) = self.have.range(..=b).next_back().map(|(s, e)| (*s, *e)).filter(|(_, e)| *e >= a) {
            self.have.remove(&s);
            (a, b) = (a.min(s), b.max(e));
        }
        self.have.insert(a, b);
        Ok(())
    }

    /// Données du flux, dans n'importe quel ordre.
    fn data(&mut self, at: u64, data: &[u8]) -> Result<()> {
        self.put(at, data)?;
        self.rebuild()
    }

    /// Datagramme de secours. Un datagramme absurde est ignoré : il ne sert qu'à gagner du temps.
    fn spare(&mut self, d: &[u8]) -> Result<()> {
        let Some((head, data)) = d.split_at_checked(HEADER) else { return Ok(()) };
        let start = u64::from_le_bytes(head[..8].try_into()?);
        let len = u32::from_le_bytes(head[8..12].try_into()?) as usize;
        let (parts, spare) = (head[12] as usize, head[13]);
        let valid = (1..=MAX_PARTS).contains(&parts)
            && (spare as usize) < MAX_SPARES
            && (parts..=MAX_LEN).contains(&len)
            && data.len() == len.div_ceil(parts)
            && start >= self.base
            && start - self.base <= MAX_AHEAD as u64;
        if !valid || self.covers((start, start + len as u64)) {
            return Ok(());
        }
        let known = self.blocks.iter().position(|b| b.start == start);
        let i = known.unwrap_or_else(|| {
            if self.blocks.len() >= MAX_BLOCKS {
                self.blocks.remove(0);
            }
            self.blocks.push(Block { start, len, parts, spares: Vec::new() });
            self.blocks.len() - 1
        });
        let b = &mut self.blocks[i];
        if (b.len, b.parts) != (len, parts) || b.spares.iter().any(|(s, _)| *s == spare) {
            return Ok(());
        }
        b.spares.push((spare, data.to_vec()));
        self.rebuild()
    }

    fn rebuild(&mut self) -> Result<()> {
        let base = self.base;
        self.blocks.retain(|b| b.start >= base);
        let mut i = 0;
        while i < self.blocks.len() {
            let b = &self.blocks[i];
            let lost: Vec<usize> = (0..b.parts).filter(|p| b.part(*p).0 < b.part(*p).1 && !self.covers(b.part(*p))).collect();
            if lost.len() > b.spares.len() {
                i += 1;
                continue;
            }
            let b = self.blocks.swap_remove(i);
            for (p, data) in lost.iter().zip(self.solve(&b, &lost)) {
                let (from, to) = b.part(*p);
                self.put(from, &data[..(to - from) as usize])?;
            }
        }
        Ok(())
    }

    /// Morceaux manquants d'un bloc qui a au moins autant de secours que de trous.
    fn solve(&self, b: &Block, lost: &[usize]) -> Vec<Vec<u8>> {
        let n = lost.len();
        let mut rows: Vec<(Vec<u8>, Vec<u8>)> = b.spares[..n]
            .iter()
            .map(|(s, data)| {
                let mut left = data.clone();
                for p in (0..b.parts).filter(|p| !lost.contains(p)) {
                    let (from, to) = b.part(p);
                    if from < to {
                        add(&mut left, &self.buf[(from - self.base) as usize..(to - self.base) as usize], weight(*s as usize, p));
                    }
                }
                (lost.iter().map(|p| weight(*s as usize, *p)).collect(), left)
            })
            .collect();
        // Élimination de Gauss ; une matrice de Cauchy a toujours un pivot non nul.
        for c in 0..n {
            let Some(p) = (c..n).find(|r| rows[*r].0[c] != 0) else { continue };
            rows.swap(c, p);
            let (mut head, mut data) = std::mem::take(&mut rows[c]);
            let k = inv(head[c]);
            head.iter_mut().for_each(|v| *v = mul(*v, k));
            data = {
                let mut out = vec![0; data.len()];
                add(&mut out, &data, k);
                out
            };
            for (h, d) in rows.iter_mut().filter(|r| !r.0.is_empty()) {
                let k = h[c];
                add(h, &head, k);
                add(d, &data, k);
            }
            rows[c] = (head, data);
        }
        rows.into_iter().map(|r| r.1).collect()
    }

    /// Message complet suivant, s'il est arrivé.
    fn message(&mut self) -> Result<Option<Vec<u8>>> {
        let ready = self.have.get(&self.base).map_or(0, |end| (*end - self.base) as usize);
        let Some(len) = self.buf[..ready].first_chunk::<4>() else { return Ok(None) };
        let len = u32::from_le_bytes(*len) as usize;
        ensure!(len <= self.max, "message de {len} octets refusé");
        if ready < 4 + len {
            return Ok(None);
        }
        let msg = self.buf[4..4 + len].to_vec();
        self.buf.drain(..4 + len);
        let end = self.have.remove(&self.base).unwrap_or(self.base);
        self.base += 4 + len as u64;
        if end > self.base {
            self.have.insert(self.base, end);
        }
        Ok(Some(msg))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn random(seed: u64) -> impl FnMut() -> usize {
        let mut r = seed;
        move || {
            r = r.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (r >> 33) as usize
        }
    }

    fn message(len: usize, r: &mut impl FnMut() -> usize) -> Vec<u8> {
        let mut m = (len as u32).to_le_bytes().to_vec();
        m.extend((0..len).map(|_| r() as u8));
        m
    }

    #[test]
    fn pertes_comblees() {
        let mut r = random(3);
        let (mut j, mut at) = (Joiner::new(1 << 20), 0u64);
        for len in [0, 1, 40, 1386, 1387, 5000, 20_000, 60_000, 200_000] {
            let m = message(len, &mut r);
            let parts = m.len().div_ceil(1400 - HEADER);
            let spares = protect(&m, at, 1400, 0.02);
            assert!(!spares.is_empty(), "{len}");
            // Autant de morceaux perdus qu'il y a de secours, n'importe où, dans un seul bloc.
            let size = m.len().div_ceil(parts.div_ceil(MAX_PARTS)).min(m.len());
            let block = &m[..size];
            let per = block.len().div_ceil(block.len().div_ceil(1400 - HEADER));
            let first = spares.iter().filter(|d| d[..8] == at.to_le_bytes()).count();
            let count = block.len().div_ceil(per);
            let mut lost: Vec<usize> = Vec::new();
            while lost.len() < first.min(count) {
                let p = r() % count;
                if !lost.contains(&p) {
                    lost.push(p);
                }
            }
            for (i, p) in block.chunks(per).enumerate().filter(|(i, _)| !lost.contains(i)).collect::<Vec<_>>().into_iter().rev() {
                j.data(at + (i * per) as u64, p).unwrap();
            }
            j.data(at + size as u64, &m[size..]).unwrap();
            for d in &spares {
                j.spare(d).unwrap();
            }
            assert_eq!(j.message().unwrap().as_deref(), Some(&m[4..]), "{len} octets");
            assert_eq!(j.message().unwrap(), None);
            at += m.len() as u64;
            // Le renvoi habituel arrive après coup : il ne doit rien déranger.
            j.data(at - m.len() as u64, &m).unwrap();
        }
        assert!(j.blocks.is_empty() && j.buf.is_empty() && j.have.is_empty());
    }

    #[test]
    fn ordre_quelconque() {
        let mut r = random(11);
        let sent: Vec<Vec<u8>> = (0..60).map(|i| message(i * 313 % 9000, &mut r)).collect();
        let flat = sent.concat();
        let mut packets: Vec<(bool, u64, Vec<u8>)> = Vec::new();
        let mut at = 0;
        for m in &sent {
            packets.extend(protect(m, at as u64, 1200, 0.01).into_iter().map(|d| (true, 0, d)));
            at += m.len();
        }
        at = 0;
        while at < flat.len() {
            let n = (1 + r() % 1300).min(flat.len() - at);
            packets.push((false, at as u64, flat[at..at + n].to_vec()));
            at += n;
        }
        for i in (1..packets.len()).rev() {
            packets.swap(i, r() % (i + 1));
        }
        let mut j = Joiner::new(1 << 20);
        let mut got = Vec::new();
        for (spare, at, p) in &packets {
            if *spare { j.spare(p) } else { j.data(*at, p) }.unwrap();
            while let Some(m) = j.message().unwrap() {
                got.push(m);
            }
        }
        assert!(got.iter().eq(sent.iter().map(|m| &m[4..])), "{} messages sur {}", got.len(), sent.len());
    }

    #[test]
    fn secours_hostiles() {
        let mut r = random(5);
        let mut j = Joiner::new(1000);
        for _ in 0..20_000 {
            let mut d: Vec<u8> = (0..r() % 60).map(|_| r() as u8).collect();
            if d.len() > HEADER {
                // En-têtes proches du vrai, pour aller plus loin que le premier contrôle.
                d[1..8].fill(0);
                d[9..12].fill(0);
                d[12] %= 5;
                d[13] %= 3;
            }
            j.spare(&d).unwrap();
        }
        assert!(j.blocks.len() <= MAX_BLOCKS && j.buf.len() <= 4096);
        // Un trou jamais bouché ne doit pas laisser la mémoire grandir sans fin.
        let mut j = Joiner::new(1000);
        assert!((1..100u64).any(|i| j.data(i << 20, &[1; 1 << 20]).is_err()));
        let mut j = Joiner::new(1000);
        j.data(0, &5000u32.to_le_bytes()).unwrap();
        assert!(j.message().is_err());
    }

    #[test]
    fn pertes_retenues() {
        let (mut l, t) = (Loss::default(), Instant::now());
        let at = |s: u64| t + Duration::from_secs(s);
        assert_eq!(l.update(at(0), 100, 0), 0.0);
        assert_eq!(l.update(at(1), 1100, 0), 0.0);
        assert!((l.update(at(2), 2100, 20) - 0.02).abs() < 1e-9);
        assert!(l.update(at(12), 12_100, 20) > 0.009);
        assert!(l.update(at(120), 90_000, 20) < 1e-4);
    }

    #[test]
    fn secours_mesures() {
        assert_eq!((spares(1, 0.0), spares(3, 0.0), spares(15, 0.0)), (1, 2, 0));
        assert_eq!((spares(15, 0.003), spares(15, 0.02), spares(64, 0.5)), (3, 4, MAX_SPARES));
    }
}
