use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::store::TransferStore;
use crate::{CoreError, Result};

/// Maximum failed pairing attempts allowed within `PAIR_RATE_WINDOW_SECS` before lockout.
pub const MAX_PAIR_FAILURES_PER_WINDOW: i64 = 5;
/// Sliding window for pairing rate limiting (5 minutes).
pub const PAIR_RATE_WINDOW_SECS: i64 = 300;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrustedDevice {
    pub device_id: String,
    pub display_name: String,
    pub os_type: String,
    pub public_key_der: Vec<u8>,
    pub first_paired_at: i64,
    pub last_seen_at: i64,
    pub last_addr: Option<String>,
    pub revoked: bool,
    pub key_changed_at: Option<i64>,
}

/// Outcome of verifying a connecting peer's certificate fingerprint against the trust store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PeerTrustStatus {
    /// Device is paired, active, and certificate matches the pinned fingerprint.
    Trusted,
    /// Unknown device; requires explicit pairing or user approval.
    Unknown,
    /// Device was previously revoked by the user; must be rejected or explicitly re-paired.
    Revoked,
    /// WARNING: Known device ID presented a DIFFERENT public key/certificate!
    KeyChanged {
        expected_fp: String,
        actual_fp: String,
    },
}

fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

impl TransferStore {
    /// Save or explicitly re-pair a trusted device with its pinned certificate DER.
    pub fn pair_device(
        &self,
        device_id: &str,
        display_name: &str,
        os_type: &str,
        cert_der: &[u8],
        addr: Option<&str>,
    ) -> Result<()> {
        let now = now_unix_secs();
        let conn = self.lock_conn()?;
        conn.execute(
            "INSERT INTO trusted_devices (
                 device_id, display_name, os_type, public_key_der,
                 first_paired_at, last_seen_at, last_addr, revoked, key_changed_at
             )
             VALUES (?1, ?2, ?3, ?4, ?5, ?5, ?6, 0, NULL)
             ON CONFLICT(device_id) DO UPDATE SET
                 display_name = excluded.display_name,
                 os_type = excluded.os_type,
                 public_key_der = excluded.public_key_der,
                 last_seen_at = excluded.last_seen_at,
                 last_addr = COALESCE(excluded.last_addr, last_addr),
                 revoked = 0,
                 key_changed_at = NULL",
            params![device_id, display_name, os_type, cert_der, now, addr],
        )?;
        Ok(())
    }

    /// Check whether a connecting peer matches the pinned certificate for `device_id`.
    pub fn check_peer_trust(&self, device_id: &str, presented_cert_der: &[u8]) -> Result<PeerTrustStatus> {
        let conn = self.lock_conn()?;
        let row: Option<(Vec<u8>, i64)> = conn
            .query_row(
                "SELECT public_key_der, revoked FROM trusted_devices WHERE device_id = ?1",
                params![device_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;

        let Some((pinned_der, revoked)) = row else {
            return Ok(PeerTrustStatus::Unknown);
        };
        if revoked != 0 {
            return Ok(PeerTrustStatus::Revoked);
        }

        let expected = *blake3::hash(&pinned_der).as_bytes();
        let actual = *blake3::hash(presented_cert_der).as_bytes();
        if expected != actual {
            let now = now_unix_secs();
            let _ = conn.execute(
                "UPDATE trusted_devices SET key_changed_at = ?2 WHERE device_id = ?1",
                params![device_id, now],
            );
            return Ok(PeerTrustStatus::KeyChanged {
                expected_fp: crate::identity::to_hex(&expected),
                actual_fp: crate::identity::to_hex(&actual),
            });
        }
        Ok(PeerTrustStatus::Trusted)
    }

    /// Revoke a trusted device (immediately prevents future trusted connections).
    pub fn revoke_device(&self, device_id: &str) -> Result<bool> {
        let changed = self.lock_conn()?.execute(
            "UPDATE trusted_devices SET revoked = 1 WHERE device_id = ?1",
            params![device_id],
        )?;
        Ok(changed > 0)
    }

    /// List all trusted devices (including revoked if requested).
    pub fn list_trusted_devices(&self, include_revoked: bool) -> Result<Vec<TrustedDevice>> {
        let conn = self.lock_conn()?;
        let sql = if include_revoked {
            "SELECT device_id, display_name, os_type, public_key_der, first_paired_at, last_seen_at, last_addr, revoked, key_changed_at
             FROM trusted_devices ORDER BY last_seen_at DESC"
        } else {
            "SELECT device_id, display_name, os_type, public_key_der, first_paired_at, last_seen_at, last_addr, revoked, key_changed_at
             FROM trusted_devices WHERE revoked = 0 ORDER BY last_seen_at DESC"
        };
        let mut stmt = conn.prepare(sql)?;
        let rows = stmt.query_map([], |r| {
            Ok(TrustedDevice {
                device_id: r.get(0)?,
                display_name: r.get(1)?,
                os_type: r.get(2)?,
                public_key_der: r.get(3)?,
                first_paired_at: r.get(4)?,
                last_seen_at: r.get(5)?,
                last_addr: r.get(6)?,
                revoked: r.get::<_, i64>(7)? != 0,
                key_changed_at: r.get(8)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Record a pairing attempt for sliding-window rate limiting.
    pub fn record_pairing_attempt(&self, peer_addr: &str, succeeded: bool) -> Result<()> {
        let now = now_unix_secs();
        self.lock_conn()?.execute(
            "INSERT INTO pairing_attempts (peer_addr, attempted_at, succeeded) VALUES (?1, ?2, ?3)",
            params![peer_addr, now, i64::from(u8::from(succeeded))],
        )?;
        Ok(())
    }

    /// Return `Err(CoreError::LimitExceeded)` if `peer_addr` exceeded failed pairing attempts.
    pub fn check_pairing_rate_limit(&self, peer_addr: &str) -> Result<()> {
        let cutoff = now_unix_secs() - PAIR_RATE_WINDOW_SECS;
        let failures: i64 = self.lock_conn()?.query_row(
            "SELECT COUNT(*) FROM pairing_attempts
             WHERE peer_addr = ?1 AND succeeded = 0 AND attempted_at >= ?2",
            params![peer_addr, cutoff],
            |r| r.get(0),
        )?;
        if failures >= MAX_PAIR_FAILURES_PER_WINDOW {
            return Err(CoreError::LimitExceeded(format!(
                "pairing rate limit exceeded for {peer_addr} ({failures} failed attempts in {}s)",
                PAIR_RATE_WINDOW_SECS
            )));
        }
        Ok(())
    }
}
