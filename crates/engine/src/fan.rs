//! Atteindre un poste dont la connexion change de port à chaque correspondant : 4G, réseaux d'entreprise.
//!
//! Un tel poste ne peut pas dire d'avance par quel port il répondra. Il ouvre donc un éventail de prises vers l'autre, et l'autre
//! frappe à des ports pris dans toute la plage, chez lui, tour à tour par trois des siens. Il lui faut 380 essais en moyenne avec 256
//! prises, deux fois plus si l'un des trois est gâché ; 3 072 suffisent alors dans 98 % des cas. Si les deux postes sont dans ce cas,
//! il faudrait des millions d'essais.

use anyhow::{ensure, Context, Result};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::time::Duration;
use tokio::task::JoinSet;
use vifdesk_core::proto;

const WIDTH: usize = 256;
/// Portes de côté de l'autre poste, d'où il frappe aussi (voir `SIDES` dans `door.rs`), et portée des paquets qui y sont envoyés :
/// au-delà du routeur de l'opérateur, en deçà de la box d'en face. Chaque prise de l'éventail n'écrit qu'à l'une d'elles : un opérateur
/// compte les ports de chaque abonné.
pub const SIDE: [u16; 2] = [3, 10];
pub const REACH: [u32; 2] = [7, 10];
/// Une box ou un opérateur oublie souvent en 30 secondes ce qui est sorti.
const KEEP: Duration = Duration::from_secs(10);
const SHOTS: u32 = 3072;
const FIRST: u32 = 1024;
const PORTS: u32 = 65536 - FIRST;
/// Envois groupés : une minuterie ne descend pas partout sous 15 ms.
const BURST: u32 = 30;
/// Pauses entre deux groupes : 300 envois par seconde, soit dix secondes en tout, ou quatre fois moins.
pub const BRISK: Duration = Duration::from_millis(100);
pub const CALM: Duration = Duration::from_millis(400);

/// Ouvre l'éventail vers `to` et rend la première prise à laquelle il a frappé, avec le port d'où il l'a fait.
pub async fn open(to: SocketAddrV4) -> Result<(UdpSocket, SocketAddrV4)> {
    let knock = proto::punch(&Default::default());
    let mut all = JoinSet::new();
    for i in 0..WIDTH {
        let side = to.port().checked_add(SIDE[i % 2]).map(|p| SocketAddrV4::new(*to.ip(), p));
        // Trop de prises pour ce système : moins nombreuses, elles demandent seulement plus d'essais.
        let Ok(s) = tokio::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await else { break };
        all.spawn(async move {
            let mut b = [0u8; 64];
            loop {
                let _ = s.send_to(&knock, to).await;
                if let (Some(side), Ok(usual)) = (side, s.ttl()) {
                    if s.set_ttl(REACH[i % 2]).is_ok() {
                        let _ = s.send_to(&knock, side).await;
                    }
                    let _ = s.set_ttl(usual);
                }
                let hit = async {
                    loop {
                        match s.recv_from(&mut b).await {
                            Ok((n, SocketAddr::V4(from))) if (from == to || Some(from) == side) && proto::parse_punch(&b[..n]).is_some() => return from,
                            Ok(_) => {}
                            // Windows signale ici qu'un envoi précédent a été refusé.
                            Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
                        }
                    }
                };
                if let Ok(from) = tokio::time::timeout(KEEP, hit).await {
                    return (s, from);
                }
            }
        });
    }
    ensure!(all.len() >= WIDTH / 4, "trop peu de prises réseau disponibles");
    let (s, from) = all.join_next().await.context("éventail fermé")??;
    Ok((s.into_std()?, from))
}

/// Ports à essayer, tous différents. Le pas les répartit dans la plage : un opérateur qui donne des ports voisins est trouvé
/// aussi vite qu'un autre.
fn ports(start: u32) -> impl Iterator<Item = u16> {
    const STEP: u32 = 39_871;
    (0..PORTS).map(move |i| (FIRST + (start + i * STEP) % PORTS) as u16)
}

/// Frappe à la porte d'un poste qui a ouvert son éventail vers `from`, une prise ou deux tour à tour. `rest` : pause entre deux
/// groupes d'envois.
pub async fn knock(from: &[&UdpSocket], ip: Ipv4Addr, rest: Duration) {
    let msg = proto::punch(&Default::default());
    let mut to = ports(rand::random_range(0..PORTS)).take(SHOTS as usize);
    loop {
        for i in 0..BURST as usize {
            let Some(p) = to.next() else { return };
            let _ = from[i % from.len()].send_to(&msg, (ip, p));
        }
        tokio::time::sleep(rest).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn ports_repartis() {
        let all: BTreeSet<u16> = ports(64_000).collect();
        assert_eq!((all.len() as u32, *all.first().unwrap() as u32), (PORTS, FIRST));
        // Où que soient 256 ports voisins, l'un d'eux est essayé très tôt.
        for start in [0, 17, 40_000, PORTS - 1] {
            let tried: BTreeSet<u16> = ports(start).take(700).collect();
            for from in (FIRST..65536 - 256).step_by(97) {
                assert!(tried.range(from as u16..(from + 256) as u16).next().is_some(), "{start} {from}");
            }
        }
    }

    /// Sans box entre les deux : l'éventail reconnaît celui à qui il est ouvert, par sa porte ou par une de celles de côté, et la prise
    /// trouvée reste utilisable.
    #[tokio::test]
    async fn eventail_trouve() {
        let bind = |port: u16| UdpSocket::bind((Ipv4Addr::LOCALHOST, port));
        let at = |s: &UdpSocket| SocketAddrV4::new(Ipv4Addr::LOCALHOST, s.local_addr().unwrap().port());
        for beside in [None, Some(0), Some(1)] {
            // Tenir aussi les portes de côté : sur une seule machine, une prise de l'éventail pourrait les prendre et s'écrire à elle-même.
            let (me, sides) = loop {
                let me = bind(0).unwrap();
                let sides: Vec<_> = SIDE.iter().filter_map(|n| bind(at(&me).port().checked_add(*n)?).ok()).collect();
                if sides.len() == SIDE.len() {
                    break (me, sides);
                }
            };
            let other = bind(0).unwrap();
            let knocker = beside.map_or(&me, |i| &sides[i]).try_clone().unwrap();
            let task = tokio::spawn(open(at(&me)));
            let found = tokio::task::spawn_blocking(move || {
                let mut b = [0u8; 64];
                let mut all = Vec::new();
                for _ in 0..WIDTH {
                    all.push(me.recv_from(&mut b).unwrap().1);
                }
                // Une prise n'écrit qu'à une des portes de côté : celle qui a écrit à la porte voulue.
                let last = Some(beside.map_or(all[WIDTH - 1], |i: usize| sides[i].recv_from(&mut b).unwrap().1));
                let msg = proto::punch(&Default::default());
                other.send_to(&msg, last.unwrap()).unwrap();
                me.send_to(b"autre chose", last.unwrap()).unwrap();
                std::thread::sleep(Duration::from_millis(100));
                (last.unwrap(), msg, sides)
            });
            let (last, msg, _sides) = found.await.unwrap();
            assert!(!task.is_finished());
            knocker.send_to(&msg, last).unwrap();
            let (s, from) = tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap().unwrap();
            assert_eq!(from, at(&knocker));
            assert_eq!(s.local_addr().unwrap().port(), last.port());
        }
    }
}
