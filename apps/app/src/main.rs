#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::net::SocketAddr;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use slint::{Model, ModelRc, VecModel};
use tokio::sync::mpsc;
use transfer_core::config::{ConflictPolicy, EngineConfig};
use transfer_core::discovery::{self, DiscoveredPeer};
use transfer_core::identity::parse_fingerprint_hex;
use transfer_core::internet::{InternetAction, InternetConfig, InternetEvent, InternetHandle};
use transfer_core::pairing::{
    DEFAULT_PAIR_TTL_SECS, PairingToken, QrPairingOffer, handle_pair_after_request,
    send_pair_request_stream,
};
use transfer_core::progress::{ProgressSnapshot, TransferControl, TransferState};
use transfer_core::protocol::{ControlMessage, read_frame_with_limit, write_frame};
use transfer_core::store::TransferStore;
use transfer_core::transfer::{recv_batch_after_offer_controlled, send_batch_quic};
use transfer_core::transport::{bind_client, bind_server_preferred};

slint::include_modules!();

fn conflict_from_index(idx: i32) -> ConflictPolicy {
    match idx {
        0 => ConflictPolicy::Ask,
        1 => ConflictPolicy::KeepBoth,
        2 => ConflictPolicy::Skip,
        3 => ConflictPolicy::Replace,
        _ => ConflictPolicy::KeepBoth,
    }
}

/// Determine the primary outbound LAN IPv4 address without sending any packets.
fn detect_local_lan_ip() -> Option<std::net::IpAddr> {
    let sock = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect("8.8.8.8:80").ok()?;
    let ip = sock.local_addr().ok()?.ip();
    if ip.is_unspecified() {
        None
    } else {
        Some(ip)
    }
}

/// Render a crisp scannable QR code (black modules on white quiet zone) into a Slint Image.
fn render_qr_image(payload: &str) -> Result<slint::Image> {
    use qrcode::{Color, QrCode};
    let code = QrCode::new(payload.as_bytes())
        .map_err(|e| anyhow::anyhow!("QR encode failed: {e}"))?;
    let modules = code.width();
    let quiet = 4usize;
    let total = modules + quiet * 2;
    let scale = 6usize;
    let size = (total * scale) as u32;
    let mut buf = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(size, size);
    let slice = buf.make_mut_slice();
    let white = slint::Rgba8Pixel { r: 255, g: 255, b: 255, a: 255 };
    let black = slint::Rgba8Pixel { r: 17, g: 24, b: 39, a: 255 };
    slice.fill(white);
    for my in 0..modules {
        for mx in 0..modules {
            if code[(mx, my)] == Color::Dark {
                for dy in 0..scale {
                    let y = (my + quiet) * scale + dy;
                    for dx in 0..scale {
                        let x = (mx + quiet) * scale + dx;
                        slice[y * (size as usize) + x] = black;
                    }
                }
            }
        }
    }
    Ok(slint::Image::from_rgba8(buf))
}

fn new_tx_id() -> String {
    let ns = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("tx-{ns:x}")
}

fn format_bytes(bytes: u64) -> String {
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = MIB * 1024.0;
    if bytes as f64 >= GIB {
        format!("{:.2} GiB", bytes as f64 / GIB)
    } else if bytes as f64 >= MIB {
        format!("{:.1} MiB", bytes as f64 / MIB)
    } else if bytes >= 1024 {
        format!("{:.1} KiB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

fn platform_icon_for(os: &str) -> &'static str {
    match os.to_ascii_lowercase().as_str() {
        "android" | "ios" => "phone",
        "linux" => "desktop",
        _ => "laptop",
    }
}

fn state_visuals(state: TransferState) -> (&'static str, &'static str, &'static str) {
    match state {
        TransferState::Completed => ("completed", "Completed", "check"),
        TransferState::Paused => ("paused", "Paused", "pause"),
        TransferState::Cancelled => ("cancelled", "Cancelled", "close"),
        TransferState::Failed => ("error", "Failed", "warn"),
        TransferState::Declined => ("cancelled", "Declined", "close"),
        TransferState::Verifying => ("verifying", "Verifying", "check"),
        TransferState::Offering | TransferState::AwaitingApproval | TransferState::NegotiatingResume => {
            ("connecting", "Connecting", "refresh")
        }
        _ => ("transferring", "Transferring", "send"),
    }
}

fn format_eta(secs: u64) -> String {
    if secs >= 3600 {
        let h = secs / 3600;
        let m = (secs % 3600) / 60;
        if m > 0 {
            format!("{h}h {m}m left")
        } else {
            format!("{h}h left")
        }
    } else if secs >= 60 {
        let m = secs / 60;
        let s = secs % 60;
        if s > 0 {
            format!("{m}m {s}s left")
        } else {
            format!("{m}m left")
        }
    } else {
        format!("{secs}s left")
    }
}

fn update_transfer_model(
    ui: &MainWindow,
    snap: &ProgressSnapshot,
    title: &str,
    peer_name: &str,
    is_paused_override: bool,
) {
    let effective_state = if is_paused_override && snap.state == TransferState::Transferring {
        TransferState::Paused
    } else {
        snap.state
    };
    let (state_key, state_label, state_icon) = state_visuals(effective_state);
    let ratio = if snap.bytes_total > 0 {
        (snap.bytes_done as f64 / snap.bytes_total as f64).clamp(0.0, 1.0) as f32
    } else if effective_state == TransferState::Completed {
        1.0
    } else {
        0.0
    };
    let mib_s = snap.bytes_per_sec / (1024.0 * 1024.0);
    let eta = snap
        .eta_seconds
        .map(format_eta)
        .unwrap_or_else(|| "—".into());
    let row = TransferItem {
        id: snap.transfer_id.clone().into(),
        title: title.into(),
        peer_name: peer_name.into(),
        state: state_key.into(),
        state_label: state_label.into(),
        state_icon: state_icon.into(),
        current_file: snap.current_file.clone().into(),
        files_label: format!("{} / {} files", snap.files_done, snap.files_total).into(),
        bytes_label: format!(
            "{} / {}",
            format_bytes(snap.bytes_done),
            format_bytes(snap.bytes_total)
        )
        .into(),
        speed_label: if effective_state == TransferState::Transferring {
            format!("{mib_s:.1} MiB/s").into()
        } else {
            state_label.into()
        },
        eta_label: if effective_state == TransferState::Transferring {
            eta.into()
        } else {
            "—".into()
        },
        progress: ratio,
        error_what: "".into(),
        error_next: "".into(),
        is_serious_error: false,
        files: {
            let file_rows: Vec<TransferFileItem> = snap
                .files
                .iter()
                .map(|f| {
                    let prog = if f.bytes_total > 0 {
                        (f.bytes_done as f32 / f.bytes_total as f32).clamp(0.0, 1.0)
                    } else if f.state == "done" || f.state == "skipped" {
                        1.0
                    } else {
                        0.0
                    };
                    let meta = match f.state.as_str() {
                        "done" => format!("Done • {}", format_bytes(f.bytes_total)),
                        "skipped" => format!("Skipped • {}", format_bytes(f.bytes_total)),
                        "active" => {
                            let left = f.bytes_total.saturating_sub(f.bytes_done);
                            format!(
                                "{} / {} • {} left",
                                format_bytes(f.bytes_done),
                                format_bytes(f.bytes_total),
                                format_bytes(left)
                            )
                        }
                        _ => format!("Queued • {}", format_bytes(f.bytes_total)),
                    };
                    TransferFileItem {
                        name: f.name.clone().into(),
                        meta: meta.into(),
                        state: f.state.clone().into(),
                        progress: prog,
                    }
                })
                .collect();
            ModelRc::from(Rc::new(VecModel::from(file_rows)))
        },
    };

    let model = ui.get_transfers();
    if snap.state == TransferState::Cancelled {
        let kept: Vec<TransferItem> = (0..model.row_count())
            .filter_map(|i| model.row_data(i))
            .filter(|r| r.id != row.id)
            .collect();
        ui.set_transfers(ModelRc::from(Rc::new(VecModel::from(kept))));
        return;
    }
    for i in 0..model.row_count() {
        if let Some(existing) = model.row_data(i)
            && existing.id == row.id
        {
            model.set_row_data(i, row);
            return;
        }
    }
    let mut rows: Vec<TransferItem> = (0..model.row_count())
        .filter_map(|i| model.row_data(i))
        .collect();
    rows.insert(0, row);
    ui.set_transfers(ModelRc::from(Rc::new(VecModel::from(rows))));
}

/// Surface a sender-side failure in both the transfer list and the toast so the
/// UI never stays stuck on "Sending..." with no feedback.
fn report_send_failure(
    weak: &slint::Weak<MainWindow>,
    tx_id: &str,
    title: &str,
    peer_label: &str,
    message: &str,
) {
    let weak = weak.clone();
    let tx_id = tx_id.to_owned();
    let title = title.to_owned();
    let peer = if peer_label.trim().is_empty() {
        "Recipient".to_owned()
    } else {
        peer_label.to_owned()
    };
    let message = message.to_owned();
    let toast_msg = message.clone();
    let _ = slint::invoke_from_event_loop(move || {
        let Some(ui) = weak.upgrade() else { return };
        let snap = ProgressSnapshot {
            transfer_id: tx_id,
            state: TransferState::Failed,
            current_file: message.clone(),
            files_done: 0,
            files_total: 0,
            bytes_done: 0,
            bytes_total: 0,
            bytes_per_sec: 0.0,
            eta_seconds: None,
            files: Vec::new(),
        };
        update_transfer_model(&ui, &snap, &title, &peer, false);
        ui.set_toast_text(toast_msg.into());
    });
}

fn path_dedup_key(path: &std::path::Path) -> String {
    let s = path.to_string_lossy();
    if cfg!(windows) {
        s.replace('/', "\\").to_lowercase()
    } else {
        s.into_owned()
    }
}

fn push_unique_path(list: &mut Vec<PathBuf>, path: PathBuf) -> bool {
    let key = path_dedup_key(&path);
    if list.iter().any(|existing| path_dedup_key(existing) == key) {
        return false;
    }
    list.push(path);
    true
}

fn rebuild_selected_files_ui(ui: &MainWindow, list: &[PathBuf]) {
    if list.is_empty() {
        ui.set_selection_summary("No files or folders selected".into());
        ui.set_selected_files(ModelRc::from(Rc::new(VecModel::from(Vec::<FileRow>::new()))));
        return;
    }
    let rows: Vec<FileRow> = list
        .iter()
        .map(|p| {
            let name = p
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| p.display().to_string());
            let meta = match std::fs::metadata(p) {
                Ok(m) if m.is_dir() => "Folder".to_owned(),
                Ok(m) => format_bytes(m.len()),
                Err(_) => "Item".to_owned(),
            };
            FileRow {
                name: name.into(),
                meta: meta.into(),
            }
        })
        .collect();
    ui.set_selection_summary(format!("{} item(s) selected", list.len()).into());
    ui.set_selected_files(ModelRc::from(Rc::new(VecModel::from(rows))));
}

fn sanitize_device_name(raw: &str) -> String {
    raw.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .trim()
        .chars()
        .take(48)
        .collect()
}

fn load_device_name(data_dir: &std::path::Path, fallback: &str) -> String {
    let path = data_dir.join("device_name.txt");
    if let Ok(raw) = std::fs::read_to_string(path) {
        let cleaned = sanitize_device_name(&raw);
        if !cleaned.is_empty() {
            return cleaned;
        }
    }
    fallback.to_owned()
}

fn save_device_name(data_dir: &std::path::Path, name: &str) -> std::io::Result<()> {
    std::fs::create_dir_all(data_dir)?;
    std::fs::write(data_dir.join("device_name.txt"), name)
}

#[derive(Clone, Debug)]
struct LastPeer {
    label: String,
    addr: String,
    fingerprint: String,
}

fn load_last_peer(data_dir: &std::path::Path) -> Option<LastPeer> {
    let raw = std::fs::read_to_string(data_dir.join("last_peer.txt")).ok()?;
    let mut lines = raw.lines();
    let label = lines.next()?.trim().to_owned();
    let addr = lines.next()?.trim().to_owned();
    let fingerprint = lines.next().unwrap_or("").trim().to_owned();
    if addr.is_empty() {
        return None;
    }
    Some(LastPeer {
        label,
        addr,
        fingerprint,
    })
}

fn save_last_peer(data_dir: &std::path::Path, peer: &LastPeer) {
    let _ = std::fs::create_dir_all(data_dir);
    let content = format!(
        "{}\n{}\n{}",
        peer.label.replace(['\r', '\n'], " "),
        peer.addr.replace(['\r', '\n'], ""),
        peer.fingerprint.replace(['\r', '\n'], "")
    );
    let _ = std::fs::write(data_dir.join("last_peer.txt"), content);
}

#[cfg(windows)]
fn available_disk_bytes(path: &std::path::Path) -> Option<u64> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let dir = if path.is_dir() {
        path.to_path_buf()
    } else {
        path.parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| path.to_path_buf())
    };
    let out = std::process::Command::new("cmd")
        .args(["/C", "dir", "/-C"])
        .arg(&dir)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let line = text.lines().rev().find(|l| l.contains("bytes free"))?;
    let digits: String = line
        .split_whitespace()
        .rev()
        .skip(2)
        .next()?
        .chars()
        .filter(|c| c.is_ascii_digit())
        .collect();
    digits.parse::<u64>().ok()
}

#[cfg(not(windows))]
fn available_disk_bytes(_path: &std::path::Path) -> Option<u64> {
    None
}

fn friendly_send_error(msg: &str) -> String {
    let lower = msg.to_ascii_lowercase();
    if lower.contains("connection lost") || lower.contains("timed out") || lower.contains("reset") {
        "Connection lost — tap Retry / Resume when the other device is back online.".to_owned()
    } else {
        format!("Send failed: {msg}")
    }
}

type RetryEntry = (Vec<PathBuf>, SocketAddr, Option<[u8; 32]>, String, ConflictPolicy);

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();

    let data_dir = platform::app_data_dir();
    let recv_dir_default = platform::default_receive_dir();
    let _ = std::fs::create_dir_all(&recv_dir_default);
    let device_name = load_device_name(&data_dir, &platform::default_device_name());
    let device_name_state: Arc<Mutex<String>> = Arc::new(Mutex::new(device_name.clone()));
    let identity = platform::load_or_create_identity(&data_dir, &device_name)?;
    let db_path = data_dir.join("lanxfer.db");
    let store = Arc::new(TransferStore::open(&db_path)?);

    let rt = Arc::new(
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()?,
    );

    let ui = MainWindow::new().map_err(|e| anyhow::anyhow!("Slint init failed: {e}"))?;
    ui.set_device_name(device_name.clone().into());
    ui.set_device_name_draft(device_name.clone().into());
    ui.set_device_fingerprint(identity.fingerprint_hex().into());
    ui.set_dest_dir(recv_dir_default.display().to_string().into());
    ui.set_app_version(env!("CARGO_PKG_VERSION").into());

    let selected_paths: Arc<Mutex<Vec<PathBuf>>> = Arc::new(Mutex::new(Vec::new()));
    let retry_map: Arc<Mutex<std::collections::HashMap<String, RetryEntry>>> =
        Arc::new(Mutex::new(std::collections::HashMap::new()));
    if let Some(last) = load_last_peer(&data_dir)
        && !last.addr.trim().is_empty()
    {
        ui.set_selected_peer_label(last.label.into());
        ui.set_target_addr(last.addr.into());
        ui.set_target_fingerprint(last.fingerprint.into());
    }

    // Wire native OS file/folder drag-and-drop onto the Slint window via winit.
    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    {
        use slint::winit_030::{EventResult, WinitWindowAccessor, winit};
        let weak_drop = ui.as_weak();
        let sel_drop = Arc::clone(&selected_paths);
        ui.window().on_winit_window_event(move |_win, event| {
            if let winit::event::WindowEvent::DroppedFile(path) = event {
                let file_name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| path.display().to_string());
                let added = if let Ok(mut list) = sel_drop.lock() {
                    push_unique_path(&mut list, path.clone())
                } else {
                    false
                };
                let w = weak_drop.clone();
                let s = Arc::clone(&sel_drop);
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = w.upgrade() {
                        if let Ok(list) = s.lock() {
                            rebuild_selected_files_ui(&ui, &list);
                        }
                        ui.set_active_screen(1);
                        if added {
                            ui.set_toast_text(format!("Added {file_name}").into());
                        } else {
                            ui.set_toast_text(format!("Already selected: {file_name}").into());
                        }
                    }
                });
            }
            EventResult::Propagate
        });
    }
    let discovered_cache: Arc<Mutex<Vec<DiscoveredPeer>>> = Arc::new(Mutex::new(Vec::new()));
    let controls_map: Arc<Mutex<std::collections::HashMap<String, TransferControl>>> =
        Arc::new(Mutex::new(std::collections::HashMap::new()));
    let dest_dir_state: Arc<Mutex<PathBuf>> = Arc::new(Mutex::new(recv_dir_default));
    let listen_port_state: Arc<Mutex<u16>> = Arc::new(Mutex::new(0));
    let pending_approval: Arc<Mutex<Option<tokio::sync::oneshot::Sender<bool>>>> =
        Arc::new(Mutex::new(None));
    let pending_internet_offer: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let active_pairing: Arc<Mutex<Option<(PairingToken, u64)>>> = Arc::new(Mutex::new(None));
    let visibility_atomic = Arc::new(std::sync::atomic::AtomicI32::new(0));
    let conflict_atomic = Arc::new(std::sync::atomic::AtomicI32::new(1));
    let mdns_handle: Arc<Mutex<Option<discovery::ServiceDaemon>>> = Arc::new(Mutex::new(None));

    let toast_timer = Rc::new(slint::Timer::default());
    let show_toast = {
        let weak = ui.as_weak();
        let timer = Rc::clone(&toast_timer);
        move |msg: String| {
            if let Some(ui) = weak.upgrade() {
                ui.set_toast_text(msg.into());
                let weak_clear = weak.clone();
                timer.start(
                    slint::TimerMode::SingleShot,
                    Duration::from_secs(3),
                    move || {
                        if let Some(ui) = weak_clear.upgrade() {
                            ui.set_toast_text("".into());
                        }
                    },
                );
            }
        }
    };

    // Internet (WebRTC / Cloudflare TURN relay) transfer session.
    let (internet_tx, internet_rx) = mpsc::unbounded_channel::<InternetEvent>();
    let internet = {
        let initial_dest = dest_dir_state
            .lock()
            .map(|d| d.clone())
            .unwrap_or_else(|_| platform::default_receive_dir());
        let initial_conflict =
            conflict_from_index(conflict_atomic.load(std::sync::atomic::Ordering::SeqCst));
        let cfg = InternetConfig {
            device_name: device_name.clone(),
            dest_dir: initial_dest,
            conflict_policy: initial_conflict,
            engine: EngineConfig {
                conflict_policy: initial_conflict,
                ..EngineConfig::default()
            },
        };
        let _guard = rt.enter();
        InternetHandle::start(Arc::clone(&store), cfg, internet_tx)
    };
    {
        let (ui_ev_tx, ui_ev_rx) = std::sync::mpsc::channel::<InternetEvent>();
        let mut rx = internet_rx;
        rt.spawn(async move {
            while let Some(ev) = rx.recv().await {
                if ui_ev_tx.send(ev).is_err() {
                    break;
                }
            }
        });
        let weak = ui.as_weak();
        let toast = show_toast.clone();
        let pending = Arc::clone(&pending_internet_offer);
        let apply = move |ui: &MainWindow, ev: InternetEvent| match ev {
            InternetEvent::Hosting { pin } => {
                ui.set_internet_hosting(true);
                ui.set_internet_code(pin.clone().into());
                ui.set_internet_connected(false);
                ui.set_internet_peer("".into());
                ui.set_internet_path("".into());
                toast(format!("Internet code {pin} ready"));
            }
            InternetEvent::Joining { pin } => {
                ui.set_internet_hosting(false);
                ui.set_internet_code("----".into());
                ui.set_internet_connected(false);
                ui.set_internet_peer("".into());
                ui.set_internet_path("".into());
                ui.set_internet_status(format!("Connecting to {pin}...").into());
            }
            InternetEvent::Connected { peer_name } => {
                ui.set_internet_connected(true);
                ui.set_internet_peer(peer_name.into());
                ui.set_internet_path("".into());
                ui.set_active_screen(1);
            }
            InternetEvent::ConnectionPath { relayed } => {
                ui.set_internet_path(
                    if relayed { "Relay (TURN)" } else { "Direct" }.into(),
                );
            }
            InternetEvent::Status(s) => ui.set_internet_status(s.into()),
            InternetEvent::Notice(s) => toast(s),
            InternetEvent::Error(s) => {
                if !ui.get_internet_connected() {
                    ui.set_internet_status(s.clone().into());
                }
                toast(s);
            }
            InternetEvent::IncomingOffer {
                id,
                name,
                rel_path,
                size,
                mime: _,
                peer_name,
            } => {
                if let Ok(mut g) = pending.lock() {
                    *g = Some(id);
                }
                let display = if rel_path.is_empty() {
                    name.clone()
                } else {
                    rel_path
                };
                let summary = format!(
                    "{peer_name} wants to send {display} over the internet ({}). Accept and save?",
                    format_bytes(size)
                );
                ui.set_pending_incoming(true);
                ui.set_pending_incoming_summary(summary.into());
                ui.set_incoming_status("Internet transfer waiting for your approval...".into());
                ui.set_active_screen(2);
                platform::notify_user(
                    "Incoming internet transfer",
                    &format!("{peer_name} wants to send {name}"),
                );
                toast(format!("Incoming internet file: {name}"));
            }
            InternetEvent::IncomingResolved {
                id,
                accepted,
                message,
            } => {
                let was_pending = pending
                    .lock()
                    .ok()
                    .and_then(|mut g| {
                        if g.as_deref() == Some(id.as_str()) {
                            g.take()
                        } else {
                            None
                        }
                    })
                    .is_some();
                if was_pending {
                    ui.set_pending_incoming(false);
                }
                ui.set_incoming_status(message.clone().into());
                if accepted {
                    ui.set_active_screen(4);
                    toast(format!("Receiving over internet: {message}"));
                } else if was_pending {
                    toast(message);
                }
            }
            InternetEvent::Progress(p) => {
                update_transfer_model(ui, &p.snapshot, &p.title, &p.peer_name, false);
            }
            InternetEvent::FileSaved {
                name,
                verified,
                bytes,
                ..
            } => {
                ui.set_incoming_status(
                    format!(
                        "{} {name} ({})",
                        if verified { "Verified & saved" } else { "Saved" },
                        format_bytes(bytes)
                    )
                    .into(),
                );
                platform::notify_user(
                    "File received over internet",
                    &format!("{name} ({})", format_bytes(bytes)),
                );
            }
            InternetEvent::HistoryChanged => {
                ui.invoke_refresh_history_clicked();
            }
            InternetEvent::Disconnected { reason } => {
                let was_connected = ui.get_internet_connected();
                if let Ok(mut g) = pending.lock()
                    && g.take().is_some()
                {
                    ui.set_pending_incoming(false);
                }
                ui.set_internet_connected(false);
                ui.set_internet_peer("".into());
                ui.set_internet_path("".into());
                if ui.get_internet_hosting() {
                    let code = ui.get_internet_code().to_string();
                    ui.set_internet_status(
                        format!(
                            "{reason}. Still hosting code {code} — waiting for another device..."
                        )
                        .into(),
                    );
                } else {
                    ui.set_internet_hosting(false);
                    ui.set_internet_code("----".into());
                    if was_connected {
                        ui.set_internet_status(format!("Disconnected: {reason}").into());
                        toast(format!("Internet disconnected: {reason}"));
                    }
                }
            }
            InternetEvent::Stopped => {
                if let Ok(mut g) = pending.lock()
                    && g.take().is_some()
                {
                    ui.set_pending_incoming(false);
                }
                ui.set_internet_hosting(false);
                ui.set_internet_connected(false);
                ui.set_internet_code("----".into());
                ui.set_internet_peer("".into());
                ui.set_internet_path("".into());
                ui.set_internet_status("Not connected".into());
            }
        };
        let timer = Rc::new(slint::Timer::default());
        timer.start(
            slint::TimerMode::Repeated,
            Duration::from_millis(40),
            move || {
                while let Ok(ev) = ui_ev_rx.try_recv() {
                    if let Some(ui) = weak.upgrade() {
                        apply(&ui, ev);
                    }
                }
            },
        );
        // Keep the polling timer alive until the UI event loop exits.
        std::mem::forget(timer);
    }
    {
        let weak = ui.as_weak();
        let handle = internet.clone();
        let toast = show_toast.clone();
        ui.on_internet_host_clicked(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_internet_hosting(true);
                ui.set_internet_code("----".into());
                ui.set_internet_connected(false);
                ui.set_internet_peer("".into());
                ui.set_internet_path("".into());
                ui.set_internet_status("Registering your 4-digit internet code...".into());
            }
            handle.host();
            toast("Starting internet host...".into());
        });
    }
    {
        let weak = ui.as_weak();
        let handle = internet.clone();
        let toast = show_toast.clone();
        ui.on_internet_join_clicked(move |raw| {
            let code = raw.trim().to_owned();
            if code.len() != 4 || !code.bytes().all(|b| b.is_ascii_digit()) {
                toast("Enter a 4-digit internet code".into());
                return;
            }
            if let Some(ui) = weak.upgrade() {
                ui.set_internet_hosting(false);
                ui.set_internet_code("----".into());
                ui.set_internet_connected(false);
                ui.set_internet_peer("".into());
                ui.set_internet_path("".into());
                ui.set_internet_status(format!("Connecting to {code}...").into());
            }
            handle.join(code.clone());
            toast(format!("Connecting to internet code {code}..."));
        });
    }
    {
        let weak = ui.as_weak();
        let handle = internet.clone();
        let pending = Arc::clone(&pending_internet_offer);
        let toast = show_toast.clone();
        ui.on_internet_stop_clicked(move || {
            handle.stop();
            if let Ok(mut g) = pending.lock()
                && g.take().is_some()
                && let Some(ui) = weak.upgrade()
            {
                ui.set_pending_incoming(false);
            }
            if let Some(ui) = weak.upgrade() {
                ui.set_internet_hosting(false);
                ui.set_internet_connected(false);
                ui.set_internet_code("----".into());
                ui.set_internet_peer("".into());
                ui.set_internet_path("".into());
                ui.set_internet_status("Not connected".into());
            }
            toast("Stopped internet session".into());
        });
    }
    {
        let weak = ui.as_weak();
        let toast = show_toast.clone();
        ui.on_internet_copy_code_clicked(move || {
            let Some(ui) = weak.upgrade() else { return };
            let pin = ui.get_internet_code().to_string();
            if pin.trim().is_empty() || pin == "----" {
                toast("Host an internet code first".into());
                return;
            }
            match arboard::Clipboard::new().and_then(|mut cb| cb.set_text(pin.clone())) {
                Ok(()) => toast(format!("Copied internet code {pin}")),
                Err(err) => toast(format!("Clipboard error: {err}")),
            }
        });
    }
    {
        let weak = ui.as_weak();
        let handle = internet.clone();
        let sel = Arc::clone(&selected_paths);
        let toast = show_toast.clone();
        ui.on_send_internet_clicked(move || {
            let Some(ui) = weak.upgrade() else { return };
            let sources = sel.lock().map(|l| l.clone()).unwrap_or_default();
            if sources.is_empty() {
                toast("Select at least one file or folder first".into());
                return;
            }
            if !ui.get_internet_connected() {
                toast("Connect over the internet first".into());
                return;
            }
            ui.set_active_screen(4);
            handle.send_files(sources);
        });
    }

    // Start live QUIC + TLS 1.3 receiver & mDNS advertiser on background Tokio runtime.
    {
        let weak = ui.as_weak();
        let id = identity.clone();
        let dev_name_state = Arc::clone(&device_name_state);
        let store_rx = Arc::clone(&store);
        let dest_rx = Arc::clone(&dest_dir_state);
        let port_state = Arc::clone(&listen_port_state);
        let approval_slot = Arc::clone(&pending_approval);
        let pairing_slot = Arc::clone(&active_pairing);
        let vis_rx = Arc::clone(&visibility_atomic);
        let conflict_rx = Arc::clone(&conflict_atomic);
        let ctrls_rx = Arc::clone(&controls_map);
        let mdns_slot = Arc::clone(&mdns_handle);

        rt.spawn(async move {
            let ep = match bind_server_preferred(&id) {
                Ok(e) => e,
                Err(err) => {
                    let msg = format!("Listener error: {err}");
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = weak.upgrade() {
                            ui.set_listen_addr(msg.into());
                        }
                    });
                    return;
                }
            };
            let local_port = ep.local_addr().map(|a| a.port()).unwrap_or(0);
            if let Ok(mut p) = port_state.lock() {
                *p = local_port;
            }
            let listen_text = match detect_local_lan_ip() {
                Some(ip) => format!("{ip}:{local_port}"),
                None => format!("0.0.0.0:{local_port}"),
            };
            let short_id: String = id.fingerprint_hex().chars().take(8).collect();
            let current_name = dev_name_state
                .lock()
                .map(|g| g.clone())
                .unwrap_or_else(|_| platform::default_device_name());
            if let Ok((daemon, _name)) = discovery::advertise(&current_name, &short_id, local_port)
                && let Ok(mut g) = mdns_slot.lock()
            {
                *g = Some(daemon);
            }

            let weak_init = weak.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = weak_init.upgrade() {
                    ui.set_listen_addr(listen_text.into());
                }
            });

            while let Some(incoming) = ep.accept().await {
                let store_conn = Arc::clone(&store_rx);
                let dest_conn = dest_rx
                    .lock()
                    .map(|d| d.clone())
                    .unwrap_or_else(|_| platform::default_receive_dir());
                let weak_conn = weak.clone();
                let approval_conn = Arc::clone(&approval_slot);
                let pairing_conn = Arc::clone(&pairing_slot);
                let id_conn = id.clone();
                let name_conn = dev_name_state
                    .lock()
                    .map(|g| g.clone())
                    .unwrap_or_else(|_| platform::default_device_name());
                let vis_conn = Arc::clone(&vis_rx);
                let conflict_conn = Arc::clone(&conflict_rx);
                let ctrls_conn = Arc::clone(&ctrls_rx);

                tokio::spawn(async move {
                    let conn = match incoming.await {
                        Ok(c) => c,
                        Err(err) => {
                            let msg = format!("Incoming handshake failed: {err}");
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(ui) = weak_conn.upgrade() {
                                    ui.set_incoming_status(msg.into());
                                }
                            });
                            return;
                        }
                    };
                    let peer_addr = conn.remote_address().to_string();

                    // Enforce Hidden visibility mode immediately.
                    if vis_conn.load(std::sync::atomic::Ordering::SeqCst) == 2 {
                        conn.close(2u32.into(), b"hidden");
                        return;
                    }

                    let (mut send, mut recv) = match conn.accept_bi().await {
                        Ok(s) => s,
                        Err(_) => return,
                    };

                    let cfg = EngineConfig {
                        conflict_policy: conflict_from_index(conflict_conn.load(std::sync::atomic::Ordering::SeqCst)),
                        ..EngineConfig::default()
                    };
                    let first_msg = match read_frame_with_limit(&mut recv, cfg.max_frame_payload_len).await {
                        Ok(m) => m,
                        Err(err) => {
                            let msg = format!("Protocol error: {err}");
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(ui) = weak_conn.upgrade() {
                                    ui.set_incoming_status(msg.into());
                                }
                            });
                            return;
                        }
                    };

                    match first_msg {
                        ControlMessage::PairRequest {
                            device_id,
                            device_name,
                            os_type,
                            cert_der,
                            token_hex,
                        } => {
                            let active = pairing_conn.lock().ok().and_then(|g| g.clone());
                            let Some((expected_tok, exp_unix)) = active else {
                                let _ = write_frame(
                                    &mut send,
                                    &ControlMessage::PairResult {
                                        accepted: false,
                                        device_id: id_conn.fingerprint_hex(),
                                        device_name: name_conn,
                                        os_type: std::env::consts::OS.to_owned(),
                                        cert_der: id_conn.cert_der.clone(),
                                        reason: "no active pairing offer".into(),
                                    },
                                )
                                .await;
                                let _ = send.finish();
                                return;
                            };
                            let peer_ip = conn.remote_address().ip().to_string();
                            match handle_pair_after_request(
                                &mut send,
                                &id_conn,
                                &name_conn,
                                &peer_ip,
                                &expected_tok,
                                exp_unix,
                                &store_conn,
                                device_id,
                                device_name.clone(),
                                os_type,
                                cert_der,
                                token_hex,
                            )
                            .await
                            {
                                Ok(_) => {
                                    let msg = format!("Paired with {device_name}");
                                    let _ = slint::invoke_from_event_loop(move || {
                                        if let Some(ui) = weak_conn.upgrade() {
                                            ui.set_toast_text(msg.into());
                                        }
                                    });
                                }
                                Err(err) => {
                                    let msg = format!("Pairing rejected: {err}");
                                    let _ = slint::invoke_from_event_loop(move || {
                                        if let Some(ui) = weak_conn.upgrade() {
                                            ui.set_toast_text(msg.into());
                                        }
                                    });
                                }
                            }
                            let _ = send.finish();
                            // Keep connection alive until peer reads PairResult and closes.
                            let _ = tokio::time::timeout(Duration::from_secs(2), conn.closed()).await;
                        }
                        ControlMessage::BatchOffer {
                            transfer_id,
                            sender_name,
                            total_entries,
                            total_files,
                            total_dirs,
                            total_bytes,
                            chunk_size,
                        } => {
                            let (atx, arx) = tokio::sync::oneshot::channel::<bool>();
                            if let Ok(mut slot) = approval_conn.lock() {
                                *slot = Some(atx);
                            }
                            let low_space_warn = available_disk_bytes(&dest_conn)
                                .filter(|free| *free < total_bytes)
                                .map(|free| {
                                    format!(
                                        "\nWarning: Low disk space ({} free, need {}).",
                                        format_bytes(free),
                                        format_bytes(total_bytes)
                                    )
                                })
                                .unwrap_or_default();
                            let summary_prompt = format!(
                                "{sender_name} ({peer_addr}) wants to send {total_files} file(s) ({}). Accept and save?{low_space_warn}",
                                format_bytes(total_bytes)
                            );
                            platform::notify_user(
                                "Incoming transfer",
                                &format!("{sender_name} wants to send {total_files} file(s) ({})", format_bytes(total_bytes)),
                            );
                            let weak_prompt = weak_conn.clone();
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(ui) = weak_prompt.upgrade() {
                                    ui.set_pending_incoming(true);
                                    ui.set_pending_incoming_summary(summary_prompt.into());
                                    ui.set_incoming_status("Waiting for your approval...".into());
                                    ui.set_active_screen(2);
                                }
                            });

                            if !arx.await.unwrap_or(false) {
                                let _ = write_frame(
                                    &mut send,
                                    &ControlMessage::Decline {
                                        transfer_id,
                                        reason: "declined by user".into(),
                                    },
                                )
                                .await;
                                let _ = send.finish();
                                conn.close(1u32.into(), b"declined");
                                let _ = slint::invoke_from_event_loop(move || {
                                    if let Some(ui) = weak_conn.upgrade() {
                                        ui.set_pending_incoming(false);
                                        ui.set_incoming_status("Incoming transfer declined.".into());
                                    }
                                });
                                return;
                            }

                            let weak_go = weak_conn.clone();
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(ui) = weak_go.upgrade() {
                                    ui.set_pending_incoming(false);
                                    ui.set_incoming_status("Accepted — receiving files...".into());
                                    ui.set_active_screen(4);
                                }
                            });

                            let rx_control = TransferControl::new();
                            if let Ok(mut map) = ctrls_conn.lock() {
                                map.insert(transfer_id.clone(), rx_control.clone());
                            }
                            let (ptx, mut prx) = mpsc::channel::<ProgressSnapshot>(16);
                            let weak_p = weak_conn.clone();
                            let peer_label = format!("{sender_name} ({peer_addr})");
                            let rx_ctrl_p = rx_control.clone();
                            tokio::spawn(async move {
                                while let Some(snap) = prx.recv().await {
                                    let w = weak_p.clone();
                                    let p = peer_label.clone();
                                    let c = rx_ctrl_p.clone();
                                    let _ = slint::invoke_from_event_loop(move || {
                                        if let Some(ui) = w.upgrade() {
                                            if c.is_cancelled() {
                                                let model = ui.get_transfers();
                                                let kept: Vec<TransferItem> = (0..model.row_count())
                                                    .filter_map(|i| model.row_data(i))
                                                    .filter(|r| r.id != snap.transfer_id)
                                                    .collect();
                                                ui.set_transfers(ModelRc::from(Rc::new(VecModel::from(kept))));
                                                return;
                                            }
                                            update_transfer_model(&ui, &snap, "Incoming transfer", &p, c.is_paused());
                                        }
                                    });
                                }
                            });

                            match recv_batch_after_offer_controlled(
                                &mut send,
                                &mut recv,
                                transfer_id,
                                total_entries,
                                total_files,
                                total_dirs,
                                total_bytes,
                                chunk_size,
                                &dest_conn,
                                &store_conn,
                                &cfg,
                                &sender_name,
                                &rx_control,
                                Some(ptx),
                            )
                            .await
                            {
                                Ok(summary) => {
                                    let msg = format!(
                                        "Received {} file(s) ({})",
                                        summary.files_completed,
                                        format_bytes(summary.bytes_total)
                                    );
                                    platform::notify_user("Transfer complete", &msg);
                                    let _ = slint::invoke_from_event_loop(move || {
                                        if let Some(ui) = weak_conn.upgrade() {
                                            ui.set_incoming_status(msg.into());
                                        }
                                    });
                                }
                                Err(err) => {
                                    let msg = format!("Receive error: {err}");
                                    let _ = slint::invoke_from_event_loop(move || {
                                        if let Some(ui) = weak_conn.upgrade() {
                                            ui.set_incoming_status(msg.into());
                                        }
                                    });
                                }
                            }
                            let _ = send.finish();
                        }
                        _ => {
                            let _ = send.finish();
                        }
                    }
                });
            }
        });
    }

    // Live mDNS scan
    {
        let weak = ui.as_weak();
        let cache = Arc::clone(&discovered_cache);
        let self_short_id: String = identity.fingerprint_hex().chars().take(8).collect();
        ui.on_scan_clicked(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_discovery_state("searching".into());
            }
            let weak_bg = weak.clone();
            let cache_bg = Arc::clone(&cache);
            let self_id = self_short_id.clone();
            std::thread::spawn(move || {
                let res = discovery::browse_with_diagnostics(Duration::from_secs(2));
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(ui) = weak_bg.upgrade() else { return };
                    match res {
                        Ok(report) => {
                            let others: Vec<DiscoveredPeer> = report
                                .peers
                                .into_iter()
                                .filter(|p| p.short_id != self_id)
                                .collect();
                            let items: Vec<PeerItem> = others
                                .iter()
                                .map(|p| PeerItem {
                                    id: p.short_id.clone().into(),
                                    name: p.display_name.clone().into(),
                                    platform_icon: platform_icon_for(&p.os_type).into(),
                                    platform_label: p.os_type.clone().into(),
                                    trust_state: "new".into(),
                                    trust_label: "Nearby".into(),
                                })
                                .collect();
                            if let Some(first) = others.first()
                                && ui.get_pair_target_addr().is_empty()
                                && let Some(addr) = first.addrs.iter().find(|a| a.is_ipv4()).or_else(|| first.addrs.first())
                            {
                                ui.set_pair_target_addr(addr.to_string().into());
                            }
                            if let Ok(mut g) = cache_bg.lock() {
                                *g = others;
                            }
                            ui.set_discovery_state(if items.is_empty() { "empty" } else { "ready" }.into());
                            ui.set_discovery_hint(report.hint.unwrap_or_default().into());
                            ui.set_peers(ModelRc::from(Rc::new(VecModel::from(items))));
                        }
                        Err(err) => {
                            ui.set_discovery_state("empty".into());
                            ui.set_discovery_hint(format!("Discovery error: {err}").into());
                        }
                    }
                });
            });
        });
    }

    // Select discovered peer -> prefill Send target address
    {
        let weak = ui.as_weak();
        let cache = Arc::clone(&discovered_cache);
        let dd_peer = data_dir.clone();
        ui.on_select_peer(move |id| {
            let Some(ui) = weak.upgrade() else { return };
            if let Ok(list) = cache.lock()
                && let Some(peer) = list.iter().find(|p| p.short_id == id.as_str())
            {
                ui.set_selected_peer_label(peer.display_name.clone().into());
                if let Some(addr) = peer.addrs.iter().find(|a| a.is_ipv4()).or_else(|| peer.addrs.first()) {
                    let addr_s = addr.to_string();
                    ui.set_target_addr(addr_s.clone().into());
                    ui.set_pair_target_addr(addr_s.clone().into());
                    save_last_peer(
                        &dd_peer,
                        &LastPeer {
                            label: peer.display_name.clone(),
                            addr: addr_s,
                            fingerprint: String::new(),
                        },
                    );
                }
            }
        });
    }

    // Pick Files / Folder / Clear
    {
        let weak = ui.as_weak();
        let sel = Arc::clone(&selected_paths);
        ui.on_pick_files_clicked(move || {
            if let Ok(files) = platform::pick_files()
                && !files.is_empty()
                && let Ok(mut list) = sel.lock()
            {
                let mut skipped = 0usize;
                for file in files {
                    if !push_unique_path(&mut list, file) {
                        skipped += 1;
                    }
                }
                if let Some(ui) = weak.upgrade() {
                    rebuild_selected_files_ui(&ui, &list);
                    if skipped > 0 {
                        ui.set_toast_text(format!("Skipped {skipped} duplicate file(s)").into());
                    }
                }
            }
        });
    }
    {
        let weak = ui.as_weak();
        let sel = Arc::clone(&selected_paths);
        ui.on_pick_folder_clicked(move || {
            if let Ok(Some(folder)) = platform::pick_folder()
                && let Ok(mut list) = sel.lock()
            {
                let added = push_unique_path(&mut list, folder);
                if let Some(ui) = weak.upgrade() {
                    rebuild_selected_files_ui(&ui, &list);
                    if !added {
                        ui.set_toast_text("Folder already selected".into());
                    }
                }
            }
        });
    }
    {
        let weak = ui.as_weak();
        let sel = Arc::clone(&selected_paths);
        ui.on_clear_selection_clicked(move || {
            if let Ok(mut list) = sel.lock() {
                list.clear();
                if let Some(ui) = weak.upgrade() {
                    rebuild_selected_files_ui(&ui, &list);
                }
            }
        });
    }
    {
        let weak = ui.as_weak();
        let sel = Arc::clone(&selected_paths);
        ui.on_remove_selected_item(move |idx| {
            if let Ok(mut list) = sel.lock() {
                let i = idx as usize;
                if i < list.len() {
                    list.remove(i);
                }
                if let Some(ui) = weak.upgrade() {
                    rebuild_selected_files_ui(&ui, &list);
                }
            }
        });
    }

    // Add clipboard text/link as a backward-compatible .txt file
    {
        let weak = ui.as_weak();
        let sel = Arc::clone(&selected_paths);
        let dd_clip = data_dir.clone();
        let toast = show_toast.clone();
        ui.on_add_clipboard_clicked(move || {
            let text = arboard::Clipboard::new()
                .and_then(|mut cb| cb.get_text())
                .unwrap_or_default();
            if text.trim().is_empty() {
                toast("Clipboard has no text to add".into());
                return;
            }
            let dir = dd_clip.join("clipboard-shares");
            if let Err(err) = std::fs::create_dir_all(&dir) {
                toast(format!("Failed to prepare clipboard text: {err}"));
                return;
            }
            let ts = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let path = dir.join(format!("shared-text-{ts}.txt"));
            if let Err(err) = std::fs::write(&path, text.as_bytes()) {
                toast(format!("Failed to save clipboard text: {err}"));
                return;
            }
            if let Ok(mut list) = sel.lock() {
                push_unique_path(&mut list, path);
                if let Some(ui) = weak.upgrade() {
                    rebuild_selected_files_ui(&ui, &list);
                }
            }
            toast("Added clipboard text".into());
        });
    }

    // Send real encrypted QUIC batch
    {
        let weak = ui.as_weak();
        let sel = Arc::clone(&selected_paths);
        let ctrls = Arc::clone(&controls_map);
        let retries = Arc::clone(&retry_map);
        let dd_send = data_dir.clone();
        let rt_send = Arc::clone(&rt);
        let toast = show_toast.clone();
        let net = internet.clone();
        ui.on_send_clicked(move || {
            let Some(ui) = weak.upgrade() else { return };
            let addr_str = ui.get_target_addr().to_string();
            let fp_str = ui.get_target_fingerprint().to_string();
            let peer_label = ui.get_selected_peer_label().to_string();
            let conflict = conflict_from_index(ui.get_conflict_index());
            let sources = sel.lock().map(|l| l.clone()).unwrap_or_default();

            if sources.is_empty() {
                toast("Select at least one file or folder first".into());
                return;
            }
            // When connected over the internet and no valid LAN address is
            // filled in, the main Send button sends over WebRTC/TURN.
            if ui.get_internet_connected() && addr_str.trim().parse::<SocketAddr>().is_err() {
                ui.set_active_screen(4);
                net.send_files(sources);
                return;
            }
            let addr: SocketAddr = match addr_str.trim().parse() {
                Ok(a) => a,
                Err(_) => {
                    if addr_str.trim().is_empty() {
                        ui.set_active_screen(0);
                        toast("Select a device first".into());
                    } else {
                        ui.set_show_manual_addr(true);
                        toast("Check IP:port under Advanced".into());
                    }
                    return;
                }
            };
            let expected_fp = if fp_str.trim().is_empty() {
                None
            } else {
                match parse_fingerprint_hex(fp_str.trim()) {
                    Ok(fp) => Some(fp),
                    Err(err) => {
                        toast(format!("Invalid fingerprint: {err}"));
                        return;
                    }
                }
            };

            let tx_id = new_tx_id();
            let title = if sources.len() == 1 {
                sources[0]
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "Transfer".into())
            } else {
                format!("{} items", sources.len())
            };
            let control = TransferControl::new();
            if let Ok(mut map) = ctrls.lock() {
                map.insert(tx_id.clone(), control.clone());
            }
            if let Ok(mut rmap) = retries.lock() {
                rmap.insert(
                    tx_id.clone(),
                    (sources.clone(), addr, expected_fp, peer_label.clone(), conflict),
                );
            }
            save_last_peer(
                &dd_send,
                &LastPeer {
                    label: peer_label.clone(),
                    addr: addr.to_string(),
                    fingerprint: fp_str.trim().to_owned(),
                },
            );
            ui.set_active_screen(4);
            toast(format!("Sending {title}…"));

            let weak_tx = weak.clone();
            let sel_done = Arc::clone(&sel);
            let retries_done = Arc::clone(&retries);
            rt_send.spawn(async move {
                eprintln!("[lanxfer] send {tx_id}: connecting to {addr}");
                let ep = match bind_client(expected_fp) {
                    Ok(e) => e,
                    Err(err) => {
                        eprintln!("[lanxfer] send {tx_id}: bind client failed: {err}");
                        report_send_failure(
                            &weak_tx,
                            &tx_id,
                            &title,
                            &peer_label,
                            &format!("Client setup failed: {err}"),
                        );
                        return;
                    }
                };
                let conn = match ep.connect(addr, "lanxfer") {
                    Ok(c) => match c.await {
                        Ok(c) => c,
                        Err(err) => {
                            eprintln!("[lanxfer] send {tx_id}: connect failed: {err}");
                            report_send_failure(
                                &weak_tx,
                                &tx_id,
                                &title,
                                &peer_label,
                                &format!("Connect failed ({addr}): {err}"),
                            );
                            return;
                        }
                    },
                    Err(err) => {
                        eprintln!("[lanxfer] send {tx_id}: connect start failed: {err}");
                        report_send_failure(
                            &weak_tx,
                            &tx_id,
                            &title,
                            &peer_label,
                            &format!("Connect failed ({addr}): {err}"),
                        );
                        return;
                    }
                };
                eprintln!("[lanxfer] send {tx_id}: connected, sending offer");

                let (ptx, mut prx) = mpsc::channel::<ProgressSnapshot>(16);
                let weak_p = weak_tx.clone();
                let title_p = title.clone();
                let peer_p = peer_label.clone();
                let ctrl_p = control.clone();
                tokio::spawn(async move {
                    while let Some(snap) = prx.recv().await {
                        let w = weak_p.clone();
                        let t = title_p.clone();
                        let p = peer_p.clone();
                        let c = ctrl_p.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = w.upgrade() {
                                if c.is_cancelled() {
                                    let model = ui.get_transfers();
                                    let kept: Vec<TransferItem> = (0..model.row_count())
                                        .filter_map(|i| model.row_data(i))
                                        .filter(|r| r.id != snap.transfer_id)
                                        .collect();
                                    ui.set_transfers(ModelRc::from(Rc::new(VecModel::from(kept))));
                                    return;
                                }
                                update_transfer_model(&ui, &snap, &t, &p, c.is_paused());
                            }
                        });
                    }
                });

                let cfg = EngineConfig {
                    conflict_policy: conflict,
                    ..EngineConfig::default()
                };
                match send_batch_quic(&conn, &tx_id, &sources, "desktop", &cfg, &control, Some(ptx)).await {
                    Ok(summary) => {
                        eprintln!(
                            "[lanxfer] send {tx_id}: complete, {} file(s), {} bytes",
                            summary.files_completed + summary.files_skipped,
                            summary.bytes_total
                        );
                        if let Ok(mut rmap) = retries_done.lock() {
                            rmap.remove(&tx_id);
                        }
                        if let Ok(mut list) = sel_done.lock() {
                            list.clear();
                            let w_clr = weak_tx.clone();
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(ui) = w_clr.upgrade() {
                                    rebuild_selected_files_ui(&ui, &[]);
                                    ui.set_toast_text("Sent — selection cleared".into());
                                }
                            });
                        }
                    }
                    Err(_err) if control.is_cancelled() => {
                        eprintln!("[lanxfer] send {tx_id}: cancelled");
                    }
                    Err(err) => {
                        let msg = err.to_string();
                        eprintln!("[lanxfer] send {tx_id}: failed: {msg}");
                        if msg.to_ascii_lowercase().contains("declined") {
                            let weak_d = weak_tx.clone();
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(ui) = weak_d.upgrade() {
                                    ui.set_toast_text(format!("Receiver declined: {msg}").into());
                                }
                            });
                        } else {
                            report_send_failure(
                                &weak_tx,
                                &tx_id,
                                &title,
                                &peer_label,
                                &friendly_send_error(&msg),
                            );
                        }
                    }
                }
                conn.close(0u32.into(), b"done");
            });
        });
    }

    // Real Pause / Resume / Cancel controls
    {
        let weak = ui.as_weak();
        let ctrls = Arc::clone(&controls_map);
        let toast = show_toast.clone();
        let net = internet.clone();
        ui.on_transfer_action(move |id, action| {
            let handled_lan = if let Ok(map) = ctrls.lock()
                && let Some(ctrl) = map.get(id.as_str())
            {
                match action.as_str() {
                    "pause" => {
                        ctrl.pause();
                        if let Some(ui) = weak.upgrade() {
                            let model = ui.get_transfers();
                            for i in 0..model.row_count() {
                                if let Some(mut row) = model.row_data(i)
                                    && row.id == id
                                {
                                    row.state = "paused".into();
                                    row.state_label = "Paused".into();
                                    row.state_icon = "pause".into();
                                    row.speed_label = "Paused".into();
                                    row.eta_label = "—".into();
                                    model.set_row_data(i, row);
                                    break;
                                }
                            }
                        }
                        toast("Paused transfer".into());
                    }
                    "resume" => {
                        ctrl.resume();
                        if let Some(ui) = weak.upgrade() {
                            let model = ui.get_transfers();
                            for i in 0..model.row_count() {
                                if let Some(mut row) = model.row_data(i)
                                    && row.id == id
                                {
                                    row.state = "transferring".into();
                                    row.state_label = "Transferring".into();
                                    row.state_icon = "send".into();
                                    row.speed_label = "Resuming…".into();
                                    model.set_row_data(i, row);
                                    break;
                                }
                            }
                        }
                        toast("Resumed transfer".into());
                    }
                    "cancel" => {
                        ctrl.cancel();
                        if let Some(ui) = weak.upgrade() {
                            let model = ui.get_transfers();
                            let kept: Vec<TransferItem> = (0..model.row_count())
                                .filter_map(|i| model.row_data(i))
                                .filter(|row| row.id != id)
                                .collect();
                            ui.set_transfers(ModelRc::from(Rc::new(VecModel::from(kept))));
                        }
                        toast("Cancelled transfer".into());
                    }
                    _ => {}
                }
                true
            } else {
                false
            };
            if handled_lan {
                return;
            }
            // Not a LAN row: route to the internet (WebRTC) session.
            let Some(act) = InternetAction::parse(action.as_str()) else {
                return;
            };
            match act {
                InternetAction::Pause => {
                    net.action(id.clone(), act);
                    if let Some(ui) = weak.upgrade() {
                        let model = ui.get_transfers();
                        for i in 0..model.row_count() {
                            if let Some(mut row) = model.row_data(i)
                                && row.id == id
                            {
                                row.state = "paused".into();
                                row.state_label = "Paused".into();
                                row.state_icon = "pause".into();
                                row.speed_label = "Paused".into();
                                row.eta_label = "—".into();
                                model.set_row_data(i, row);
                                break;
                            }
                        }
                    }
                    toast("Paused internet transfer".into());
                }
                InternetAction::Resume => {
                    net.action(id.clone(), act);
                    if let Some(ui) = weak.upgrade() {
                        let model = ui.get_transfers();
                        for i in 0..model.row_count() {
                            if let Some(mut row) = model.row_data(i)
                                && row.id == id
                            {
                                row.state = "transferring".into();
                                row.state_label = "Transferring".into();
                                row.state_icon = "send".into();
                                row.speed_label = "Resuming…".into();
                                model.set_row_data(i, row);
                                break;
                            }
                        }
                    }
                    toast("Resumed internet transfer".into());
                }
                InternetAction::Cancel => {
                    net.action(id.clone(), act);
                    if let Some(ui) = weak.upgrade() {
                        let model = ui.get_transfers();
                        let kept: Vec<TransferItem> = (0..model.row_count())
                            .filter_map(|i| model.row_data(i))
                            .filter(|row| row.id != id)
                            .collect();
                        ui.set_transfers(ModelRc::from(Rc::new(VecModel::from(kept))));
                    }
                    toast("Cancelled internet transfer".into());
                }
            }
        });
    }

    // Incoming Accept / Decline
    {
        let slot = Arc::clone(&pending_approval);
        let net_offer = Arc::clone(&pending_internet_offer);
        let net = internet.clone();
        let toast = show_toast.clone();
        ui.on_accept_incoming_clicked(move || {
            let offering = net_offer.lock().ok().and_then(|g| g.clone());
            if let Some(id) = offering {
                net.respond_offer(id, true);
                toast("Accepting internet transfer…".into());
                return;
            }
            if let Ok(mut g) = slot.lock()
                && let Some(tx) = g.take()
            {
                let _ = tx.send(true);
            }
        });
    }
    {
        let slot = Arc::clone(&pending_approval);
        let net_offer = Arc::clone(&pending_internet_offer);
        let net = internet.clone();
        let toast = show_toast.clone();
        ui.on_decline_incoming_clicked(move || {
            let offering = net_offer.lock().ok().and_then(|g| g.clone());
            if let Some(id) = offering {
                net.respond_offer(id, false);
                toast("Declined internet transfer".into());
                return;
            }
            if let Ok(mut g) = slot.lock()
                && let Some(tx) = g.take()
            {
                let _ = tx.send(false);
            }
        });
    }

    // Real QR pairing offer (10-min TTL, simple 4-digit code + compact lanxfer://pair URI bitmap)
    {
        let weak = ui.as_weak();
        let id = identity.clone();
        let name_state = Arc::clone(&device_name_state);
        let port_state = Arc::clone(&listen_port_state);
        let pairing_slot = Arc::clone(&active_pairing);
        let toast = show_toast.clone();
        ui.on_generate_qr_clicked(move || {
            let port = port_state.lock().map(|p| *p).unwrap_or(0);
            let addrs = if port > 0 {
                let ip = detect_local_lan_ip().unwrap_or(std::net::IpAddr::from([127, 0, 0, 1]));
                vec![SocketAddr::new(ip, port)]
            } else {
                vec![]
            };
            let name = name_state
                .lock()
                .map(|g| g.clone())
                .unwrap_or_else(|_| platform::default_device_name());
            if let Ok((offer, tok, pin)) = QrPairingOffer::create_with_pin(&name, &id.fingerprint, addrs, DEFAULT_PAIR_TTL_SECS)
                && let Some(ui) = weak.upgrade()
            {
                let payload = offer.encode_compact_qr(&pin);
                if let Ok(mut g) = pairing_slot.lock() {
                    *g = Some((tok, offer.expires_at_unix));
                }
                match render_qr_image(&payload) {
                    Ok(img) => {
                        ui.set_qr_image(img);
                        ui.set_has_qr_image(true);
                    }
                    Err(err) => {
                        toast(format!("QR render error: {err}"));
                    }
                }
                ui.set_pair_pin_display(pin.clone().into());
                ui.set_qr_payload(payload.into());
                toast(format!("Pairing code {pin} ready (valid 10 min)"));
            }
        });
    }
    {
        let weak = ui.as_weak();
        let toast = show_toast.clone();
        ui.on_copy_qr_clicked(move || {
            if let Some(ui) = weak.upgrade() {
                let pin = ui.get_pair_pin_display().to_string();
                if pin.trim().is_empty() || pin == "----" {
                    toast("Tap 'Generate code' first".into());
                    return;
                }
                match arboard::Clipboard::new().and_then(|mut cb| cb.set_text(pin.clone())) {
                    Ok(()) => toast(format!("Copied code {pin}")),
                    Err(err) => toast(format!("Clipboard error: {err}")),
                }
            }
        });
    }
    {
        let toast = show_toast.clone();
        ui.on_scan_qr_clicked(move || {
            toast("Use the camera scanner on Android, or enter the 4-digit code below.".into());
        });
    }
    {
        let weak = ui.as_weak();
        let id = identity.clone();
        let name_state = Arc::clone(&device_name_state);
        let st = Arc::clone(&store);
        let rt_pair = Arc::clone(&rt);
        let toast = show_toast.clone();
        ui.on_pair_with_code_clicked(move || {
            let Some(ui) = weak.upgrade() else { return };
            let raw = ui.get_pair_invite_input().to_string();
            let raw_trim = raw.trim();
            let addr_input = ui.get_pair_target_addr().to_string();

            let (addrs, expected_fp, tok, peer_label): (Vec<SocketAddr>, Option<[u8; 32]>, PairingToken, String) =
                if raw_trim.len() == 4 && raw_trim.bytes().all(|b| b.is_ascii_digit()) {
                    let Ok(tok) = PairingToken::from_pin(raw_trim) else {
                        toast("Code must be exactly 4 digits".into());
                        return;
                    };
                    if let Ok(parsed_addr) = addr_input.trim().parse::<SocketAddr>() {
                        (vec![parsed_addr], None, tok, parsed_addr.to_string())
                    } else if !addr_input.trim().is_empty() {
                        toast("Invalid IP:port — clear it to auto-find on Wi-Fi".into());
                        return;
                    } else {
                        // Auto-discover nearby LanXfer peers over mDNS in the background.
                        (Vec::new(), None, tok, format!("device with code {raw_trim}"))
                    }
                } else {
                    let offer = match QrPairingOffer::parse_qr_payload(raw_trim) {
                        Ok(o) => o,
                        Err(err) => {
                            toast(format!("Enter a 4-digit code or scan QR: {err}"));
                            return;
                        }
                    };
                    if let Err(err) = offer.verify_not_expired() {
                        toast(format!("Code expired: {err}"));
                        return;
                    }
                    let Ok(fp) = parse_fingerprint_hex(&offer.fingerprint_hex) else {
                        toast("Invalid device fingerprint in QR".into());
                        return;
                    };
                    let Ok(tok) = PairingToken::from_hex(&offer.token_hex) else {
                        toast("Invalid pairing token in QR".into());
                        return;
                    };
                    let Some(addr) = offer
                        .addrs
                        .iter()
                        .find(|a| a.is_ipv4())
                        .or_else(|| offer.addrs.first())
                        .copied()
                    else {
                        toast("No reachable address in QR code".into());
                        return;
                    };
                    (vec![addr], Some(fp), tok, offer.device_name)
                };

            toast(if addrs.is_empty() {
                "Searching Wi-Fi for matching device…".into()
            } else {
                format!("Pairing with {peer_label}…")
            });
            let weak_bg = weak.clone();
            let id_bg = id.clone();
            let name_bg = name_state
                .lock()
                .map(|g| g.clone())
                .unwrap_or_else(|_| platform::default_device_name());
            let st_bg = Arc::clone(&st);
            let self_short_id: String = id.fingerprint_hex().chars().take(8).collect();
            rt_pair.spawn(async move {
                let candidate_addrs: Vec<(SocketAddr, String)> = if addrs.is_empty() {
                    let self_id = self_short_id;
                    tokio::task::spawn_blocking(move || {
                        discovery::browse_with_diagnostics(Duration::from_secs(2))
                            .map(|rep| {
                                rep.peers
                                    .into_iter()
                                    .filter(|p| p.short_id != self_id)
                                    .filter_map(|p| {
                                        let a = p
                                            .addrs
                                            .iter()
                                            .find(|x| x.is_ipv4())
                                            .or_else(|| p.addrs.first())
                                            .copied()?;
                                        Some((a, p.display_name))
                                    })
                                    .collect()
                            })
                            .unwrap_or_default()
                    })
                    .await
                    .unwrap_or_default()
                } else {
                    addrs.into_iter().map(|a| (a, peer_label.clone())).collect()
                };

                if candidate_addrs.is_empty() {
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = weak_bg.upgrade() {
                            ui.set_toast_text("No nearby device found — open Pair on the other device or enter IP:port".into());
                        }
                    });
                    return;
                }

                let mut last_err = String::from("no device accepted that code");
                let mut paired_name: Option<String> = None;
                for (addr, label) in candidate_addrs {
                    let attempt: Result<String, String> = async {
                        let ep = bind_client(expected_fp).map_err(|e| e.to_string())?;
                        let conn = ep
                            .connect(addr, "lanxfer")
                            .map_err(|e| e.to_string())?
                            .await
                            .map_err(|e| e.to_string())?;
                        let (mut send, mut recv) = conn.open_bi().await.map_err(|e| e.to_string())?;
                        let peer_ip = addr.ip().to_string();
                        let paired = send_pair_request_stream(
                            &mut send,
                            &mut recv,
                            &id_bg,
                            &name_bg,
                            &peer_ip,
                            &tok,
                            &st_bg,
                        )
                        .await
                        .map_err(|e| e.to_string())?;
                        let _ = send.finish();
                        conn.close(0u32.into(), b"paired");
                        Ok(paired)
                    }
                    .await;
                    match attempt {
                        Ok(_) => {
                            paired_name = Some(label);
                            break;
                        }
                        Err(e) => {
                            last_err = e;
                        }
                    }
                }

                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak_bg.upgrade() {
                        match paired_name {
                            Some(name) => {
                                ui.set_pair_invite_input("".into());
                                ui.invoke_refresh_trusted_clicked();
                                ui.set_toast_text(format!("Paired with {name}").into());
                            }
                            None => {
                                ui.set_toast_text(format!("Pairing failed: {last_err}").into());
                            }
                        }
                    }
                });
            });
        });
    }
    {
        let dest = Arc::clone(&dest_dir_state);
        ui.on_open_receive_folder_clicked(move || {
            if let Ok(dir) = dest.lock() {
                #[cfg(windows)]
                {
                    let _ = std::process::Command::new("explorer.exe").arg(&*dir).spawn();
                }
            }
        });
    }

    // Real SQLite History & Trusted Devices
    {
        let weak = ui.as_weak();
        let st = Arc::clone(&store);
        ui.on_refresh_history_clicked(move || {
            if let Ok(rows) = st.list_history(50)
                && let Some(ui) = weak.upgrade()
            {
                let items: Vec<HistoryRow> = rows
                    .into_iter()
                    .map(|r| {
                        let (icon, label) = match r.state.as_str() {
                            "completed" => ("check", "Completed"),
                            "failed" => ("warn", "Failed"),
                            "cancelled" => ("close", "Cancelled"),
                            _ => ("dot", "In progress"),
                        };
                        HistoryRow {
                            id: r.transfer_id.into(),
                            title: format!("{} file(s) ({})", r.total_files, r.direction).into(),
                            peer_name: r.peer_id.into(),
                            when_label: "Saved locally".into(),
                            size_label: format!(
                                "{} / {}",
                                format_bytes(r.bytes_verified),
                                format_bytes(r.total_bytes)
                            )
                            .into(),
                            state: r.state.into(),
                            state_label: label.into(),
                            state_icon: icon.into(),
                            can_retry: false,
                        }
                    })
                    .collect();
                ui.set_history(ModelRc::from(Rc::new(VecModel::from(items))));
            }
        });
    }
    {
        let weak = ui.as_weak();
        let st = Arc::clone(&store);
        let toast = show_toast.clone();
        ui.on_clear_history_clicked(move || {
            match st.clear_history() {
                Ok(n) => {
                    if let Some(ui) = weak.upgrade() {
                        ui.invoke_refresh_history_clicked();
                    }
                    toast(format!("Cleared {n} history entry(s)"));
                }
                Err(err) => {
                    toast(format!("Clear history failed: {err}"));
                }
            }
        });
    }
    {
        let weak = ui.as_weak();
        let st = Arc::clone(&store);
        ui.on_refresh_trusted_clicked(move || {
            if let Some(ui) = weak.upgrade() {
                match st.list_trusted_devices(false) {
                    Ok(rows) => {
                        let items: Vec<PeerItem> = rows
                            .into_iter()
                            .map(|d| {
                                let short: String = d.device_id.chars().take(12).collect();
                                PeerItem {
                                    id: d.device_id.into(),
                                    name: d.display_name.into(),
                                    platform_icon: platform_icon_for(&d.os_type).into(),
                                    platform_label: d.os_type.into(),
                                    trust_state: "trusted".into(),
                                    trust_label: format!("ID {short}…").into(),
                                }
                            })
                            .collect();
                        ui.set_trusted_text(if items.is_empty() { "No trusted devices paired yet." } else { "" }.into());
                        ui.set_trusted_devices(ModelRc::from(Rc::new(VecModel::from(items))));
                    }
                    Err(err) => {
                        ui.set_trusted_text(format!("Trust store error: {err}").into());
                    }
                }
            }
        });
    }
    {
        let weak = ui.as_weak();
        let st = Arc::clone(&store);
        let toast = show_toast.clone();
        ui.on_revoke_device_clicked(move |device_id| {
            let _ = st.revoke_device(device_id.as_str());
            if let Some(ui) = weak.upgrade() {
                ui.invoke_refresh_trusted_clicked();
            }
            toast("Device revoked".into());
        });
    }

    // Receive folder picker & visibility cycle
    {
        let weak = ui.as_weak();
        let dest = Arc::clone(&dest_dir_state);
        let conflict = Arc::clone(&conflict_atomic);
        let net = internet.clone();
        ui.on_pick_dest_clicked(move || {
            if let Ok(Some(dir)) = platform::pick_folder() {
                if let Ok(mut g) = dest.lock() {
                    *g = dir.clone();
                }
                let policy = conflict_from_index(
                    conflict.load(std::sync::atomic::Ordering::SeqCst),
                );
                net.update_config(dir.clone(), policy);
                if let Some(ui) = weak.upgrade() {
                    ui.set_dest_dir(dir.display().to_string().into());
                }
            }
        });
    }
    {
        let weak = ui.as_weak();
        let vis = Arc::clone(&visibility_atomic);
        let mdns_slot = Arc::clone(&mdns_handle);
        let id = identity.clone();
        let dev_name_state = Arc::clone(&device_name_state);
        let port_state = Arc::clone(&listen_port_state);
        let toast = show_toast.clone();
        ui.on_cycle_visibility(move || {
            if let Some(ui) = weak.upgrade() {
                let next = (ui.get_visibility_index() + 1) % 3;
                ui.set_visibility_index(next);
                vis.store(next, std::sync::atomic::Ordering::SeqCst);
                if next == 2 {
                    if let Ok(mut g) = mdns_slot.lock()
                        && let Some(d) = g.take()
                    {
                        let _ = d.shutdown();
                    }
                } else if let Ok(mut g) = mdns_slot.lock()
                    && g.is_none()
                {
                    let port = port_state.lock().map(|p| *p).unwrap_or(0);
                    if port > 0 {
                        let short_id: String = id.fingerprint_hex().chars().take(8).collect();
                        let dev_name = dev_name_state
                            .lock()
                            .map(|s| s.clone())
                            .unwrap_or_else(|_| platform::default_device_name());
                        if let Ok((d, _)) = discovery::advertise(&dev_name, &short_id, port) {
                            *g = Some(d);
                        }
                    }
                }
                let label = match next {
                    0 => "Visible to everyone nearby",
                    1 => "Visible to trusted devices only",
                    _ => "Hidden — mDNS stopped & incoming blocked",
                };
                toast(label.to_owned());
            }
        });
    }
    {
        let weak = ui.as_weak();
        let dev_name_state = Arc::clone(&device_name_state);
        let data_dir_save = data_dir.clone();
        let mdns_slot = Arc::clone(&mdns_handle);
        let id = identity.clone();
        let port_state = Arc::clone(&listen_port_state);
        let vis = Arc::clone(&visibility_atomic);
        let inet_name = internet.clone();
        let toast = show_toast.clone();
        ui.on_device_name_changed(move |raw| {
            let cleaned = sanitize_device_name(&raw);
            if cleaned.is_empty() {
                toast("Device name cannot be empty".into());
                return;
            }
            if let Err(err) = save_device_name(&data_dir_save, &cleaned) {
                toast(format!("Failed to save name: {err}"));
                return;
            }
            if let Ok(mut g) = dev_name_state.lock() {
                *g = cleaned.clone();
            }
            inet_name.set_device_name(cleaned.clone());
            if let Some(ui) = weak.upgrade() {
                ui.set_device_name(cleaned.clone().into());
                ui.set_device_name_draft(cleaned.clone().into());
            }
            if vis.load(std::sync::atomic::Ordering::SeqCst) != 2 {
                let port = port_state.lock().map(|p| *p).unwrap_or(0);
                if port > 0
                    && let Ok(mut g) = mdns_slot.lock()
                {
                    if let Some(old) = g.take() {
                        let _ = old.shutdown();
                    }
                    let short_id: String = id.fingerprint_hex().chars().take(8).collect();
                    if let Ok((d, _)) = discovery::advertise(&cleaned, &short_id, port) {
                        *g = Some(d);
                    }
                }
            }
            toast(format!("Device name saved: {cleaned}"));
        });
    }
    {
        let conflict = Arc::clone(&conflict_atomic);
        let dest = Arc::clone(&dest_dir_state);
        let net = internet.clone();
        ui.on_conflict_changed(move |idx| {
            conflict.store(idx, std::sync::atomic::Ordering::SeqCst);
            let dest_dir = dest
                .lock()
                .map(|d| d.clone())
                .unwrap_or_else(|_| platform::default_receive_dir());
            net.update_config(dest_dir, conflict_from_index(idx));
        });
    }
    {
        let weak = ui.as_weak();
        let toast = show_toast.clone();
        ui.on_clear_finished_transfers(move || {
            if let Some(ui) = weak.upgrade() {
                let model = ui.get_transfers();
                let total = model.row_count();
                let kept: Vec<TransferItem> = (0..total)
                    .filter_map(|i| model.row_data(i))
                    .filter(|row| {
                        matches!(
                            row.state.as_str(),
                            "connecting"
                                | "waiting"
                                | "transferring"
                                | "paused"
                                | "resuming"
                                | "verifying"
                        )
                    })
                    .collect();
                let removed = total.saturating_sub(kept.len());
                ui.set_transfers(ModelRc::from(Rc::new(VecModel::from(kept))));
                if removed > 0 {
                    toast(format!("Cleared {removed} finished transfer(s)"));
                } else {
                    toast("No finished transfers to clear".into());
                }
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_dismiss_transfer(move |id| {
            if let Some(ui) = weak.upgrade() {
                let model = ui.get_transfers();
                let kept: Vec<TransferItem> = (0..model.row_count())
                    .filter_map(|i| model.row_data(i))
                    .filter(|row| row.id != id)
                    .collect();
                ui.set_transfers(ModelRc::from(Rc::new(VecModel::from(kept))));
            }
        });
    }
    {
        let weak = ui.as_weak();
        let retries = Arc::clone(&retry_map);
        let ctrls = Arc::clone(&controls_map);
        let rt_retry = Arc::clone(&rt);
        let toast = show_toast.clone();
        ui.on_retry_transfer(move |old_id| {
            let entry = retries
                .lock()
                .ok()
                .and_then(|mut m| m.remove(old_id.as_str()));
            let Some((sources, addr, expected_fp, peer_label, conflict)) = entry else {
                toast("Original files unavailable — re-select them to resend".into());
                return;
            };
            if let Some(ui) = weak.upgrade() {
                let model = ui.get_transfers();
                let kept: Vec<TransferItem> = (0..model.row_count())
                    .filter_map(|i| model.row_data(i))
                    .filter(|r| r.id != old_id)
                    .collect();
                ui.set_transfers(ModelRc::from(Rc::new(VecModel::from(kept))));
            }
            let tx_id = new_tx_id();
            let title = if sources.len() == 1 {
                sources[0]
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "Transfer".into())
            } else {
                format!("{} items", sources.len())
            };
            let control = TransferControl::new();
            if let Ok(mut map) = ctrls.lock() {
                map.insert(tx_id.clone(), control.clone());
            }
            if let Ok(mut rmap) = retries.lock() {
                rmap.insert(
                    tx_id.clone(),
                    (sources.clone(), addr, expected_fp, peer_label.clone(), conflict),
                );
            }
            toast(format!("Retrying {title}…"));
            let weak_tx = weak.clone();
            let retries_done = Arc::clone(&retries);
            rt_retry.spawn(async move {
                let ep = match bind_client(expected_fp) {
                    Ok(e) => e,
                    Err(err) => {
                        report_send_failure(&weak_tx, &tx_id, &title, &peer_label, &format!("Client setup failed: {err}"));
                        return;
                    }
                };
                let conn = match ep.connect(addr, "lanxfer") {
                    Ok(c) => match c.await {
                        Ok(c) => c,
                        Err(err) => {
                            report_send_failure(&weak_tx, &tx_id, &title, &peer_label, &friendly_send_error(&err.to_string()));
                            return;
                        }
                    },
                    Err(err) => {
                        report_send_failure(&weak_tx, &tx_id, &title, &peer_label, &friendly_send_error(&err.to_string()));
                        return;
                    }
                };
                let (ptx, mut prx) = mpsc::channel::<ProgressSnapshot>(16);
                let weak_p = weak_tx.clone();
                let title_p = title.clone();
                let peer_p = peer_label.clone();
                let ctrl_p = control.clone();
                tokio::spawn(async move {
                    while let Some(snap) = prx.recv().await {
                        let w = weak_p.clone();
                        let t = title_p.clone();
                        let p = peer_p.clone();
                        let c = ctrl_p.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = w.upgrade() && !c.is_cancelled() {
                                update_transfer_model(&ui, &snap, &t, &p, c.is_paused());
                            }
                        });
                    }
                });
                let cfg = EngineConfig {
                    conflict_policy: conflict,
                    ..EngineConfig::default()
                };
                match send_batch_quic(&conn, &tx_id, &sources, "desktop", &cfg, &control, Some(ptx)).await {
                    Ok(_) => {
                        if let Ok(mut rmap) = retries_done.lock() {
                            rmap.remove(&tx_id);
                        }
                    }
                    Err(_) if control.is_cancelled() => {}
                    Err(err) => {
                        report_send_failure(&weak_tx, &tx_id, &title, &peer_label, &friendly_send_error(&err.to_string()));
                    }
                }
                conn.close(0u32.into(), b"done");
            });
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_dismiss_toast(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_toast_text("".into());
            }
        });
    }

    ui.run().map_err(|e| anyhow::anyhow!("Slint run failed: {e}"))?;
    Ok(())
}
