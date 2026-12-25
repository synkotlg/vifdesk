//! Adresse de ce poste vue d'Internet, demandée à un serveur STUN public (RFC 8489). Ne sert que si
//! l'hébergement est demandé et que la box ne donne pas cette adresse elle-même.

use anyhow::{Context, Result};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, ToSocketAddrs, UdpSocket};
use std::time::{Duration, Instant};
use vifdesk_core::quic::{Bound, STUN_COOKIE as COOKIE};

const SERVERS: [&str; 2] = ["stun.cloudflare.com:3478", "stun.l.google.com:19302"];
const WAIT: Duration = Duration::from_millis(700);

pub fn public_ip(local: Ipv4Addr) -> Option<Ipv4Addr> {
    SERVERS.iter().find_map(|s| ask(s, local).inspect_err(|e| log::info!("adresse Internet selon {s} : {e:#}")).ok())
}

fn ask(server: impl ToSocketAddrs, local: Ipv4Addr) -> Result<Ipv4Addr> {
    let to = server.to_socket_addrs()?.find(SocketAddr::is_ipv4).context("pas d'adresse IPv4")?;
    let s = UdpSocket::bind((local, 0))?;
    s.connect(to)?;
    let id: [u8; 12] = rand::random();
    let mut b = [0u8; 1500];
    for _ in 0..3 {
        s.send(&question(&id))?;
        let end = Instant::now() + WAIT;
        while let Some(left) = end.checked_duration_since(Instant::now()).filter(|d| !d.is_zero()) {
            s.set_read_timeout(Some(left))?;
            let Ok(n) = s.recv(&mut b) else { break };
            if let Some(at) = parse(&b[..n], &id) {
                return Ok(*at.ip());
            }
        }
    }
    anyhow::bail!("pas de réponse")
}

fn question(id: &[u8; 12]) -> Vec<u8> {
    [&[0, 1, 0, 0][..], &COOKIE, id].concat()
}

/// Adresse et port sous lesquels la box montre cette prise. Deux serveurs sont interrogés : si la box ne montre pas la
/// même adresse à chacun, un correspondant ne peut pas la connaître d'avance.
pub async fn mapped(net: &Bound) -> Result<SocketAddrV4> {
    let mut answers = net.stun.lock().await;
    while answers.try_recv().is_ok() {}
    let id: [u8; 12] = rand::random();
    let mut to = Vec::new();
    for s in SERVERS {
        if let Ok(mut a) = tokio::net::lookup_host(s).await {
            to.extend(a.find(SocketAddr::is_ipv4));
        }
    }
    anyhow::ensure!(!to.is_empty(), "Internet ne répond pas : vérifiez la connexion de ce PC.");
    // Le dernier octet de la question dit à quel serveur elle a été posée.
    let ask = |i: usize| [&id[..11], &[i as u8]].concat().try_into().unwrap_or(id);
    let mut seen: Vec<Option<SocketAddrV4>> = vec![None; to.len()];
    for _ in 0..4 {
        for (i, a) in to.iter().enumerate().filter(|(i, _)| seen[*i].is_none()) {
            let _ = net.raw.send_to(&question(&ask(i)), a);
        }
        let end = tokio::time::Instant::now() + Duration::from_millis(350);
        while seen.contains(&None) {
            let Ok(Some(b)) = tokio::time::timeout_at(end, answers.recv()).await else { break };
            for (i, s) in seen.iter_mut().enumerate() {
                *s = s.or_else(|| parse(&b, &ask(i)));
            }
        }
        if !seen.contains(&None) {
            break;
        }
    }
    let mut found = seen.into_iter().flatten();
    let first = found.next().context("Internet ne répond pas : vérifiez la connexion de ce PC.")?;
    anyhow::ensure!(
        found.all(|a| a == first),
        "Cette connexion change d'adresse à chaque correspondant (réseau d'entreprise ou 4G) : d'ici, seul un port ouvert sur la box de l'autre poste permet d'entrer."
    );
    Ok(first)
}

fn parse(b: &[u8], id: &[u8; 12]) -> Option<SocketAddrV4> {
    if b.get(..2)? != [1, 1] || b.get(4..8)? != COOKIE || b.get(8..20)? != id {
        return None;
    }
    let (mut rest, mut plain) = (b.get(20..)?, None);
    while let Some(&[k0, k1, l0, l1]) = rest.first_chunk::<4>() {
        let len = u16::from_be_bytes([l0, l1]) as usize;
        let Some(value) = rest.get(4..4 + len) else { break };
        // Famille 1 : IPv4. Le premier octet ne sert pas.
        if let Ok(&[_, 1, p, q, a, b, c, d]) = <&[u8; 8]>::try_from(value) {
            match [k0, k1] {
                [0, 0x20] => {
                    let ip = Ipv4Addr::from([a ^ COOKIE[0], b ^ COOKIE[1], c ^ COOKIE[2], d ^ COOKIE[3]]);
                    return Some(SocketAddrV4::new(ip, u16::from_be_bytes([p ^ COOKIE[0], q ^ COOKIE[1]])));
                }
                [0, 1] => plain = Some(SocketAddrV4::new(Ipv4Addr::from([a, b, c, d]), u16::from_be_bytes([p, q]))),
                _ => {}
            }
        }
        rest = rest.get(4 + len.next_multiple_of(4)..).unwrap_or(&[]);
    }
    plain
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Exemple de la RFC 5769, réduit à l'attribut utile : 192.0.2.1, port 32853.
    #[test]
    fn reponse_de_la_norme() {
        let id = [0xb7, 0xe7, 0xa7, 0x01, 0xbc, 0x34, 0xd6, 0x86, 0xfa, 0x87, 0xdf, 0xae];
        let head = [&[1, 1, 0, 0x18][..], &COOKIE, &id].concat();
        let software = [&[0x80, 0x22, 0, 11][..], b"test vector "].concat();
        let address = [0, 0x20, 0, 8, 0, 1, 0xa1, 0x47, 0xe1, 0x12, 0xa6, 0x43];
        let b = [&head[..], &software, &address].concat();
        assert_eq!(parse(&b, &id), Some("192.0.2.1:32853".parse().unwrap()));
        assert_eq!(parse(&b, &[0; 12]), None);
        // Un paquet coupé n'importe où ne fait jamais échouer la lecture.
        for n in 0..b.len() {
            assert_eq!(parse(&b[..n], &id), None);
        }
        let old = [&head[..], &[0, 1, 0, 8, 0, 1, 1, 1, 82, 65, 1, 2]].concat();
        assert_eq!(parse(&old, &id), Some("82.65.1.2:257".parse().unwrap()));
    }

    #[test]
    fn serveur_muet() {
        let s = UdpSocket::bind("127.0.0.1:0").unwrap();
        assert!(ask(s.local_addr().unwrap(), Ipv4Addr::LOCALHOST).is_err());
    }
}
