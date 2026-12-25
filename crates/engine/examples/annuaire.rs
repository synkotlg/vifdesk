//! Faux réseau d'annuaire, pour les essais : `annuaire ADRESSE NOMBRE`. La première machine écoute sur le port 6881.
//! Lecture volontairement indépendante de celle de `directory.rs`.

use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::sync::{Arc, Mutex};

type Id = [u8; 20];

/// Texte qui suit le premier `name` du paquet.
fn field<'a>(b: &'a [u8], name: &str) -> Option<&'a [u8]> {
    let at = b.windows(name.len()).position(|w| w == name.as_bytes())? + name.len();
    let colon = at + b[at..].iter().position(|c| *c == b':')?;
    let n: usize = std::str::from_utf8(&b[at..colon]).ok()?.parse().ok()?;
    b.get(colon + 1..colon + 1 + n)
}

fn put(out: &mut Vec<u8>, name: &str, v: &[u8]) {
    out.extend(format!("{}:{name}{}:", name.len(), v.len()).bytes());
    out.extend(v);
}

struct Kept {
    k: Vec<u8>,
    sig: Vec<u8>,
    v: Vec<u8>,
    seq: i64,
}

/// Lance `count` machines ; chacune n'en connaît que quelques-unes. Rend leurs adresses et le nombre de questions reçues.
pub fn launch(ip: Ipv4Addr, first: u16, count: usize) -> std::io::Result<(Vec<SocketAddrV4>, Arc<Mutex<usize>>)> {
    let mut socks = Vec::new();
    for i in 0..count {
        socks.push(UdpSocket::bind((ip, if first == 0 { 0 } else { first + i as u16 }))?);
    }
    let all: Vec<(Id, SocketAddrV4)> =
        socks.iter().map(|s| Ok((rand::random(), SocketAddrV4::new(ip, s.local_addr()?.port())))).collect::<std::io::Result<_>>()?;
    let asked = Arc::new(Mutex::new(0));
    for (i, s) in socks.into_iter().enumerate() {
        let me = all[i].0;
        // Ses voisines, plus quelques machines au hasard.
        let mut near = all.clone();
        near.sort_by_key(|(id, _)| -> Id { std::array::from_fn(|n| id[n] ^ me[n]) });
        let mut known: Vec<_> = near.into_iter().take(12).collect();
        known.extend((0..12).map(|_| all[rand::random_range(0..count)]));
        let asked = asked.clone();
        std::thread::spawn(move || {
            let mut store: HashMap<Id, Kept> = HashMap::new();
            let mut b = [0u8; 2048];
            loop {
                let Ok((n, from)) = s.recv_from(&mut b) else { continue };
                let b = &b[..n];
                *asked.lock().unwrap() += 1;
                let Some(ticket) = field(b, "1:t") else { continue };
                let token = format!("t{from}");
                let mut r = b"d1:rd".to_vec();
                let mut error = None;
                if let Some(target) = field(b, "6:target").and_then(|t| Id::try_from(t).ok()) {
                    let kept = store.get(&target);
                    put(&mut r, "id", &me);
                    if let Some(k) = kept {
                        put(&mut r, "k", &k.k);
                    }
                    let mut near = known.clone();
                    near.sort_by_key(|(id, _)| -> Id { std::array::from_fn(|n| id[n] ^ target[n]) });
                    near.dedup();
                    let nodes: Vec<u8> = near
                        .iter()
                        .take(8)
                        .flat_map(|(id, at)| [&id[..], &at.ip().octets(), &at.port().to_be_bytes()].concat())
                        .collect();
                    put(&mut r, "nodes", &nodes);
                    if let Some(k) = kept {
                        r.extend(format!("3:seqi{}e", k.seq).bytes());
                        put(&mut r, "sig", &k.sig);
                    }
                    put(&mut r, "token", token.as_bytes());
                    if let Some(k) = kept {
                        put(&mut r, "v", &k.v);
                    }
                } else if let (Some(k), Some(salt), Some(sig), Some(v)) = (field(b, "1:k"), field(b, "4:salt"), field(b, "3:sig"), field(b, "1:v")) {
                    let at = b.windows(6).position(|w| w == b"3:seqi").unwrap() + 6;
                    let end = at + b[at..].iter().position(|c| *c == b'e').unwrap();
                    let seq: i64 = std::str::from_utf8(&b[at..end]).unwrap().parse().unwrap();
                    let d = ring::digest::digest(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY, &[k, salt].concat());
                    let target: Id = d.as_ref().try_into().unwrap();
                    if field(b, "5:token") != Some(token.as_bytes()) {
                        error = Some("203:");
                    } else if store.get(&target).is_some_and(|o| o.seq > seq) {
                        error = Some("302:");
                    } else {
                        store.insert(target, Kept { k: k.into(), sig: sig.into(), v: v.into(), seq });
                    }
                    put(&mut r, "id", &me);
                } else {
                    error = Some("204:");
                }
                let mut r = match error {
                    Some(e) => format!("d1:eli{}e5:refuse", &e[..3]).into_bytes(),
                    None => r,
                };
                r.push(b'e');
                put(&mut r, "t", ticket);
                r.extend(if error.is_some() { b"1:y1:ee" } else { b"1:y1:re" });
                let _ = s.send_to(&r, from);
            }
        });
    }
    Ok((all.into_iter().map(|a| a.1).collect(), asked))
}

#[allow(dead_code)]
fn main() -> anyhow::Result<()> {
    let a: Vec<String> = std::env::args().collect();
    let (ip, count) = (a.get(1).map_or("127.0.0.1", |s| s).parse()?, a.get(2).map_or("60", |s| s).parse()?);
    let (all, asked) = launch(ip, 6881, count)?;
    println!("{} machines, à partir de {}", all.len(), all[0]);
    loop {
        let before = *asked.lock().unwrap();
        std::thread::sleep(std::time::Duration::from_secs(10));
        println!("{} questions en 10 s", *asked.lock().unwrap() - before);
    }
}
