use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use tokio::sync::mpsc;
use transfer_core::config::{ConflictPolicy, EngineConfig};
use transfer_core::discovery;
use transfer_core::identity::parse_fingerprint_hex;
use transfer_core::pairing::{DEFAULT_PAIR_TTL_SECS, QrPairingOffer};
use transfer_core::progress::{ProgressSnapshot, TransferControl};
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
    let active_control: Arc<Mutex<Option<TransferControl>>> = Arc::new(Mutex::new(None));
    let dest_dir_state: Arc<Mutex<PathBuf>> = Arc::new(Mutex::new(recv_dir_default));
    let listen_port_state: Arc<Mutex<u16>> = Arc::new(Mutex::new(0));
    let pending_approval: Arc<Mutex<Option<tokio::sync::oneshot::Sender<bool>>>> =
        Arc::new(Mutex::new(None));

    // Start background QUIC + TLS 1.3 receiver and mDNS advertiser.
    {
        let weak = ui.as_weak();
        let id = identity.clone();
        let dev_name = device_name.clone();
        let store_rx = Arc::clone(&store);
        let dest_rx = Arc::clone(&dest_dir_state);
        let port_state = Arc::clone(&listen_port_state);
        let approval_slot = Arc::clone(&pending_approval);

        rt.spawn(async move {
            let bind_addr: SocketAddr = "0.0.0.0:0".parse().unwrap_or_else(|_| SocketAddr::from(([0, 0, 0, 0], 0)));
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
            let listen_text = format!("0.0.0.0:{local_port}");
            let short_id = id.fingerprint_hex().chars().take(8).collect::<String>();
            let _mdns = discovery::advertise(&dev_name, &short_id, local_port).ok();

            let weak_init = weak.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = weak_init.upgrade() {
                    ui.set_listen_addr(listen_text.into());
                    ui.set_status_text("Listening on LAN".into());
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

                    // Require explicit user approval before accepting incoming transfers.
                    let (atx, arx) = tokio::sync::oneshot::channel::<bool>();
                    if let Ok(mut slot) = approval_conn.lock() {
                        *slot = Some(atx);
                    }
                    let summary_prompt = format!("Encrypted transfer request from {peer_addr}. Accept and save to your receive folder?");
                    let weak_prompt = weak_conn.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = weak_prompt.upgrade() {
                            ui.set_pending_incoming(true);
                            ui.set_pending_incoming_summary(summary_prompt.into());
                            ui.set_incoming_status("Waiting for your approval...".into());
                            ui.set_active_tab(2);
                        }
                    });
                    let approved = arx.await.unwrap_or(false);
                    if !approved {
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
                            ui.set_active_tab(3);
                        }
                    });
                    let cfg = EngineConfig {
                        conflict_policy: ConflictPolicy::KeepBoth,
                        ..EngineConfig::default()
                    };
                    let (ptx, mut prx) = mpsc::channel::<ProgressSnapshot>(16);
                    let weak_p = weak_conn.clone();
                    tokio::spawn(async move {
                        while let Some(snap) = prx.recv().await {
                            let ratio = if snap.bytes_total > 0 {
                                (snap.bytes_done as f64 / snap.bytes_total as f64) as f32
                            } else {
                                0.0
                            };
                            let mib_s = snap.bytes_per_sec / (1024.0 * 1024.0);
                            let detail = format!(
                                "{}/{} files • {} / {} • {:.1} MiB/s",
                                snap.files_done,
                                snap.files_total,
                                format_bytes(snap.bytes_done),
                                format_bytes(snap.bytes_total),
                                mib_s
                            );
                            let st = format!("{:?}", snap.state);
                            let cf = snap.current_file;
                            let weak_tick = weak_p.clone();
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(ui) = weak_tick.upgrade() {
                                    ui.set_progress_ratio(ratio);
                                    ui.set_activity_state(st.into());
                                    ui.set_activity_file(cf.into());
                                    ui.set_activity_detail(detail.into());
                                }
                            });
                        }
                    });

                    match recv_batch_quic(&conn, &dest_conn, &store_conn, &cfg, &peer_addr, Some(ptx)).await {
                        Ok(summary) => {
                            let msg = format!(
                                "Received {} file(s) ({}) from {peer_addr}",
                                summary.files_completed,
                                format_bytes(summary.bytes_total)
                            );
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(ui) = weak_conn.upgrade() {
                                    ui.set_incoming_status(msg.clone().into());
                                    ui.set_status_text(msg.into());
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

    // Scan LAN callback
    {
        let weak = ui.as_weak();
        ui.on_scan_clicked(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_status_text("Scanning LAN (2s)...".into());
            }
            let weak_bg = weak.clone();
            std::thread::spawn(move || {
                let (peers_text, hint_text) = match discovery::browse_with_diagnostics(Duration::from_secs(2)) {
                    Ok(report) if report.peers.is_empty() => (
                        "No nearby devices discovered.".to_owned(),
                        report.hint.unwrap_or_default(),
                    ),
                    Ok(report) => {
                        let txt = report
                            .peers
                            .into_iter()
                            .map(|p| format!("• {} [{}]  {:?}", p.display_name, p.os_type, p.addrs))
                            .collect::<Vec<_>>()
                            .join("\n");
                        (txt, String::new())
                    }
                    Err(err) => (format!("Discovery error: {err}"), String::new()),
                };
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak_bg.upgrade() {
                        ui.set_discovered_peers(peers_text.into());
                        ui.set_discovery_hint(hint_text.into());
                        ui.set_status_text("Scan complete".into());
                    }
                });
            });
        });
    }

    // Generate QR pairing payload
    {
        let weak = ui.as_weak();
        let id = identity.clone();
        let name = device_name.clone();
        let port_state = Arc::clone(&listen_port_state);
        ui.on_generate_qr_clicked(move || {
            let port = port_state.lock().map(|p| *p).unwrap_or(0);
            let addrs = if port > 0 {
                vec![SocketAddr::from(([0, 0, 0, 0], port))]
            } else {
                vec![]
            };
            if let Ok((offer, _tok)) = QrPairingOffer::create(&name, &id.fingerprint, addrs, DEFAULT_PAIR_TTL_SECS)
                && let Ok(payload) = offer.encode_qr_payload()
                && let Some(ui) = weak.upgrade()
            {
                ui.set_qr_payload(payload.into());
                ui.set_status_text("Generated 120s pairing offer".into());
            }
        });
    }

    // Pick Files / Pick Folder / Clear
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
                    ui.set_selected_summary(format!("{} item(s) selected for sending.", list.len()).into());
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
                list.push(folder.clone());
                if let Some(ui) = weak.upgrade() {
                    ui.set_selected_summary(format!("{} item(s) selected (latest: {})", list.len(), folder.display()).into());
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
            }
            if let Some(ui) = weak.upgrade() {
                ui.set_selected_summary("No files or folders selected.".into());
            }
        });
    }

    // Send callback
    {
        let weak = ui.as_weak();
        let sel = Arc::clone(&selected_paths);
        let ctrl_slot = Arc::clone(&active_control);
        let rt_send = Arc::clone(&rt);
        ui.on_send_clicked(move || {
            let Some(ui) = weak.upgrade() else { return };
            let addr_str = ui.get_target_addr().to_string();
            let fp_str = ui.get_target_fingerprint().to_string();
            let conflict = conflict_from_index(ui.get_conflict_index());
            let sources = sel.lock().map(|l| l.clone()).unwrap_or_default();

            if sources.is_empty() {
                ui.set_status_text("Select at least one file or folder first".into());
                return;
            }
            let addr: SocketAddr = match addr_str.trim().parse() {
                Ok(a) => a,
                Err(_) => {
                    ui.set_status_text("Invalid recipient IP:port".into());
                    return;
                }
            };
            let expected_fp = if fp_str.trim().is_empty() {
                None
            } else {
                match parse_fingerprint_hex(fp_str.trim()) {
                    Ok(fp) => Some(fp),
                    Err(err) => {
                        ui.set_status_text(format!("Invalid fingerprint: {err}").into());
                        return;
                    }
                }
            };

            let control = TransferControl::new();
            if let Ok(mut slot) = ctrl_slot.lock() {
                *slot = Some(control.clone());
            }
            ui.set_active_tab(3);
            ui.set_activity_state("Connecting...".into());
            ui.set_status_text("Connecting over QUIC TLS 1.3...".into());

            let weak_tx = weak.clone();
            rt_send.spawn(async move {
                let ep = match bind_client(expected_fp) {
                    Ok(e) => e,
                    Err(err) => {
                        let msg = format!("Client init error: {err}");
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = weak_tx.upgrade() {
                                ui.set_status_text(msg.into());
                                ui.set_activity_state("Failed".into());
                            }
                        });
                        return;
                    }
                };
                let conn = match ep.connect(addr, "lanxfer") {
                    Ok(c) => match c.await {
                        Ok(c) => c,
                        Err(err) => {
                            let msg = format!("Connect failed: {err}");
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(ui) = weak_tx.upgrade() {
                                    ui.set_status_text(msg.into());
                                    ui.set_activity_state("Failed".into());
                                }
                            });
                            return;
                        }
                    },
                    Err(err) => {
                        let msg = format!("Connect error: {err}");
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = weak_tx.upgrade() {
                                ui.set_status_text(msg.into());
                            }
                        });
                        return;
                    }
                };

                let (ptx, mut prx) = mpsc::channel::<ProgressSnapshot>(16);
                let weak_p = weak_tx.clone();
                tokio::spawn(async move {
                    while let Some(snap) = prx.recv().await {
                        let ratio = if snap.bytes_total > 0 {
                            (snap.bytes_done as f64 / snap.bytes_total as f64) as f32
                        } else {
                            0.0
                        };
                        let mib_s = snap.bytes_per_sec / (1024.0 * 1024.0);
                        let eta = snap
                            .eta_seconds
                            .map(|s| format!("{s}s"))
                            .unwrap_or_else(|| "—".into());
                        let detail = format!(
                            "{}/{} files • {} / {} • {:.1} MiB/s • ETA {eta}",
                            snap.files_done,
                            snap.files_total,
                            format_bytes(snap.bytes_done),
                            format_bytes(snap.bytes_total),
                            mib_s
                        );
                        let st = format!("{:?}", snap.state);
                        let cf = snap.current_file;
                        let weak_tick = weak_p.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = weak_tick.upgrade() {
                                ui.set_progress_ratio(ratio);
                                ui.set_activity_state(st.into());
                                ui.set_activity_file(cf.into());
                                ui.set_activity_detail(detail.into());
                            }
                        });
                    }
                });

                let cfg = EngineConfig {
                    conflict_policy: conflict,
                    ..EngineConfig::default()
                };
                match send_batch_quic(&conn, &new_tx_id(), &sources, "desktop", &cfg, &control, Some(ptx)).await {
                    Ok(summary) => {
                        let msg = format!(
                            "Sent {} file(s) ({})",
                            summary.files_completed,
                            format_bytes(summary.bytes_total)
                        );
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = weak_tx.upgrade() {
                                ui.set_status_text(msg.into());
                                ui.set_activity_state("Completed".into());
                                ui.set_progress_ratio(1.0);
                            }
                        });
                    }
                    Err(err) => {
                        let msg = format!("Send failed: {err}");
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = weak_tx.upgrade() {
                                ui.set_status_text(msg.into());
                                ui.set_activity_state("Failed / Cancelled".into());
                            }
                        });
                    }
                }
                conn.close(0u32.into(), b"done");
            });
        });
    }

    // Pause / Resume / Cancel
    {
        let c = Arc::clone(&active_control);
        ui.on_pause_clicked(move || {
            if let Ok(Some(ctrl)) = c.lock().map(|g| g.clone()) {
                ctrl.pause();
            }
        });
    }
    {
        let c = Arc::clone(&active_control);
        ui.on_resume_clicked(move || {
            if let Ok(Some(ctrl)) = c.lock().map(|g| g.clone()) {
                ctrl.resume();
            }
        });
    }
    {
        let c = Arc::clone(&active_control);
        ui.on_cancel_clicked(move || {
            if let Ok(Some(ctrl)) = c.lock().map(|g| g.clone()) {
                ctrl.cancel();
            }
        });
    }

    // History & Trusted Devices refresh
    {
        let weak = ui.as_weak();
        let st = Arc::clone(&store);
        ui.on_refresh_history_clicked(move || {
            let text = match st.list_history(50) {
                Ok(rows) if rows.is_empty() => "No transfers recorded yet.".to_owned(),
                Ok(rows) => rows
                    .into_iter()
                    .map(|r| {
                        format!(
                            "• {} | {} | {} | {} / {} ({} files)",
                            r.transfer_id,
                            r.direction,
                            r.state,
                            format_bytes(r.bytes_verified),
                            format_bytes(r.total_bytes),
                            r.total_files
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
                Err(err) => format!("History error: {err}"),
            };
            if let Some(ui) = weak.upgrade() {
                ui.set_history_text(text.into());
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
                        let short_id: String = d.device_id.chars().take(12).collect();
                        format!("• {} ({}){flag} — id={short_id}...", d.display_name, d.os_type)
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

    // Incoming transfer Accept / Decline callbacks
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

    // Destination folder picker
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
    ui.on_toggle_theme_clicked(|| {});

    ui.run().map_err(|e| anyhow::anyhow!("Slint run failed: {e}"))?;
    Ok(())
}
