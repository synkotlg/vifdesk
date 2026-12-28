//! Recherche d'un poste par identifiant sur le réseau local, sans serveur.

use anyhow::Result;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;
use tokio::net::UdpSocket;
use vifdesk_core::proto::{Card, DeskId, DISCOVERY_PORT};

const ASK: &[u8; 4] = b"VFD?";
const ANSWER: &[u8; 4] = b"VFD!";
/// Port habituel de ce signal ; aucun programme n'y écoute.
const WAKE_PORT: u16 = 9;

fn message(kind: &[u8; 4], id: DeskId) -> Vec<u8> {
    [&kind[..], id.to_string().as_bytes()].concat()
}

/// Répond aux recherches portant exactement sur cet identifiant ; les autres restent sans réponse,
/// donc balayer le réseau ne révèle pas les postes présents.
pub async fn answer(id: DeskId, port: u16) -> Result<()> {
    let s = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::DGRAM, None)?;
    s.set_reuse_address(true)?;
    s.set_nonblocking(true)?;
    s.bind(&SocketAddr::from((Ipv4Addr::UNSPECIFIED, DISCOVERY_PORT)).into())?;
    let s = UdpSocket::from_std(s.into())?;
    let want = message(ASK, id);
    let mut reply = message(ANSWER, id);
    reply.extend_from_slice(&port.to_le_bytes());
    let mut buf = [0u8; 64];
    loop {
        // Windows signale ici les réponses ICMP d'envois précédents : sans gravité.
        let Ok((n, from)) = s.recv_from(&mut buf).await else {
            tokio::time::sleep(Duration::from_millis(50)).await;
            continue;
        };
        if buf[..n] == want[..] {
            let _ = s.send_to(&reply, from).await;
        }
    }
}

/// Paquet qui rallume un poste : la carte réseau, encore alimentée, guette sa propre adresse répétée seize fois.
fn magic(card: &Card) -> Vec<u8> {
    [&[0xFF; 6][..], &card.repeat(16)].concat()
}

/// Demande aux postes qui portent ces cartes de s'allumer. Le signal ne sort pas du réseau local. Rend le nombre d'envois.
pub async fn wake(cards: &[Card]) -> usize {
    let mut sent = 0;
    for i in if_addrs::get_if_addrs().unwrap_or_default() {
        let if_addrs::IfAddr::V4(v) = i.addr else { continue };
        if v.ip.is_loopback() {
            continue;
        }
        // Une prise par carte : sinon, le système n'emploie que celle qui mène à Internet.
        let Ok(s) = UdpSocket::bind((v.ip, 0)).await else { continue };
        let _ = s.set_broadcast(true);
        for card in cards {
            for to in [Some(Ipv4Addr::BROADCAST), v.broadcast].into_iter().flatten() {
                sent += s.send_to(&magic(card), (to, WAKE_PORT)).await.is_ok() as usize;
            }
        }
    }
    sent
}

/// Cherche l'hôte pendant une seconde au plus.
pub async fn find(id: DeskId) -> Result<Option<SocketAddr>> {
    let s = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await?;
    s.set_broadcast(true)?;
    let mut targets = vec![Ipv4Addr::BROADCAST, Ipv4Addr::LOCALHOST];
    for i in if_addrs::get_if_addrs().unwrap_or_default() {
        if let if_addrs::IfAddr::V4(v) = i.addr {
            targets.extend(v.broadcast);
        }
    }
    targets.sort_unstable();
    targets.dedup();
    let ask = message(ASK, id);
    let want = message(ANSWER, id);
    let mut buf = [0u8; 64];
    for _ in 0..4 {
        for t in &targets {
            let _ = s.send_to(&ask, (*t, DISCOVERY_PORT)).await;
        }
        let wait = async {
            loop {
                if let Ok((n, from)) = s.recv_from(&mut buf).await {
                    if n == want.len() + 2 && buf[..want.len()] == want[..] {
                        return SocketAddr::new(from.ip(), u16::from_le_bytes([buf[n - 2], buf[n - 1]]));
                    }
                }
            }
        };
        if let Ok(a) = tokio::time::timeout(Duration::from_millis(250), wait).await {
            return Ok(Some(a));
        }
    }
    Ok(None)
}

/// Adresses IPv4 locales de ce poste, pour les correspondants situés derrière la même box.
pub fn local_addrs(port: u16) -> Vec<SocketAddr> {
    if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter(|i| !i.is_loopback())
        .filter_map(|i| match i.ip() {
            IpAddr::V4(v) if !v.is_link_local() => Some(SocketAddr::new(v.into(), port)),
            _ => None,
        })
        .take(8)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signal_d_allumage() {
        let m = magic(&[1, 2, 3, 4, 5, 6]);
        assert_eq!(m.len(), 102);
        assert_eq!(m[..12], [255, 255, 255, 255, 255, 255, 1, 2, 3, 4, 5, 6]);
        assert!(m[6..].chunks(6).all(|c| c == [1, 2, 3, 4, 5, 6]));
    }
}
