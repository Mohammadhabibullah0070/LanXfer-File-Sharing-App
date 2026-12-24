//! Shared UI-independent LAN file transfer engine.

pub mod config;
pub mod conflict;
pub mod discovery;
pub mod error;
pub mod identity;
pub mod internet;
pub mod manifest;
pub mod pairing;
pub mod pake;
pub mod path_safety;
pub mod progress;
pub mod protocol;
pub mod store;
pub mod tcp_transport;
pub mod transfer;
pub mod transport;
pub mod trust;

pub use config::{ConflictPolicy, EngineConfig};
pub use error::{CoreError, Result};
pub use progress::{ProgressSnapshot, TransferControl, TransferState};
pub use trust::{PeerTrustStatus, TrustedDevice};

/// ALPN identifier negotiated during TLS 1.3 handshakes.
pub const ALPN_PROTOCOL: &[u8] = b"lanxfer/1";

/// Default streaming chunk size (4 MiB).
pub const DEFAULT_CHUNK_SIZE: usize = 4 * 1024 * 1024;

/// Maximum allowed control frame payload size (4 MiB).
pub const MAX_FRAME_PAYLOAD_LEN: usize = 4 * 1024 * 1024;
