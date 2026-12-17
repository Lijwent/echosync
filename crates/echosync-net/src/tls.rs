//! rustls/quinn configuration.
//!
//! Certificates are self-signed, so no chain is validated: the verifiers only
//! check that the peer owns the key of the certificate it presented (the TLS
//! handshake signature). Who that certificate belongs to is decided after the
//! handshake, by its fingerprint: pinned, or established by PIN pairing.

use crate::{Fingerprint, Identity, NetError};
use quinn::crypto::rustls::{QuicClientConfig, QuicServerConfig};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{verify_tls12_signature, verify_tls13_signature, CryptoProvider};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{DigitallySignedStruct, DistinguishedName, SignatureScheme};
use std::sync::Arc;
use std::time::Duration;

/// ALPN protocol id.
pub const ALPN: &[u8] = b"echosync/1";

/// ring keeps the Windows cross-build free of aws-lc (cmake + NASM). Its
/// provider has no post-quantum key exchange, hence the deprecation notice.
#[allow(deprecated)]
fn provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

#[derive(Debug)]
struct PeerKeyOnly(Arc<CryptoProvider>);

impl PeerKeyOnly {
    fn tls12(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }
    fn tls13(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }
    fn schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

impl ServerCertVerifier for PeerKeyOnly {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        m: &[u8],
        c: &CertificateDer<'_>,
        d: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.tls12(m, c, d)
    }
    fn verify_tls13_signature(
        &self,
        m: &[u8],
        c: &CertificateDer<'_>,
        d: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.tls13(m, c, d)
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.schemes()
    }
}

impl ClientCertVerifier for PeerKeyOnly {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }
    fn verify_client_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _now: UnixTime,
    ) -> Result<ClientCertVerified, rustls::Error> {
        Ok(ClientCertVerified::assertion())
    }
    fn client_auth_mandatory(&self) -> bool {
        true
    }
    fn verify_tls12_signature(
        &self,
        m: &[u8],
        c: &CertificateDer<'_>,
        d: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.tls12(m, c, d)
    }
    fn verify_tls13_signature(
        &self,
        m: &[u8],
        c: &CertificateDer<'_>,
        d: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.tls13(m, c, d)
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.schemes()
    }
}

fn cert_and_key(id: &Identity) -> (Vec<CertificateDer<'static>>, PrivateKeyDer<'static>) {
    (
        vec![CertificateDer::from(id.cert_der.clone())],
        PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(id.key_der.clone())),
    )
}

/// quinn's default ceiling for MTU discovery, as a UDP payload: no QUIC
/// datagram can be larger.
pub(crate) const MAX_UDP_PAYLOAD: usize = 1452;

/// Datagram send buffer of a receiver, which sends no audio.
pub(crate) const RECEIVER_SEND_BUFFER: usize = 32 * 1024;

fn transport(datagram_send_buffer: usize) -> Arc<quinn::TransportConfig> {
    let mut t = quinn::TransportConfig::default();
    t.max_idle_timeout(Some(
        Duration::from_secs(10)
            .try_into()
            .expect("valid idle timeout"),
    ));
    t.keep_alive_interval(Some(Duration::from_secs(1)));
    // 1280 B (the IPv6 minimum) fits a 3 ms raw f32 frame in one datagram
    // from the first packet; MTU discovery raises it further on Ethernet.
    t.initial_mtu(1280);
    t.datagram_receive_buffer_size(Some(1 << 20));
    // Audio that cannot leave soon is stale: past this size quinn drops the
    // oldest queued datagrams instead of queueing latency. Senders size it
    // from their bitrate (see `audio_send_buffer`).
    t.datagram_send_buffer_size(datagram_send_buffer);
    t.max_concurrent_uni_streams(0u8.into());
    t.max_concurrent_bidi_streams(1u8.into());
    Arc::new(t)
}

pub(crate) fn client_config(
    id: &Identity,
    datagram_send_buffer: usize,
) -> Result<quinn::ClientConfig, NetError> {
    let (certs, key) = cert_and_key(id);
    let provider = provider();
    let mut tls = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(tls_err)?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(PeerKeyOnly(provider)))
        .with_client_auth_cert(certs, key)
        .map_err(tls_err)?;
    tls.alpn_protocols = vec![ALPN.to_vec()];
    let mut cfg =
        quinn::ClientConfig::new(Arc::new(QuicClientConfig::try_from(tls).map_err(tls_err)?));
    cfg.transport_config(transport(datagram_send_buffer));
    Ok(cfg)
}

pub(crate) fn server_config(id: &Identity) -> Result<quinn::ServerConfig, NetError> {
    let (certs, key) = cert_and_key(id);
    let provider = provider();
    let mut tls = rustls::ServerConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(tls_err)?
        .with_client_cert_verifier(Arc::new(PeerKeyOnly(provider)))
        .with_single_cert(certs, key)
        .map_err(tls_err)?;
    tls.alpn_protocols = vec![ALPN.to_vec()];
    let mut cfg = quinn::ServerConfig::with_crypto(Arc::new(
        QuicServerConfig::try_from(tls).map_err(tls_err)?,
    ));
    cfg.transport_config(transport(RECEIVER_SEND_BUFFER));
    Ok(cfg)
}

fn tls_err(e: impl std::fmt::Display) -> NetError {
    NetError::Config(format!("TLS setup: {e}"))
}

/// Fingerprint of the certificate the peer proved it owns.
pub(crate) fn peer_fingerprint(conn: &quinn::Connection) -> Result<Fingerprint, NetError> {
    let certs = conn
        .peer_identity()
        .and_then(|any| any.downcast::<Vec<CertificateDer<'static>>>().ok())
        .ok_or_else(|| NetError::Protocol("peer presented no certificate".into()))?;
    let leaf = certs
        .first()
        .ok_or_else(|| NetError::Protocol("peer presented no certificate".into()))?;
    Ok(Fingerprint::of_cert(leaf))
}
