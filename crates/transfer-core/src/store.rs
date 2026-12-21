use std::path::Path;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::manifest::{EntryKind, ManifestEntry};
use crate::{CoreError, Result};

const SCHEMA_VERSION: i64 = 2;

/// Summary row for transfer history UI / CLI.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransferRecord {
    pub transfer_id: String,
    pub direction: String,
    pub peer_id: String,
    pub state: String,
    pub total_files: u64,
    pub total_bytes: u64,
    pub bytes_verified: u64,
    pub updated_at: i64,
    pub error_message: Option<String>,
}

fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Thread-safe SQLite WAL checkpoint & history store matching `ARCHITECTURE.md`.
pub struct TransferStore {
    conn: Mutex<Connection>,
}

impl TransferStore {
    pub fn open(path: &Path) -> Result<Self> {
        let conn = Connection::open(path)?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA foreign_keys = ON;
             PRAGMA synchronous = NORMAL;

             CREATE TABLE IF NOT EXISTS schema_meta (
                 version INTEGER PRIMARY KEY
             );

             CREATE TABLE IF NOT EXISTS trusted_devices (
                 device_id       TEXT PRIMARY KEY,
                 display_name    TEXT NOT NULL,
                 os_type         TEXT NOT NULL,
                 public_key_der  BLOB NOT NULL,
                 first_paired_at INTEGER NOT NULL,
                 last_seen_at    INTEGER NOT NULL,
                 last_addr       TEXT,
                 revoked         INTEGER NOT NULL DEFAULT 0,
                 key_changed_at  INTEGER
             );

             CREATE TABLE IF NOT EXISTS transfers (
                 transfer_id     TEXT PRIMARY KEY,
                 direction       TEXT NOT NULL DEFAULT 'recv',
                 peer_id         TEXT NOT NULL DEFAULT 'unknown',
                 state           TEXT NOT NULL,
                 rel_path        TEXT NOT NULL DEFAULT '',
                 file_size       INTEGER NOT NULL DEFAULT 0,
                 total_files     INTEGER NOT NULL DEFAULT 1,
                 total_bytes     INTEGER NOT NULL DEFAULT 0,
                 bytes_verified  INTEGER NOT NULL DEFAULT 0,
                 chunk_size      INTEGER NOT NULL,
                 src_mtime_ns    INTEGER NOT NULL DEFAULT 0,
                 part_path       TEXT NOT NULL DEFAULT '',
                 final_path      TEXT NOT NULL DEFAULT '',
                 error_message   TEXT,
                 created_at      INTEGER NOT NULL DEFAULT 0,
                 updated_at      INTEGER NOT NULL DEFAULT 0,
                 completed_at    INTEGER
             );

             CREATE TABLE IF NOT EXISTS transfer_entries (
                 transfer_id     TEXT NOT NULL REFERENCES transfers(transfer_id) ON DELETE CASCADE,
                 entry_id        INTEGER NOT NULL,
                 kind            TEXT NOT NULL,
                 rel_path        TEXT NOT NULL,
                 size_bytes      INTEGER NOT NULL,
                 src_mtime_ns    INTEGER NOT NULL DEFAULT 0,
                 part_path       TEXT,
                 final_path      TEXT,
                 expected_blake3 BLOB,
                 actual_blake3   BLOB,
                 state           TEXT NOT NULL,
                 PRIMARY KEY (transfer_id, entry_id)
             );

             CREATE TABLE IF NOT EXISTS verified_chunks (
                 transfer_id     TEXT NOT NULL REFERENCES transfers(transfer_id) ON DELETE CASCADE,
                 entry_id        INTEGER NOT NULL DEFAULT 0,
                 chunk_index     INTEGER NOT NULL,
                 offset_bytes    INTEGER NOT NULL,
                 length_bytes    INTEGER NOT NULL,
                 chunk_blake3    BLOB NOT NULL,
                 verified_at     INTEGER NOT NULL DEFAULT 0,
                 PRIMARY KEY (transfer_id, entry_id, chunk_index)
             );

             CREATE TABLE IF NOT EXISTS pairing_attempts (
                 peer_addr       TEXT NOT NULL,
                 attempted_at    INTEGER NOT NULL,
                 succeeded       INTEGER NOT NULL
             );

             CREATE TABLE IF NOT EXISTS settings (
                 key             TEXT PRIMARY KEY,
                 value           TEXT NOT NULL
             );

             CREATE INDEX IF NOT EXISTS idx_transfers_state ON transfers(state, updated_at);
             CREATE INDEX IF NOT EXISTS idx_entries_state ON transfer_entries(transfer_id, state);",
        )?;
        conn.execute(
            "INSERT OR REPLACE INTO schema_meta (version) VALUES (?1)",
            params![SCHEMA_VERSION],
        )?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    pub(crate) fn lock_conn(&self) -> Result<std::sync::MutexGuard<'_, Connection>> {
        self.conn
            .lock()
            .map_err(|_| CoreError::Protocol("sqlite store mutex poisoned".into()))
    }

    // --- Single-file v0 helpers (Phase 2 compatibility) ---

    #[allow(clippy::too_many_arguments)]
    pub fn upsert_transfer(
        &self,
        transfer_id: &str,
        rel_path: &str,
        file_size: u64,
        chunk_size: u32,
        src_mtime_ns: i64,
        part_path: &str,
        final_path: &str,
        state: &str,
    ) -> Result<()> {
        let now = now_unix_secs();
        let size_i64 = i64::try_from(file_size).unwrap_or(i64::MAX);
        self.lock_conn()?.execute(
            "INSERT INTO transfers (
                 transfer_id, direction, peer_id, state, rel_path, file_size,
                 total_files, total_bytes, chunk_size, src_mtime_ns,
                 part_path, final_path, created_at, updated_at
             )
             VALUES (?1, 'recv', 'unknown', ?8, ?2, ?3, 1, ?3, ?4, ?5, ?6, ?7, ?9, ?9)
             ON CONFLICT(transfer_id) DO UPDATE SET
                 state = excluded.state,
                 src_mtime_ns = excluded.src_mtime_ns,
                 updated_at = excluded.updated_at",
            params![
                transfer_id,
                rel_path,
                size_i64,
                i64::from(chunk_size),
                src_mtime_ns,
                part_path,
                final_path,
                state,
                now
            ],
        )?;
        Ok(())
    }

    pub fn existing_src_mtime(&self, transfer_id: &str) -> Result<Option<i64>> {
        let mtime = self
            .lock_conn()?
            .query_row(
                "SELECT src_mtime_ns FROM transfers WHERE transfer_id = ?1",
                params![transfer_id],
                |row| row.get(0),
            )
            .optional()?;
        Ok(mtime)
    }

    pub fn clear_chunks(&self, transfer_id: &str) -> Result<()> {
        self.lock_conn()?.execute(
            "DELETE FROM verified_chunks WHERE transfer_id = ?1 AND entry_id = 0",
            params![transfer_id],
        )?;
        Ok(())
    }

    pub fn clear_entry_chunks(&self, transfer_id: &str, entry_id: u64) -> Result<()> {
        let eid = i64::try_from(entry_id).unwrap_or(i64::MAX);
        self.lock_conn()?.execute(
            "DELETE FROM verified_chunks WHERE transfer_id = ?1 AND entry_id = ?2",
            params![transfer_id, eid],
        )?;
        Ok(())
    }

    pub fn record_verified_chunk(
        &self,
        transfer_id: &str,
        chunk_index: u64,
        offset_bytes: u64,
        length_bytes: u32,
        chunk_blake3: &[u8; 32],
    ) -> Result<()> {
        self.record_entry_verified_chunk(
            transfer_id,
            0,
            chunk_index,
            offset_bytes,
            length_bytes,
            chunk_blake3,
        )
    }

    pub fn record_entry_verified_chunk(
        &self,
        transfer_id: &str,
        entry_id: u64,
        chunk_index: u64,
        offset_bytes: u64,
        length_bytes: u32,
        chunk_blake3: &[u8; 32],
    ) -> Result<()> {
        let now = now_unix_secs();
        let eid = i64::try_from(entry_id).unwrap_or(i64::MAX);
        let idx_i64 = i64::try_from(chunk_index).unwrap_or(i64::MAX);
        let off_i64 = i64::try_from(offset_bytes).unwrap_or(i64::MAX);
        self.lock_conn()?.execute(
            "INSERT OR REPLACE INTO verified_chunks (
                 transfer_id, entry_id, chunk_index, offset_bytes, length_bytes, chunk_blake3, verified_at
             )
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                transfer_id,
                eid,
                idx_i64,
                off_i64,
                i64::from(length_bytes),
                chunk_blake3.as_slice(),
                now
            ],
        )?;
        Ok(())
    }

    pub fn list_verified_chunks(&self, transfer_id: &str) -> Result<Vec<(u64, u64, u32, [u8; 32])>> {
        self.list_entry_verified_chunks(transfer_id, 0)
    }

    pub fn list_entry_verified_chunks(
        &self,
        transfer_id: &str,
        entry_id: u64,
    ) -> Result<Vec<(u64, u64, u32, [u8; 32])>> {
        let eid = i64::try_from(entry_id).unwrap_or(i64::MAX);
        let conn = self.lock_conn()?;
        let mut stmt = conn.prepare(
            "SELECT chunk_index, offset_bytes, length_bytes, chunk_blake3
             FROM verified_chunks
             WHERE transfer_id = ?1 AND entry_id = ?2
             ORDER BY chunk_index ASC",
        )?;
        let rows = stmt.query_map(params![transfer_id, eid], |row| {
            let idx: i64 = row.get(0)?;
            let off: i64 = row.get(1)?;
            let len: i64 = row.get(2)?;
            let hash_vec: Vec<u8> = row.get(3)?;
            let mut hash = [0u8; 32];
            if hash_vec.len() == 32 {
                hash.copy_from_slice(&hash_vec);
            }
            Ok((
                u64::try_from(idx).unwrap_or(0),
                u64::try_from(off).unwrap_or(0),
                u32::try_from(len).unwrap_or(0),
                hash,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    // --- Batch / manifest persistence helpers (Phase 3) ---

    #[allow(clippy::too_many_arguments)]
    pub fn upsert_batch_transfer(
        &self,
        transfer_id: &str,
        direction: &str,
        peer_id: &str,
        total_files: u64,
        total_bytes: u64,
        chunk_size: u32,
        state: &str,
    ) -> Result<()> {
        let now = now_unix_secs();
        let tf = i64::try_from(total_files).unwrap_or(i64::MAX);
        let tb = i64::try_from(total_bytes).unwrap_or(i64::MAX);
        self.lock_conn()?.execute(
            "INSERT INTO transfers (
                 transfer_id, direction, peer_id, state, total_files, total_bytes, chunk_size, created_at, updated_at
             )
             VALUES (?1, ?2, ?3, ?7, ?4, ?5, ?6, ?8, ?8)
             ON CONFLICT(transfer_id) DO UPDATE SET
                 state = excluded.state,
                 updated_at = excluded.updated_at",
            params![transfer_id, direction, peer_id, tf, tb, i64::from(chunk_size), state, now],
        )?;
        Ok(())
    }

    /// Persist a paginated manifest batch inside a single SQLite transaction.
    pub fn insert_manifest_page(&self, transfer_id: &str, entries: &[ManifestEntry]) -> Result<()> {
        let mut conn = self.lock_conn()?;
        let tx = conn.transaction()?;
        {
            let mut stmt = tx.prepare_cached(
                "INSERT INTO transfer_entries (
                     transfer_id, entry_id, kind, rel_path, size_bytes, src_mtime_ns, state
                 )
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'pending')
                 ON CONFLICT(transfer_id, entry_id) DO UPDATE SET
                     src_mtime_ns = excluded.src_mtime_ns",
            )?;
            for e in entries {
                let kind = match e.kind {
                    EntryKind::File => "file",
                    EntryKind::Dir => "dir",
                };
                let eid = i64::try_from(e.entry_id).unwrap_or(i64::MAX);
                let sz = i64::try_from(e.size_bytes).unwrap_or(i64::MAX);
                stmt.execute(params![
                    transfer_id,
                    eid,
                    kind,
                    e.rel_path.join("/"),
                    sz,
                    e.mtime_ns
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn entry_src_mtime(&self, transfer_id: &str, entry_id: u64) -> Result<Option<i64>> {
        let eid = i64::try_from(entry_id).unwrap_or(i64::MAX);
        let mtime = self
            .lock_conn()?
            .query_row(
                "SELECT src_mtime_ns FROM transfer_entries WHERE transfer_id = ?1 AND entry_id = ?2",
                params![transfer_id, eid],
                |row| row.get(0),
            )
            .optional()?;
        Ok(mtime)
    }

    pub fn set_entry_state(
        &self,
        transfer_id: &str,
        entry_id: u64,
        state: &str,
        actual_blake3: Option<&[u8; 32]>,
    ) -> Result<()> {
        let eid = i64::try_from(entry_id).unwrap_or(i64::MAX);
        self.lock_conn()?.execute(
            "UPDATE transfer_entries
             SET state = ?3, actual_blake3 = COALESCE(?4, actual_blake3)
             WHERE transfer_id = ?1 AND entry_id = ?2",
            params![transfer_id, eid, state, actual_blake3.map(|h| h.as_slice())],
        )?;
        Ok(())
    }

    pub fn add_verified_bytes(&self, transfer_id: &str, delta: u64) -> Result<()> {
        let now = now_unix_secs();
        let d = i64::try_from(delta).unwrap_or(i64::MAX);
        self.lock_conn()?.execute(
            "UPDATE transfers
             SET bytes_verified = bytes_verified + ?2, updated_at = ?3
             WHERE transfer_id = ?1",
            params![transfer_id, d, now],
        )?;
        Ok(())
    }

    pub fn set_state(&self, transfer_id: &str, state: &str) -> Result<()> {
        let now = now_unix_secs();
        let completed_at = if state == "completed" { Some(now) } else { None };
        self.lock_conn()?.execute(
            "UPDATE transfers
             SET state = ?2, updated_at = ?3, completed_at = COALESCE(?4, completed_at)
             WHERE transfer_id = ?1",
            params![transfer_id, state, now, completed_at],
        )?;
        Ok(())
    }

    pub fn set_error(&self, transfer_id: &str, message: &str) -> Result<()> {
        let now = now_unix_secs();
        self.lock_conn()?.execute(
            "UPDATE transfers
             SET state = 'failed', error_message = ?2, updated_at = ?3
             WHERE transfer_id = ?1",
            params![transfer_id, message, now],
        )?;
        Ok(())
    }

    pub fn list_history(&self, limit: u32) -> Result<Vec<TransferRecord>> {
        let conn = self.lock_conn()?;
        let mut stmt = conn.prepare(
            "SELECT transfer_id, direction, peer_id, state, total_files, total_bytes, bytes_verified, updated_at, error_message
             FROM transfers
             ORDER BY updated_at DESC
             LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![i64::from(limit)], |row| {
            Ok(TransferRecord {
                transfer_id: row.get(0)?,
                direction: row.get(1)?,
                peer_id: row.get(2)?,
                state: row.get(3)?,
                total_files: u64::try_from(row.get::<_, i64>(4)?).unwrap_or(0),
                total_bytes: u64::try_from(row.get::<_, i64>(5)?).unwrap_or(0),
                bytes_verified: u64::try_from(row.get::<_, i64>(6)?).unwrap_or(0),
                updated_at: row.get(7)?,
                error_message: row.get(8)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Delete all transfer history records (including stale interrupted rows).
    pub fn clear_history(&self) -> Result<usize> {
        let conn = self.lock_conn()?;
        conn.execute("DELETE FROM verified_chunks", [])?;
        conn.execute("DELETE FROM transfer_entries", [])?;
        let deleted = conn.execute("DELETE FROM transfers", [])?;
        Ok(deleted)
    }

    pub fn list_dir_entries(&self, transfer_id: &str) -> Result<Vec<String>> {
        let conn = self.lock_conn()?;
        let mut stmt = conn.prepare(
            "SELECT rel_path FROM transfer_entries
             WHERE transfer_id = ?1 AND kind = 'dir'
             ORDER BY entry_id ASC",
        )?;
        let rows = stmt.query_map(params![transfer_id], |row| row.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }
}
