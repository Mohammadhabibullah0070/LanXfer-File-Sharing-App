//! Android native entry point (`cdylib`) powered by the shared `transfer-core` engine
//! and the exact same Direction B Slint UI as Windows.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicI32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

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

// ─── Minimal JNI Bridge to MainActivity.kt ──────────────────────────────────

mod jni_bridge {
    use std::path::PathBuf;
    use std::sync::OnceLock;

    use jni::JNIEnv;
    use jni::JavaVM;
    use jni::objects::{GlobalRef, JObject, JString, JValue};
    use tokio::sync::mpsc;

    struct AndroidCtx {
        vm: JavaVM,
        activity: GlobalRef,
    }

    static ANDROID_CTX: OnceLock<AndroidCtx> = OnceLock::new();
    static PICKED_TX: OnceLock<mpsc::UnboundedSender<Vec<PathBuf>>> = OnceLock::new();
    static DEST_TX: OnceLock<mpsc::UnboundedSender<String>> = OnceLock::new();
    static QR_SCANNED_TX: OnceLock<mpsc::UnboundedSender<String>> = OnceLock::new();

    pub fn init(vm_ptr: *mut std::ffi::c_void, activity_ptr: *mut std::ffi::c_void) {
        if vm_ptr.is_null() || activity_ptr.is_null() {
            return;
        }
        // SAFETY: `AndroidApp::vm_as_ptr()` and `activity_as_ptr()` return valid live JNI pointers
        // owned by the Android process for the lifetime of `MainActivity`.
        let Ok(vm) = (unsafe { JavaVM::from_raw(vm_ptr.cast()) }) else {
            return;
        };
        let global = {
            let Ok(env) = vm.attach_current_thread() else {
                return;
            };
            let obj = unsafe { JObject::from_raw(activity_ptr.cast()) };
            env.new_global_ref(obj).ok()
        };
        if let Some(global) = global {
            let _ = ANDROID_CTX.set(AndroidCtx { vm, activity: global });
        }
    }

    pub fn set_picked_sender(tx: mpsc::UnboundedSender<Vec<PathBuf>>) {
        let _ = PICKED_TX.set(tx);
    }

    pub fn set_dest_sender(tx: mpsc::UnboundedSender<String>) {
        let _ = DEST_TX.set(tx);
    }

    pub fn set_qr_scanned_sender(tx: mpsc::UnboundedSender<String>) {
        let _ = QR_SCANNED_TX.set(tx);
    }

    pub fn scan_qr_code() {
        call_void_noargs("scanQrCode");
    }

    fn call_void_noargs(method: &str) {
        let Some(ctx) = ANDROID_CTX.get() else { return };
        let Ok(mut env) = ctx.vm.attach_current_thread() else {
            return;
        };
        let _ = env.call_method(ctx.activity.as_obj(), method, "()V", &[]);
    }

    pub fn pick_files() {
        call_void_noargs("pickFiles");
    }

    pub fn pick_folder() {
        call_void_noargs("pickFolder");
    }

    pub fn pick_dest_folder() {
        call_void_noargs("pickDestFolder");
    }

    pub fn get_saved_dest_label() -> Option<String> {
        let ctx = ANDROID_CTX.get()?;
        let mut env = ctx.vm.attach_current_thread().ok()?;
        let val = env
            .call_method(ctx.activity.as_obj(), "getSavedDestLabel", "()Ljava/lang/String;", &[])
            .ok()?
            .l()
            .ok()?;
        if val.is_null() {
            return None;
        }
        let jstr = JString::from(val);
        let s: String = env.get_string(&jstr).ok()?.into();
        if s.is_empty() { None } else { Some(s) }
    }

    pub fn export_received_dir(staging_path: &std::path::Path) -> bool {
        let Some(ctx) = ANDROID_CTX.get() else {
            return false;
        };
        let Ok(mut env) = ctx.vm.attach_current_thread() else {
            return false;
        };
        let Ok(jpath) = env.new_string(staging_path.to_string_lossy().as_ref()) else {
            return false;
        };
        env.call_method(
            ctx.activity.as_obj(),
            "exportReceivedDir",
            "(Ljava/lang/String;)Z",
            &[JValue::Object(&jpath)],
        )
        .and_then(|v| v.z())
        .unwrap_or(false)
    }

    pub fn open_receive_folder() {
        call_void_noargs("openReceiveFolder");
    }

    pub fn start_transfer_service() {
        call_void_noargs("startTransferService");
    }

    pub fn stop_transfer_service() {
        call_void_noargs("stopTransferService");
    }

    pub fn copy_to_clipboard(text: &str) {
        let Some(ctx) = ANDROID_CTX.get() else { return };
        let Ok(mut env) = ctx.vm.attach_current_thread() else {
            return;
        };
        let Ok(jtext) = env.new_string(text) else { return };
        let _ = env.call_method(
            ctx.activity.as_obj(),
            "copyToClipboard",
            "(Ljava/lang/String;)V",
            &[JValue::Object(&jtext)],
        );
    }

    pub fn log(message: &str) {
        let Some(ctx) = ANDROID_CTX.get() else { return };
        let Ok(mut env) = ctx.vm.attach_current_thread() else {
            return;
        };
        let Ok(jmsg) = env.new_string(message) else {
            return;
        };
        let _ = env.call_method(
            ctx.activity.as_obj(),
            "logDebug",
            "(Ljava/lang/String;)V",
            &[JValue::Object(&jmsg)],
        );
    }

    pub fn get_available_disk_bytes(path: &str) -> Option<u64> {
        let ctx = ANDROID_CTX.get()?;
        let mut env = ctx.vm.attach_current_thread().ok()?;
        let jpath = env.new_string(path).ok()?;
        let val = env
            .call_method(
                ctx.activity.as_obj(),
                "getAvailableDiskBytes",
                "(Ljava/lang/String;)J",
                &[JValue::Object(&jpath)],
            )
            .ok()?
            .j()
            .ok()?;
        if val >= 0 { Some(val as u64) } else { None }
    }

    pub fn get_clipboard_text() -> String {
        let Some(ctx) = ANDROID_CTX.get() else {
            return String::new();
        };
        let Ok(mut env) = ctx.vm.attach_current_thread() else {
            return String::new();
        };
        let Ok(obj) = env
            .call_method(
                ctx.activity.as_obj(),
                "getClipboardText",
                "()Ljava/lang/String;",
                &[],
            )
            .and_then(|v| v.l())
        else {
            return String::new();
        };
        let jstr = JString::from(obj);
        env.get_string(&jstr)
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default()
    }

    pub fn request_battery_opt() {
        let Some(ctx) = ANDROID_CTX.get() else { return };
        let Ok(mut env) = ctx.vm.attach_current_thread() else {
            return;
        };
        let _ = env.call_method(
            ctx.activity.as_obj(),
            "requestBatteryOptimizationExemption",
            "()V",
            &[],
        );
    }

    pub fn show_notification(title: &str, body: &str) {
        let Some(ctx) = ANDROID_CTX.get() else { return };
        let Ok(mut env) = ctx.vm.attach_current_thread() else {
            return;
        };
        let (Ok(jt), Ok(jb)) = (env.new_string(title), env.new_string(body)) else {
            return;
        };
        let _ = env.call_method(
            ctx.activity.as_obj(),
            "showNotification",
            "(Ljava/lang/String;Ljava/lang/String;)V",
            &[JValue::Object(&jt), JValue::Object(&jb)],
        );
    }

    #[unsafe(no_mangle)]
    pub extern "system" fn Java_com_lanxfer_app_MainActivity_nativeOnPickedPaths(
        mut env: JNIEnv,
        _class: JObject,
        joined_paths: JString,
    ) {
        let Ok(jstr) = env.get_string(&joined_paths) else {
            return;
        };
        let s: String = jstr.into();
        let paths: Vec<PathBuf> = s
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(PathBuf::from)
            .collect();
        if !paths.is_empty()
            && let Some(tx) = PICKED_TX.get()
        {
            let _ = tx.send(paths);
        }
    }

    #[unsafe(no_mangle)]
    pub extern "system" fn Java_com_lanxfer_app_MainActivity_nativeOnDestFolderChanged(
        mut env: JNIEnv,
        _class: JObject,
        display_label: JString,
    ) {
        let Ok(jstr) = env.get_string(&display_label) else {
            return;
        };
        let s: String = jstr.into();
        if !s.is_empty()
            && let Some(tx) = DEST_TX.get()
        {
            let _ = tx.send(s);
        }
    }

    #[unsafe(no_mangle)]
    pub extern "system" fn Java_com_lanxfer_app_MainActivity_nativeOnQrScanned(
        mut env: JNIEnv,
        _class: JObject,
        raw_payload: JString,
    ) {
        let Ok(jstr) = env.get_string(&raw_payload) else {
            return;
        };
        let s: String = jstr.into();
        if !s.is_empty()
            && let Some(tx) = QR_SCANNED_TX.get()
        {
            let _ = tx.send(s);
        }
    }
}

// ─── Shared UI Helpers ──────────────────────────────────────────────────────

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

struct ServiceGuard(Arc<AtomicUsize>);
impl ServiceGuard {
    fn acquire(counter: Arc<AtomicUsize>) -> Self {
        if counter.fetch_add(1, Ordering::SeqCst) == 0 {
            jni_bridge::start_transfer_service();
        }
        Self(counter)
    }
}
impl Drop for ServiceGuard {
    fn drop(&mut self) {
        if self.0.fetch_sub(1, Ordering::SeqCst) == 1 {
            jni_bridge::stop_transfer_service();
        }
    }
}

// ─── Android Entry Point ────────────────────────────────────────────────────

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

fn sanitize_device_name(raw: &str) -> String {
    raw.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .trim()
        .chars()
        .take(48)
        .collect()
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

#[unsafe(no_mangle)]
fn android_main(app: slint::android::AndroidApp) {
    let data_dir: PathBuf = app
        .internal_data_path()
        .unwrap_or_else(|| PathBuf::from("/data/local/tmp/lanxfer"));
    let recv_dir = data_dir.join("received");
    let _ = std::fs::create_dir_all(&recv_dir);

    jni_bridge::init(app.vm_as_ptr(), app.activity_as_ptr());

    if slint::android::init(app).is_err() {
        return;
    }

    let device_name = load_device_name(&data_dir, "Android Phone");
    let device_name_state: Arc<Mutex<String>> = Arc::new(Mutex::new(device_name.clone()));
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
    ui.set_device_name_draft(device_name.clone().into());
    ui.set_device_fingerprint(identity.fingerprint_hex().into());
    let initial_dest = jni_bridge::get_saved_dest_label()
        .unwrap_or_else(|| recv_dir.display().to_string());
    ui.set_dest_dir(initial_dest.into());
    ui.set_app_version(env!("CARGO_PKG_VERSION").into());

    let selected_paths: Arc<Mutex<Vec<PathBuf>>> = Arc::new(Mutex::new(Vec::new()));
    ui.set_show_battery_opt(true);
    if let Some(last) = load_last_peer(&data_dir)
        && !last.addr.trim().is_empty()
    {
        ui.set_selected_peer_label(last.label.into());
        ui.set_target_addr(last.addr.into());
        ui.set_target_fingerprint(last.fingerprint.into());
    }
    let discovered_cache: Arc<Mutex<Vec<DiscoveredPeer>>> = Arc::new(Mutex::new(Vec::new()));
    let controls_map: Arc<Mutex<HashMap<String, TransferControl>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let listen_port_state: Arc<Mutex<u16>> = Arc::new(Mutex::new(0));
    let pending_approval: Arc<Mutex<Option<tokio::sync::oneshot::Sender<bool>>>> =
        Arc::new(Mutex::new(None));
    let pending_internet_offer: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let active_pairing: Arc<Mutex<Option<(PairingToken, u64)>>> = Arc::new(Mutex::new(None));
    let visibility_atomic = Arc::new(AtomicI32::new(0));
    let conflict_atomic = Arc::new(AtomicI32::new(1));
    let mdns_handle: Arc<Mutex<Option<discovery::ServiceDaemon>>> = Arc::new(Mutex::new(None));
    let active_transfers = Arc::new(AtomicUsize::new(0));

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
    // Received files are staged internally under `internet_stage/stage_<id>`
    // when a custom SAF destination is active, then exported to the chosen
    // folder — mirroring the LAN receive path.
    let custom_dest = Arc::new(AtomicI32::new(
        if jni_bridge::get_saved_dest_label().is_some() { 1 } else { 0 },
    ));
    let internet_stage_root = recv_dir.join("internet_stage");
    let _ = std::fs::create_dir_all(&internet_stage_root);
    let (internet_tx, internet_rx) = mpsc::unbounded_channel::<InternetEvent>();
    let internet = {
        let initial_conflict = conflict_from_index(conflict_atomic.load(Ordering::SeqCst));
        let cfg = InternetConfig {
            device_name: device_name.clone(),
            dest_dir: recv_dir.clone(),
            conflict_policy: initial_conflict,
            engine: EngineConfig {
                conflict_policy: initial_conflict,
                ..EngineConfig::default()
            },
        };
        let _guard = rt.enter();
        InternetHandle::start(Arc::clone(&store), cfg, internet_tx)
    };
    let internet_service_guard: Arc<Mutex<Option<ServiceGuard>>> =
        Arc::new(Mutex::new(None));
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
        let weak_apply = weak.clone();
        let toast = show_toast.clone();
        let pending = Arc::clone(&pending_internet_offer);
        let svc_counter = Arc::clone(&active_transfers);
        let svc_guard = Arc::clone(&internet_service_guard);
        let stage_root_ev = internet_stage_root.clone();
        let rt_export = Arc::clone(&rt);
        let apply = move |ui: &MainWindow, ev: InternetEvent| match ev {
            InternetEvent::Hosting { pin } => {
                ui.set_internet_hosting(true);
                ui.set_internet_code(pin.clone().into());
                ui.set_internet_connected(false);
                ui.set_internet_peer("".into());
                ui.set_internet_path("".into());
                if let Ok(mut g) = svc_guard.lock()
                    && g.is_none()
                {
                    *g = Some(ServiceGuard::acquire(Arc::clone(&svc_counter)));
                }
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
                if let Ok(mut g) = svc_guard.lock()
                    && g.is_none()
                {
                    *g = Some(ServiceGuard::acquire(Arc::clone(&svc_counter)));
                }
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
                jni_bridge::show_notification(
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
                transfer_id,
                name,
                path,
                verified,
                bytes,
            } => {
                let stage_dir = stage_root_ev.join(format!("stage_{transfer_id}"));
                if path.starts_with(&stage_dir) {
                    // Export the completed file to the user's SAF folder off
                    // the UI thread; Kotlin removes the staging dir on success.
                    let export_dir = stage_dir.clone();
                    let weak_export = weak_apply.clone();
                    rt_export.spawn_blocking(move || {
                        let ok = jni_bridge::export_received_dir(&export_dir);
                        if !ok {
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(ui) = weak_export.upgrade() {
                                    ui.set_toast_text(
                                        "Could not save to chosen folder; kept in app storage"
                                            .into(),
                                    );
                                }
                            });
                        }
                    });
                }
                ui.set_incoming_status(
                    format!(
                        "{} {name} ({})",
                        if verified { "Verified & saved" } else { "Saved" },
                        format_bytes(bytes)
                    )
                    .into(),
                );
                jni_bridge::show_notification(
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
                    if let Ok(mut g) = svc_guard.lock() {
                        let _ = g.take();
                    }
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
                if let Ok(mut g) = svc_guard.lock() {
                    let _ = g.take();
                }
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
            jni_bridge::copy_to_clipboard(&pin);
            toast(format!("Copied internet code {pin}"));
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

    // Receive picked SAF paths streamed from Kotlin on a background thread.
    {
        let (picked_tx, mut picked_rx) = mpsc::unbounded_channel::<Vec<PathBuf>>();
        jni_bridge::set_picked_sender(picked_tx);
        let weak = ui.as_weak();
        let sel = Arc::clone(&selected_paths);
        rt.spawn(async move {
            while let Some(paths) = picked_rx.recv().await {
                let count = paths.len();
                if let Ok(mut list) = sel.lock() {
                    list.extend(paths);
                }
                let w = weak.clone();
                let s = Arc::clone(&sel);
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = w.upgrade() {
                        if let Ok(list) = s.lock() {
                            rebuild_selected_files_ui(&ui, &list);
                        }
                        ui.set_active_screen(1);
                        ui.set_toast_text(format!("Added {count} item(s)").into());
                    }
                });
            }
        });
    }

    // Receive user-selected SAF destination folder updates from Kotlin.
    {
        let (dest_tx, mut dest_rx) = mpsc::unbounded_channel::<String>();
        jni_bridge::set_dest_sender(dest_tx);
        let weak = ui.as_weak();
        let custom = Arc::clone(&custom_dest);
        let net = internet.clone();
        let recv_placeholder = recv_dir.clone();
        let conflict = Arc::clone(&conflict_atomic);
        rt.spawn(async move {
            while let Some(label) = dest_rx.recv().await {
                custom.store(1, Ordering::SeqCst);
                let policy = conflict_from_index(conflict.load(Ordering::SeqCst));
                net.update_config(recv_placeholder.clone(), policy);
                let w = weak.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = w.upgrade() {
                        ui.set_dest_dir(label.into());
                        ui.set_toast_text("Save folder updated".into());
                    }
                });
            }
        });
    }

    // Receive scanned QR payloads from Android's ML Kit camera scanner and pair instantly.
    {
        let (qr_tx, mut qr_rx) = mpsc::unbounded_channel::<String>();
        jni_bridge::set_qr_scanned_sender(qr_tx);
        let weak = ui.as_weak();
        rt.spawn(async move {
            while let Some(raw) = qr_rx.recv().await {
                let w = weak.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = w.upgrade() {
                        ui.set_pair_invite_input(raw.into());
                        ui.invoke_pair_with_code_clicked();
                        ui.set_pair_invite_input("".into());
                    }
                });
            }
        });
    }

    // Start live QUIC + TLS 1.3 receiver & mDNS advertiser on background Tokio runtime.
    {
        let weak = ui.as_weak();
        let id = identity.clone();
        let dev_name_state = Arc::clone(&device_name_state);
        let store_rx = Arc::clone(&store);
        let dest_rx = recv_dir.clone();
        let port_state = Arc::clone(&listen_port_state);
        let approval_slot = Arc::clone(&pending_approval);
        let pairing_slot = Arc::clone(&active_pairing);
        let vis_rx = Arc::clone(&visibility_atomic);
        let conflict_rx = Arc::clone(&conflict_atomic);
        let ctrls_rx = Arc::clone(&controls_map);
        let mdns_slot = Arc::clone(&mdns_handle);
        let svc_counter = Arc::clone(&active_transfers);

        rt.spawn(async move {
            let ep = match bind_server_preferred(&id) {
                Ok(e) => e,
                Err(err) => {
                    jni_bridge::log(&format!("listener bind failed: {err}"));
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
            jni_bridge::log(&format!("LAN listener bound on UDP port {local_port}"));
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
                .unwrap_or_else(|_| "Android Phone".to_owned());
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
                let dest_conn = dest_rx.clone();
                let weak_conn = weak.clone();
                let approval_conn = Arc::clone(&approval_slot);
                let pairing_conn = Arc::clone(&pairing_slot);
                let id_conn = id.clone();
                let name_conn = dev_name_state
                    .lock()
                    .map(|g| g.clone())
                    .unwrap_or_else(|_| "Android Phone".to_owned());
                let vis_conn = Arc::clone(&vis_rx);
                let conflict_conn = Arc::clone(&conflict_rx);
                let ctrls_conn = Arc::clone(&ctrls_rx);
                let svc_conn = Arc::clone(&svc_counter);

                tokio::spawn(async move {
                    let Ok(conn) = incoming.await else { return };
                    let peer_addr = conn.remote_address().to_string();
                    jni_bridge::log(&format!("incoming QUIC connection from {peer_addr}"));

                    if vis_conn.load(Ordering::SeqCst) == 2 {
                        jni_bridge::log("connection rejected: visibility is Hidden");
                        conn.close(2u32.into(), b"hidden");
                        return;
                    }

                    let (mut send, mut recv) = match conn.accept_bi().await {
                        Ok(s) => s,
                        Err(err) => {
                            jni_bridge::log(&format!("accept_bi failed from {peer_addr}: {err}"));
                            let weak_err = weak_conn.clone();
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(ui) = weak_err.upgrade() {
                                    ui.set_incoming_status(
                                        "Incoming connection closed before offer.".into(),
                                    );
                                }
                            });
                            return;
                        }
                    };

                    let cfg = EngineConfig {
                        conflict_policy: conflict_from_index(conflict_conn.load(Ordering::SeqCst)),
                        ..EngineConfig::default()
                    };
                    let first_msg = match read_frame_with_limit(&mut recv, cfg.max_frame_payload_len).await {
                        Ok(m) => m,
                        Err(err) => {
                            jni_bridge::log(&format!("reading first frame failed: {err}"));
                            let weak_err = weak_conn.clone();
                            let msg = format!("Incoming offer error: {err}");
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(ui) = weak_err.upgrade() {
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
                                        os_type: "android".to_owned(),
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
                                    jni_bridge::show_notification("Device paired", &msg);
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
                            jni_bridge::log(&format!(
                                "BatchOffer received: tx={transfer_id} from {sender_name} ({peer_addr}) files={total_files} entries={total_entries} dirs={total_dirs} bytes={total_bytes} chunk={chunk_size}"
                            ));
                            let (atx, arx) = tokio::sync::oneshot::channel::<bool>();
                            if let Ok(mut slot) = approval_conn.lock() {
                                *slot = Some(atx);
                            }
                            let low_space_warn = jni_bridge::get_available_disk_bytes(&dest_conn.to_string_lossy())
                                .filter(|free| *free < total_bytes)
                                .map(|free| {
                                    format!(
                                        "\nWarning: Low storage ({} free, need {}).",
                                        format_bytes(free),
                                        format_bytes(total_bytes)
                                    )
                                })
                                .unwrap_or_default();
                            let summary_prompt = format!(
                                "{sender_name} ({peer_addr}) wants to send {total_files} file(s) ({}). Accept and save?{low_space_warn}",
                                format_bytes(total_bytes)
                            );
                            jni_bridge::show_notification(
                                "Incoming transfer",
                                &format!(
                                    "{sender_name} wants to send {total_files} file(s) ({})",
                                    format_bytes(total_bytes)
                                ),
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

                            let _svc_guard = ServiceGuard::acquire(svc_conn);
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

                            let has_custom_dest = jni_bridge::get_saved_dest_label().is_some();
                            let stage_dir = if has_custom_dest {
                                let d = dest_conn.join(format!("stage_{transfer_id}"));
                                let _ = std::fs::create_dir_all(&d);
                                d
                            } else {
                                dest_conn.clone()
                            };
                            match recv_batch_after_offer_controlled(
                                &mut send,
                                &mut recv,
                                transfer_id,
                                total_entries,
                                total_files,
                                total_dirs,
                                total_bytes,
                                chunk_size,
                                &stage_dir,
                                &store_conn,
                                &cfg,
                                &sender_name,
                                &rx_control,
                                Some(ptx),
                            )
                            .await
                            {
                                Ok(summary) => {
                                    if has_custom_dest {
                                        let _ = jni_bridge::export_received_dir(&stage_dir);
                                    }
                                    let msg = format!(
                                        "Received {} file(s) ({})",
                                        summary.files_completed,
                                        format_bytes(summary.bytes_total)
                                    );
                                    jni_bridge::show_notification("Transfer complete", &msg);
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

    // mDNS scan callback (filters out our own short_id)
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
                            ui.set_discovery_state(
                                if items.is_empty() { "empty" } else { "ready" }.into(),
                            );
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
                if let Some(addr) = peer
                    .addrs
                    .iter()
                    .find(|a| a.is_ipv4())
                    .or_else(|| peer.addrs.first())
                {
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

    // SAF Pick Files / Folder / Clear
    {
        ui.on_pick_files_clicked(|| {
            jni_bridge::pick_files();
        });
    }
    {
        ui.on_pick_folder_clicked(|| {
            jni_bridge::pick_folder();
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

    // Send real encrypted QUIC batch
    {
        let weak = ui.as_weak();
        let sel = Arc::clone(&selected_paths);
        let ctrls = Arc::clone(&controls_map);
        let rt_send = Arc::clone(&rt);
        let svc_counter = Arc::clone(&active_transfers);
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
            ui.set_active_screen(4);
            toast(format!("Sending {title}…"));

            let weak_tx = weak.clone();
            let svc_send = Arc::clone(&svc_counter);
            rt_send.spawn(async move {
                let _svc_guard = ServiceGuard::acquire(svc_send);
                let Ok(ep) = bind_client(expected_fp) else {
                    return;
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
                match send_batch_quic(&conn, &tx_id, &sources, "android", &cfg, &control, Some(ptx)).await {
                    Ok(_) => {
                        for src in &sources {
                            if src.to_string_lossy().contains("/outbox/") {
                                if src.is_dir() {
                                    let _ = std::fs::remove_dir_all(src);
                                } else {
                                    let _ = std::fs::remove_file(src);
                                }
                            }
                        }
                        jni_bridge::show_notification("Transfer sent", &format!("Sent {title}"));
                    }
                    Err(err) => {
                        if control.is_cancelled() {
                            for src in &sources {
                                if src.to_string_lossy().contains("/outbox/") {
                                    if src.is_dir() {
                                        let _ = std::fs::remove_dir_all(src);
                                    } else {
                                        let _ = std::fs::remove_file(src);
                                    }
                                }
                            }
                        }
                        let msg = format!("Send failed: {err}");
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = weak_tx.upgrade() {
                                ui.set_toast_text(msg.into());
                            }
                        });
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
        let custom = Arc::clone(&custom_dest);
        let stage_root = internet_stage_root.clone();
        let recv = recv_dir.clone();
        let conflict = Arc::clone(&conflict_atomic);
        let toast = show_toast.clone();
        ui.on_accept_incoming_clicked(move || {
            let offering = net_offer.lock().ok().and_then(|g| g.clone());
            if let Some(id) = offering {
                let policy = conflict_from_index(conflict.load(Ordering::SeqCst));
                let dest = if custom.load(Ordering::SeqCst) != 0 {
                    stage_root.join(format!("stage_{id}"))
                } else {
                    recv.clone()
                };
                net.update_config(dest, policy);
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

    // QR pairing offer (10-min TTL, simple 4-digit code + compact lanxfer://pair URI bitmap)
    {
        let weak = ui.as_weak();
        let id = identity.clone();
        let name_state = Arc::clone(&device_name_state);
        let port_state = Arc::clone(&listen_port_state);
        let pairing_slot = Arc::clone(&active_pairing);
        let toast = show_toast.clone();
        ui.on_generate_qr_clicked(move || {
            let port = port_state.lock().map(|p| *p).unwrap_or(0);
            let ip = detect_local_lan_ip().unwrap_or(std::net::IpAddr::from([127, 0, 0, 1]));
            let addrs = if port > 0 {
                vec![SocketAddr::new(ip, port)]
            } else {
                vec![]
            };
            let name = name_state
                .lock()
                .map(|g| g.clone())
                .unwrap_or_else(|_| "Android Phone".to_owned());
            if let Ok((offer, tok, pin)) = QrPairingOffer::create_with_pin(&name, &id.fingerprint, addrs, DEFAULT_PAIR_TTL_SECS)
                && let Some(ui) = weak.upgrade()
            {
                let payload = offer.encode_compact_qr(&pin);
                if let Ok(mut g) = pairing_slot.lock() {
                    *g = Some((tok, offer.expires_at_unix));
                }
                if let Ok(img) = render_qr_image(&payload) {
                    ui.set_qr_image(img);
                    ui.set_has_qr_image(true);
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
                jni_bridge::copy_to_clipboard(&pin);
                toast(format!("Copied code {pin}"));
            }
        });
    }
    {
        ui.on_scan_qr_clicked(|| {
            jni_bridge::scan_qr_code();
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
                .unwrap_or_else(|_| "Android Phone".to_owned());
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
        ui.on_open_receive_folder_clicked(|| {
            jni_bridge::open_receive_folder();
        });
    }
    {
        ui.on_pick_dest_clicked(|| {
            jni_bridge::pick_dest_folder();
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
                        ui.set_trusted_text(
                            if items.is_empty() {
                                "No trusted devices paired yet."
                            } else {
                                ""
                            }
                            .into(),
                        );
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

    // Visibility cycle (stops/starts mDNS + blocks incoming when Hidden)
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
                vis.store(next, Ordering::SeqCst);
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
                            .unwrap_or_else(|_| "Android Phone".to_owned());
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
            if vis.load(Ordering::SeqCst) != 2 {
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
        let net = internet.clone();
        let custom = Arc::clone(&custom_dest);
        let stage_root = internet_stage_root.clone();
        let recv = recv_dir.clone();
        ui.on_conflict_changed(move |idx| {
            conflict.store(idx, Ordering::SeqCst);
            // Non-custom destinations use the internal receive dir directly.
            // Custom SAF destinations get a fresh per-file stage at accept.
            let dest = if custom.load(Ordering::SeqCst) != 0 {
                stage_root.clone()
            } else {
                recv.clone()
            };
            net.update_config(dest, conflict_from_index(idx));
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
        let sel = Arc::clone(&selected_paths);
        let dd_clip = data_dir.clone();
        let toast = show_toast.clone();
        ui.on_add_clipboard_clicked(move || {
            let text = jni_bridge::get_clipboard_text();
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
                list.push(path);
                if let Some(ui) = weak.upgrade() {
                    rebuild_selected_files_ui(&ui, &list);
                }
            }
            toast("Added clipboard text".into());
        });
    }
    {
        let toast = show_toast.clone();
        ui.on_request_battery_opt_clicked(move || {
            jni_bridge::request_battery_opt();
            toast("Opening battery optimization setting…".into());
        });
    }
    {
        let toast = show_toast.clone();
        ui.on_retry_transfer(move |_id| {
            toast("Re-select files to retry on Android".into());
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

    let _ = ui.run();
}
