//! Authentification mutuelle par mot de passe.
//!
//! SPAKE2 prouve des deux côtés la connaissance du mot de passe sans rien révéler qui permette de
//! le chercher hors ligne. La confirmation inclut un secret exporté de la session TLS : si un
//! intermédiaire termine le TLS de chaque côté, les deux secrets diffèrent et l'authentification
//! échoue. Aucune autorité de certification n'est donc nécessaire, et le relais n'a pas à être de
//! confiance.

use crate::proto::{self, Challenge, Hello, Named, PakeOffer, PakeProof, Purpose, Response, Verdict};
use anyhow::{bail, ensure, Result};
use hmac::{Hmac, Mac};
use quinn::{Connection, RecvStream, SendStream};
use sha2::Sha256;
use spake2::{Ed25519Group, Identity, Password, Spake2};
use std::collections::HashMap;
use std::net::{IpAddr, Ipv6Addr};
use std::time::{Duration, Instant};

const MAX_MSG: usize = 4096;
const MAX_METHODS: usize = 4;
pub const MIN_PASSWORD: usize = 8;

/// Mot de passe étiré par Argon2id. C'est cette forme, jamais le texte, que l'hôte conserve.
#[derive(Clone)]
pub struct Secret {
    pub salt: [u8; 16],
    pub key: [u8; 32],
}

impl Secret {
    pub fn new(password: &str) -> Self {
        Self::derive(password, rand::random())
    }

    pub fn derive(password: &str, salt: [u8; 16]) -> Self {
        let mut key = [0u8; 32];
        // Paramètres recommandés par l'OWASP : 19 Mio, 2 passes, 1 voie.
        let params = argon2::Params::new(19 * 1024, 2, 1, Some(32)).expect("paramètres constants valides");
        argon2::Argon2::new(argon2::Algorithm::Argon2id, argon2::Version::V0x13, params)
            .hash_password_into(password.as_bytes(), &salt, &mut key)
            .expect("tailles constantes valides");
        Self { salt, key }
    }
}

/// Mot de passe temporaire facile à dicter : 8 caractères sans ambiguïté, environ 39 bits, ce qui
/// suffit puisque les essais sont limités et impossibles hors ligne.
pub fn random_password() -> String {
    const ALPHABET: &[u8] = b"abcdefghjkmnpqrstuvwxyz23456789";
    (0..8).map(|_| ALPHABET[rand::random_range(0..ALPHABET.len())] as char).collect()
}

/// Raison de refuser un mot de passe permanent, ou `None` s'il convient. Il ouvre l'accès sans personne devant le poste :
/// un mot de passe trop court ou trop répandu se devinerait, l'identifiant étant public dans l'annuaire.
pub fn password_problem(password: &str) -> Option<String> {
    if password.chars().count() < MIN_PASSWORD {
        return Some(format!("{MIN_PASSWORD} caractères au minimum"));
    }
    // Quelques mots de passe parmi les plus répandus. La courte liste ne prétend pas tout couvrir : elle écarte les pires.
    const COMMON: &[&str] = &[
        "12345678", "123456789", "1234567890", "azertyui", "azertyuiop", "qwertyui", "qwertyuiop", "motdepasse",
        "password", "passw0rd", "00000000", "11111111", "iloveyou", "abcdefgh", "changeme", "adminadmin",
        "bonjour1", "soleil123", "vifdesk12", "administrator",
    ];
    let low = password.trim().to_lowercase();
    if COMMON.contains(&low.as_str()) {
        return Some("mot de passe trop répandu : en choisir un autre".into());
    }
    // Un seul caractère répété.
    if low.chars().collect::<Vec<_>>().windows(2).all(|w| w[0] == w[1]) {
        return Some("mot de passe trop simple : varier les caractères".into());
    }
    None
}

fn ids() -> (Identity, Identity) {
    (Identity::new(b"vifdesk client"), Identity::new(b"vifdesk hote"))
}

fn channel_binding(conn: &Connection) -> Result<[u8; 32]> {
    let mut out = [0u8; 32];
    conn.export_keying_material(&mut out, b"EXPORTER-vifdesk-auth-v1", b"")
        .map_err(|_| anyhow::anyhow!("liaison au canal TLS impossible"))?;
    Ok(out)
}

fn confirm(key: &[u8], role: &[u8], binding: &[u8; 32]) -> Hmac<Sha256> {
    let mut m = Hmac::<Sha256>::new_from_slice(key).expect("HMAC accepte toute longueur de clé");
    m.update(role);
    m.update(binding);
    m
}

#[derive(Debug)]
pub enum LoginError {
    BadPassword,
    Locked { secs: u32 },
    Busy,
    Version { host: u16 },
    Other(anyhow::Error),
}

impl<E: Into<anyhow::Error>> From<E> for LoginError {
    fn from(e: E) -> Self {
        Self::Other(e.into())
    }
}

/// Ce que le client sait : le mot de passe saisi, ou sa forme étirée mémorisée lors d'une session passée.
pub enum Credential {
    Password(String),
    Known(Secret),
}

/// Côté client. Renvoie le nom de l'hôte et le secret accepté, que l'appelant peut mémoriser.
pub async fn login(
    conn: &Connection,
    tx: &mut SendStream,
    rx: &mut RecvStream,
    name: &str,
    credential: Credential,
    purpose: Purpose,
) -> Result<(String, Secret), LoginError> {
    proto::send(tx, &Hello { version: proto::VERSION, name: name.into() }).await?;
    let ch: Challenge = proto::recv(rx, MAX_MSG).await?;
    if ch.version < proto::OLDEST {
        return Err(LoginError::Version { host: ch.version });
    }
    if ch.methods.is_empty() || ch.methods.len() > MAX_METHODS {
        return Err(LoginError::Other(anyhow::anyhow!("défi d'authentification invalide")));
    }
    let binding = channel_binding(conn)?;
    // Argon2 occupe un coeur quelques dizaines de millisecondes : hors du thread réseau.
    let (proofs, keys) = tokio::task::spawn_blocking(move || {
        let (a, b) = ids();
        let mut proofs = Vec::new();
        let mut keys = Vec::new();
        for m in ch.methods {
            let secret = match &credential {
                Credential::Password(p) => Secret::derive(p, m.salt),
                Credential::Known(s) => s.clone(),
            };
            let (state, msg) = Spake2::<Ed25519Group>::start_a(&Password::new(secret.key), &a, &b);
            let key = state.finish(&m.msg).map_err(|_| anyhow::anyhow!("échange de clé refusé"))?;
            let tag = confirm(&key, b"client", &binding).finalize().into_bytes().into();
            proofs.push(PakeProof { msg, confirm: tag });
            keys.push((key, secret));
        }
        Ok::<_, anyhow::Error>((proofs, keys))
    })
    .await??;
    proto::send(tx, &Response { proofs, purpose }).await?;
    match proto::recv::<Verdict>(rx, MAX_MSG).await? {
        Verdict::Accepted { method, confirm: tag } => {
            // L'hôte doit lui aussi prouver qu'il connaît le mot de passe.
            let proven = keys
                .into_iter()
                .nth(method as usize)
                .filter(|(k, _)| confirm(k, b"hote", &binding).verify_slice(&tag).is_ok());
            let Some((_, secret)) = proven else {
                return Err(LoginError::Other(anyhow::anyhow!("l'hôte n'a pas prouvé son identité, connexion interrompue")));
            };
            // Le nom du PC ne vient qu'ici, après preuve : un `Challenge` vide le promet dans un message à part. Un hôte d'avant
            // la version 0.23 le donnait déjà dans le `Challenge`.
            let name = if ch.name.is_empty() { proto::recv::<Named>(rx, MAX_MSG).await?.name } else { ch.name };
            Ok((name.chars().filter(|c| !c.is_control()).take(64).collect(), secret))
        }
        Verdict::BadPassword => Err(LoginError::BadPassword),
        Verdict::Locked { secs } => Err(LoginError::Locked { secs }),
        Verdict::Version { host } => Err(LoginError::Version { host }),
        Verdict::Busy => Err(LoginError::Busy),
    }
}

/// Côté hôte. Renvoie le nom annoncé par le client, et ce qu'il vient faire. `version` reçoit celle qu'il annonce, avant toute
/// preuve : n'importe qui peut dire n'importe laquelle.
pub async fn accept(
    conn: &Connection,
    tx: &mut SendStream,
    rx: &mut RecvStream,
    name: &str,
    secrets: &[Secret],
    version: impl FnOnce(u16),
) -> Result<(String, Purpose)> {
    let hello: Hello = proto::recv(rx, MAX_MSG).await?;
    version(hello.version);
    ensure!(!secrets.is_empty() && secrets.len() <= MAX_METHODS, "aucun mot de passe défini");
    let (a, b) = ids();
    let mut states = Vec::new();
    let mut methods = Vec::new();
    for s in secrets {
        let (state, msg) = Spake2::<Ed25519Group>::start_b(&Password::new(s.key), &a, &b);
        states.push(state);
        methods.push(PakeOffer { salt: s.salt, msg });
    }
    // Nom vide avant toute preuve : il ne part qu'une fois le mot de passe prouvé (message `Named`, plus bas).
    proto::send(tx, &Challenge { version: proto::VERSION, name: String::new(), methods }).await?;
    if hello.version < proto::OLDEST {
        bail!("version du client incompatible : {}", hello.version);
    }
    let resp: Response = proto::recv(rx, MAX_MSG).await?;
    let binding = channel_binding(conn)?;
    let mut accepted = None;
    for (i, (state, proof)) in states.into_iter().zip(&resp.proofs).enumerate() {
        let Ok(key) = state.finish(&proof.msg) else { continue };
        if confirm(&key, b"client", &binding).verify_slice(&proof.confirm).is_ok() {
            accepted = Some(Verdict::Accepted {
                method: i as u8,
                confirm: confirm(&key, b"hote", &binding).finalize().into_bytes().into(),
            });
        }
    }
    let Some(v) = accepted else {
        proto::send(tx, &Verdict::BadPassword).await?;
        let _ = tx.finish();
        bail!(WrongPassword);
    };
    proto::send(tx, &v).await?;
    // Le mot de passe est prouvé : le nom du PC peut partir.
    proto::send(tx, &Named { name: name.into() }).await?;
    let clean = hello.name.chars().filter(|c| !c.is_control()).take(64).collect();
    Ok((clean, resp.purpose))
}

/// Refuse un client qui a déjà envoyé `Hello`, sans vérifier de mot de passe ni donner d'indice. Le nom de l'hôte reste caché,
/// comme dans un vrai défi.
pub async fn reject(tx: &mut SendStream, rx: &mut RecvStream, v: Verdict) -> Result<()> {
    let (a, b) = ids();
    let (_, msg) = Spake2::<Ed25519Group>::start_b(&Password::new(rand::random::<[u8; 32]>()), &a, &b);
    let methods = vec![PakeOffer { salt: rand::random(), msg }];
    proto::send(tx, &Challenge { version: proto::VERSION, name: String::new(), methods }).await?;
    let _: Response = proto::recv(rx, MAX_MSG).await?;
    proto::send(tx, &v).await?;
    let _ = tx.finish();
    Ok(())
}

#[derive(Debug)]
pub struct WrongPassword;
impl std::fmt::Display for WrongPassword {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("mot de passe incorrect")
    }
}
impl std::error::Error for WrongPassword {}

/// Limite les essais : trois erreurs libres par adresse, puis un délai qui double jusqu'à 5 minutes.
#[derive(Default)]
pub struct Throttle(HashMap<IpAddr, (u32, Instant)>);

impl Throttle {
    const FREE: u32 = 3;
    const MAX_DELAY: u64 = 300;

    /// Un abonné dispose de milliards d'adresses IPv6 : elles comptent pour une seule, avec celles de ses proches voisins.
    fn who(ip: IpAddr) -> IpAddr {
        match ip {
            IpAddr::V6(a) => Ipv6Addr::from_bits(a.to_bits() >> 80 << 80).into(),
            v4 => v4,
        }
    }

    /// Secondes d'attente imposées à cette adresse, ou 0.
    pub fn wait_secs(&self, ip: IpAddr, now: Instant) -> u32 {
        let Some((n, last)) = self.0.get(&Self::who(ip)) else { return 0 };
        if *n < Self::FREE {
            return 0;
        }
        let delay = Duration::from_secs((1u64 << (n - Self::FREE).min(12)).clamp(2, Self::MAX_DELAY));
        (*last + delay).saturating_duration_since(now).as_secs_f32().ceil() as u32
    }

    /// À appeler avant de vérifier un mot de passe : des essais simultanés comptent tous.
    pub fn attempt(&mut self, ip: IpAddr, now: Instant) {
        if self.0.len() > 4096 {
            self.0.retain(|_, (_, t)| now.saturating_duration_since(*t) < Duration::from_secs(3600));
        }
        let e = self.0.entry(Self::who(ip)).or_insert((0, now));
        *e = (e.0.saturating_add(1), now);
    }

    pub fn success(&mut self, ip: IpAddr) {
        self.0.remove(&Self::who(ip));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::quic;

    async fn attempt(host_pw: &[&str], client_pw: &str) -> (Result<(String, Purpose)>, Result<String, LoginError>) {
        let secrets: Vec<Secret> = host_pw.iter().map(|p| Secret::new(p)).collect();
        let id = quic::Identity::generate().unwrap();
        let server = quic::bind(0, Some(&id)).unwrap();
        let client = quic::bind(0, None).unwrap();
        let addr = (std::net::Ipv4Addr::LOCALHOST, server.endpoint.local_addr().unwrap().port()).into();
        let host = async {
            let conn = server.endpoint.accept().await.unwrap().await.unwrap();
            let (mut tx, mut rx) = conn.accept_bi().await.unwrap();
            let r = accept(&conn, &mut tx, &mut rx, "hote", &secrets, |v| assert_eq!(v, proto::VERSION)).await;
            let _ = tx.finish();
            conn.closed().await;
            r
        };
        let guest = async {
            let conn = client.connect(addr).unwrap().await.unwrap();
            let (mut tx, mut rx) = conn.open_bi().await.unwrap();
            let r = login(&conn, &mut tx, &mut rx, "client", Credential::Password(client_pw.into()), Purpose::Files).await.map(|r| r.0);
            conn.close(0u32.into(), b"");
            r
        };
        tokio::join!(host, guest)
    }

    #[tokio::test]
    async fn mot_de_passe() {
        let (h, c) = attempt(&["temporaire", "permanent-long"], "permanent-long").await;
        assert_eq!(h.unwrap(), ("client".into(), Purpose::Files));
        assert_eq!(c.unwrap(), "hote");
        let (h, c) = attempt(&["temporaire", "permanent-long"], "mauvais").await;
        assert!(h.unwrap_err().is::<WrongPassword>());
        assert!(matches!(c, Err(LoginError::BadPassword)));
    }

    /// Un intermédiaire qui termine le TLS des deux côtés et recopie les messages doit échouer.
    #[tokio::test]
    async fn intermediaire_detecte() {
        let secrets = [Secret::new("bon mot de passe")];
        let (idh, idm) = (quic::Identity::generate().unwrap(), quic::Identity::generate().unwrap());
        let host = quic::bind(0, Some(&idh)).unwrap();
        let mitm = quic::bind(0, Some(&idm)).unwrap();
        let client = quic::bind(0, None).unwrap();
        let local = |e: &quic::Bound| (std::net::Ipv4Addr::LOCALHOST, e.endpoint.local_addr().unwrap().port()).into();
        let (host_addr, mitm_addr) = (local(&host), local(&mitm));
        let h = async {
            let conn = host.endpoint.accept().await.unwrap().await.unwrap();
            let (mut tx, mut rx) = conn.accept_bi().await.unwrap();
            let r = accept(&conn, &mut tx, &mut rx, "hote", &secrets, |v| assert_eq!(v, proto::VERSION)).await;
            conn.closed().await;
            r
        };
        let m = async {
            let down = mitm.endpoint.accept().await.unwrap().await.unwrap();
            let up = mitm.connect(host_addr).unwrap().await.unwrap();
            let (mut dtx, mut drx) = down.accept_bi().await.unwrap();
            let (mut utx, mut urx) = up.open_bi().await.unwrap();
            for i in 0..4 {
                let (rx, tx) = if i % 2 == 0 { (&mut drx, &mut utx) } else { (&mut urx, &mut dtx) };
                let b = proto::recv_bytes(rx, MAX_MSG).await.unwrap();
                tx.write_all(&(b.len() as u32).to_le_bytes()).await.unwrap();
                tx.write_all(&b).await.unwrap();
            }
            down.closed().await;
            up.close(0u32.into(), b"");
        };
        let c = async {
            let conn = client.connect(mitm_addr).unwrap().await.unwrap();
            let (mut tx, mut rx) = conn.open_bi().await.unwrap();
            let r = login(&conn, &mut tx, &mut rx, "client", Credential::Password("bon mot de passe".into()), Purpose::Control { display: 0 }).await;
            conn.close(0u32.into(), b"");
            r
        };
        let (h, _, c) = tokio::join!(h, m, c);
        assert!(h.unwrap_err().is::<WrongPassword>());
        assert!(c.is_err());
    }

    #[test]
    fn essais_limites() {
        let (mut t, now, ip) = (Throttle::default(), Instant::now(), IpAddr::from([10, 0, 0, 1]));
        for _ in 0..3 {
            assert_eq!(t.wait_secs(ip, now), 0);
            t.attempt(ip, now);
        }
        assert_eq!(t.wait_secs(ip, now), 2);
        (0..40).for_each(|_| t.attempt(ip, now));
        assert_eq!(t.wait_secs(ip, now), 300);
        assert_eq!(t.wait_secs(IpAddr::from([10, 0, 0, 2]), now), 0);
        assert_eq!(t.wait_secs(ip, now + Duration::from_secs(301)), 0);
        t.success(ip);
        assert_eq!(t.wait_secs(ip, now), 0);
        // Changer d'adresse IPv6 chez soi ne donne pas d'essais de plus.
        let six = |s: &str| s.parse::<IpAddr>().unwrap();
        ["2a01:e0a:1:2::1", "2a01:e0a:1:3:4::5", "2a01:e0a:1:2::7"].into_iter().for_each(|s| t.attempt(six(s), now));
        assert_eq!(t.wait_secs(six("2a01:e0a:1:ffff::9"), now), 2);
        assert_eq!(t.wait_secs(six("2a01:e0a:2::1"), now), 0);
    }

    #[test]
    fn mots_de_passe_faibles_refuses() {
        for bad in ["court", "1234567", "12345678", "azertyuiop", "PassWord", "aaaaaaaa", "00000000", "  password  "] {
            assert!(password_problem(bad).is_some(), "{bad} aurait dû être refusé");
        }
        for good in ["un bon mot de passe", "tr0mbone-agrafe", "Xk7m-aze9qp"] {
            assert!(password_problem(good).is_none(), "{good} aurait dû passer");
        }
        // Un mot de passe temporaire tiré au hasard est toujours accepté.
        for _ in 0..200 {
            assert!(password_problem(&random_password()).is_none());
        }
    }
}
