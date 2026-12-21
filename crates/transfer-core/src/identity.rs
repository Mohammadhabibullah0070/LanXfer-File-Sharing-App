use std::fmt;

use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};

use crate::{CoreError, Result};

/// Persistent device identity backed by a self-signed Ed25519 certificate.
#[derive(Clone)]
pub struct DeviceIdentity {
    pub cert_der: Vec<u8>,
    pub key_pkcs8_der: Vec<u8>,
    pub fingerprint: [u8; 32],
}

impl fmt::Debug for DeviceIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeviceIdentity")
            .field("fingerprint_hex", &self.fingerprint_hex())
            .field("key_pkcs8_der", &"<redacted>")
            .finish()
    }
}

impl DeviceIdentity {
    /// Generate a fresh Ed25519 self-signed identity certificate.
    pub fn generate(common_name: &str) -> Result<Self> {
        let certified = rcgen::generate_simple_self_signed(vec![common_name.to_owned()])
            .map_err(|e| CoreError::Tls(format!("rcgen failed: {e}")))?;
        let cert_der = certified.cert.der().to_vec();
        let key_pkcs8_der = certified.signing_key.serialize_der();
        let fingerprint = fingerprint_of_cert(&cert_der);
        Ok(Self {
            cert_der,
            key_pkcs8_der,
            fingerprint,
        })
    }

    pub fn fingerprint_hex(&self) -> String {
        to_hex(&self.fingerprint)
    }

    pub fn cert_chain(&self) -> Vec<CertificateDer<'static>> {
        vec![CertificateDer::from(self.cert_der.clone())]
    }

    pub fn private_key(&self) -> PrivateKeyDer<'static> {
        PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(self.key_pkcs8_der.clone()))
    }
}

/// Compute BLAKE3 fingerprint of a DER-encoded X.509 certificate.
pub fn fingerprint_of_cert(cert_der: &[u8]) -> [u8; 32] {
    *blake3::hash(cert_der).as_bytes()
}

pub fn to_hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

pub fn parse_fingerprint_hex(hex: &str) -> Result<[u8; 32]> {
    if hex.len() != 64 {
        return Err(CoreError::Tls(format!(
            "expected 64-char hex fingerprint, got {}",
            hex.len()
        )));
    }
    let mut out = [0u8; 32];
    for i in 0..32 {
        let byte = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16)
            .map_err(|e| CoreError::Tls(format!("invalid hex fingerprint: {e}")))?;
        out[i] = byte;
    }
    Ok(out)
}
