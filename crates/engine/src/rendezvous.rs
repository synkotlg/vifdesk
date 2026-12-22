//! Dialogue avec le serveur de mise en relation.

use crate::discovery::local_addrs;
use anyhow::{bail, Context, Result};
use std::net::{SocketAddr, UdpSocket};
use std::time::Duration;
use vifdesk_core::proto::{self, DeskId, FromRelay, SessionToken, ToRelay, RELAY_PORT, VERSION};
use vifdesk_core::quic::Bound;
use vifdesk_core::quinn;

const MAX_MSG: usize = 4096;

pub async fn resolve(host: &str, default_port: u16) -> Result<SocketAddr> {
    let with_port = if host.rsplit_once(':').is_some_and(|(_, p)| p.parse::<u16>().is_ok()) {
        host.to_owned()
    } else {
        format!("{host}:{default_port}")
    };
    let found = tokio::net::lookup_host(&with_port)
        .await
        .with_context(|| format!("adresse introuvable : {host}"))?
        .find(SocketAddr::is_ipv4);
    found.with_context(|| format!("pas d'adresse IPv4 pour {host}"))
}

/// Envoie des datagrammes d'ouverture pendant environ 3 secondes : ils créent dans la box la règle
/// qui laissera entrer le correspondant.
pub async fn punch(raw: UdpSocket, to: Vec<SocketAddr>, token: SessionToken) {
    let msg = proto::punch(&token);
    for i in 0..24 {
        for a in &to {
            let _ = raw.send_to(&msg, a);
        }
        tokio::time::sleep(Duration::from_millis(if i < 10 { 50 } else { 180 })).await;
    }
}

/// Garde l'hôte joignable tant que la connexion tient. `on_ready` est appelé une fois inscrit.
pub async fn serve(net: &Bound, relay: &str, key: &str, id: DeskId, on_ready: impl Fn()) -> Result<()> {
    let addr = resolve(relay, RELAY_PORT).await?;
    let conn = net.connect(addr)?.await.context("serveur de mise en relation injoignable")?;
    let (mut tx, mut rx) = conn.open_bi().await?;
    let lan = local_addrs(net.endpoint.local_addr()?.port());
    proto::send(&mut tx, &ToRelay::Register { version: VERSION, key: key.into(), id, lan }).await?;
    loop {
        match proto::recv::<FromRelay>(&mut rx, MAX_MSG).await? {
            FromRelay::Registered => on_ready(),
            FromRelay::Incoming { client, relay_port, token } => {
                log::info!("connexion annoncée depuis {client}");
                let raw = net.raw.try_clone()?;
                tokio::spawn(punch(raw, vec![client, SocketAddr::new(addr.ip(), relay_port)], token));
            }
            other => bail!(refusal(other)),
        }
    }
}

pub struct Route {
    pub direct: Vec<SocketAddr>,
    pub relay: SocketAddr,
    pub token: SessionToken,
    /// À garder ouvert jusqu'à la fin de l'établissement.
    pub _conn: quinn::Connection,
}

pub async fn lookup(net: &Bound, relay: &str, key: &str, id: DeskId) -> Result<Route> {
    let addr = resolve(relay, RELAY_PORT).await?;
    let conn = net.connect(addr)?.await.context("serveur de mise en relation injoignable")?;
    let (mut tx, mut rx) = conn.open_bi().await?;
    proto::send(&mut tx, &ToRelay::Lookup { version: VERSION, key: key.into(), id }).await?;
    match proto::recv::<FromRelay>(&mut rx, MAX_MSG).await? {
        FromRelay::Found { host, lan, relay_port, token } => {
            let mut direct = lan;
            direct.push(host);
            Ok(Route { direct, relay: SocketAddr::new(addr.ip(), relay_port), token, _conn: conn })
        }
        other => bail!(refusal(other)),
    }
}

fn refusal(m: FromRelay) -> String {
    match m {
        FromRelay::IdTaken => "cet identifiant appartient déjà à un autre poste sur ce serveur".into(),
        FromRelay::Offline => "ce poste n'est pas en ligne".into(),
        FromRelay::BadKey => "clé du serveur de mise en relation refusée".into(),
        FromRelay::Version { relay } => format!("le serveur de mise en relation utilise une autre version ({relay})"),
        FromRelay::Overloaded => "serveur de mise en relation saturé, réessayer dans un instant".into(),
        m => format!("réponse inattendue du serveur : {m:?}"),
    }
}
