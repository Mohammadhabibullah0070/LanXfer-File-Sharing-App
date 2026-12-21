//! Android native entry point (`cdylib`) powered by the shared `transfer-core` engine
//! and the exact same Direction B Slint UI as Windows.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use slint::{ModelRc, VecModel};
use tokio::sync::mpsc;
use transfer_core::config::{ConflictPolicy, EngineConfig};
use transfer_core::discovery::{self, DiscoveredPeer};
use transfer_core::pairing::{DEFAULT_PAIR_TTL_SECS, PairingToken, QrPairingOffer};
use transfer_core::progress::{ProgressSnapshot, TransferControl, TransferState};
use transfer_core::store::TransferStore;
use transfer_core::transfer::recv_batch_quic;
use transfer_core::transport::bind_server;

slint::include_modules!();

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

fn detect_local_lan_ip() -> Option<std::net::IpAddr> {
    let sock = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect("8.8.8.8:80").ok()?;
    let ip = sock.local_addr().ok()?.ip();
    if ip.is_unspecified() { None } else { Some(ip) }
}

fn render_qr_image(payload: &str) -> Result<slint::Image, String> {
    use qrcode::{Color, QrCode};
    let code = QrCode::new(payload.as_bytes()).map_err(|e| e.to_string())?;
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

fn platform_icon_for(os: &str) -> &'static str {
    match os.to_ascii_lowercase().as_str() {
        "android" | "ios" => "phone",
        "linux" => "desktop",
        _ => "laptop",
    }
}

#[unsafe(no_mangle)]
fn android_main(app: slint::android::AndroidApp) {
    let data_dir: PathBuf = app
        .internal_data_path()
        .unwrap_or_else(|| PathBuf::from("/data/local/tmp/lanxfer"));
    let recv_dir = data_dir.join("received");
    let _ = std::fs::create_dir_all(&recv_dir);

    if slint::android::init(app).is_err() {
        return;
    }

    let device_name = "Android Phone".to_owned();
    let Ok(identity) = platform::load_or_create_identity(&data_dir, &device_name) else {
        return;
    };
    let Ok(store) = TransferStore::open(&data_dir.join("lanxfer.db")) else {
        return;
    };
    let store = Arc::new(store);
    let Ok(rt) = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    else {
        return;
    };
    let rt = Arc::new(rt);

    let Ok(ui) = MainWindow::new() else { return };
    ui.set_device_name(device_name.clone().into());
    ui.set_device_fingerprint(identity.fingerprint_hex().into());
    ui.set_dest_dir(recv_dir.display().to_string().into());
    ui.set_app_version(env!("CARGO_PKG_VERSION").into());

    let listen_port_state: Arc<Mutex<u16>> = Arc::new(Mutex::new(0));
    let active_pairing: Arc<Mutex<Option<(PairingToken, u64)>>> = Arc::new(Mutex::new(None));
    let discovered_cache: Arc<Mutex<Vec<DiscoveredPeer>>> = Arc::new(Mutex::new(Vec::new()));
    let _controls: Arc<Mutex<Option<TransferControl>>> = Arc::new(Mutex::new(None));

    // Start background QUIC + TLS 1.3 receiver and mDNS advertiser.
    {
        let weak = ui.as_weak();
        let id = identity.clone();
        let dev_name = device_name.clone();
        let store_rx = Arc::clone(&store);
        let dest_rx = recv_dir.clone();
        let port_state = Arc::clone(&listen_port_state);

        rt.spawn(async move {
            let Ok(ep) = bind_server(SocketAddr::from(([0, 0, 0, 0], 0)), &id) else {
                return;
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
                let dest_conn = dest_rx.clone();
                let weak_conn = weak.clone();
                tokio::spawn(async move {
                    let Ok(conn) = incoming.await else { return };
                    let peer_addr = conn.remote_address().to_string();
                    let cfg = EngineConfig {
                        conflict_policy: ConflictPolicy::KeepBoth,
                        ..EngineConfig::default()
                    };
                    let (ptx, mut prx) = mpsc::channel::<ProgressSnapshot>(16);
                    let weak_p = weak_conn.clone();
                    tokio::spawn(async move {
                        while let Some(snap) = prx.recv().await {
                            let msg = format!(
                                "{:?}: {} / {} files ({})",
                                snap.state,
                                snap.files_done,
                                snap.files_total,
                                format_bytes(snap.bytes_done)
                            );
                            let w = weak_p.clone();
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(ui) = w.upgrade() {
                                    ui.set_incoming_status(msg.into());
                                }
                            });
                            if snap.state == TransferState::Completed {
                                break;
                            }
                        }
                    });
                    let _ = recv_batch_quic(&conn, &dest_conn, &store_conn, &cfg, &peer_addr, Some(ptx)).await;
                });
            }
        });
    }

    // mDNS scan callback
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
                    if let Ok(report) = res {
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
                        if let Ok(mut g) = cache_bg.lock() {
                            *g = others;
                        }
                        ui.set_discovery_state(if items.is_empty() { "empty" } else { "ready" }.into());
                        ui.set_discovery_hint(report.hint.unwrap_or_default().into());
                        ui.set_peers(ModelRc::from(Rc::new(VecModel::from(items))));
                    }
                });
            });
        });
    }

    // QR pairing offer callback
    {
        let weak = ui.as_weak();
        let id = identity.clone();
        let name = device_name.clone();
        let port_state = Arc::clone(&listen_port_state);
        let pairing_slot = Arc::clone(&active_pairing);
        ui.on_generate_qr_clicked(move || {
            let port = port_state.lock().map(|p| *p).unwrap_or(0);
            let ip = detect_local_lan_ip().unwrap_or(std::net::IpAddr::from([127, 0, 0, 1]));
            let addrs = if port > 0 { vec![SocketAddr::new(ip, port)] } else { vec![] };
            if let Ok((offer, tok)) = QrPairingOffer::create(&name, &id.fingerprint, addrs, DEFAULT_PAIR_TTL_SECS)
                && let Ok(payload) = offer.encode_qr_payload()
                && let Some(ui) = weak.upgrade()
            {
                if let Ok(mut g) = pairing_slot.lock() {
                    *g = Some((tok, offer.expires_at_unix));
                }
                if let Ok(img) = render_qr_image(&payload) {
                    ui.set_qr_image(img);
                    ui.set_has_qr_image(true);
                }
                ui.set_qr_payload(payload.into());
            }
        });
    }

    // History refresh
    {
        let weak = ui.as_weak();
        let st = Arc::clone(&store);
        ui.on_refresh_history_clicked(move || {
            if let Ok(rows) = st.list_history(50)
                && let Some(ui) = weak.upgrade()
            {
                let items: Vec<HistoryRow> = rows
                    .into_iter()
                    .map(|r| HistoryRow {
                        id: r.transfer_id.into(),
                        title: format!("{} file(s) ({})", r.total_files, r.direction).into(),
                        peer_name: r.peer_id.into(),
                        when_label: "Saved locally".into(),
                        size_label: format_bytes(r.total_bytes).into(),
                        state: r.state.into(),
                        state_label: "Saved".into(),
                        state_icon: "check".into(),
                        can_retry: false,
                    })
                    .collect();
                ui.set_history(ModelRc::from(Rc::new(VecModel::from(items))));
            }
        });
    }

    let _ = ui.run();
}
