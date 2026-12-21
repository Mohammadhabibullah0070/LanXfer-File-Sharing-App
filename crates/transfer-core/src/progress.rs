use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

/// Cooperative cancellation / pause controller shared across UI and engine tasks.
#[derive(Debug, Clone, Default)]
pub struct TransferControl {
    cancelled: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
}

impl TransferControl {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
    }

    pub fn pause(&self) {
        self.paused.store(true, Ordering::SeqCst);
    }

    pub fn resume(&self) {
        self.paused.store(false, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::SeqCst)
    }
}

/// High-level transfer lifecycle state matching the documented state machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransferState {
    Draft,
    Offering,
    AwaitingApproval,
    Declined,
    NegotiatingResume,
    Transferring,
    Paused,
    Verifying,
    Completed,
    Failed,
    Cancelled,
}

impl TransferState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Draft => "draft",
            Self::Offering => "offering",
            Self::AwaitingApproval => "awaiting_approval",
            Self::Declined => "declined",
            Self::NegotiatingResume => "negotiating_resume",
            Self::Transferring => "transferring",
            Self::Paused => "paused",
            Self::Verifying => "verifying",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

/// Coalesced progress snapshot emitted to UI / CLI at 4–10 Hz.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProgressSnapshot {
    pub transfer_id: String,
    pub state: TransferState,
    pub current_file: String,
    pub files_done: u64,
    pub files_total: u64,
    pub bytes_done: u64,
    pub bytes_total: u64,
    pub bytes_per_sec: f64,
    pub eta_seconds: Option<u64>,
}

/// Throttled progress reporter that prevents flooding the UI thread.
pub struct ProgressReporter {
    transfer_id: String,
    tx: Option<mpsc::Sender<ProgressSnapshot>>,
    interval: Duration,
    started_at: Instant,
    last_emit: Option<Instant>,
    pub files_total: u64,
    pub bytes_total: u64,
    pub files_done: u64,
    pub bytes_done: u64,
}

impl ProgressReporter {
    pub fn new(
        transfer_id: String,
        tx: Option<mpsc::Sender<ProgressSnapshot>>,
        interval: Duration,
        files_total: u64,
        bytes_total: u64,
    ) -> Self {
        Self {
            transfer_id,
            tx,
            interval,
            started_at: Instant::now(),
            last_emit: None,
            files_total,
            bytes_total,
            files_done: 0,
            bytes_done: 0,
        }
    }

    pub fn emit(&mut self, state: TransferState, current_file: &str, force: bool) {
        let Some(tx) = &self.tx else { return };
        let now = Instant::now();
        if !force
            && let Some(prev) = self.last_emit
            && now.duration_since(prev) < self.interval
        {
            return;
        }
        self.last_emit = Some(now);

        let elapsed = now.duration_since(self.started_at).as_secs_f64();
        let bps = if elapsed > 0.001 {
            self.bytes_done as f64 / elapsed
        } else {
            0.0
        };
        let eta_seconds = if bps > 1.0 && self.bytes_total >= self.bytes_done {
            Some(((self.bytes_total - self.bytes_done) as f64 / bps).ceil() as u64)
        } else {
            None
        };

        let _ = tx.try_send(ProgressSnapshot {
            transfer_id: self.transfer_id.clone(),
            state,
            current_file: current_file.to_owned(),
            files_done: self.files_done,
            files_total: self.files_total,
            bytes_done: self.bytes_done,
            bytes_total: self.bytes_total,
            bytes_per_sec: bps,
            eta_seconds,
        });
    }
}
