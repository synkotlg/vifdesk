//! Transport QUIC : une seule prise UDP par processus, pour tout le trafic.

use anyhow::{Context, Result};
use quinn::crypto::rustls::{QuicClientConfig, QuicServerConfig};
use quinn::{Endpoint, EndpointConfig, IdleTimeout, TransportConfig, VarInt};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{ring, verify_tls13_signature, CryptoProvider};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{DigitallySignedStruct, DistinguishedName, SignatureScheme};
use sha2::{Digest, Sha256};
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::Arc;
use std::time::Duration;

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

fn transport() -> Arc<TransportConfig> {
    let mut t = TransportConfig::default();
    t.congestion_controller_factory(Arc::new(crate::congestion::Factory))
        .initial_rtt(Duration::from_millis(100))
        .keep_alive_interval(Some(Duration::from_secs(4)))
        .max_idle_timeout(Some(IdleTimeout::from(VarInt::from_u32(15_000))))
        .stream_receive_window(VarInt::from_u32(16 << 20))
        .receive_window(VarInt::from_u32(24 << 20))
        .send_window(24 << 20)
        .max_concurrent_bidi_streams(4u32.into())
        .max_concurrent_uni_streams(4u32.into());
    Arc::new(t)
}

pub struct Bound {
    pub endpoint: Endpoint,
    /// Même prise UDP que `endpoint`, pour envoyer des datagrammes bruts (ouverture de NAT).
    pub raw: UdpSocket,
    client: quinn::ClientConfig,
}

impl Bound {
    pub fn connect(&self, addr: SocketAddr) -> Result<quinn::Connecting> {
        Ok(self.endpoint.connect_with(self.client.clone(), addr, "vifdesk")?)
    }
}

/// Ouvre la prise UDP. Avec une identité, l'extrémité accepte aussi les connexions entrantes.
pub fn bind(port: u16, identity: Option<&Identity>) -> Result<Bound> {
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
    client.transport_config(transport());

    let server = match identity {
        Some(id) => {
            let (certs, key) = id.rustls();
            let mut tls = rustls::ServerConfig::builder_with_provider(provider)
                .with_protocol_versions(&[&rustls::version::TLS13])?
                .with_client_cert_verifier(verifier)
                .with_single_cert(certs, key)?;
            tls.alpn_protocols = vec![ALPN.to_vec()];
            let mut c = quinn::ServerConfig::with_crypto(Arc::new(QuicServerConfig::try_from(tls)?));
            c.transport_config(transport());
            Some(c)
        }
        None => None,
    };

    let sock = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::DGRAM, Some(socket2::Protocol::UDP))?;
    // Les tampons par défaut (64 Kio sous Windows) perdent des paquets dès qu'une grande image part.
    let _ = sock.set_recv_buffer_size(4 << 20);
    let _ = sock.set_send_buffer_size(4 << 20);
    sock.bind(&SocketAddr::from((Ipv4Addr::UNSPECIFIED, port)).into())
        .with_context(|| format!("port UDP {port} indisponible"))?;
    let sock: UdpSocket = sock.into();
    let raw = sock.try_clone()?;
    let runtime = quinn::default_runtime().context("exécuteur tokio requis")?;
    let endpoint = Endpoint::new(EndpointConfig::default(), server, sock, runtime)?;
    Ok(Bound { endpoint, raw, client })
}
