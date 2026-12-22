//! Recherche d'un poste par identifiant sur le réseau local, sans serveur.

use anyhow::Result;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;
use tokio::net::UdpSocket;
use vifdesk_core::proto::{DeskId, DISCOVERY_PORT};

const ASK: &[u8; 4] = b"VFD?";
const ANSWER: &[u8; 4] = b"VFD!";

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
