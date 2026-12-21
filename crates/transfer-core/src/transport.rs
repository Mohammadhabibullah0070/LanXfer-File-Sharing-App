use std::net::SocketAddr;
use std::sync::Arc;

use quinn::crypto::rustls::{QuicClientConfig, QuicServerConfig};
use quinn::{ClientConfig, Endpoint, ServerConfig};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, Error as RustlsError, SignatureScheme};

use crate::identity::{DeviceIdentity, fingerprint_of_cert};
use crate::{ALPN_PROTOCOL, CoreError, Result};

/// Build a Quinn server endpoint using TLS 1.3 and `ring`.
pub fn bind_server(bind_addr: SocketAddr, identity: &DeviceIdentity) -> Result<Endpoint> {
    ensure_ring_provider();
    let mut tls_cfg = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(identity.cert_chain(), identity.private_key())
        .map_err(|e| CoreError::Tls(format!("server TLS config failed: {e}")))?;
    tls_cfg.alpn_protocols = vec![ALPN_PROTOCOL.to_vec()];

    let quic_tls = QuicServerConfig::try_from(tls_cfg)
        .map_err(|e| CoreError::Tls(format!("QUIC server TLS failed: {e}")))?;
    let server_cfg = ServerConfig::with_crypto(Arc::new(quic_tls));
    let endpoint = Endpoint::server(server_cfg, bind_addr)
        .map_err(|e| CoreError::Transport(format!("bind {bind_addr} failed: {e}")))?;
    Ok(endpoint)
}

/// Build a Quinn client endpoint pinning an expected server certificate fingerprint.
/// When `expected_fp` is `None`, the caller must obtain explicit user consent out-of-band
/// (used only during initial Phase 2 spike discovery before pairing).
pub fn bind_client(expected_fp: Option<[u8; 32]>) -> Result<Endpoint> {
    ensure_ring_provider();
    let verifier = Arc::new(PinnedFingerprintVerifier { expected_fp });
    let mut tls_cfg = rustls::ClientConfig::builder()
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();
    tls_cfg.alpn_protocols = vec![ALPN_PROTOCOL.to_vec()];

    let quic_tls = QuicClientConfig::try_from(tls_cfg)
        .map_err(|e| CoreError::Tls(format!("QUIC client TLS failed: {e}")))?;
    let client_cfg = ClientConfig::new(Arc::new(quic_tls));

    let mut endpoint = Endpoint::client(SocketAddr::from(([0, 0, 0, 0], 0)))
        .map_err(|e| CoreError::Transport(format!("client bind failed: {e}")))?;
    endpoint.set_default_client_config(client_cfg);
    Ok(endpoint)
}

fn ensure_ring_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

#[derive(Debug)]
struct PinnedFingerprintVerifier {
    expected_fp: Option<[u8; 32]>,
}

impl ServerCertVerifier for PinnedFingerprintVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, RustlsError> {
        let actual = fingerprint_of_cert(end_entity.as_ref());
        if let Some(expected) = self.expected_fp
            && actual != expected
        {
            return Err(RustlsError::General(
                "peer certificate fingerprint mismatch (possible identity change or MITM)".into(),
            ));
        }
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, RustlsError> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &rustls::crypto::ring::default_provider().signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, RustlsError> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &rustls::crypto::ring::default_provider().signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        rustls::crypto::ring::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}
