//! Transport QUIC : une seule prise UDP par processus, pour tout le trafic.

use anyhow::{Context, Result};
use quinn::crypto::rustls::{QuicClientConfig, QuicServerConfig};
use quinn::udp::{RecvMeta, Transmit};
use crate::proto::parse_punch;
use quinn::{AsyncUdpSocket, Endpoint, EndpointConfig, IdleTimeout, TransportConfig, UdpPoller, VarInt};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{ring, verify_tls13_signature, CryptoProvider};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{DigitallySignedStruct, DistinguishedName, SignatureScheme};
use sha2::{Digest, Sha256};
use std::io::IoSliceMut;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context as Task, Poll};
use std::time::Duration;
use tokio::sync::{broadcast, mpsc};

const ALPN: &[u8] = b"vifdesk/1";

/// Certificat autosigné propre à un poste.
#[derive(Clone)]
pub struct Identity {
    pub cert: Vec<u8>,
    pub key: Vec<u8>,
}

impl Identity {
    pub fn generate() -> Result<Self> {
        let c = rcgen::generate_simple_self_signed(vec!["vifdesk".into()])?;
        Ok(Self { cert: c.cert.der().to_vec(), key: c.signing_key.serialize_der() })
    }

    /// Même valeur que [`peer_fingerprint`] chez le correspondant.
    pub fn fingerprint(&self) -> [u8; 32] {
        Sha256::digest(&self.cert).into()
    }

    fn rustls(&self) -> (Vec<CertificateDer<'static>>, PrivateKeyDer<'static>) {
        (vec![self.cert.clone().into()], PrivatePkcs8KeyDer::from(self.key.clone()).into())
    }
}

/// Empreinte du certificat présenté par le correspondant.
pub fn peer_fingerprint(conn: &quinn::Connection) -> Option<[u8; 32]> {
    let certs = conn.peer_identity()?.downcast::<Vec<CertificateDer<'static>>>().ok()?;
    Some(Sha256::digest(certs.first()?).into())
}

/// Accepte tout certificat autosigné, mais vérifie que le correspondant en détient la clé.
/// L'authentification réelle est faite par [`crate::auth`], liée à cette session TLS.
#[derive(Debug)]
struct SelfSigned(Arc<CryptoProvider>);

impl SelfSigned {
    fn check(&self, m: &[u8], c: &CertificateDer, d: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(m, c, d, &self.0.signature_verification_algorithms)
    }
}

impl ServerCertVerifier for SelfSigned {
    fn verify_server_cert(
        &self,
        _: &CertificateDer,
        _: &[CertificateDer],
        _: &ServerName,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::General("TLS 1.2 refusé".into()))
    }
    fn verify_tls13_signature(
        &self,
        m: &[u8],
        c: &CertificateDer,
        d: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.check(m, c, d)
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

impl ClientCertVerifier for SelfSigned {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }
    fn client_auth_mandatory(&self) -> bool {
        false
    }
    fn verify_client_cert(
        &self,
        _: &CertificateDer,
        _: &[CertificateDer],
        _: UnixTime,
    ) -> Result<ClientCertVerified, rustls::Error> {
        Ok(ClientCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::General("TLS 1.2 refusé".into()))
    }
    fn verify_tls13_signature(
        &self,
        m: &[u8],
        c: &CertificateDer,
        d: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.check(m, c, d)
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

/// Mémoire de réception d'une session authentifiée : assez pour qu'une grande image ou un envoi de fichier remplisse la liaison.
pub const RECV_WINDOW: u32 = 24 << 20;
/// Tant que le mot de passe n'est pas prouvé, l'hôte n'accepte que de quoi faire l'authentification : un inconnu ne peut pas
/// faire gonfler sa mémoire. L'hôte élargit ensuite la fenêtre par [`quinn::Connection::set_receive_window`].
const PRE_AUTH_WINDOW: u32 = 512 << 10;

fn transport(receive_window: u32) -> Arc<TransportConfig> {
    let mut t = TransportConfig::default();
    t.congestion_controller_factory(Arc::new(crate::congestion::Factory))
        .initial_rtt(Duration::from_millis(100))
        .keep_alive_interval(Some(Duration::from_secs(4)))
        .max_idle_timeout(Some(IdleTimeout::from(VarInt::from_u32(15_000))))
        .stream_receive_window(VarInt::from_u32(16 << 20))
        .receive_window(VarInt::from_u32(receive_window))
        .send_window(24 << 20)
        .max_concurrent_bidi_streams(4u32.into())
        .max_concurrent_uni_streams(4u32.into());
    Arc::new(t)
}

/// Réponse STUN (RFC 8489) à une question posée depuis cette prise : elle dit sous quelle adresse la box la montre.
pub const STUN_COOKIE: [u8; 4] = [0x21, 0x12, 0xa4, 0x42];

/// Prise UDP de QUIC, dont les réponses STUN et les datagrammes d'ouverture sont détournés : quinn les jetterait.
#[derive(Debug)]
struct Tap {
    inner: Arc<dyn AsyncUdpSocket>,
    stun: mpsc::Sender<Vec<u8>>,
    knocks: broadcast::Sender<SocketAddr>,
}

impl AsyncUdpSocket for Tap {
    fn create_io_poller(self: Arc<Self>) -> Pin<Box<dyn UdpPoller>> {
        self.inner.clone().create_io_poller()
    }
    fn try_send(&self, t: &Transmit) -> std::io::Result<()> {
        self.inner.try_send(t)
    }
    fn poll_recv(&self, cx: &mut Task, bufs: &mut [IoSliceMut<'_>], meta: &mut [RecvMeta]) -> Poll<std::io::Result<usize>> {
        let r = self.inner.poll_recv(cx, bufs, meta);
        if let Poll::Ready(Err(e)) = &r {
            // Windows signale ainsi un paquet arrêté en chemin (voir `Bound::whisper`). Quinn fermerait la prise : seule une
            // liaison refusée le laisse continuer.
            const NET_RESET: i32 = 10052;
            if cfg!(windows) && e.raw_os_error() == Some(NET_RESET) {
                return Poll::Ready(Err(std::io::ErrorKind::ConnectionReset.into()));
            }
        }
        if let Poll::Ready(Ok(n)) = r {
            for (m, b) in meta.iter_mut().zip(bufs.iter()).take(n) {
                let b = &b[..m.len];
                if b.starts_with(&[1, 1]) && b.get(4..8) == Some(&STUN_COOKIE) {
                    // File pleine : personne n'attend ces réponses, elles peuvent se perdre.
                    let _ = self.stun.try_send(b.to_vec());
                    m.len = 0;
                } else if parse_punch(b).is_some() {
                    let _ = self.knocks.send(m.addr);
                    m.len = 0;
                }
            }
        }
        r
    }
    fn local_addr(&self) -> std::io::Result<SocketAddr> {
        self.inner.local_addr()
    }
    fn max_transmit_segments(&self) -> usize {
        self.inner.max_transmit_segments()
    }
    fn max_receive_segments(&self) -> usize {
        self.inner.max_receive_segments()
    }
    fn may_fragment(&self) -> bool {
        self.inner.may_fragment()
    }
}

pub struct Bound {
    pub endpoint: Endpoint,
    /// Réponses STUN reçues par cette prise.
    pub stun: tokio::sync::Mutex<mpsc::Receiver<Vec<u8>>>,
    /// Qui a envoyé un datagramme d'ouverture à cette prise.
    pub knocks: broadcast::Sender<SocketAddr>,
    /// Même prise UDP que `endpoint`, pour envoyer des datagrammes bruts (ouverture de NAT).
    pub raw: UdpSocket,
    /// Portée ordinaire des paquets.
    ttl: std::sync::Mutex<u32>,
    client: quinn::ClientConfig,
}

impl Bound {
    pub fn connect(&self, addr: SocketAddr) -> Result<quinn::Connecting> {
        Ok(self.endpoint.connect_with(self.client.clone(), addr, "vifdesk")?)
    }

    /// Datagramme d'ouverture arrêté en chemin, après `hops` machines : il prépare notre box sans atteindre celle d'en face.
    pub fn whisper(&self, to: SocketAddrV4, hops: u32) {
        // La portée vaut pour toute la prise, le temps d'un envoi : QUIC renverrait un paquet parti au même instant.
        let usual = self.ttl.lock().unwrap();
        if self.raw.set_ttl(hops).is_ok() {
            let _ = self.raw.send_to(&crate::proto::punch(&Default::default()), to);
        }
        let _ = self.raw.set_ttl(*usual);
    }
}

/// Ouvre la prise UDP. Avec une identité, l'extrémité accepte aussi les connexions entrantes.
pub fn bind(port: u16, identity: Option<&Identity>) -> Result<Bound> {
    bind_at((Ipv4Addr::UNSPECIFIED, port).into(), identity)
}

/// Comme [`bind`], à une seule des adresses de ce poste.
pub fn bind_at(at: SocketAddr, identity: Option<&Identity>) -> Result<Bound> {
    adopt(UdpSocket::bind(at).with_context(|| format!("port UDP {} indisponible", at.port()))?, identity)
}

/// Comme [`bind`], sur une prise déjà ouverte.
pub fn adopt(sock: UdpSocket, identity: Option<&Identity>) -> Result<Bound> {
    // Déprécié seulement faute d'algorithmes post-quantiques ; `ring` se compile partout sans outillage.
    #[allow(deprecated)]
    let provider = Arc::new(ring::default_provider());
    let verifier = Arc::new(SelfSigned(provider.clone()));

    let builder = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(verifier.clone());
    let mut tls = match identity {
        Some(id) => {
            let (certs, key) = id.rustls();
            builder.with_client_auth_cert(certs, key)?
        }
        None => builder.with_no_client_auth(),
    };
    tls.alpn_protocols = vec![ALPN.to_vec()];
    let mut client = quinn::ClientConfig::new(Arc::new(QuicClientConfig::try_from(tls)?));
    // Côté client, la fenêtre reçoit la vidéo de l'hôte : elle est pleine d'emblée.
    client.transport_config(transport(RECV_WINDOW));

    let server = match identity {
        Some(id) => {
            let (certs, key) = id.rustls();
            let mut tls = rustls::ServerConfig::builder_with_provider(provider)
                .with_protocol_versions(&[&rustls::version::TLS13])?
                .with_client_cert_verifier(verifier)
                .with_single_cert(certs, key)?;
            tls.alpn_protocols = vec![ALPN.to_vec()];
            let mut c = quinn::ServerConfig::with_crypto(Arc::new(QuicServerConfig::try_from(tls)?));
            // Côté hôte, la fenêtre reste petite jusqu'à ce que le mot de passe soit prouvé (voir `host::admit`).
            c.transport_config(transport(PRE_AUTH_WINDOW));
            Some(c)
        }
        None => None,
    };

    // Les tampons par défaut (64 Kio sous Windows) perdent des paquets dès qu'une grande image part.
    let buffers = socket2::SockRef::from(&sock);
    let _ = buffers.set_recv_buffer_size(4 << 20);
    let _ = buffers.set_send_buffer_size(4 << 20);
    // Windows ne la donne pas pour une prise IPv6, où `whisper` ne sert pas.
    let (raw, ttl) = (sock.try_clone()?, sock.ttl().unwrap_or(64));
    let runtime = quinn::default_runtime().context("exécuteur tokio requis")?;
    let ((stun, answers), knocks) = (mpsc::channel(8), broadcast::Sender::new(16));
    let tap = Arc::new(Tap { inner: runtime.wrap_udp_socket(sock)?, stun, knocks: knocks.clone() });
    let endpoint = Endpoint::new_with_abstract_socket(EndpointConfig::default(), server, tap, runtime)?;
    Ok(Bound { endpoint, stun: answers.into(), knocks, raw, ttl: ttl.into(), client })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Des paquets arrêtés en chemin ne changent ni la portée des suivants, ni la prise : sous Windows, la réponse du routeur qui les
    /// arrête est une erreur de lecture.
    #[tokio::test]
    async fn paquets_arretes_en_chemin() {
        let host = bind(0, Some(&Identity::generate().unwrap())).unwrap();
        let guest = bind(0, None).unwrap();
        let usual = guest.raw.ttl().unwrap();
        // Adresse réservée à la documentation : personne n'y répond.
        for hops in [1, 2, 3, 1, 2, 3] {
            guest.whisper("192.0.2.1:41001".parse().unwrap(), hops);
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(guest.raw.ttl().unwrap(), usual);
        let mut knocks = guest.knocks.subscribe();
        let to: SocketAddr = (Ipv4Addr::LOCALHOST, host.raw.local_addr().unwrap().port()).into();
        let me: SocketAddr = (Ipv4Addr::LOCALHOST, guest.raw.local_addr().unwrap().port()).into();
        host.raw.send_to(&crate::proto::punch(&Default::default()), me).unwrap();
        assert_eq!(tokio::time::timeout(Duration::from_secs(5), knocks.recv()).await.unwrap().unwrap(), to);
        let accept = async { host.endpoint.accept().await.unwrap().await.unwrap() };
        let link = async { tokio::join!(guest.connect(to).unwrap(), accept) };
        assert!(tokio::time::timeout(Duration::from_secs(5), link).await.unwrap().0.is_ok());
    }
}
