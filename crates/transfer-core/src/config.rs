use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::DEFAULT_CHUNK_SIZE;

/// User-facing or policy-driven behavior when a destination file already exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ConflictPolicy {
    /// Reject/pause until explicit user decision is provided.
    #[default]
    Ask,
    /// Save incoming file under a unique suffixed name (`file (1).ext`).
    KeepBoth,
    /// Skip the colliding entry without overwriting.
    Skip,
    /// Overwrite destination file atomically (requires explicit approval).
    Replace,
}

/// Configurable engine limits and tuning parameters.
/// All defaults target < 150 MB incremental transfer-engine RAM.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EngineConfig {
    /// Streaming chunk size in bytes (initial sweep range: 1–8 MiB).
    pub chunk_size: usize,
    /// Active streams for large files (>= 64 MiB).
    pub large_file_streams: usize,
    /// Active concurrent streams for small files (< 4 MiB).
    pub small_file_streams: usize,
    /// Global buffer budget in bytes across active pipelines.
    pub buffer_budget_bytes: usize,
    /// Number of manifest entries streamed per page.
    pub manifest_page_size: usize,
    /// Maximum allowed total files/directories in a single transfer.
    pub max_total_entries: u64,
    /// Maximum allowed relative path depth.
    pub max_path_depth: usize,
    /// Maximum allowed control frame payload size.
    pub max_frame_payload_len: usize,
    /// Minimum interval between emitted UI progress snapshots (4–10 Hz target).
    pub progress_interval: Duration,
    /// Whether to follow symbolic links while scanning source folders (default: false).
    pub follow_symlinks: bool,
    /// Default destination conflict policy.
    pub conflict_policy: ConflictPolicy,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            chunk_size: DEFAULT_CHUNK_SIZE,
            large_file_streams: 2,
            small_file_streams: 6,
            buffer_budget_bytes: 96 * 1024 * 1024, // 96 MiB ceiling (leaves headroom < 150 MiB)
            manifest_page_size: 256,
            max_total_entries: 250_000,
            max_path_depth: 64,
            max_frame_payload_len: 4 * 1024 * 1024,
            progress_interval: Duration::from_millis(150), // ~6.6 Hz
            follow_symlinks: false,
            conflict_policy: ConflictPolicy::Ask,
        }
    }
}

impl EngineConfig {
    /// Bounded queue depth derived from the configured byte budget and chunk size.
    pub fn channel_capacity(&self) -> usize {
        let chunk = self.chunk_size.max(64 * 1024);
        (self.buffer_budget_bytes / chunk).clamp(2, 64)
    }
}
