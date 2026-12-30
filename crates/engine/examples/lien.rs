//! Simulateur de liaison : fait passer l'UDP entre un client et un hôte avec délai, gigue, pertes et débit
//! limité. Fonctionne partout, sans droits particuliers.
//!
//!   lien PORT CIBLE DELAI_MS GIGUE_MS PERTE_POURCENT DEBIT_MBPS TAMPON_MS [DEBIT_CLIENT_MBPS]
//!
//! Le délai est celui d'un sens ; un débit nul n'impose pas de limite. Le débit vaut pour le sens
//! hôte vers client, comme l'envoi d'une box ; celui de l'autre sens est facultatif. Le tampon est la file d'attente de la box, en durée.
//!
//! `LIEN_ARRETS="PERIODE_MS DUREE_MS"` retient tout pendant DUREE toutes les PERIODE, comme un Wi-Fi qui cherche d'autres réseaux.
//! `LIEN_CREUX="PERIODE_MS DUREE_MS DEBIT_MBPS"` fait tomber le débit pendant DUREE, comme quand quelqu'un d'autre s'en sert.

use anyhow::Result;
use std::net::{SocketAddr, UdpSocket};
use std::sync::mpsc::{channel, Receiver};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone)]
struct Path {
    /// Arrêts : période et durée.
    stops: Option<(f64, f64)>,
    /// Creux : période, durée et débit.
    dips: Option<(f64, f64, f64)>,
    delay: f64,
    jitter: f64,
    loss: f64,
    mbps: f64,
    buffer: f64,
}

fn deliver(rx: Receiver<(Instant, Vec<u8>)>, send: impl Fn(&[u8])) {
    for (at, p) in rx {
        let left = at.saturating_duration_since(Instant::now());
        if left > Duration::from_micros(200) {
            std::thread::sleep(left);
        }
        send(&p);
    }
}

fn relay(sock: &UdpSocket, p: &Path, seed: u64, out: std::sync::mpsc::Sender<(Instant, Vec<u8>)>, from: impl Fn(SocketAddr)) {
    let mut r = seed;
    let mut random = move || {
        r = r.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (r >> 40) as f64 / (1u64 << 24) as f64
    };
    let start = Instant::now();
    let (mut free, mut last) = (start, start);
    // Le premier arrêt et le premier creux n'arrivent qu'au bout d'une période.
    let within = |at: Instant, every: f64, long: f64| {
        let t = (at - start).as_secs_f64() * 1000.0;
        (t > every && t % every < long).then(|| Duration::from_secs_f64((long - t % every) / 1000.0))
    };
    let mut buf = [0u8; 65536];
    loop {
        // Windows signale ici le refus d'un envoi précédent.
        let Ok((n, a)) = sock.recv_from(&mut buf) else { continue };
        from(a);
        let now = Instant::now();
        if random() * 100.0 < p.loss {
            continue;
        }
        if p.mbps > 0.0 {
            let start = free.max(now);
            if (start - now).as_secs_f64() * 1000.0 > p.buffer {
                continue;
            }
            let mbps = p.dips.filter(|d| within(start, d.0, d.1).is_some()).map_or(p.mbps, |d| d.2);
            free = start + Duration::from_secs_f64(n as f64 * 8e-6 / mbps);
        }
        let at = free.max(now) + Duration::from_secs_f64((p.delay + random() * p.jitter) / 1000.0);
        let at = p.stops.and_then(|s| within(at, s.0, s.1)).map_or(at, |left| at + left);
        last = last.max(at);
        if out.send((last, buf[..n].to_vec())).is_err() {
            return;
        }
    }
}

fn open(port: u16) -> Result<UdpSocket> {
    let s = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::DGRAM, None)?;
    let _ = s.set_recv_buffer_size(8 << 20);
    let _ = s.set_send_buffer_size(8 << 20);
    s.bind(&SocketAddr::from(([127, 0, 0, 1], port)).into())?;
    Ok(s.into())
}

fn main() -> Result<()> {
    let a: Vec<String> = std::env::args().skip(1).collect();
    anyhow::ensure!(matches!(a.len(), 7 | 8), "usage : voir l'en-tête du fichier");
    let f = |i: usize| a[i].parse::<f64>();
    let target: SocketAddr = a[1].parse()?;
    let env = |name: &str| -> Vec<f64> { std::env::var(name).map_or(Vec::new(), |v| v.split(' ').filter_map(|n| n.parse().ok()).collect()) };
    let stops = env("LIEN_ARRETS")[..].first_chunk().map(|[a, b]| (*a, *b));
    let dips = env("LIEN_CREUX")[..].first_chunk().map(|[a, b, c]| (*a, *b, *c));
    let down = Path { stops, dips, delay: f(2)?, jitter: f(3)?, loss: f(4)?, mbps: f(5)?, buffer: f(6)? };
    let up = Path { mbps: if a.len() == 8 { f(7)? } else { 0.0 }, dips: None, ..down.clone() };
    let (front, back) = (Arc::new(open(a[0].parse()?)?), Arc::new(open(0)?));
    let client = Arc::new(Mutex::new(None::<SocketAddr>));
    let (to_host, host_rx) = channel();
    let (to_client, client_rx) = channel();
    let (b, f, c) = (back.clone(), front.clone(), client.clone());
    std::thread::spawn(move || deliver(host_rx, |p| drop(b.send_to(p, target))));
    std::thread::spawn(move || {
        deliver(client_rx, |p| {
            let to = *c.lock().unwrap();
            if let Some(to) = to {
                let _ = f.send_to(p, to);
            }
        })
    });
    let b = back.clone();
    std::thread::spawn(move || relay(&b, &down, 1, to_client, |_| {}));
    relay(&front, &up, 2, to_host, |a| *client.lock().unwrap() = Some(a));
    Ok(())
}
