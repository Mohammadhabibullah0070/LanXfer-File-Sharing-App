//! Browser-compatible internet transfers over WebRTC data channels.
//!
//! Native clients register on the same public PeerJS signaling service and use
//! the same Cloudflare Realtime TURN credentials (plus public fallbacks) as the
//! browser `/send` page. The data-channel protocol mirrors `website/send.js`:
//! JSON text frames for control messages and raw binary frames for file chunks.

use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::fs::{self, File, OpenOptions};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use webrtc::api::APIBuilder;
use webrtc::api::interceptor_registry::register_default_interceptors;
use webrtc::api::media_engine::MediaEngine;
use webrtc::api::setting_engine::{SctpMaxMessageSize, SettingEngine};
use webrtc::data_channel::RTCDataChannel;
use webrtc::data_channel::data_channel_message::DataChannelMessage;
use webrtc::data_channel::data_channel_state::RTCDataChannelState;
use webrtc::ice::candidate::{CandidatePairState, CandidateType};
use webrtc::ice_transport::ice_candidate::{RTCIceCandidate, RTCIceCandidateInit};
use webrtc::ice_transport::ice_server::RTCIceServer;
use webrtc::interceptor::registry::Registry;
use webrtc::peer_connection::RTCPeerConnection;
use webrtc::peer_connection::configuration::RTCConfiguration;
use webrtc::peer_connection::peer_connection_state::RTCPeerConnectionState;
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;
use webrtc::stats::{ICECandidatePairStats, StatsReportType};

use crate::config::{ConflictPolicy, EngineConfig};
use crate::conflict::{keep_both_path, part_path_for};
use crate::manifest::{EntryKind, scan_sources};
use crate::path_safety::safe_join;
use crate::progress::{ProgressSnapshot, TransferState};
use crate::store::TransferStore;
use crate::{CoreError, Result};

/// PeerJS room prefix used by the browser `/send` page.
pub const ROOM_PREFIX: &str = "lanxfer-web-v1-";
/// PeerJS ID prefix for native joiners.
pub const NATIVE_PEER_PREFIX: &str = "lanxfer-native-v1-";
/// Public PeerJS signaling service.
pub const PEERJS_HOST: &str = "0.peerjs.com:443";
/// PeerJS application key.
pub const PEERJS_KEY: &str = "peerjs";
/// PeerJS protocol version.
pub const PEERJS_VERSION: &str = "1.5.4";
/// Canonical Cloudflare TURN credential Worker URL.
pub const TURN_CREDENTIALS_URL: &str =
    "https://lanxfer-turn.adobe-webdev2000.workers.dev/turn-credentials";
/// Maximum SCTP message size accepted by `webrtc` 0.14 data channels.
pub const WEBRTC_CHUNK_SIZE: usize = 65_535;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const SIGNAL_RETRY_DELAY: Duration = Duration::from_secs(2);
const ICE_CREDENTIALS_TTL: Duration = Duration::from_secs(55 * 60);
const ICE_CREDENTIALS_TIMEOUT: Duration = Duration::from_secs(4);
const BUFFER_HIGH: usize = 8 * 1024 * 1024;
const BUFFER_LOW: usize = 4 * 1024 * 1024;
const PATH_CHECK_INTERVAL: Duration = Duration::from_millis(300);
const PATH_CHECK_ATTEMPTS: u8 = 20;
const DISCONNECT_GRACE: Duration = Duration::from_secs(8);

static TRANSFER_COUNTER: AtomicU64 = AtomicU64::new(1);

/// User-facing configuration for an internet transfer session.
#[derive(Debug, Clone)]
pub struct InternetConfig {
    pub device_name: String,
    pub dest_dir: PathBuf,
    pub conflict_policy: ConflictPolicy,
    pub engine: EngineConfig,
}

/// Pause / resume / cancel request for an active transfer row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InternetAction {
    Pause,
    Resume,
    Cancel,
}

impl InternetAction {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "pause" => Some(Self::Pause),
            "resume" => Some(Self::Resume),
            "cancel" => Some(Self::Cancel),
            _ => None,
        }
    }
}

/// Progress update enriched with row title and peer name for the UI model.
#[derive(Debug, Clone)]
pub struct InternetProgress {
    pub snapshot: ProgressSnapshot,
    pub title: String,
    pub peer_name: String,
}

/// Events emitted by the internet transfer session.
#[derive(Debug, Clone)]
pub enum InternetEvent {
    Hosting { pin: String },
    Joining { pin: String },
    Connected { peer_name: String },
    ConnectionPath { relayed: bool },
    Status(String),
    Notice(String),
    Error(String),
    IncomingOffer {
        id: String,
        name: String,
        rel_path: String,
        size: u64,
        mime: String,
        peer_name: String,
    },
    IncomingResolved {
        id: String,
        accepted: bool,
        message: String,
    },
    Progress(InternetProgress),
    FileSaved {
        transfer_id: String,
        name: String,
        path: PathBuf,
        verified: bool,
        bytes: u64,
    },
    HistoryChanged,
    Disconnected { reason: String },
    Stopped,
}

/// Clonable handle used by native UI glue to drive the session task.
#[derive(Clone)]
pub struct InternetHandle {
    cmd_tx: mpsc::UnboundedSender<InternetCommand>,
}

impl InternetHandle {
    /// Start a session task on the current Tokio runtime.
    pub fn start(
        store: Arc<TransferStore>,
        config: InternetConfig,
        event_tx: mpsc::UnboundedSender<InternetEvent>,
    ) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (internal_tx, internal_rx) = mpsc::unbounded_channel();
        let session = Session::new(store, config, event_tx, internal_tx);
        tokio::spawn(run_session(session, cmd_rx, internal_rx));
        Self { cmd_tx }
    }

    pub fn host(&self) {
        let _ = self.cmd_tx.send(InternetCommand::Host);
    }

    pub fn join(&self, pin: impl Into<String>) {
        let _ = self.cmd_tx.send(InternetCommand::Join(pin.into()));
    }

    pub fn stop(&self) {
        let _ = self.cmd_tx.send(InternetCommand::Stop);
    }

    pub fn disconnect_peer(&self) {
        let _ = self.cmd_tx.send(InternetCommand::Disconnect);
    }

    pub fn send_files(&self, sources: Vec<PathBuf>) {
        let _ = self.cmd_tx.send(InternetCommand::SendFiles(sources));
    }

    pub fn respond_offer(&self, id: impl Into<String>, accept: bool) {
        let _ = self.cmd_tx.send(InternetCommand::RespondOffer {
            id: id.into(),
            accept,
        });
    }

    pub fn action(&self, id: impl Into<String>, action: InternetAction) {
        let _ = self.cmd_tx.send(InternetCommand::Action {
            id: id.into(),
            action,
        });
    }

    pub fn update_config(&self, dest_dir: PathBuf, conflict_policy: ConflictPolicy) {
        let _ = self.cmd_tx.send(InternetCommand::UpdateConfig {
            dest_dir,
            conflict_policy,
        });
    }

    pub fn set_device_name(&self, device_name: impl Into<String>) {
        let _ = self.cmd_tx.send(InternetCommand::SetDeviceName(device_name.into()));
    }
}

enum InternetCommand {
    Host,
    Join(String),
    Stop,
    Disconnect,
    SendFiles(Vec<PathBuf>),
    RespondOffer { id: String, accept: bool },
    Action { id: String, action: InternetAction },
    UpdateConfig { dest_dir: PathBuf, conflict_policy: ConflictPolicy },
    SetDeviceName(String),
}

enum SignalEvent {
    Message(u64, Value),
    Closed(u64, String),
}

#[derive(Debug, Clone, Copy)]
enum PcStateKind {
    Connected,
    Disconnected,
    Failed,
    Closed,
    Other,
}

#[derive(Debug)]
enum SendOutcome {
    Completed { blake3: String },
    Cancelled,
    Failed(String),
}

enum InternalEvent {
    Signal(SignalEvent),
    LocalCandidate {
        conn_gen: u64,
        init: RTCIceCandidateInit,
    },
    PcState {
        conn_gen: u64,
        state: PcStateKind,
    },
    RemoteDataChannel {
        conn_gen: u64,
        dc: Arc<RTCDataChannel>,
    },
    DataChannelOpened {
        conn_gen: u64,
    },
    DataChannelClosed {
        conn_gen: u64,
    },
    DataChannelMessage {
        conn_gen: u64,
        is_string: bool,
        data: Vec<u8>,
    },
    SendProgress {
        conn_gen: u64,
        transfer_id: String,
        bytes_sent: u64,
    },
    SendFinished {
        conn_gen: u64,
        transfer_id: String,
        outcome: SendOutcome,
    },
}

#[derive(Debug, Clone)]
struct PendingSend {
    source: PathBuf,
    name: String,
    rel_path: String,
}

struct ActiveSend {
    conn_gen: u64,
    id: String,
    title: String,
    peer_name: String,
    source: PathBuf,
    size: u64,
    started_at: Instant,
    bytes_sent: u64,
    started: bool,
    paused: Arc<AtomicBool>,
    cancelled: Arc<AtomicBool>,
}

struct PendingOffer {
    id: String,
    name: String,
    rel_path: String,
    size: u64,
}

struct ActiveRecv {
    conn_gen: u64,
    id: String,
    name: String,
    title: String,
    key: String,
    peer_name: String,
    final_path: PathBuf,
    part_path: PathBuf,
    part_file: File,
    hasher: blake3::Hasher,
    size: u64,
    bytes_received: u64,
    started_at: Instant,
    last_emit: Instant,
    paused: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConnRole {
    Caller,
    Host,
}

struct ActiveConn {
    generation: u64,
    pc: Arc<RTCPeerConnection>,
    dc: Option<Arc<RTCDataChannel>>,
    remote_peer_id: String,
    connection_id: String,
    peer_name: String,
    role: ConnRole,
    remote_desc_set: bool,
    buffered_candidates: Vec<RTCIceCandidateInit>,
    dc_open: bool,
    hello_sent: bool,
    relayed: Option<bool>,
    path_attempts: u8,
    path_next_check: Option<Instant>,
    disconnect_deadline: Option<Instant>,
}

struct Session {
    store: Arc<TransferStore>,
    cfg: InternetConfig,
    event_tx: mpsc::UnboundedSender<InternetEvent>,
    internal_tx: mpsc::UnboundedSender<InternalEvent>,
    ice_cache: Option<(Vec<RTCIceServer>, Instant)>,
    signal_gen: u64,
    signal_tx: Option<mpsc::UnboundedSender<Value>>,
    signal_registered: bool,
    signal_wanted: bool,
    signal_retry_at: Option<Instant>,
    my_peer_id: Option<String>,
    host_pin: Option<String>,
    join_target: Option<String>,
    joining_pin: Option<String>,
    connect_deadline: Option<Instant>,
    conn: Option<ActiveConn>,
    next_conn_gen: u64,
    send_queue: VecDeque<PendingSend>,
    active_send: Option<ActiveSend>,
    pending_offer: Option<PendingOffer>,
    active_recv: Option<ActiveRecv>,
    seen_names: HashSet<String>,
}

async fn run_session(
    mut session: Session,
    mut cmd_rx: mpsc::UnboundedReceiver<InternetCommand>,
    mut internal_rx: mpsc::UnboundedReceiver<InternalEvent>,
) {
    crate::transport::ensure_ring_provider();
    let mut tick = tokio::time::interval(Duration::from_millis(100));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            cmd = cmd_rx.recv() => match cmd {
                Some(cmd) => session.handle_command(cmd).await,
                None => {
                    session.shutdown().await;
                    break;
                }
            },
            ev = internal_rx.recv() => match ev {
                Some(ev) => session.handle_internal(ev).await,
                None => break,
            },
            _ = tick.tick() => session.on_tick().await,
        }
    }
}

impl Session {
    fn new(
        store: Arc<TransferStore>,
        cfg: InternetConfig,
        event_tx: mpsc::UnboundedSender<InternetEvent>,
        internal_tx: mpsc::UnboundedSender<InternalEvent>,
    ) -> Self {
        Self {
            store,
            cfg,
            event_tx,
            internal_tx,
            ice_cache: None,
            signal_gen: 0,
            signal_tx: None,
            signal_registered: false,
            signal_wanted: false,
            signal_retry_at: None,
            my_peer_id: None,
            host_pin: None,
            join_target: None,
            joining_pin: None,
            connect_deadline: None,
            conn: None,
            next_conn_gen: 1,
            send_queue: VecDeque::new(),
            active_send: None,
            pending_offer: None,
            active_recv: None,
            seen_names: HashSet::new(),
        }
    }

    fn emit(&self, ev: InternetEvent) {
        let _ = self.event_tx.send(ev);
    }

    fn next_id(&mut self) -> u64 {
        let g = self.next_conn_gen;
        self.next_conn_gen = self.next_conn_gen.saturating_add(1);
        g
    }

    async fn handle_command(&mut self, cmd: InternetCommand) {
        match cmd {
            InternetCommand::Host => self.begin_host().await,
            InternetCommand::Join(pin) => self.begin_join(pin).await,
            InternetCommand::Stop => self.stop_all().await,
            InternetCommand::Disconnect => {
                let had = self.conn.is_some();
                if had {
                    self.teardown_conn("Disconnected").await;
                } else {
                    self.emit(InternetEvent::Status("Not connected".into()));
                }
            }
            InternetCommand::SendFiles(sources) => self.begin_send_files(sources).await,
            InternetCommand::RespondOffer { id, accept } => self.respond_offer(id, accept).await,
            InternetCommand::Action { id, action } => self.handle_action(id, action).await,
            InternetCommand::UpdateConfig {
                dest_dir,
                conflict_policy,
            } => {
                self.cfg.dest_dir = dest_dir;
                self.cfg.conflict_policy = conflict_policy;
                self.cfg.engine.conflict_policy = conflict_policy;
            }
            InternetCommand::SetDeviceName(name) => {
                if !name.trim().is_empty() {
                    self.cfg.device_name = name;
                }
            }
        }
    }

    async fn begin_host(&mut self) {
        if self.conn.is_some() {
            self.teardown_conn("Starting new internet code").await;
        }
        self.join_target = None;
        self.joining_pin = None;
        self.connect_deadline = None;
        let pin = generate_pin();
        self.host_pin = Some(pin.clone());
        self.my_peer_id = Some(format!("{ROOM_PREFIX}{pin}"));
        self.signal_wanted = true;
        self.signal_registered = false;
        self.signal_retry_at = None;
        self.restart_signal();
        self.emit(InternetEvent::Status(
            "Registering your 4-digit internet code...".into(),
        ));
    }

    async fn begin_join(&mut self, pin: String) {
        let pin = pin.trim().to_owned();
        if pin.len() != 4 || !pin.bytes().all(|b| b.is_ascii_digit()) {
            self.emit(InternetEvent::Error("Enter a 4-digit code".into()));
            return;
        }
        let target_id = format!("{ROOM_PREFIX}{pin}");
        if self.my_peer_id.as_deref() == Some(target_id.as_str()) {
            self.emit(InternetEvent::Error(
                "Cannot connect to this device's own code".into(),
            ));
            return;
        }
        if self.conn.is_some() {
            self.teardown_conn("Connecting to another device").await;
        }
        self.join_target = Some(pin.clone());
        self.joining_pin = Some(pin.clone());
        self.emit(InternetEvent::Joining { pin });
        self.signal_wanted = true;
        self.signal_retry_at = None;
        // Joining always uses a native peer id so the joiner's own hosted room
        // (if any) is no longer advertised and cannot collide with the callee.
        self.host_pin = None;
        let reusable_id = self
            .my_peer_id
            .as_deref()
            .is_some_and(|id| id.starts_with(NATIVE_PEER_PREFIX));
        let mut restarted = false;
        if !reusable_id {
            self.my_peer_id = Some(generate_native_peer_id());
            if self.signal_tx.is_some() {
                // Drop the previous room registration before joining from a
                // fresh native peer id.
                self.restart_signal();
                restarted = true;
            }
        }
        if self.signal_tx.is_none() {
            if !restarted {
                self.restart_signal();
            }
            self.emit(InternetEvent::Status(
                "Registering with the pairing service...".into(),
            ));
            return;
        }
        if self.signal_registered {
            self.initiate_join_offer().await;
        } else {
            self.emit(InternetEvent::Status(
                "Preparing connection to the internet peer...".into(),
            ));
        }
    }

    fn restart_signal(&mut self) {
        self.signal_tx = None;
        self.signal_registered = false;
        let Some(my_id) = self.my_peer_id.clone() else {
            return;
        };
        self.signal_gen = self.signal_gen.saturating_add(1);
        let generation = self.signal_gen;
        let tx = spawn_signal_client(generation, my_id, self.internal_tx.clone());
        self.signal_tx = Some(tx);
    }

    fn signal_send(&self, value: Value) {
        if let Some(tx) = &self.signal_tx {
            let _ = tx.send(value);
        }
    }

    async fn stop_all(&mut self) {
        self.signal_wanted = false;
        self.signal_tx = None;
        self.signal_registered = false;
        self.signal_retry_at = None;
        self.signal_gen = self.signal_gen.saturating_add(1);
        self.my_peer_id = None;
        self.host_pin = None;
        self.join_target = None;
        self.joining_pin = None;
        self.connect_deadline = None;
        self.send_queue.clear();
        if self.conn.is_some() {
            self.teardown_conn("Disconnected").await;
        }
        self.emit(InternetEvent::Stopped);
    }

    async fn shutdown(&mut self) {
        self.signal_wanted = false;
        self.signal_tx = None;
        self.send_queue.clear();
        if self.conn.is_some() {
            self.teardown_conn("Session ended").await;
        }
    }

    async fn get_ice_servers(&mut self) -> Vec<RTCIceServer> {
        if let Some((servers, expires)) = &self.ice_cache
            && Instant::now() < *expires
        {
            return servers.clone();
        }
        let cloudflare = fetch_cloudflare_ice().await;
        if cloudflare.is_empty() {
            // Do not cache failures so the next connection attempt can retry.
            return fallback_ice_servers();
        }
        let mut servers = cloudflare;
        servers.extend(fallback_ice_servers());
        self.ice_cache = Some((servers.clone(), Instant::now() + ICE_CREDENTIALS_TTL));
        servers
    }

    async fn new_peer(&mut self) -> Result<Arc<RTCPeerConnection>> {
        let ice = self.get_ice_servers().await;
        build_peer_connection(&ice).await
    }

    async fn initiate_join_offer(&mut self) {
        let Some(target_pin) = self.join_target.clone() else {
            return;
        };
        let target_id = format!("{ROOM_PREFIX}{target_pin}");
        if self.my_peer_id.as_deref() == Some(target_id.as_str()) {
            self.emit(InternetEvent::Error(
                "Cannot connect to this device's own code".into(),
            ));
            return;
        }
        if let Some(conn) = &self.conn
            && conn.remote_peer_id == target_id
            && matches!(conn.role, ConnRole::Caller)
        {
            return;
        }
        if self.conn.is_some() {
            self.teardown_conn("Replacing connection").await;
        }
        let pc = match self.new_peer().await {
            Ok(pc) => pc,
            Err(err) => {
                self.emit(InternetEvent::Error(format!(
                    "Could not initialize WebRTC: {err}"
                )));
                self.fail_join_pending();
                return;
            }
        };
        let generation = self.next_id();
        let conn_id = generate_connection_id();
        let dc = match pc.create_data_channel(&conn_id, None).await {
            Ok(dc) => dc,
            Err(err) => {
                let _ = pc.close().await;
                self.emit(InternetEvent::Error(format!(
                    "Could not create data channel: {err}"
                )));
                self.fail_join_pending();
                return;
            }
        };
        attach_dc_handlers(&dc, generation, self.internal_tx.clone());
        attach_pc_handlers(&pc, generation, self.internal_tx.clone());
        self.conn = Some(ActiveConn {
            generation,
            pc: Arc::clone(&pc),
            dc: Some(Arc::clone(&dc)),
            remote_peer_id: target_id.clone(),
            connection_id: conn_id.clone(),
            peer_name: String::new(),
            role: ConnRole::Caller,
            remote_desc_set: false,
            buffered_candidates: Vec::new(),
            dc_open: false,
            hello_sent: false,
            relayed: None,
            path_attempts: 0,
            path_next_check: None,
            disconnect_deadline: None,
        });
        self.connect_deadline = Some(Instant::now() + CONNECT_TIMEOUT);

        let offer = match pc.create_offer(None).await {
            Ok(o) => o,
            Err(err) => {
                self.emit(InternetEvent::Error(format!(
                    "Could not create WebRTC offer: {err}"
                )));
                self.teardown_conn("Offer failed").await;
                return;
            }
        };
        if let Err(err) = pc.set_local_description(offer.clone()).await {
            self.emit(InternetEvent::Error(format!(
                "Could not set local description: {err}"
            )));
            self.teardown_conn("Offer failed").await;
            return;
        }
        let mut patched = offer;
        patched.sdp = patch_max_message_size(patched.sdp);
        let payload = json!({
            "sdp": patched,
            "type": "data",
            "connectionId": conn_id,
            "metadata": null,
            "label": conn_id,
            "reliable": true,
            "serialization": "raw",
        });
        self.signal_send(json!({
            "type": "OFFER",
            "payload": payload,
            "dst": target_id,
        }));
        self.emit(InternetEvent::Status(format!(
            "Connecting to {target_pin}..."
        )));
    }

    fn fail_join_pending(&mut self) {
        self.join_target = None;
        self.joining_pin = None;
        self.connect_deadline = None;
    }

    async fn begin_send_files(&mut self, sources: Vec<PathBuf>) {
        if self.conn.as_ref().map(|c| c.dc_open) != Some(true) {
            self.emit(InternetEvent::Error(
                "Connect to a device over the internet first".into(),
            ));
            return;
        }
        if sources.is_empty() {
            self.emit(InternetEvent::Error(
                "Select at least one file or folder first".into(),
            ));
            return;
        }
        let engine = self.cfg.engine.clone();
        let mut files: Vec<PendingSend> = Vec::new();
        let scan = scan_sources(&sources, &engine, |local| {
            if local.entry.kind == EntryKind::File {
                let name = local
                    .entry
                    .rel_path
                    .last()
                    .cloned()
                    .unwrap_or_else(|| "file".into());
                files.push(PendingSend {
                    source: local.abs_path,
                    name,
                    rel_path: local.entry.rel_path.join("/"),
                });
            }
            Ok(())
        });
        if let Err(err) = scan {
            self.emit(InternetEvent::Error(format!(
                "Could not scan selected items: {err}"
            )));
            return;
        }
        if files.is_empty() {
            self.emit(InternetEvent::Error(
                "Selected folders contain no files to send".into(),
            ));
            return;
        }
        for f in files {
            self.send_queue.push_back(f);
        }
        if self.active_send.is_none() {
            self.start_next_send().await;
        }
    }

    async fn start_next_send(&mut self) {
        loop {
            let Some(item) = self.send_queue.pop_front() else {
                return;
            };
            let Some(conn) = self.conn.as_ref() else {
                self.send_queue.clear();
                return;
            };
            if !conn.dc_open || conn.dc.is_none() {
                self.send_queue.clear();
                self.emit(InternetEvent::Error(
                    "Connection closed before files could be sent".into(),
                ));
                return;
            }
            let conn_gen = conn.generation;
            let peer_name = display_peer_name(&conn.peer_name, &conn.remote_peer_id);
            let meta = match fs::metadata(&item.source).await {
                Ok(m) if m.is_file() => m,
                Ok(_) => {
                    self.emit(InternetEvent::Notice(format!(
                        "Skipped non-file {}",
                        item.rel_path
                    )));
                    continue;
                }
                Err(err) => {
                    self.emit(InternetEvent::Error(format!(
                        "Could not read {}: {err}",
                        item.rel_path
                    )));
                    continue;
                }
            };
            let size = meta.len();
            let id = generate_transfer_id();
            let _ = self.store.upsert_batch_transfer(
                &id,
                "send",
                &peer_name,
                1,
                size,
                WEBRTC_CHUNK_SIZE as u32,
                "awaiting_approval",
            );
            let paused = Arc::new(AtomicBool::new(false));
            let cancelled = Arc::new(AtomicBool::new(false));
            self.active_send = Some(ActiveSend {
                conn_gen,
                id: id.clone(),
                title: item.rel_path.clone(),
                peer_name: peer_name.clone(),
                source: item.source.clone(),
                size,
                started_at: Instant::now(),
                bytes_sent: 0,
                started: false,
                paused,
                cancelled,
            });
            self.emit_progress(
                &id,
                TransferState::AwaitingApproval,
                &item.rel_path,
                0,
                1,
                0,
                size,
                0.0,
                &item.rel_path,
                &peer_name,
            );
            self.emit(InternetEvent::HistoryChanged);
            let sent = self
                .send_control(json!({
                    "type": "offer",
                    "id": id,
                    "name": item.name,
                    "relPath": item.rel_path,
                    "size": size,
                    "mime": "application/octet-stream",
                }))
                .await;
            if !sent {
                if let Some(send) = self.active_send.take() {
                    let _ = self.store.set_error(&send.id, "Could not send offer");
                    self.emit(InternetEvent::Error("Could not send offer".into()));
                    self.emit_progress(
                        &send.id,
                        TransferState::Failed,
                        &send.title,
                        0,
                        1,
                        send.bytes_sent,
                        send.size,
                        0.0,
                        &send.title,
                        &send.peer_name,
                    );
                    self.emit(InternetEvent::HistoryChanged);
                }
                self.send_queue.clear();
            }
            return;
        }
    }

    async fn send_control(&self, value: Value) -> bool {
        let Some(dc) = self.conn.as_ref().and_then(|c| c.dc.clone()) else {
            return false;
        };
        dc.send_text(value.to_string()).await.is_ok()
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_progress(
        &self,
        id: &str,
        state: TransferState,
        current_file: &str,
        files_done: u64,
        files_total: u64,
        bytes_done: u64,
        bytes_total: u64,
        bytes_per_sec: f64,
        title: &str,
        peer_name: &str,
    ) {
        let eta_seconds = if bytes_per_sec > 1.0 && bytes_total >= bytes_done {
            Some(((bytes_total - bytes_done) as f64 / bytes_per_sec).ceil() as u64)
        } else {
            None
        };
        self.emit(InternetEvent::Progress(InternetProgress {
            snapshot: ProgressSnapshot {
                transfer_id: id.to_owned(),
                state,
                current_file: current_file.to_owned(),
                files_done,
                files_total,
                bytes_done,
                bytes_total,
                bytes_per_sec,
                eta_seconds,
                files: Vec::new(),
            },
            title: title.to_owned(),
            peer_name: peer_name.to_owned(),
        }));
    }

    #[allow(clippy::too_many_arguments)]
    async fn handle_action(&mut self, id: String, action: InternetAction) {
        let is_send = self
            .active_send
            .as_ref()
            .map(|s| s.id == id && s.conn_gen == self.conn.as_ref().map(|c| c.generation).unwrap_or(0))
            .unwrap_or(false);
        if is_send {
            match action {
                InternetAction::Pause => {
                    let Some(send) = self.active_send.as_ref() else {
                        return;
                    };
                    send.paused.store(true, Ordering::SeqCst);
                    let (title, peer, bytes, size) =
                        (send.title.clone(), send.peer_name.clone(), send.bytes_sent, send.size);
                    let _ = self.send_control(json!({"type": "pause", "id": id})).await;
                    self.emit_progress(
                        &id,
                        TransferState::Paused,
                        &title,
                        0,
                        1,
                        bytes,
                        size,
                        0.0,
                        &title,
                        &peer,
                    );
                }
                InternetAction::Resume => {
                    let Some(send) = self.active_send.as_ref() else {
                        return;
                    };
                    send.paused.store(false, Ordering::SeqCst);
                    let (title, peer, bytes, size, started) = (
                        send.title.clone(),
                        send.peer_name.clone(),
                        send.bytes_sent,
                        send.size,
                        send.started_at,
                    );
                    let _ = self.send_control(json!({"type": "resume", "id": id})).await;
                    let bps = rate(bytes, started);
                    self.emit_progress(
                        &id,
                        TransferState::Transferring,
                        &title,
                        0,
                        1,
                        bytes,
                        size,
                        bps,
                        &title,
                        &peer,
                    );
                }
                InternetAction::Cancel => {
                    let _ = self.send_control(json!({"type": "cancel", "id": id})).await;
                    self.cancel_active_send(&id, true).await;
                }
            }
            return;
        }
        let is_recv = self
            .active_recv
            .as_ref()
            .map(|r| r.id == id)
            .unwrap_or(false);
        if is_recv {
            match action {
                InternetAction::Pause => {
                    if let Some(recv) = self.active_recv.as_mut() {
                        recv.paused = true;
                    }
                    let _ = self.send_control(json!({"type": "pause", "id": id})).await;
                    self.emit_recv_progress_for(&id, TransferState::Paused);
                }
                InternetAction::Resume => {
                    if let Some(recv) = self.active_recv.as_mut() {
                        recv.paused = false;
                    }
                    let _ = self.send_control(json!({"type": "resume", "id": id})).await;
                    self.emit_recv_progress_for(&id, TransferState::Transferring);
                }
                InternetAction::Cancel => {
                    let _ = self.send_control(json!({"type": "cancel", "id": id})).await;
                    self.cancel_active_recv(&id).await;
                }
            }
        }
    }

    fn emit_recv_progress_for(&self, id: &str, state: TransferState) {
        let Some(recv) = self.active_recv.as_ref() else {
            return;
        };
        if recv.id != id {
            return;
        }
        let bps = rate(recv.bytes_received, recv.started_at);
        self.emit_progress(
            &recv.id,
            state,
            &recv.title,
            0,
            1,
            recv.bytes_received,
            recv.size,
            bps,
            &recv.title,
            &recv.peer_name,
        );
    }

    async fn cancel_active_send(&mut self, id: &str, local: bool) {
        let Some(send) = self.active_send.as_ref() else {
            return;
        };
        if send.id != id {
            return;
        }
        if send.started {
            // Keep the active send in place until the background file task
            // acknowledges cancellation so leftover binary chunks cannot
            // bleed into the next file's receiver.
            send.cancelled.store(true, Ordering::SeqCst);
            let _ = self.store.set_state(&send.id, "cancelled");
            let (title, peer, bytes, size) =
                (send.title.clone(), send.peer_name.clone(), send.bytes_sent, send.size);
            self.emit_progress(
                id,
                TransferState::Cancelled,
                &title,
                0,
                1,
                bytes,
                size,
                0.0,
                &title,
                &peer,
            );
            self.emit(InternetEvent::HistoryChanged);
            if local {
                self.emit(InternetEvent::Notice("Transfer cancelled".into()));
            }
            return;
        }
        let Some(send) = self.active_send.take() else {
            return;
        };
        send.cancelled.store(true, Ordering::SeqCst);
        let _ = self.store.set_state(&send.id, "cancelled");
        self.emit_progress(
            &send.id,
            TransferState::Cancelled,
            &send.title,
            0,
            1,
            send.bytes_sent,
            send.size,
            0.0,
            &send.title,
            &send.peer_name,
        );
        self.emit(InternetEvent::HistoryChanged);
        if local {
            self.emit(InternetEvent::Notice("Transfer cancelled".into()));
        }
        self.start_next_send().await;
    }

    async fn cancel_active_recv(&mut self, id: &str) {
        let matches = self
            .active_recv
            .as_ref()
            .map(|r| r.id == id)
            .unwrap_or(false);
        if !matches {
            return;
        }
        let Some(recv) = self.active_recv.take() else {
            return;
        };
        drop(recv.part_file);
        let _ = fs::remove_file(&recv.part_path).await;
        let _ = self.store.set_state(&recv.id, "cancelled");
        self.emit_progress(
            &recv.id,
            TransferState::Cancelled,
            &recv.title,
            0,
            1,
            recv.bytes_received,
            recv.size,
            0.0,
            &recv.title,
            &recv.peer_name,
        );
        self.emit(InternetEvent::HistoryChanged);
        self.emit(InternetEvent::Notice("Transfer cancelled".into()));
    }

    async fn fail_active_recv(&mut self, id: &str, message: &str) {
        let matches = self
            .active_recv
            .as_ref()
            .map(|r| r.id == id)
            .unwrap_or(false);
        if !matches {
            return;
        }
        let Some(recv) = self.active_recv.take() else {
            return;
        };
        drop(recv.part_file);
        let _ = fs::remove_file(&recv.part_path).await;
        let _ = self.store.set_error(&recv.id, message);
        let _ = self.send_control(json!({"type": "cancel", "id": id})).await;
        self.emit_progress(
            &recv.id,
            TransferState::Failed,
            &recv.title,
            0,
            1,
            recv.bytes_received,
            recv.size,
            0.0,
            &recv.title,
            &recv.peer_name,
        );
        self.emit(InternetEvent::Error(message.to_owned()));
        self.emit(InternetEvent::HistoryChanged);
    }

    async fn respond_offer(&mut self, id: String, accept: bool) {
        let Some(offer) = self.pending_offer.take() else {
            return;
        };
        if offer.id != id {
            self.pending_offer = Some(offer);
            return;
        }
        let peer_name = self
            .conn
            .as_ref()
            .map(|c| display_peer_name(&c.peer_name, &c.remote_peer_id))
            .unwrap_or_else(|| "Unknown peer".into());
        if !accept {
            let _ = self
                .send_control(json!({"type": "decline", "id": id, "reason": "Declined"}))
                .await;
            let _ = self.store.upsert_batch_transfer(
                &offer.id,
                "recv",
                &peer_name,
                1,
                offer.size,
                WEBRTC_CHUNK_SIZE as u32,
                "declined",
            );
            self.emit(InternetEvent::IncomingResolved {
                id: offer.id.clone(),
                accepted: false,
                message: "Declined file".into(),
            });
            self.emit(InternetEvent::HistoryChanged);
            self.emit(InternetEvent::Notice("Declined file".into()));
            return;
        }
        if self.active_recv.is_some() {
            let _ = self
                .send_control(json!({"type": "decline", "id": id, "reason": "Busy"}))
                .await;
            self.emit(InternetEvent::IncomingResolved {
                id: offer.id.clone(),
                accepted: false,
                message: "Another incoming transfer is already active".into(),
            });
            return;
        }
        let mut segs = sanitize_rel_segments(if offer.rel_path.is_empty() {
            &offer.name
        } else {
            &offer.rel_path
        });
        if segs.is_empty() {
            segs.push("file".into());
        }
        let final_path = match safe_join(&self.cfg.dest_dir, &segs) {
            Ok(p) => p,
            Err(err) => {
                let _ = self
                    .send_control(json!({"type": "decline", "id": id, "reason": "Invalid path"}))
                    .await;
                self.emit(InternetEvent::IncomingResolved {
                    id: offer.id.clone(),
                    accepted: false,
                    message: format!("Rejected unsafe path: {err}"),
                });
                self.emit(InternetEvent::Notice(format!(
                    "Rejected unsafe file path: {err}"
                )));
                return;
            }
        };
        let key = segs.join("/");
        let exists = self.seen_names.contains(&key) || final_path.exists();
        let (final_path, key, decline_reason) = if !exists {
            (final_path, key, None)
        } else {
            match self.cfg.conflict_policy {
                ConflictPolicy::Replace => (final_path, key, None),
                ConflictPolicy::KeepBoth => {
                    let candidate = unique_keep_both_path(&final_path, &segs, &self.seen_names);
                    let cname = candidate
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("file")
                        .to_owned();
                    let mut csegs = segs.clone();
                    if let Some(last) = csegs.last_mut() {
                        *last = cname;
                    }
                    (candidate, csegs.join("/"), None)
                }
                ConflictPolicy::Skip => (final_path, key, Some("Skipped (duplicate)")),
                ConflictPolicy::Ask => (final_path, key, Some("File already exists")),
            }
        };
        if let Some(reason) = decline_reason {
            let _ = self
                .send_control(json!({"type": "decline", "id": id, "reason": reason}))
                .await;
            let state = if reason == "Skipped (duplicate)" {
                "skipped"
            } else {
                "declined"
            };
            let _ = self.store.upsert_batch_transfer(
                &offer.id,
                "recv",
                &peer_name,
                1,
                offer.size,
                WEBRTC_CHUNK_SIZE as u32,
                state,
            );
            let msg = if reason == "Skipped (duplicate)" {
                format!("Skipped duplicate: {key}")
            } else {
                format!("Could not save {key}: {reason}")
            };
            self.emit(InternetEvent::IncomingResolved {
                id: offer.id.clone(),
                accepted: false,
                message: msg.clone(),
            });
            self.emit(InternetEvent::HistoryChanged);
            self.emit(InternetEvent::Notice(msg));
            return;
        }
        if let Some(parent) = final_path.parent()
            && let Err(err) = fs::create_dir_all(parent).await
        {
            let _ = self
                .send_control(json!({"type": "decline", "id": id, "reason": "Write failed"}))
                .await;
            self.emit(InternetEvent::IncomingResolved {
                id: offer.id.clone(),
                accepted: false,
                message: format!("Could not create destination folder: {err}"),
            });
            return;
        }
        let part_path = part_path_for(&final_path);
        let part_file = match OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(true)
            .open(&part_path)
            .await
        {
            Ok(f) => f,
            Err(err) => {
                let _ = self
                    .send_control(json!({"type": "decline", "id": id, "reason": "Write failed"}))
                    .await;
                self.emit(InternetEvent::IncomingResolved {
                    id: offer.id.clone(),
                    accepted: false,
                    message: format!("Could not open destination file: {err}"),
                });
                return;
            }
        };
        let conn_gen = self.conn.as_ref().map(|c| c.generation).unwrap_or(0);
        let _ = self.store.upsert_batch_transfer(
            &offer.id,
            "recv",
            &peer_name,
            1,
            offer.size,
            WEBRTC_CHUNK_SIZE as u32,
            "transferring",
        );
        let name = final_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(&offer.name)
            .to_owned();
        self.active_recv = Some(ActiveRecv {
            conn_gen,
            id: offer.id.clone(),
            name,
            title: key.clone(),
            key: key.clone(),
            peer_name: peer_name.clone(),
            final_path,
            part_path,
            part_file,
            hasher: blake3::Hasher::new(),
            size: offer.size,
            bytes_received: 0,
            started_at: Instant::now(),
            last_emit: Instant::now(),
            paused: false,
        });
        let sent = self
            .send_control(json!({"type": "accept", "id": offer.id}))
            .await;
        if !sent {
            self.fail_active_recv(&offer.id, "Connection closed before accepting file")
                .await;
            return;
        }
        self.emit(InternetEvent::IncomingResolved {
            id: offer.id.clone(),
            accepted: true,
            message: format!("Receiving {key}"),
        });
        self.emit(InternetEvent::HistoryChanged);
        self.emit_progress(
            &offer.id,
            TransferState::Transferring,
            &key,
            0,
            1,
            0,
            offer.size,
            0.0,
            &key,
            &peer_name,
        );
    }

    async fn handle_internal(&mut self, ev: InternalEvent) {
        match ev {
            InternalEvent::Signal(sig) => self.handle_signal(sig).await,
            InternalEvent::LocalCandidate { conn_gen, init } => {
                let Some(conn) = self.conn.as_ref() else {
                    return;
                };
                if conn.generation != conn_gen {
                    return;
                }
                let dst = conn.remote_peer_id.clone();
                let connection_id = conn.connection_id.clone();
                let payload = json!({
                    "candidate": init,
                    "type": "data",
                    "connectionId": connection_id,
                });
                self.signal_send(json!({
                    "type": "CANDIDATE",
                    "payload": payload,
                    "dst": dst,
                }));
            }
            InternalEvent::PcState { conn_gen, state } => {
                self.handle_pc_state(conn_gen, state).await;
            }
            InternalEvent::RemoteDataChannel { conn_gen, dc } => {
                let Some(conn) = self.conn.as_mut() else {
                    return;
                };
                if conn.generation != conn_gen {
                    return;
                }
                if conn.dc.is_none() {
                    conn.dc = Some(dc);
                }
            }
            InternalEvent::DataChannelOpened { conn_gen } => {
                self.handle_dc_open(conn_gen).await;
            }
            InternalEvent::DataChannelClosed { conn_gen } => {
                let matches = self.conn.as_ref().map(|c| c.generation == conn_gen).unwrap_or(false);
                if matches {
                    self.teardown_conn("Connection closed").await;
                }
            }
            InternalEvent::DataChannelMessage {
                conn_gen,
                is_string,
                data,
            } => {
                let matches = self.conn.as_ref().map(|c| c.generation == conn_gen).unwrap_or(false);
                if !matches {
                    return;
                }
                if is_string {
                    self.handle_control_message(&data).await;
                } else {
                    self.handle_recv_chunk(&data).await;
                }
            }
            InternalEvent::SendProgress {
                conn_gen,
                transfer_id,
                bytes_sent,
            } => {
                let Some(send) = self.active_send.as_mut() else {
                    return;
                };
                if send.id != transfer_id || send.conn_gen != conn_gen {
                    return;
                }
                send.bytes_sent = bytes_sent.max(send.bytes_sent);
                let paused = send.paused.load(Ordering::SeqCst);
                let bps = if paused {
                    0.0
                } else {
                    rate(send.bytes_sent, send.started_at)
                };
                let state = if paused {
                    TransferState::Paused
                } else {
                    TransferState::Transferring
                };
                let title = send.title.clone();
                let peer = send.peer_name.clone();
                let size = send.size;
                let bytes = send.bytes_sent;
                self.emit_progress(
                    &transfer_id,
                    state,
                    &title,
                    0,
                    1,
                    bytes,
                    size,
                    bps,
                    &title,
                    &peer,
                );
            }
            InternalEvent::SendFinished {
                conn_gen,
                transfer_id,
                outcome,
            } => {
                self.handle_send_finished(conn_gen, transfer_id, outcome).await;
            }
        }
    }

    async fn handle_signal(&mut self, ev: SignalEvent) {
        match ev {
            SignalEvent::Closed(generation, reason) => {
                if generation != self.signal_gen {
                    return;
                }
                self.signal_tx = None;
                self.signal_registered = false;
                if self.signal_wanted {
                    self.signal_retry_at = Some(Instant::now() + SIGNAL_RETRY_DELAY);
                    self.emit(InternetEvent::Status(format!(
                        "Pairing service connection lost ({reason}) - reconnecting..."
                    )));
                }
            }
            SignalEvent::Message(generation, value) => {
                if generation != self.signal_gen {
                    return;
                }
                let typ = value.get("type").and_then(|v| v.as_str()).unwrap_or("");
                match typ {
                    "OPEN" => {
                        self.signal_registered = true;
                        self.signal_retry_at = None;
                        if let Some(pin) = self.host_pin.clone() {
                            self.emit(InternetEvent::Hosting { pin });
                            self.emit(InternetEvent::Status(
                                "Waiting for the other device...".into(),
                            ));
                        }
                        if self.join_target.is_some() && self.conn.is_none() {
                            self.initiate_join_offer().await;
                        }
                    }
                    "OFFER" => self.handle_remote_offer_signal(&value).await,
                    "ANSWER" => self.handle_answer_signal(&value).await,
                    "CANDIDATE" => self.handle_candidate_signal(&value).await,
                    "EXPIRE" => {
                        if self.join_target.is_some() {
                            self.emit(InternetEvent::Error(
                                "No device found with that 4-digit code. Check the code on the other device and try again."
                                    .into(),
                            ));
                            if self.conn.is_some() {
                                self.teardown_conn("Code not found").await;
                            }
                            self.fail_join_pending();
                        }
                    }
                    "ID-TAKEN" => {
                        if self.host_pin.is_some() {
                            self.emit(InternetEvent::Notice(
                                "Code already in use; generating a new code".into(),
                            ));
                            self.begin_host().await;
                        }
                    }
                    "ERROR" | "INVALID-KEY" => {
                        let msg = value
                            .get("payload")
                            .map(|p| p.to_string())
                            .unwrap_or_else(|| "Signaling error".into());
                        self.emit(InternetEvent::Error(format!("Signaling error: {msg}")));
                    }
                    "LEAVE" => {
                        let src = value.get("src").and_then(|v| v.as_str()).unwrap_or("");
                        let matches = self
                            .conn
                            .as_ref()
                            .map(|c| c.remote_peer_id == src)
                            .unwrap_or(false);
                        if matches {
                            self.teardown_conn("Peer left").await;
                        }
                    }
                    "HEARTBEAT" => {}
                    _ => {}
                }
            }
        }
    }

    async fn handle_remote_offer_signal(&mut self, value: &Value) {
        let Some(src) = value.get("src").and_then(|v| v.as_str()).map(str::to_owned) else {
            return;
        };
        if self.my_peer_id.as_deref() == Some(src.as_str()) {
            return;
        }
        let payload = &value["payload"];
        let offer: RTCSessionDescription = match serde_json::from_value(payload["sdp"].clone()) {
            Ok(o) => o,
            Err(err) => {
                tracing::warn!("internet: invalid offer SDP: {err}");
                return;
            }
        };
        let conn_id = payload
            .get("connectionId")
            .and_then(|v| v.as_str())
            .or_else(|| payload.get("label").and_then(|v| v.as_str()))
            .unwrap_or("dc")
            .to_owned();
        if self.conn.is_some() {
            self.teardown_conn("Replaced by a new connection").await;
        }
        let pc = match self.new_peer().await {
            Ok(pc) => pc,
            Err(err) => {
                self.emit(InternetEvent::Error(format!(
                    "Could not initialize WebRTC: {err}"
                )));
                return;
            }
        };
        let generation = self.next_id();
        attach_pc_handlers(&pc, generation, self.internal_tx.clone());
        let tx_dc = self.internal_tx.clone();
        pc.on_data_channel(Box::new(move |dc| {
            // Attach handlers synchronously before the transport opens the
            // channel, otherwise an immediate browser `hello` can be dropped.
            attach_dc_handlers(&dc, generation, tx_dc.clone());
            let tx = tx_dc.clone();
            Box::pin(async move {
                let _ = tx.send(InternalEvent::RemoteDataChannel {
                    conn_gen: generation,
                    dc,
                });
            })
        }));
        self.conn = Some(ActiveConn {
            generation,
            pc: Arc::clone(&pc),
            dc: None,
            remote_peer_id: src.clone(),
            connection_id: conn_id.clone(),
            peer_name: String::new(),
            role: ConnRole::Host,
            remote_desc_set: false,
            buffered_candidates: Vec::new(),
            dc_open: false,
            hello_sent: false,
            relayed: None,
            path_attempts: 0,
            path_next_check: None,
            disconnect_deadline: None,
        });
        if let Err(err) = pc.set_remote_description(offer).await {
            self.emit(InternetEvent::Error(format!(
                "Could not set remote description: {err}"
            )));
            self.teardown_conn("Offer failed").await;
            return;
        }
        if let Some(conn) = self.conn.as_mut() {
            conn.remote_desc_set = true;
        }
        let answer = match pc.create_answer(None).await {
            Ok(a) => a,
            Err(err) => {
                self.emit(InternetEvent::Error(format!(
                    "Could not create answer: {err}"
                )));
                self.teardown_conn("Answer failed").await;
                return;
            }
        };
        if let Err(err) = pc.set_local_description(answer.clone()).await {
            self.emit(InternetEvent::Error(format!(
                "Could not set local description: {err}"
            )));
            self.teardown_conn("Answer failed").await;
            return;
        }
        let mut patched = answer;
        patched.sdp = patch_max_message_size(patched.sdp);
        let payload = json!({
            "sdp": patched,
            "type": "data",
            "connectionId": conn_id,
        });
        self.signal_send(json!({
            "type": "ANSWER",
            "payload": payload,
            "dst": src,
        }));
        self.flush_buffered_candidates().await;
    }

    async fn handle_answer_signal(&mut self, value: &Value) {
        let src = value.get("src").and_then(|v| v.as_str()).unwrap_or("");
        let Some(conn) = self.conn.as_ref() else {
            return;
        };
        if !matches!(conn.role, ConnRole::Caller) {
            return;
        }
        if !src.is_empty() && conn.remote_peer_id != src {
            return;
        }
        let pc = Arc::clone(&conn.pc);
        let answer: RTCSessionDescription = match serde_json::from_value(value["payload"]["sdp"].clone())
        {
            Ok(a) => a,
            Err(err) => {
                self.emit(InternetEvent::Error(format!(
                    "Invalid WebRTC answer: {err}"
                )));
                self.teardown_conn("Invalid answer").await;
                return;
            }
        };
        if let Err(err) = pc.set_remote_description(answer).await {
            self.emit(InternetEvent::Error(format!(
                "Could not apply remote answer: {err}"
            )));
            self.teardown_conn("Answer failed").await;
            return;
        }
        if let Some(conn) = self.conn.as_mut() {
            conn.remote_desc_set = true;
        }
        self.flush_buffered_candidates().await;
    }

    async fn flush_buffered_candidates(&mut self) {
        let Some(conn) = self.conn.as_mut() else {
            return;
        };
        if !conn.remote_desc_set || conn.buffered_candidates.is_empty() {
            return;
        }
        let pc = Arc::clone(&conn.pc);
        let candidates = std::mem::take(&mut conn.buffered_candidates);
        for c in candidates {
            if let Err(err) = pc.add_ice_candidate(c).await {
                tracing::debug!("internet: add buffered ICE candidate failed: {err}");
            }
        }
    }

    async fn handle_candidate_signal(&mut self, value: &Value) {
        let src = value.get("src").and_then(|v| v.as_str()).unwrap_or("");
        let payload = &value["payload"];
        let conn_id = payload
            .get("connectionId")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let Some(init) = parse_remote_candidate(&payload["candidate"]) else {
            return;
        };
        let Some(conn) = self.conn.as_mut() else {
            return;
        };
        if !src.is_empty() && conn.remote_peer_id != src {
            return;
        }
        if !conn_id.is_empty() && conn.connection_id != conn_id {
            return;
        }
        if !conn.remote_desc_set {
            conn.buffered_candidates.push(init);
            return;
        }
        let pc = Arc::clone(&conn.pc);
        if let Err(err) = pc.add_ice_candidate(init).await {
            tracing::debug!("internet: add ICE candidate failed: {err}");
        }
    }

    async fn handle_pc_state(&mut self, conn_gen: u64, state: PcStateKind) {
        let Some(conn) = self.conn.as_mut() else {
            return;
        };
        if conn.generation != conn_gen {
            return;
        }
        match state {
            PcStateKind::Connected => {
                conn.disconnect_deadline = None;
                if conn.dc_open && conn.path_next_check.is_none() && conn.relayed.is_none() {
                    conn.path_attempts = PATH_CHECK_ATTEMPTS;
                    conn.path_next_check = Some(Instant::now());
                }
            }
            PcStateKind::Disconnected => {
                conn.disconnect_deadline = Some(Instant::now() + DISCONNECT_GRACE);
                self.emit(InternetEvent::Status(
                    "Connection interrupted - retrying...".into(),
                ));
            }
            PcStateKind::Failed => {
                self.teardown_conn("Connection failed").await;
            }
            PcStateKind::Closed => {
                self.teardown_conn("Connection closed").await;
            }
            PcStateKind::Other => {}
        }
    }

    async fn handle_dc_open(&mut self, conn_gen: u64) {
        let Some(conn) = self.conn.as_mut() else {
            return;
        };
        if conn.generation != conn_gen || conn.dc_open {
            return;
        }
        conn.dc_open = true;
        conn.disconnect_deadline = None;
        self.connect_deadline = None;
        self.join_target = None;
        self.joining_pin = None;
        let peer_label = display_peer_name(&conn.peer_name, &conn.remote_peer_id);
        if !conn.hello_sent {
            conn.hello_sent = true;
            let hello = json!({"type": "hello", "name": self.cfg.device_name});
            if let Some(dc) = conn.dc.clone() {
                let _ = dc.send_text(hello.to_string()).await;
            }
        }
        let path_at = Instant::now();
        if let Some(conn) = self.conn.as_mut() {
            conn.path_attempts = PATH_CHECK_ATTEMPTS;
            conn.path_next_check = Some(path_at);
        }
        self.emit(InternetEvent::Connected {
            peer_name: peer_label,
        });
        self.emit(InternetEvent::Status(
            "Connected - ready to share files.".into(),
        ));
        self.emit(InternetEvent::Notice("Devices connected!".into()));
    }

    async fn handle_control_message(&mut self, data: &[u8]) {
        let Ok(text) = std::str::from_utf8(data) else {
            return;
        };
        let Ok(value) = serde_json::from_str::<Value>(text) else {
            return;
        };
        let typ = value.get("type").and_then(|v| v.as_str()).unwrap_or("");
        match typ {
            "hello" => {
                let raw = value.get("name").and_then(|v| v.as_str()).unwrap_or("");
                let name: String = raw.chars().take(40).collect();
                if name.is_empty() {
                    return;
                }
                if let Some(conn) = self.conn.as_mut() {
                    conn.peer_name = name.clone();
                }
                self.emit(InternetEvent::Connected {
                    peer_name: name.clone(),
                });
            }
            "offer" => {
                let Some(id) = value.get("id").and_then(|v| v.as_str()) else {
                    return;
                };
                let name = value
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("file")
                    .to_owned();
                let rel_path = value
                    .get("relPath")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or(&name)
                    .to_owned();
                let size = value.get("size").and_then(|v| v.as_u64()).unwrap_or(0);
                let mime = value
                    .get("mime")
                    .and_then(|v| v.as_str())
                    .unwrap_or("application/octet-stream")
                    .to_owned();
                let peer_name = self
                    .conn
                    .as_ref()
                    .map(|c| display_peer_name(&c.peer_name, &c.remote_peer_id))
                    .unwrap_or_else(|| "Unknown peer".into());
                self.pending_offer = Some(PendingOffer {
                    id: id.to_owned(),
                    name: name.clone(),
                    rel_path: rel_path.clone(),
                    size,
                });
                self.emit(InternetEvent::IncomingOffer {
                    id: id.to_owned(),
                    name,
                    rel_path,
                    size,
                    mime,
                    peer_name,
                });
            }
            "accept" => {
                let Some(id) = value.get("id").and_then(|v| v.as_str()) else {
                    return;
                };
                self.handle_accept_send(id.to_owned()).await;
            }
            "decline" => {
                let Some(id) = value.get("id").and_then(|v| v.as_str()) else {
                    return;
                };
                let reason = value
                    .get("reason")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Declined")
                    .to_owned();
                self.handle_decline_send(id, &reason).await;
            }
            "pause" => {
                let Some(id) = value.get("id").and_then(|v| v.as_str()) else {
                    return;
                };
                if let Some(send) = self.active_send.as_mut()
                    && send.id == id
                {
                    send.paused.store(true, Ordering::SeqCst);
                    let title = send.title.clone();
                    let peer = send.peer_name.clone();
                    let bytes = send.bytes_sent;
                    let size = send.size;
                    self.emit_progress(
                        id,
                        TransferState::Paused,
                        &title,
                        0,
                        1,
                        bytes,
                        size,
                        0.0,
                        &title,
                        &peer,
                    );
                }
                if let Some(recv) = self.active_recv.as_mut()
                    && recv.id == id
                {
                    recv.paused = true;
                    self.emit_recv_progress_for(id, TransferState::Paused);
                }
            }
            "resume" => {
                let Some(id) = value.get("id").and_then(|v| v.as_str()) else {
                    return;
                };
                if let Some(send) = self.active_send.as_mut()
                    && send.id == id
                {
                    send.paused.store(false, Ordering::SeqCst);
                    let title = send.title.clone();
                    let peer = send.peer_name.clone();
                    let bytes = send.bytes_sent;
                    let size = send.size;
                    let bps = rate(bytes, send.started_at);
                    self.emit_progress(
                        id,
                        TransferState::Transferring,
                        &title,
                        0,
                        1,
                        bytes,
                        size,
                        bps,
                        &title,
                        &peer,
                    );
                }
                if let Some(recv) = self.active_recv.as_mut()
                    && recv.id == id
                {
                    recv.paused = false;
                    self.emit_recv_progress_for(id, TransferState::Transferring);
                }
            }
            "cancel" => {
                let Some(id) = value.get("id").and_then(|v| v.as_str()) else {
                    return;
                };
                let send_match = self
                    .active_send
                    .as_ref()
                    .map(|s| s.id == id)
                    .unwrap_or(false);
                if send_match {
                    self.cancel_active_send(id, false).await;
                } else {
                    let recv_match = self
                        .active_recv
                        .as_ref()
                        .map(|r| r.id == id)
                        .unwrap_or(false);
                    if recv_match {
                        self.cancel_active_recv(id).await;
                    }
                }
            }
            "done" => {
                let Some(id) = value.get("id").and_then(|v| v.as_str()) else {
                    return;
                };
                let expected = value
                    .get("blake3")
                    .and_then(|v| v.as_str())
                    .map(str::to_owned);
                self.finalize_recv(id, expected).await;
            }
            _ => {}
        }
    }

    async fn handle_accept_send(&mut self, id: String) {
        let spawn_info = {
            let Some(send) = self.active_send.as_mut() else {
                return;
            };
            if send.id != id || send.started {
                return;
            }
            let Some(conn) = self.conn.as_ref() else {
                return;
            };
            if conn.generation != send.conn_gen {
                return;
            }
            let Some(dc) = conn.dc.clone() else {
                return;
            };
            send.started = true;
            send.started_at = Instant::now();
            (
                dc,
                send.conn_gen,
                send.id.clone(),
                send.title.clone(),
                send.peer_name.clone(),
                send.source.clone(),
                send.size,
                Arc::clone(&send.paused),
                Arc::clone(&send.cancelled),
            )
        };
        let (dc, generation, id, title, peer, source, size, paused, cancelled) = spawn_info;
        let _ = self.store.set_state(&id, "transferring");
        self.emit(InternetEvent::HistoryChanged);
        self.emit_progress(
            &id,
            TransferState::Transferring,
            &title,
            0,
            1,
            0,
            size,
            0.0,
            &title,
            &peer,
        );
        let internal_tx = self.internal_tx.clone();
        tokio::spawn(async move {
            let outcome = run_send_task(
                dc,
                generation,
                id.clone(),
                source,
                size,
                paused,
                cancelled,
                internal_tx.clone(),
            )
            .await;
            let _ = internal_tx.send(InternalEvent::SendFinished {
                conn_gen: generation,
                transfer_id: id,
                outcome,
            });
        });
    }

    async fn handle_decline_send(&mut self, id: &str, reason: &str) {
        let matches = self
            .active_send
            .as_ref()
            .map(|s| s.id == id && !s.started)
            .unwrap_or(false);
        if !matches {
            return;
        }
        let Some(send) = self.active_send.take() else {
            return;
        };
        let label = if reason == "Skipped (duplicate)" {
            "skipped"
        } else {
            "declined"
        };
        let _ = self.store.set_state(&send.id, label);
        self.emit_progress(
            &send.id,
            TransferState::Declined,
            &send.title,
            0,
            1,
            0,
            send.size,
            0.0,
            &send.title,
            &send.peer_name,
        );
        self.emit(InternetEvent::HistoryChanged);
        let msg = if reason == "Skipped (duplicate)" {
            format!("Skipped duplicate: {}", send.title)
        } else {
            format!("Declined: {} ({reason})", send.title)
        };
        self.emit(InternetEvent::Notice(msg));
        self.start_next_send().await;
    }

    async fn handle_send_finished(
        &mut self,
        conn_gen: u64,
        transfer_id: String,
        outcome: SendOutcome,
    ) {
        let matches = self
            .active_send
            .as_ref()
            .map(|s| s.id == transfer_id && s.conn_gen == conn_gen)
            .unwrap_or(false);
        if !matches {
            return;
        }
        let Some(send) = self.active_send.take() else {
            return;
        };
        match outcome {
            SendOutcome::Completed { blake3 } => {
                let _ = self.store.set_state(&send.id, "completed");
                let _ = self.store.add_verified_bytes(&send.id, send.size);
                let _ = blake3;
                self.emit_progress(
                    &send.id,
                    TransferState::Completed,
                    &send.title,
                    1,
                    1,
                    send.size,
                    send.size,
                    0.0,
                    &send.title,
                    &send.peer_name,
                );
                self.emit(InternetEvent::HistoryChanged);
                self.emit(InternetEvent::Notice(format!("Sent {}", send.title)));
            }
            SendOutcome::Cancelled => {
                let _ = self.store.set_state(&send.id, "cancelled");
                self.emit_progress(
                    &send.id,
                    TransferState::Cancelled,
                    &send.title,
                    0,
                    1,
                    send.bytes_sent,
                    send.size,
                    0.0,
                    &send.title,
                    &send.peer_name,
                );
                self.emit(InternetEvent::HistoryChanged);
            }
            SendOutcome::Failed(message) => {
                let _ = self.store.set_error(&send.id, &message);
                self.emit(InternetEvent::Error(format!(
                    "Send failed for {}: {message}",
                    send.title
                )));
                self.emit_progress(
                    &send.id,
                    TransferState::Failed,
                    &send.title,
                    0,
                    1,
                    send.bytes_sent,
                    send.size,
                    0.0,
                    &send.title,
                    &send.peer_name,
                );
                self.emit(InternetEvent::HistoryChanged);
            }
        }
        self.start_next_send().await;
    }

    async fn handle_recv_chunk(&mut self, data: &[u8]) {
        let Some(recv) = self.active_recv.as_mut() else {
            return;
        };
        if recv.conn_gen != self.conn.as_ref().map(|c| c.generation).unwrap_or(0) {
            return;
        }
        let remaining = recv.size.saturating_sub(recv.bytes_received);
        if data.len() as u64 > remaining {
            let id = recv.id.clone();
            self.fail_active_recv(&id, "Received more data than expected")
                .await;
            return;
        }
        if let Err(err) = recv.part_file.write_all(data).await {
            let id = recv.id.clone();
            self.fail_active_recv(&id, &format!("Write failed: {err}"))
                .await;
            return;
        }
        recv.hasher.update(data);
        recv.bytes_received = recv.bytes_received.saturating_add(data.len() as u64);
        let _ = self
            .store
            .add_verified_bytes(&recv.id, data.len() as u64);
        let now = Instant::now();
        if now.duration_since(recv.last_emit) >= Duration::from_millis(120)
            || recv.bytes_received >= recv.size
        {
            recv.last_emit = now;
            let id = recv.id.clone();
            let state = if recv.paused {
                TransferState::Paused
            } else {
                TransferState::Transferring
            };
            self.emit_recv_progress_for(&id, state);
        }
    }

    async fn finalize_recv(&mut self, id: &str, expected_blake3: Option<String>) {
        let matches = self
            .active_recv
            .as_ref()
            .map(|r| r.id == id)
            .unwrap_or(false);
        if !matches {
            return;
        }
        let Some(mut recv) = self.active_recv.take() else {
            return;
        };
        if let Err(err) = recv.part_file.flush().await {
            let _ = fs::remove_file(&recv.part_path).await;
            let _ = self.store.set_error(&recv.id, &format!("flush failed: {err}"));
            self.emit_progress(
                &recv.id,
                TransferState::Failed,
                &recv.title,
                0,
                1,
                recv.bytes_received,
                recv.size,
                0.0,
                &recv.title,
                &recv.peer_name,
            );
            self.emit(InternetEvent::Error(format!(
                "Could not finalize {}: {err}",
                recv.title
            )));
            self.emit(InternetEvent::HistoryChanged);
            return;
        }
        let _ = recv.part_file.sync_all().await;
        drop(recv.part_file);
        let actual = recv.hasher.finalize().to_hex().to_string();
        let hash_ok = expected_blake3
            .as_deref()
            .map(|h| h.eq_ignore_ascii_case(&actual))
            .unwrap_or(true);
        let size_ok = recv.bytes_received == recv.size;
        if !hash_ok || !size_ok {
            let _ = fs::remove_file(&recv.part_path).await;
            let reason = if !hash_ok {
                "checksum mismatch"
            } else {
                "incomplete file"
            };
            let _ = self.store.set_error(&recv.id, reason);
            self.emit_progress(
                &recv.id,
                TransferState::Failed,
                &recv.title,
                0,
                1,
                recv.bytes_received,
                recv.size,
                0.0,
                &recv.title,
                &recv.peer_name,
            );
            self.emit(InternetEvent::Error(format!(
                "Checksum mismatch on {} - file discarded",
                recv.name
            )));
            self.emit(InternetEvent::HistoryChanged);
            return;
        }
        if fs::try_exists(&recv.final_path).await.unwrap_or(false)
            && let Err(err) = fs::remove_file(&recv.final_path).await
        {
            let _ = fs::remove_file(&recv.part_path).await;
            let _ = self.store.set_error(&recv.id, &format!("replace failed: {err}"));
            self.emit_progress(
                &recv.id,
                TransferState::Failed,
                &recv.title,
                0,
                1,
                recv.bytes_received,
                recv.size,
                0.0,
                &recv.title,
                &recv.peer_name,
            );
            self.emit(InternetEvent::Error(format!(
                "Could not replace {}: {err}",
                recv.title
            )));
            self.emit(InternetEvent::HistoryChanged);
            return;
        }
        if let Err(err) = fs::rename(&recv.part_path, &recv.final_path).await {
            let _ = fs::remove_file(&recv.part_path).await;
            let _ = self.store.set_error(&recv.id, &format!("rename failed: {err}"));
            self.emit_progress(
                &recv.id,
                TransferState::Failed,
                &recv.title,
                0,
                1,
                recv.bytes_received,
                recv.size,
                0.0,
                &recv.title,
                &recv.peer_name,
            );
            self.emit(InternetEvent::Error(format!(
                "Could not save {}: {err}",
                recv.title
            )));
            self.emit(InternetEvent::HistoryChanged);
            return;
        }
        self.seen_names.insert(recv.key.clone());
        let _ = self.store.set_state(&recv.id, "completed");
        self.emit_progress(
            &recv.id,
            TransferState::Completed,
            &recv.title,
            1,
            1,
            recv.size,
            recv.size,
            0.0,
            &recv.title,
            &recv.peer_name,
        );
        self.emit(InternetEvent::FileSaved {
            transfer_id: recv.id.clone(),
            name: recv.name.clone(),
            path: recv.final_path.clone(),
            verified: expected_blake3.is_some(),
            bytes: recv.size,
        });
        self.emit(InternetEvent::HistoryChanged);
        self.emit(InternetEvent::Notice(format!(
            "{} {}",
            if expected_blake3.is_some() {
                "Verified & saved"
            } else {
                "Saved"
            },
            recv.name
        )));
    }

    async fn teardown_conn(&mut self, reason: &str) {
        let Some(conn) = self.conn.take() else {
            return;
        };
        self.connect_deadline = None;
        self.join_target = None;
        self.joining_pin = None;
        let peer_name = display_peer_name(&conn.peer_name, &conn.remote_peer_id);
        if let Some(dc) = &conn.dc {
            let _ = dc.close().await;
        }
        let _ = conn.pc.close().await;
        if let Some(send) = self.active_send.take() {
            send.cancelled.store(true, Ordering::SeqCst);
            let _ = self.store.set_error(&send.id, reason);
            self.emit_progress(
                &send.id,
                TransferState::Cancelled,
                &send.title,
                0,
                1,
                send.bytes_sent,
                send.size,
                0.0,
                &send.title,
                &send.peer_name,
            );
            self.emit(InternetEvent::HistoryChanged);
        }
        self.send_queue.clear();
        if let Some(recv) = self.active_recv.take() {
            drop(recv.part_file);
            let _ = fs::remove_file(&recv.part_path).await;
            let _ = self.store.set_error(&recv.id, reason);
            self.emit_progress(
                &recv.id,
                TransferState::Cancelled,
                &recv.title,
                0,
                1,
                recv.bytes_received,
                recv.size,
                0.0,
                &recv.title,
                &recv.peer_name,
            );
            self.emit(InternetEvent::HistoryChanged);
        }
        if let Some(offer) = self.pending_offer.take() {
            self.emit(InternetEvent::IncomingResolved {
                id: offer.id,
                accepted: false,
                message: "Connection closed".into(),
            });
        }
        self.emit(InternetEvent::Disconnected {
            reason: format!("{reason} ({peer_name})"),
        });
    }

    async fn on_tick(&mut self) {
        let now = Instant::now();
        if let Some(at) = self.signal_retry_at
            && now >= at
        {
            self.signal_retry_at = None;
            if self.signal_wanted && self.signal_tx.is_none() && self.my_peer_id.is_some() {
                self.restart_signal();
            }
        }
        if let Some(deadline) = self.connect_deadline
            && now >= deadline
        {
            self.connect_deadline = None;
            let pending = self
                .conn
                .as_ref()
                .map(|c| !c.dc_open)
                .unwrap_or(false);
            if pending {
                self.emit(InternetEvent::Error(
                    "Could not reach that device. Make sure the code is still shown on the other device, both apps stay open, and both devices have internet."
                        .into(),
                ));
                self.teardown_conn("Connection timed out").await;
            }
        }
        let disconnect_due = self
            .conn
            .as_ref()
            .and_then(|c| c.disconnect_deadline)
            .map(|d| now >= d)
            .unwrap_or(false);
        if disconnect_due {
            self.teardown_conn("Connection interrupted").await;
            return;
        }
        let path_due = self
            .conn
            .as_ref()
            .and_then(|c| c.path_next_check)
            .map(|t| now >= t)
            .unwrap_or(false);
        if path_due {
            self.check_connection_path().await;
        }
    }

    async fn check_connection_path(&mut self) {
        let Some(conn) = self.conn.as_ref() else {
            return;
        };
        let generation = conn.generation;
        let pc = Arc::clone(&conn.pc);
        let result = detect_connection_path(&pc).await;
        let Some(conn) = self.conn.as_mut() else {
            return;
        };
        if conn.generation != generation {
            return;
        }
        match result {
            Some(relayed) => {
                conn.path_next_check = None;
                if conn.relayed != Some(relayed) {
                    conn.relayed = Some(relayed);
                    self.emit(InternetEvent::ConnectionPath { relayed });
                }
            }
            None => {
                conn.path_attempts = conn.path_attempts.saturating_sub(1);
                if conn.path_attempts == 0 {
                    conn.path_next_check = None;
                } else {
                    conn.path_next_check = Some(Instant::now() + PATH_CHECK_INTERVAL);
                }
            }
        }
    }
}

async fn run_send_task(
    dc: Arc<RTCDataChannel>,
    conn_gen: u64,
    transfer_id: String,
    source: PathBuf,
    size: u64,
    paused: Arc<AtomicBool>,
    cancelled: Arc<AtomicBool>,
    internal_tx: mpsc::UnboundedSender<InternalEvent>,
) -> SendOutcome {
    let mut file = match File::open(&source).await {
        Ok(f) => f,
        Err(err) => return SendOutcome::Failed(format!("Could not open source: {err}")),
    };
    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0u8; WEBRTC_CHUNK_SIZE];
    let mut offset: u64 = 0;
    let mut last_emit = Instant::now();
    loop {
        if cancelled.load(Ordering::SeqCst) {
            return SendOutcome::Cancelled;
        }
        if paused.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(20)).await;
            continue;
        }
        if offset >= size {
            break;
        }
        if dc.ready_state() != RTCDataChannelState::Open {
            return SendOutcome::Failed("Connection closed".into());
        }
        if dc.buffered_amount().await > BUFFER_HIGH {
            tokio::time::sleep(Duration::from_millis(10)).await;
            continue;
        }
        let remaining = usize::try_from(size - offset).unwrap_or(usize::MAX);
        let to_read = remaining.min(WEBRTC_CHUNK_SIZE);
        let n = match file.read(&mut buf[..to_read]).await {
            Ok(n) => n,
            Err(err) => return SendOutcome::Failed(format!("Read failed: {err}")),
        };
        if n == 0 {
            return SendOutcome::Failed("Source file changed during transfer".into());
        }
        hasher.update(&buf[..n]);
        let chunk = Bytes::copy_from_slice(&buf[..n]);
        if let Err(err) = dc.send(&chunk).await {
            return SendOutcome::Failed(format!("Send failed: {err}"));
        }
        offset = offset.saturating_add(n as u64);
        let now = Instant::now();
        if now.duration_since(last_emit) >= Duration::from_millis(120) || offset >= size {
            last_emit = now;
            let _ = internal_tx.send(InternalEvent::SendProgress {
                conn_gen,
                transfer_id: transfer_id.clone(),
                bytes_sent: offset,
            });
        }
        if dc.buffered_amount().await > BUFFER_HIGH {
            while dc.buffered_amount().await > BUFFER_LOW {
                if cancelled.load(Ordering::SeqCst) {
                    return SendOutcome::Cancelled;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
    }
    if cancelled.load(Ordering::SeqCst) {
        return SendOutcome::Cancelled;
    }
    let blake3 = hasher.finalize().to_hex().to_string();
    let done = json!({"type": "done", "id": transfer_id, "blake3": blake3});
    if let Err(err) = dc.send_text(done.to_string()).await {
        return SendOutcome::Failed(format!("Completion signal failed: {err}"));
    }
    SendOutcome::Completed { blake3 }
}

fn attach_dc_handlers(
    dc: &Arc<RTCDataChannel>,
    conn_gen: u64,
    internal_tx: mpsc::UnboundedSender<InternalEvent>,
) {
    let tx_open = internal_tx.clone();
    dc.on_open(Box::new(move || {
        let tx = tx_open.clone();
        Box::pin(async move {
            let _ = tx.send(InternalEvent::DataChannelOpened { conn_gen });
        })
    }));
    let tx_msg = internal_tx.clone();
    dc.on_message(Box::new(move |msg: DataChannelMessage| {
        let tx = tx_msg.clone();
        Box::pin(async move {
            let data = msg.data.to_vec();
            let _ = tx.send(InternalEvent::DataChannelMessage {
                conn_gen,
                is_string: msg.is_string,
                data,
            });
        })
    }));
    let tx_close = internal_tx;
    dc.on_close(Box::new(move || {
        let tx = tx_close.clone();
        Box::pin(async move {
            let _ = tx.send(InternalEvent::DataChannelClosed { conn_gen });
        })
    }));
}

fn attach_pc_handlers(
    pc: &Arc<RTCPeerConnection>,
    conn_gen: u64,
    internal_tx: mpsc::UnboundedSender<InternalEvent>,
) {
    let tx_cand = internal_tx.clone();
    pc.on_ice_candidate(Box::new(move |candidate: Option<RTCIceCandidate>| {
        let tx = tx_cand.clone();
        Box::pin(async move {
            if let Some(candidate) = candidate
                && let Ok(mut init) = candidate.to_json()
            {
                init.sdp_mid = Some("0".into());
                init.sdp_mline_index = Some(0);
                let _ = tx.send(InternalEvent::LocalCandidate { conn_gen, init });
            }
        })
    }));
    let tx_state = internal_tx;
    pc.on_peer_connection_state_change(Box::new(move |state| {
        let tx = tx_state.clone();
        Box::pin(async move {
            let kind = match state {
                RTCPeerConnectionState::Connected => PcStateKind::Connected,
                RTCPeerConnectionState::Disconnected => PcStateKind::Disconnected,
                RTCPeerConnectionState::Failed => PcStateKind::Failed,
                RTCPeerConnectionState::Closed => PcStateKind::Closed,
                _ => PcStateKind::Other,
            };
            let _ = tx.send(InternalEvent::PcState {
                conn_gen,
                state: kind,
            });
        })
    }));
}

async fn build_peer_connection(ice_servers: &[RTCIceServer]) -> Result<Arc<RTCPeerConnection>> {
    let mut media = MediaEngine::default();
    media
        .register_default_codecs()
        .map_err(|e| CoreError::Transport(format!("register_default_codecs failed: {e}")))?;
    let mut registry = Registry::new();
    registry = register_default_interceptors(registry, &mut media)
        .map_err(|e| CoreError::Transport(format!("interceptors failed: {e}")))?;
    let mut setting_engine = SettingEngine::default();
    setting_engine.set_sctp_max_message_size_can_send(SctpMaxMessageSize::Bounded(
        WEBRTC_CHUNK_SIZE as u32,
    ));
    let api = APIBuilder::new()
        .with_media_engine(media)
        .with_interceptor_registry(registry)
        .with_setting_engine(setting_engine)
        .build();
    let cfg = RTCConfiguration {
        ice_servers: ice_servers.to_vec(),
        ..Default::default()
    };
    let pc = api
        .new_peer_connection(cfg)
        .await
        .map_err(|e| CoreError::Transport(format!("new_peer_connection failed: {e}")))?;
    Ok(Arc::new(pc))
}

fn spawn_signal_client(
    generation: u64,
    my_id: String,
    internal_tx: mpsc::UnboundedSender<InternalEvent>,
) -> mpsc::UnboundedSender<Value> {
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<Value>();
    tokio::spawn(async move {
        let token = random_hex::<16>();
        let url = format!(
            "wss://{PEERJS_HOST}/peerjs?key={PEERJS_KEY}&id={my_id}&token={token}&version={PEERJS_VERSION}"
        );
        let ws = match tokio_tungstenite::connect_async(&url).await {
            Ok((ws, _)) => ws,
            Err(err) => {
                let _ = internal_tx.send(InternalEvent::Signal(SignalEvent::Closed(
                    generation,
                    format!("connect failed: {err}"),
                )));
                return;
            }
        };
        let (mut write, mut read) = ws.split();
        let mut hb = tokio::time::interval(Duration::from_secs(5));
        hb.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        hb.tick().await;
        loop {
            tokio::select! {
                cmd = cmd_rx.recv() => match cmd {
                    Some(value) => {
                        let text = value.to_string();
                        if let Err(err) = write.send(WsMessage::Text(text.into())).await {
                            let _ = internal_tx.send(InternalEvent::Signal(SignalEvent::Closed(
                                generation,
                                format!("send failed: {err}"),
                            )));
                            break;
                        }
                    }
                    None => {
                        let _ = write.close().await;
                        break;
                    }
                },
                msg = read.next() => match msg {
                    Some(Ok(WsMessage::Text(text))) => {
                        match serde_json::from_str::<Value>(text.as_str()) {
                            Ok(value) => {
                                let _ = internal_tx.send(InternalEvent::Signal(
                                    SignalEvent::Message(generation, value),
                                ));
                            }
                            Err(err) => tracing::debug!("internet: bad signaling JSON: {err}"),
                        }
                    }
                    Some(Ok(WsMessage::Ping(payload))) => {
                        let _ = write.send(WsMessage::Pong(payload)).await;
                    }
                    Some(Ok(WsMessage::Close(_))) | None => {
                        let _ = internal_tx.send(InternalEvent::Signal(SignalEvent::Closed(
                            generation,
                            "socket closed".into(),
                        )));
                        break;
                    }
                    Some(Ok(_)) => {}
                    Some(Err(err)) => {
                        let _ = internal_tx.send(InternalEvent::Signal(SignalEvent::Closed(
                            generation,
                            format!("socket error: {err}"),
                        )));
                        break;
                    }
                },
                _ = hb.tick() => {
                    let hb_msg = json!({"type": "HEARTBEAT"}).to_string();
                    if write.send(WsMessage::Text(hb_msg.into())).await.is_err() {
                        let _ = internal_tx.send(InternalEvent::Signal(SignalEvent::Closed(
                            generation,
                            "heartbeat failed".into(),
                        )));
                        break;
                    }
                }
            }
        }
    });
    cmd_tx
}

async fn fetch_cloudflare_ice() -> Vec<RTCIceServer> {
    let client = match reqwest::Client::builder()
        .timeout(ICE_CREDENTIALS_TIMEOUT)
        .build()
    {
        Ok(c) => c,
        Err(_) => return Vec::new(),
    };
    let resp = match client
        .get(TURN_CREDENTIALS_URL)
        .header("cache-control", "no-store")
        .send()
        .await
    {
        Ok(r) if r.status().is_success() => r,
        _ => return Vec::new(),
    };
    let value: Value = match resp.json().await {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };
    let Some(servers) = value.get("iceServers").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for s in servers {
        let mut urls = Vec::new();
        if let Some(arr) = s.get("urls").and_then(|v| v.as_array()) {
            for u in arr {
                if let Some(u) = u.as_str() {
                    urls.push(u.to_owned());
                }
            }
        } else if let Some(u) = s.get("urls").and_then(|v| v.as_str()) {
            urls.push(u.to_owned());
        }
        if urls.is_empty() {
            continue;
        }
        out.push(RTCIceServer {
            urls,
            username: s
                .get("username")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_owned(),
            credential: s
                .get("credential")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_owned(),
            ..Default::default()
        });
    }
    out
}

fn fallback_ice_servers() -> Vec<RTCIceServer> {
    vec![
        RTCIceServer {
            urls: vec!["stun:stun.l.google.com:19302".into()],
            ..Default::default()
        },
        RTCIceServer {
            urls: vec!["stun:stun1.l.google.com:19302".into()],
            ..Default::default()
        },
        RTCIceServer {
            urls: vec!["stun:stun.cloudflare.com:3478".into()],
            ..Default::default()
        },
        RTCIceServer {
            urls: vec![
                "turn:152.67.9.43:3478".into(),
                "turn:152.67.9.43:3478?transport=tcp".into(),
                "turn:152.67.9.43:443?transport=tcp".into(),
            ],
            username: "contus".into(),
            credential: "SAE@admin".into(),
            ..Default::default()
        },
        RTCIceServer {
            urls: vec![
                "turn:146.190.244.213:3478".into(),
                "turn:146.190.244.213:3478?transport=tcp".into(),
                "turn:turn.quickblox.com:3478".into(),
                "turn:turn.quickblox.com:3478?transport=tcp".into(),
            ],
            username: "quickblox".into(),
            credential: "baccb97ba2d92d71e26eb9886da5f1e0".into(),
            ..Default::default()
        },
        RTCIceServer {
            urls: vec![
                "turn:188.40.107.24:3478".into(),
                "turn:188.40.107.24:3478?transport=tcp".into(),
                "turn:turn.bettercrewl.ink:3478".into(),
                "turn:turn.bettercrewl.ink:3478?transport=tcp".into(),
            ],
            username: "M9DRVaByiujoXeuYAAAG".into(),
            credential: "TpHR9HQNZ8taxjb3".into(),
            ..Default::default()
        },
        RTCIceServer {
            urls: vec![
                "turn:47.96.130.35:3478".into(),
                "turn:47.96.130.35:3478?transport=tcp".into(),
            ],
            username: "webrtc".into(),
            credential: "Webrtc987123654".into(),
            ..Default::default()
        },
    ]
}

async fn detect_connection_path(pc: &Arc<RTCPeerConnection>) -> Option<bool> {
    let report = pc.get_stats().await;
    let mut best: Option<(&ICECandidatePairStats, u8)> = None;
    for rep in report.reports.values() {
        if let StatsReportType::CandidatePair(pair) = rep {
            let ok = matches!(pair.state, CandidatePairState::Succeeded);
            let score = if pair.nominated && ok {
                3
            } else if pair.nominated {
                2
            } else if ok {
                1
            } else {
                0
            };
            if score == 0 {
                continue;
            }
            if best.map(|(_, s)| score > s).unwrap_or(true) {
                best = Some((pair, score));
            }
        }
    }
    let (pair, _) = best?;
    let mut relayed = false;
    for rep in report.reports.values() {
        match rep {
            StatsReportType::LocalCandidate(c) if c.id == pair.local_candidate_id => {
                relayed |= matches!(c.candidate_type, CandidateType::Relay);
            }
            StatsReportType::RemoteCandidate(c) if c.id == pair.remote_candidate_id => {
                relayed |= matches!(c.candidate_type, CandidateType::Relay);
            }
            _ => {}
        }
    }
    Some(relayed)
}

fn parse_remote_candidate(value: &Value) -> Option<RTCIceCandidateInit> {
    match value {
        Value::String(s) if !s.is_empty() => Some(RTCIceCandidateInit {
            candidate: s.clone(),
            sdp_mid: Some("0".into()),
            sdp_mline_index: Some(0),
            username_fragment: None,
        }),
        Value::Object(map) => {
            let (candidate, inner_map) = match map.get("candidate") {
                Some(Value::String(s)) if !s.is_empty() => (s.clone(), None),
                Some(Value::Object(inner)) => {
                    let s = inner.get("candidate").and_then(|v| v.as_str())?;
                    (s.to_owned(), Some(inner))
                }
                _ => return None,
            };
            let lookup = |key: &str| -> Option<&Value> {
                map.get(key)
                    .or_else(|| inner_map.and_then(|m| m.get(key)))
            };
            let sdp_mid = lookup("sdpMid")
                .or_else(|| lookup("sdp_mid"))
                .and_then(|v| v.as_str())
                .map(str::to_owned);
            let sdp_mline_index = lookup("sdpMLineIndex")
                .or_else(|| lookup("sdp_mline_index"))
                .and_then(|v| v.as_u64())
                .and_then(|n| u16::try_from(n).ok());
            let username_fragment = lookup("usernameFragment")
                .or_else(|| lookup("username_fragment"))
                .and_then(|v| v.as_str())
                .map(str::to_owned);
            Some(RTCIceCandidateInit {
                candidate,
                sdp_mid,
                sdp_mline_index,
                username_fragment,
            })
        }
        _ => None,
    }
}

/// Patch the SDP `a=max-message-size` attribute to 65535 so browser senders
/// bound chunks to the limit supported by `webrtc` 0.14. Call after
/// `set_local_description` on the serialized copy sent to the peer.
pub fn patch_max_message_size(sdp: String) -> String {
    let eol = if sdp.contains("\r\n") { "\r\n" } else { "\n" };
    let trailing = sdp.ends_with(eol);
    let lines: Vec<&str> = sdp.lines().collect();
    let Some(start) = lines.iter().position(|l| l.starts_with("m=application")) else {
        return sdp;
    };
    let end = lines[start + 1..]
        .iter()
        .position(|l| l.starts_with("m="))
        .map(|i| start + 1 + i)
        .unwrap_or(lines.len());
    let mut out: Vec<String> = Vec::with_capacity(lines.len() + 1);
    for (i, line) in lines.iter().enumerate() {
        if i == start {
            out.push((*line).to_owned());
            out.push(format!("a=max-message-size:{WEBRTC_CHUNK_SIZE}"));
            continue;
        }
        if i > start && i < end && line.starts_with("a=max-message-size:") {
            continue;
        }
        out.push((*line).to_owned());
    }
    let mut patched = out.join(eol);
    if trailing {
        patched.push_str(eol);
    }
    patched
}

/// Browser-equivalent relative path sanitization.
pub fn sanitize_rel_segments(raw_rel: &str) -> Vec<String> {
    raw_rel
        .replace('\\', "/")
        .split('/')
        .map(|segment| {
            segment
                .chars()
                .map(|c| match c {
                    '<' | '>' | ':' | '"' | '|' | '?' | '*' => '_',
                    c if (c as u32) <= 0x1f => '_',
                    c => c,
                })
                .collect::<String>()
                .trim()
                .to_owned()
        })
        .filter(|s| !s.is_empty() && s != "." && s != "..")
        .collect()
}

fn unique_keep_both_path(
    original: &Path,
    segs: &[String],
    seen_names: &HashSet<String>,
) -> PathBuf {
    if !original.exists() {
        let key = segs.join("/");
        if !seen_names.contains(&key) {
            return original.to_path_buf();
        }
    }
    let parent = original.parent().unwrap_or_else(|| Path::new("."));
    let stem = original
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".into());
    let ext = original.extension().map(|e| e.to_string_lossy().into_owned());
    let dirs = &segs[..segs.len().saturating_sub(1)];
    for n in 1u64..=100_000 {
        let name = match &ext {
            Some(e) if !e.is_empty() => format!("{stem} ({n}).{e}"),
            _ => format!("{stem} ({n})"),
        };
        let mut candidate_key = dirs.join("/");
        if !candidate_key.is_empty() {
            candidate_key.push('/');
        }
        candidate_key.push_str(&name);
        let candidate = parent.join(&name);
        if !candidate.exists() && !seen_names.contains(&candidate_key) {
            return candidate;
        }
    }
    keep_both_path(original)
}

fn display_peer_name(name: &str, remote_peer_id: &str) -> String {
    if !name.trim().is_empty() {
        return name.trim().chars().take(40).collect();
    }
    let suffix: String = remote_peer_id
        .chars()
        .rev()
        .take(8)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    if suffix.is_empty() {
        "Connected device".into()
    } else {
        format!("Device {suffix}")
    }
}

fn rate(bytes: u64, started: Instant) -> f64 {
    let elapsed = started.elapsed().as_secs_f64();
    if elapsed > 0.001 {
        bytes as f64 / elapsed
    } else {
        0.0
    }
}

fn generate_pin() -> String {
    if let Ok(pin) = crate::pairing::generate_pin_4() {
        return pin;
    }
    let ns = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    format!("{:04}", u32::from(ns) % 10_000)
}

fn random_bytes<const N: usize>() -> [u8; N] {
    let mut raw = [0u8; N];
    if getrandom::fill(&mut raw).is_err() {
        let seed = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        for (i, b) in raw.iter_mut().enumerate() {
            *b = ((seed.rotate_left((i as u32 * 7) % 64) >> ((i % 8) * 8)) & 0xff) as u8;
        }
    }
    raw
}

fn random_hex<const N: usize>() -> String {
    let bytes = random_bytes::<N>();
    let mut out = String::with_capacity(N * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn generate_native_peer_id() -> String {
    format!("{NATIVE_PEER_PREFIX}{}", random_hex::<8>())
}

fn generate_connection_id() -> String {
    format!("dc_{}", random_hex::<8>())
}

fn generate_transfer_id() -> String {
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let seq = TRANSFER_COUNTER.fetch_add(1, Ordering::Relaxed);
    let rand = random_bytes::<2>();
    format!(
        "net-{ms:x}-{:x}{:02x}{:02x}",
        seq & 0xffff,
        rand[0],
        rand[1]
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patches_max_message_size_without_duplicates() {
        let sdp = "v=0\r\nm=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\na=max-message-size:262144\r\nc=IN IP4 0.0.0.0\r\n";
        let patched = patch_max_message_size(sdp.to_owned());
        assert!(patched.contains("a=max-message-size:65535\r\n"));
        assert!(!patched.contains("262144"));
        assert_eq!(patched.matches("a=max-message-size:").count(), 1);
        assert_eq!(patched.matches("m=application").count(), 1);
    }

    #[test]
    fn sanitizes_like_browser() {
        assert_eq!(
            sanitize_rel_segments("..\\folder/./a<b>c?.txt"),
            vec!["folder".to_owned(), "a_b_c_.txt".to_owned()]
        );
        assert_eq!(
            sanitize_rel_segments("../../"),
            Vec::<String>::new()
        );
        assert_eq!(
            sanitize_rel_segments("  file.txt  "),
            vec!["file.txt".to_owned()]
        );
    }

    #[test]
    fn parses_browser_candidate_shapes() {
        let v = json!({
            "candidate": {"candidate": "candidate:1 1 udp 1 1.2.3.4 5000 typ host", "sdpMid": "0", "sdpMLineIndex": 0}
        });
        let init = parse_remote_candidate(&v);
        assert!(init.is_some());
        let direct = parse_remote_candidate(&json!({"candidate": "candidate:2 1 udp 1 1.2.3.5 5000 typ host"}));
        assert!(direct.is_some());
    }
}
