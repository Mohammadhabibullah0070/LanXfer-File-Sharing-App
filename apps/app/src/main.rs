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
use transfer_core::pairing::{DEFAULT_PAIR_TTL_SECS, QrPairingOffer};
use transfer_core::progress::{ProgressSnapshot, TransferControl, TransferState};
use transfer_core::store::TransferStore;
use transfer_core::transfer::{recv_batch_quic, send_batch_quic};
use transfer_core::transport::{bind_client, bind_server};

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

fn update_transfer_model(ui: &MainWindow, snap: &ProgressSnapshot, title: &str, peer_name: &str) {
    let (state_key, state_label, state_icon) = state_visuals(snap.state);
    let ratio = if snap.bytes_total > 0 {
        (snap.bytes_done as f64 / snap.bytes_total as f64).clamp(0.0, 1.0) as f32
    } else if snap.state == TransferState::Completed {
        1.0
    } else {
        0.0
    };
    let mib_s = snap.bytes_per_sec / (1024.0 * 1024.0);
    let eta = snap
        .eta_seconds
        .map(|s| format!("{s}s left"))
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
        speed_label: if snap.state == TransferState::Transferring {
            format!("{mib_s:.1} MiB/s").into()
        } else {
            state_label.into()
        },
        eta_label: if snap.state == TransferState::Transferring {
            eta.into()
        } else {
            "—".into()
        },
        progress: ratio,
        error_what: "".into(),
        error_next: "".into(),
        is_serious_error: false,
    };

    let model = ui.get_transfers();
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

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();

    let data_dir = platform::app_data_dir();
    let recv_dir_default = platform::default_receive_dir();
    let _ = std::fs::create_dir_all(&recv_dir_default);
    let device_name = platform::default_device_name();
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
    ui.set_device_fingerprint(identity.fingerprint_hex().into());
    ui.set_dest_dir(recv_dir_default.display().to_string().into());
    ui.set_app_version(env!("CARGO_PKG_VERSION").into());

    let selected_paths: Arc<Mutex<Vec<PathBuf>>> = Arc::new(Mutex::new(Vec::new()));
    let discovered_cache: Arc<Mutex<Vec<DiscoveredPeer>>> = Arc::new(Mutex::new(Vec::new()));
    let controls_map: Arc<Mutex<std::collections::HashMap<String, TransferControl>>> =
        Arc::new(Mutex::new(std::collections::HashMap::new()));
    let dest_dir_state: Arc<Mutex<PathBuf>> = Arc::new(Mutex::new(recv_dir_default));
    let listen_port_state: Arc<Mutex<u16>> = Arc::new(Mutex::new(0));
    let pending_approval: Arc<Mutex<Option<tokio::sync::oneshot::Sender<bool>>>> =
        Arc::new(Mutex::new(None));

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

    // Start live QUIC + TLS 1.3 receiver & mDNS advertiser on background Tokio runtime.
    {
        let weak = ui.as_weak();
        let id = identity.clone();
        let dev_name = device_name.clone();
        let store_rx = Arc::clone(&store);
        let dest_rx = Arc::clone(&dest_dir_state);
        let port_state = Arc::clone(&listen_port_state);
        let approval_slot = Arc::clone(&pending_approval);

        rt.spawn(async move {
            let bind_addr = SocketAddr::from(([0, 0, 0, 0], 0));
            let ep = match bind_server(bind_addr, &id) {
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
            let _mdns = discovery::advertise(&dev_name, &short_id, local_port).ok();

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

                    let (atx, arx) = tokio::sync::oneshot::channel::<bool>();
                    if let Ok(mut slot) = approval_conn.lock() {
                        *slot = Some(atx);
                    }
                    let summary_prompt = format!(
                        "Encrypted transfer request from {peer_addr}. Accept and save to your receive folder?"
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

                    let cfg = EngineConfig {
                        conflict_policy: ConflictPolicy::KeepBoth,
                        ..EngineConfig::default()
                    };
                    let (ptx, mut prx) = mpsc::channel::<ProgressSnapshot>(16);
                    let weak_p = weak_conn.clone();
                    let peer_label = peer_addr.clone();
                    tokio::spawn(async move {
                        while let Some(snap) = prx.recv().await {
                            let w = weak_p.clone();
                            let p = peer_label.clone();
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(ui) = w.upgrade() {
                                    update_transfer_model(&ui, &snap, "Incoming transfer", &p);
                                }
                            });
                        }
                    });

                    match recv_batch_quic(&conn, &dest_conn, &store_conn, &cfg, &peer_addr, Some(ptx)).await {
                        Ok(summary) => {
                            let msg = format!(
                                "Received {} file(s) ({})",
                                summary.files_completed,
                                format_bytes(summary.bytes_total)
                            );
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
                });
            }
        });
    }

    // Live mDNS scan
    {
        let weak = ui.as_weak();
        let cache = Arc::clone(&discovered_cache);
        ui.on_scan_clicked(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_discovery_state("searching".into());
            }
            let weak_bg = weak.clone();
            let cache_bg = Arc::clone(&cache);
            std::thread::spawn(move || {
                let res = discovery::browse_with_diagnostics(Duration::from_secs(2));
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(ui) = weak_bg.upgrade() else { return };
                    match res {
                        Ok(report) => {
                            let items: Vec<PeerItem> = report
                                .peers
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
                            if let Ok(mut g) = cache_bg.lock() {
                                *g = report.peers;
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
        ui.on_select_peer(move |id| {
            let Some(ui) = weak.upgrade() else { return };
            if let Ok(list) = cache.lock()
                && let Some(peer) = list.iter().find(|p| p.short_id == id.as_str())
            {
                ui.set_selected_peer_label(peer.display_name.clone().into());
                if let Some(addr) = peer.addrs.iter().find(|a| a.is_ipv4()).or_else(|| peer.addrs.first()) {
                    ui.set_target_addr(addr.to_string().into());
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
                list.extend(files);
                if let Some(ui) = weak.upgrade() {
                    rebuild_selected_files_ui(&ui, &list);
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
                list.push(folder);
                if let Some(ui) = weak.upgrade() {
                    rebuild_selected_files_ui(&ui, &list);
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

    // Send real encrypted QUIC batch
    {
        let weak = ui.as_weak();
        let sel = Arc::clone(&selected_paths);
        let ctrls = Arc::clone(&controls_map);
        let rt_send = Arc::clone(&rt);
        let toast = show_toast.clone();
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
            let addr: SocketAddr = match addr_str.trim().parse() {
                Ok(a) => a,
                Err(_) => {
                    toast("Enter a valid recipient IP:port".into());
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
            ui.set_active_screen(4);
            toast(format!("Sending {title}…"));

            let weak_tx = weak.clone();
            rt_send.spawn(async move {
                let ep = match bind_client(expected_fp) {
                    Ok(e) => e,
                    Err(_) => return,
                };
                let conn = match ep.connect(addr, "lanxfer") {
                    Ok(c) => match c.await {
                        Ok(c) => c,
                        Err(err) => {
                            let msg = format!("Connect failed: {err}");
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(ui) = weak_tx.upgrade() {
                                    ui.set_toast_text(msg.into());
                                }
                            });
                            return;
                        }
                    },
                    Err(_) => return,
                };

                let (ptx, mut prx) = mpsc::channel::<ProgressSnapshot>(16);
                let weak_p = weak_tx.clone();
                let title_p = title.clone();
                let peer_p = peer_label.clone();
                tokio::spawn(async move {
                    while let Some(snap) = prx.recv().await {
                        let w = weak_p.clone();
                        let t = title_p.clone();
                        let p = peer_p.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = w.upgrade() {
                                update_transfer_model(&ui, &snap, &t, &p);
                            }
                        });
                    }
                });

                let cfg = EngineConfig {
                    conflict_policy: conflict,
                    ..EngineConfig::default()
                };
                let _ = send_batch_quic(&conn, &tx_id, &sources, "desktop", &cfg, &control, Some(ptx)).await;
                conn.close(0u32.into(), b"done");
            });
        });
    }

    // Real Pause / Resume / Cancel controls
    {
        let ctrls = Arc::clone(&controls_map);
        let toast = show_toast.clone();
        ui.on_transfer_action(move |id, action| {
            if let Ok(map) = ctrls.lock()
                && let Some(ctrl) = map.get(id.as_str())
            {
                match action.as_str() {
                    "pause" => {
                        ctrl.pause();
                        toast("Paused transfer".into());
                    }
                    "resume" => {
                        ctrl.resume();
                        toast("Resumed transfer".into());
                    }
                    "cancel" => {
                        ctrl.cancel();
                        toast("Cancelled transfer".into());
                    }
                    _ => {}
                }
            }
        });
    }

    // Incoming Accept / Decline
    {
        let slot = Arc::clone(&pending_approval);
        ui.on_accept_incoming_clicked(move || {
            if let Ok(mut g) = slot.lock()
                && let Some(tx) = g.take()
            {
                let _ = tx.send(true);
            }
        });
    }
    {
        let slot = Arc::clone(&pending_approval);
        ui.on_decline_incoming_clicked(move || {
            if let Ok(mut g) = slot.lock()
                && let Some(tx) = g.take()
            {
                let _ = tx.send(false);
            }
        });
    }

    // Real QR pairing offer (real LAN IP + scannable QR bitmap)
    {
        let weak = ui.as_weak();
        let id = identity.clone();
        let name = device_name.clone();
        let port_state = Arc::clone(&listen_port_state);
        let toast = show_toast.clone();
        ui.on_generate_qr_clicked(move || {
            let port = port_state.lock().map(|p| *p).unwrap_or(0);
            let addrs = if port > 0 {
                let ip = detect_local_lan_ip().unwrap_or(std::net::IpAddr::from([127, 0, 0, 1]));
                vec![SocketAddr::new(ip, port)]
            } else {
                vec![]
            };
            if let Ok((offer, _tok)) = QrPairingOffer::create(&name, &id.fingerprint, addrs, DEFAULT_PAIR_TTL_SECS)
                && let Ok(payload) = offer.encode_qr_payload()
                && let Some(ui) = weak.upgrade()
            {
                match render_qr_image(&payload) {
                    Ok(img) => {
                        ui.set_qr_image(img);
                        ui.set_has_qr_image(true);
                    }
                    Err(err) => {
                        toast(format!("QR render error: {err}"));
                    }
                }
                ui.set_qr_payload(payload.into());
                toast("Generated scannable 120s QR code".into());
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
        ui.on_refresh_trusted_clicked(move || {
            let text = match st.list_trusted_devices(true) {
                Ok(rows) if rows.is_empty() => "No trusted devices paired yet.".to_owned(),
                Ok(rows) => rows
                    .into_iter()
                    .map(|d| {
                        let flag = if d.revoked { " [REVOKED]" } else { "" };
                        let short: String = d.device_id.chars().take(12).collect();
                        format!("• {} ({}){flag} — {short}…", d.display_name, d.os_type)
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
                Err(err) => format!("Trust store error: {err}"),
            };
            if let Some(ui) = weak.upgrade() {
                ui.set_trusted_text(text.into());
            }
        });
    }

    // Receive folder picker & visibility cycle
    {
        let weak = ui.as_weak();
        let dest = Arc::clone(&dest_dir_state);
        ui.on_pick_dest_clicked(move || {
            if let Ok(Some(dir)) = platform::pick_folder() {
                if let Ok(mut g) = dest.lock() {
                    *g = dir.clone();
                }
                if let Some(ui) = weak.upgrade() {
                    ui.set_dest_dir(dir.display().to_string().into());
                }
            }
        });
    }
    {
        let weak = ui.as_weak();
        let toast = show_toast.clone();
        ui.on_cycle_visibility(move || {
            if let Some(ui) = weak.upgrade() {
                let next = (ui.get_visibility_index() + 1) % 3;
                ui.set_visibility_index(next);
                let label = match next {
                    0 => "Visible to everyone nearby",
                    1 => "Visible to trusted devices only",
                    _ => "Hidden from nearby devices",
                };
                toast(label.to_owned());
            }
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
