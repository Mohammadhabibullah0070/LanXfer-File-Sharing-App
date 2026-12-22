use std::fmt;
use std::net::SocketAddr;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use subtle::ConstantTimeEq;
use zeroize::Zeroize;

use crate::identity::{parse_fingerprint_hex, to_hex};
use crate::{CoreError, Result};

/// Default lifetime of a QR / 4-digit code pairing session (10 minutes = 600 seconds).
pub const DEFAULT_PAIR_TTL_SECS: u64 = 600;

/// Generate a cryptographically random 4-digit pairing code (e.g. `"4829"`).
pub fn generate_pin_4() -> Result<String> {
    let mut raw = [0u8; 4];
    getrandom::fill(&mut raw).map_err(|e| CoreError::Tls(format!("CSPRNG failed: {e}")))?;
    let val = u32::from_le_bytes(raw) % 10_000;
    Ok(format!("{val:04}"))
}

/// Single-use high-entropy pairing token (128 bits), redacted in logs and zeroized on drop.
#[derive(Clone, Zeroize)]
#[zeroize(drop)]
pub struct PairingToken {
    bytes: [u8; 16],
}

impl fmt::Debug for PairingToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PairingToken(<redacted>)")
    }
}

impl PairingToken {
    /// Generate a fresh 128-bit token using the OS CSPRNG (`getrandom`).
    pub fn generate() -> Result<Self> {
        let mut bytes = [0u8; 16];
        getrandom::fill(&mut bytes)
            .map_err(|e| CoreError::Tls(format!("CSPRNG failed: {e}")))?;
        Ok(Self { bytes })
    }

    /// Derive a 128-bit pairing token deterministically from a 4-digit PIN via BLAKE3.
    pub fn from_pin(pin: &str) -> Result<Self> {
        let trimmed = pin.trim();
        if trimmed.len() != 4 || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
            return Err(CoreError::Protocol("pairing code must be exactly 4 digits".into()));
        }
        let derived = blake3::derive_key("lanxfer-pair-pin-v1", trimmed.as_bytes());
        let mut bytes = [0u8; 16];
        bytes.copy_from_slice(&derived[..16]);
        Ok(Self { bytes })
    }

    pub fn from_hex(hex: &str) -> Result<Self> {
        if hex.len() != 32 {
            return Err(CoreError::Protocol("pairing token must be 32 hex chars".into()));
        }
        let mut bytes = [0u8; 16];
        for i in 0..16 {
            bytes[i] = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16)
                .map_err(|e| CoreError::Protocol(format!("invalid pairing token hex: {e}")))?;
        }
        Ok(Self { bytes })
    }

    pub fn to_hex_secret(&self) -> String {
        to_hex(&self.bytes)
    }

    /// Constant-time equality check to resist timing side channels.
    pub fn constant_time_eq(&self, other: &Self) -> bool {
        self.bytes.ct_eq(&other.bytes).into()
    }
}

/// QR-code pairing invitation encoded as compact JSON (never logged with token intact).
#[derive(Clone, Serialize, Deserialize)]
pub struct QrPairingOffer {
    pub version: u8,
    pub device_name: String,
    pub os_type: String,
    pub fingerprint_hex: String,
    pub addrs: Vec<SocketAddr>,
    pub token_hex: String,
    pub expires_at_unix: u64,
}

impl fmt::Debug for QrPairingOffer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("QrPairingOffer")
            .field("version", &self.version)
            .field("device_name", &self.device_name)
            .field("os_type", &self.os_type)
            .field("fingerprint_hex", &self.fingerprint_hex)
            .field("addrs", &self.addrs)
            .field("token_hex", &"<redacted>")
            .field("expires_at_unix", &self.expires_at_unix)
            .finish()
    }
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

impl QrPairingOffer {
    pub fn create(
        device_name: &str,
        fingerprint: &[u8; 32],
        addrs: Vec<SocketAddr>,
        ttl_secs: u64,
    ) -> Result<(Self, PairingToken)> {
        let token = PairingToken::generate()?;
        let offer = Self {
            version: 1,
            device_name: device_name.chars().take(64).collect(),
            os_type: std::env::consts::OS.to_owned(),
            fingerprint_hex: to_hex(fingerprint),
            addrs,
            token_hex: token.to_hex_secret(),
            expires_at_unix: now_unix().saturating_add(ttl_secs),
        };
        Ok((offer, token))
    }

    /// Create a pairing offer backed by a simple 4-digit PIN (default 10-min TTL).
    pub fn create_with_pin(
        device_name: &str,
        fingerprint: &[u8; 32],
        addrs: Vec<SocketAddr>,
        ttl_secs: u64,
    ) -> Result<(Self, PairingToken, String)> {
        let pin = generate_pin_4()?;
        let token = PairingToken::from_pin(&pin)?;
        let offer = Self {
            version: 1,
            device_name: device_name.chars().take(64).collect(),
            os_type: std::env::consts::OS.to_owned(),
            fingerprint_hex: to_hex(fingerprint),
            addrs,
            token_hex: token.to_hex_secret(),
            expires_at_unix: now_unix().saturating_add(ttl_secs),
        };
        Ok((offer, token, pin))
    }

    /// Encode as a compact `lanxfer://pair?...` URI for fast, low-density QR scanning.
    pub fn encode_compact_qr(&self, pin: &str) -> String {
        let addr = self
            .addrs
            .iter()
            .find(|a| a.is_ipv4())
            .or_else(|| self.addrs.first())
            .map(|a| a.to_string())
            .unwrap_or_default();
        let safe_name: String = self
            .device_name
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_' || *c == ' ')
            .take(32)
            .collect::<String>()
            .replace(' ', "_");
        format!(
            "lanxfer://pair?c={}&a={}&f={}&e={}&n={}",
            pin.trim(),
            addr,
            self.fingerprint_hex,
            self.expires_at_unix,
            safe_name
        )
    }

    pub fn encode_qr_payload(&self) -> Result<String> {
        Ok(serde_json::to_string(self)?)
    }

    /// Parse either a compact `lanxfer://pair?...` URI or a legacy JSON offer.
    pub fn parse_qr_payload(raw: &str) -> Result<Self> {
        let trimmed = raw.trim();
        if trimmed.len() > 4096 {
            return Err(CoreError::LimitExceeded("QR pairing payload too large".into()));
        }
        if let Some(query) = trimmed.strip_prefix("lanxfer://pair?") {
            let mut pin = "";
            let mut addr_str = "";
            let mut fp_hex = "";
            let mut exp_str = "";
            let mut name = "LanXfer Device";
            for part in query.split('&') {
                if let Some((k, v)) = part.split_once('=') {
                    match k {
                        "c" => pin = v,
                        "a" => addr_str = v,
                        "f" => fp_hex = v,
                        "e" => exp_str = v,
                        "n" if !v.is_empty() => name = v,
                        _ => {}
                    }
                }
            }
            let token = PairingToken::from_pin(pin)?;
            let _ = parse_fingerprint_hex(fp_hex)?;
            let expires_at_unix = exp_str
                .parse::<u64>()
                .map_err(|_| CoreError::Protocol("invalid expiry in QR code".into()))?;
            let addrs = if addr_str.is_empty() {
                Vec::new()
            } else {
                vec![addr_str
                    .parse::<SocketAddr>()
                    .map_err(|_| CoreError::Protocol("invalid address in QR code".into()))?]
            };
            return Ok(Self {
                version: 1,
                device_name: name.replace('_', " "),
                os_type: "lan".to_owned(),
                fingerprint_hex: fp_hex.to_owned(),
                addrs,
                token_hex: token.to_hex_secret(),
                expires_at_unix,
            });
        }
        let offer: Self = serde_json::from_str(trimmed)?;
        if offer.version != 1 {
            return Err(CoreError::Protocol(format!(
                "unsupported QR pairing version {}",
                offer.version
            )));
        }
        let _ = parse_fingerprint_hex(&offer.fingerprint_hex)?;
        let _ = PairingToken::from_hex(&offer.token_hex)?;
        Ok(offer)
    }

    pub fn verify_not_expired(&self) -> Result<()> {
        if now_unix() > self.expires_at_unix {
            return Err(CoreError::Protocol("pairing QR code has expired".into()));
        }
        Ok(())
    }

    pub fn verify_token(&self, expected: &PairingToken) -> Result<()> {
        self.verify_not_expired()?;
        let presented = PairingToken::from_hex(&self.token_hex)?;
        if !presented.constant_time_eq(expected) {
            return Err(CoreError::Tls("invalid pairing token".into()));
        }
        Ok(())
    }
}

/// Initiator side of the live QR pairing handshake over an encrypted TLS 1.3 stream.
/// On acceptance, persists the responder's pinned certificate into `store`.
#[allow(clippy::too_many_arguments)]
pub async fn send_pair_request_stream<W, R>(
    send: &mut W,
    recv: &mut R,
    local_id: &crate::identity::DeviceIdentity,
    local_name: &str,
    peer_addr: &str,
    token: &PairingToken,
    store: &crate::store::TransferStore,
) -> Result<String>
where
    W: tokio::io::AsyncWrite + Unpin,
    R: tokio::io::AsyncRead + Unpin,
{
    use crate::protocol::{ControlMessage, read_frame, write_frame};

    write_frame(
        send,
        &ControlMessage::PairRequest {
            device_id: local_id.fingerprint_hex(),
            device_name: local_name.to_owned(),
            os_type: std::env::consts::OS.to_owned(),
            cert_der: local_id.cert_der.clone(),
            token_hex: token.to_hex_secret(),
        },
    )
    .await?;

    match read_frame(recv).await? {
        ControlMessage::PairResult {
            accepted: true,
            device_id,
            device_name,
            os_type,
            cert_der,
            ..
        } => {
            store.pair_device(&device_id, &device_name, &os_type, &cert_der, Some(peer_addr))?;
            Ok(device_id)
        }
        ControlMessage::PairResult {
            accepted: false,
            reason,
            ..
        } => Err(CoreError::Tls(format!("pairing rejected: {reason}"))),
        other => Err(CoreError::Protocol(format!(
            "expected PairResult, got {other:?}"
        ))),
    }
}

/// Responder side of the live QR pairing handshake over an encrypted TLS 1.3 stream.
/// Enforces sliding-window rate limiting, token expiry, constant-time token compare,
/// and persists the paired initiator into `store`.
#[allow(clippy::too_many_arguments)]
pub async fn handle_pair_request_stream<W, R>(
    send: &mut W,
    recv: &mut R,
    local_id: &crate::identity::DeviceIdentity,
    local_name: &str,
    peer_addr: &str,
    expected_token: &PairingToken,
    expires_at_unix: u64,
    store: &crate::store::TransferStore,
) -> Result<String>
where
    W: tokio::io::AsyncWrite + Unpin,
    R: tokio::io::AsyncRead + Unpin,
{
    use crate::protocol::{ControlMessage, read_frame, write_frame};

    store.check_pairing_rate_limit(peer_addr)?;

    let (device_id, device_name, os_type, cert_der, token_hex) = match read_frame(recv).await? {
        ControlMessage::PairRequest {
            device_id,
            device_name,
            os_type,
            cert_der,
            token_hex,
        } => (device_id, device_name, os_type, cert_der, token_hex),
        other => {
            return Err(CoreError::Protocol(format!(
                "expected PairRequest, got {other:?}"
            )));
        }
    };

    let expired = now_unix() > expires_at_unix;
    let presented = PairingToken::from_hex(&token_hex).ok();
    let token_ok = !expired
        && presented
            .as_ref()
            .is_some_and(|p| p.constant_time_eq(expected_token));

    // Confirm presented cert matches claimed device_id fingerprint.
    let cert_fp = crate::identity::to_hex(&crate::identity::fingerprint_of_cert(&cert_der));
    let id_ok = cert_fp == device_id;

    if !token_ok || !id_ok {
        store.record_pairing_attempt(peer_addr, false)?;
        let reason = if expired {
            "pairing token expired"
        } else if !id_ok {
            "certificate fingerprint does not match device_id"
        } else {
            "invalid pairing token"
        };
        let _ = write_frame(
            send,
            &ControlMessage::PairResult {
                accepted: false,
                device_id: local_id.fingerprint_hex(),
                device_name: local_name.to_owned(),
                os_type: std::env::consts::OS.to_owned(),
                cert_der: local_id.cert_der.clone(),
                reason: reason.to_owned(),
            },
        )
        .await;
        return Err(CoreError::Tls(reason.to_owned()));
    }

    store.record_pairing_attempt(peer_addr, true)?;
    store.pair_device(&device_id, &device_name, &os_type, &cert_der, Some(peer_addr))?;

    write_frame(
        send,
        &ControlMessage::PairResult {
            accepted: true,
            device_id: local_id.fingerprint_hex(),
            device_name: local_name.to_owned(),
            os_type: std::env::consts::OS.to_owned(),
            cert_der: local_id.cert_der.clone(),
            reason: "ok".into(),
        },
    )
    .await?;

    Ok(device_id)
}

/// Complete a pairing handshake when `PairRequest` has already been read by a dispatcher.
#[allow(clippy::too_many_arguments)]
pub async fn handle_pair_after_request<W>(
    send: &mut W,
    local_id: &crate::identity::DeviceIdentity,
    local_name: &str,
    peer_addr: &str,
    expected_token: &PairingToken,
    expires_at_unix: u64,
    store: &crate::store::TransferStore,
    device_id: String,
    device_name: String,
    os_type: String,
    cert_der: Vec<u8>,
    token_hex: String,
) -> Result<String>
where
    W: tokio::io::AsyncWrite + Unpin,
{
    use crate::protocol::{ControlMessage, write_frame};

    store.check_pairing_rate_limit(peer_addr)?;
    let expired = now_unix() > expires_at_unix;
    let presented = PairingToken::from_hex(&token_hex).ok();
    let token_ok = !expired
        && presented
            .as_ref()
            .is_some_and(|p| p.constant_time_eq(expected_token));
    let cert_fp = crate::identity::to_hex(&crate::identity::fingerprint_of_cert(&cert_der));
    let id_ok = cert_fp == device_id;

    if !token_ok || !id_ok {
        store.record_pairing_attempt(peer_addr, false)?;
        let reason = if expired {
            "pairing token expired"
        } else if !id_ok {
            "certificate fingerprint does not match device_id"
        } else {
            "invalid pairing token"
        };
        let _ = write_frame(
            send,
            &ControlMessage::PairResult {
                accepted: false,
                device_id: local_id.fingerprint_hex(),
                device_name: local_name.to_owned(),
                os_type: std::env::consts::OS.to_owned(),
                cert_der: local_id.cert_der.clone(),
                reason: reason.to_owned(),
            },
        )
        .await;
        return Err(CoreError::Tls(reason.to_owned()));
    }

    store.record_pairing_attempt(peer_addr, true)?;
    store.pair_device(&device_id, &device_name, &os_type, &cert_der, Some(peer_addr))?;

    write_frame(
        send,
        &ControlMessage::PairResult {
            accepted: true,
            device_id: local_id.fingerprint_hex(),
            device_name: local_name.to_owned(),
            os_type: std::env::consts::OS.to_owned(),
            cert_der: local_id.cert_der.clone(),
            reason: "ok".into(),
        },
    )
    .await?;

    Ok(device_id)
}
