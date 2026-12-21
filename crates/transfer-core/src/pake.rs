//! Optional PIN-based pairing using SPAKE2 (`spake2 = "0.4"`).
//!
//! # Security Audit Note
//! Per ADR-008 and the RustCrypto `spake2` documentation, the `spake2` crate has
//! **not** received an independent third-party security audit. High-entropy QR code
//! pairing remains the recommended default. Always pair over TLS 1.3 and enforce
//! strict rate limiting (`TransferStore::check_pairing_rate_limit`) and short TTLs.

use spake2::{Ed25519Group, Identity, Password, Spake2};
use subtle::ConstantTimeEq;
use zeroize::Zeroize;

use crate::{CoreError, Result};

const ID_INITIATOR: &[u8] = b"lanxfer-pair-initiator-v1";
const ID_RESPONDER: &[u8] = b"lanxfer-pair-responder-v1";

/// Derived shared key material from a completed SPAKE2 exchange (zeroized on drop).
#[derive(Zeroize)]
#[zeroize(drop)]
pub struct PakeSharedKey {
    bytes: Vec<u8>,
}

impl PakeSharedKey {
    /// Compute a confirmation tag bound to a role label for explicit key confirmation.
    pub fn confirmation_tag(&self, role: &[u8]) -> [u8; 32] {
        let mut h = blake3::Hasher::new();
        h.update(b"lanxfer-pake-confirm-v1");
        h.update(role);
        h.update(&self.bytes);
        *h.finalize().as_bytes()
    }

    pub fn verify_tag(&self, role: &[u8], presented: &[u8; 32]) -> bool {
        let expected = self.confirmation_tag(role);
        expected.ct_eq(presented).into()
    }

    pub fn matches(&self, other: &Self) -> bool {
        self.bytes.ct_eq(&other.bytes).into()
    }
}

/// Active SPAKE2 handshake state (single-use).
pub struct PakeSession {
    state: Spake2<Ed25519Group>,
}

impl PakeSession {
    /// Start an initiator (client) SPAKE2 handshake with a user-entered PIN.
    /// Returns the session and the outbound message bytes to send over TLS 1.3.
    pub fn start_initiator(pin: &str) -> Result<(Self, Vec<u8>)> {
        validate_pin(pin)?;
        let (state, msg) = Spake2::<Ed25519Group>::start_a(
            &Password::new(pin.as_bytes()),
            &Identity::new(ID_INITIATOR),
            &Identity::new(ID_RESPONDER),
        );
        Ok((Self { state }, msg))
    }

    /// Start a responder (host) SPAKE2 handshake with the displayed PIN.
    /// Returns the session and the outbound message bytes to send over TLS 1.3.
    pub fn start_responder(pin: &str) -> Result<(Self, Vec<u8>)> {
        validate_pin(pin)?;
        let (state, msg) = Spake2::<Ed25519Group>::start_b(
            &Password::new(pin.as_bytes()),
            &Identity::new(ID_INITIATOR),
            &Identity::new(ID_RESPONDER),
        );
        Ok((Self { state }, msg))
    }

    /// Complete the handshake with the peer's SPAKE2 message bytes.
    pub fn finish(self, peer_msg: &[u8]) -> Result<PakeSharedKey> {
        let key = self
            .state
            .finish(peer_msg)
            .map_err(|_| CoreError::Tls("SPAKE2 key exchange failed".into()))?;
        Ok(PakeSharedKey { bytes: key })
    }
}

fn validate_pin(pin: &str) -> Result<()> {
    if pin.len() < 6 || pin.len() > 32 {
        return Err(CoreError::Protocol(
            "pairing PIN must be between 6 and 32 characters".into(),
        ));
    }
    Ok(())
}
