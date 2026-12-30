//! Second chemin par Internet, en IPv6, quand les deux postes ont une telle adresse.
//!
//! Rien n'y est partagé entre abonnés et aucun port ne change en route : ce qui arrête parfois l'IPv4 (voir `door.rs`) n'y existe
//! pas. Les box jettent pourtant ce que personne n'attend. Les deux postes s'écrivent donc en même temps, chacun à l'adresse que
//! l'autre a mise dans sa fiche de l'annuaire. Les deux chemins sont essayés ensemble, et le premier qui aboutit sert.

use crate::door::{dial, heard};
use anyhow::Result;
use std::net::{Ipv6Addr, SocketAddr, SocketAddrV6, UdpSocket};
use std::sync::Arc;
use std::time::{Duration, Instant};
use vifdesk_core::proto;
use vifdesk_core::quic::{self, Bound, Identity};
use vifdesk_core::quinn::Connection;

/// Adresse quelconque d'Internet : elle sert à savoir par où ce poste sortirait, rien ne lui est envoyé.
const ANYWHERE: Ipv6Addr = Ipv6Addr::new(0x2001, 0x4860, 0x4860, 0, 0, 0, 0, 0x8888);

/// Adresse joignable depuis tout Internet : ni locale, ni celle d'un tunnel (Teredo, 6to4), ni réservée à la documentation.
pub fn is_public(ip: Ipv6Addr) -> bool {
    let [a, b, ..] = ip.segments();
    a & 0xE000 == 0x2000 && a != 0x2002 && !(a == 0x2001 && (b == 0 || b == 0xDB8))
}

/// Adresse par laquelle ce poste sort. Sans envoyer aucun paquet.
pub fn address() -> Option<Ipv6Addr> {
    let s = UdpSocket::bind((Ipv6Addr::UNSPECIFIED, 0)).ok()?;
    s.connect((ANYWHERE, 53)).ok()?;
    match s.local_addr().ok()? {
        SocketAddr::V6(a) if is_public(*a.ip()) => Some(*a.ip()),
        _ => None,
    }
}

/// Prise à cette adresse, par ce port ou par un autre s'il est pris.
pub fn open(ip: Ipv6Addr, port: u16, identity: Option<&Identity>) -> Option<(SocketAddrV6, Arc<Bound>)> {
    let bind = |p| quic::bind_at(SocketAddr::from((ip, p)), identity);
    let net = bind(port).or_else(|_| bind(0)).inspect_err(|e| log::info!("IPv6 : {e:#}")).ok()?;
    let port = net.raw.local_addr().ok()?.port();
    Some((SocketAddrV6::new(ip, port, 0, 0), Arc::new(net)))
}

/// Écrit à l'invité pendant `long`, vite d'abord : notre box laisse alors entrer ce qu'il envoie.
pub async fn knock(net: Arc<Bound>, to: SocketAddrV6, long: Duration) {
    let (knock, start) = (proto::punch(&Default::default()), Instant::now());
    while start.elapsed() < long {
        let _ = net.raw.send_to(&knock, to);
        tokio::time::sleep(Duration::from_millis(if start.elapsed().as_secs() < 15 { 250 } else { 1000 })).await;
    }
}

/// Se connecte à l'hôte. Recommence tant que l'appelant attend, et aussitôt que l'hôte a frappé ici.
pub async fn reach(net: Arc<Bound>, to: SocketAddrV6) -> Result<(Arc<Bound>, Connection)> {
    let to = SocketAddr::V6(to);
    let mut knocks = net.knocks.subscribe();
    loop {
        let quick = async {
            heard(&mut knocks, to).await;
            dial(&net, to).await
        };
        let found = tokio::select! {
            c = dial(&net, to) => c?,
            c = quick => c?,
        };
        if let Some(c) = found {
            return Ok((net, c));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adresses_d_internet() {
        for (ip, public) in [
            ("2a01:e0a::1", true),
            ("2001:4860:4860::8888", true),
            ("::1", false),
            ("::", false),
            ("fe80::1", false),
            ("fd00::1", false),
            ("ff02::1", false),
            ("::ffff:192.168.1.1", false),
            ("2001:db8::1", false),
            ("2001::1", false),
            ("2002:c0a8:101::1", false),
        ] {
            assert_eq!(is_public(ip.parse().unwrap()), public, "{ip}");
        }
    }

    /// L'hôte frappe chez l'invité, qui se connecte. Sauté sur une machine sans IPv6.
    #[tokio::test]
    async fn entree_en_ipv6() {
        let Some((host, server)) = open(Ipv6Addr::LOCALHOST, 0, Some(&Identity::generate().unwrap())) else {
            println!("pas d'IPv6 ici");
            return;
        };
        let (guest, net) = open(Ipv6Addr::LOCALHOST, 0, None).unwrap();
        let knocks = tokio::spawn(knock(server.clone(), guest, Duration::from_secs(5)));
        // Deux essais peuvent se croiser : l'hôte les accepte tous, l'invité garde le premier qui aboutit.
        let accept = tokio::spawn(async move {
            let mut all = Vec::new();
            while let Some(c) = server.endpoint.accept().await {
                assert_eq!(c.remote_address(), SocketAddr::V6(guest));
                all.extend(c.await);
            }
        });
        let (_net, conn) = tokio::time::timeout(Duration::from_secs(5), reach(net, host)).await.unwrap().unwrap();
        assert_eq!(conn.remote_address(), SocketAddr::V6(host));
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(conn.close_reason().is_none());
        knocks.abort();
        accept.abort();
        // Port pris : un autre sert.
        assert_ne!(open(Ipv6Addr::LOCALHOST, host.port(), None).unwrap().0.port(), host.port());
    }
}
