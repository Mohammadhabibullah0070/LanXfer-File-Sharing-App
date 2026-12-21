# Project Progress (PROGRESS.md)

**Current Phase:** Phase 2 — Feasibility Spike *(COMPLETE — awaiting approval for Phase 3)*  
**Last Updated:** 2026-12-21  
**Application Source Code Written:** Phase 2 spike (`crates/transfer-core`, `crates/platform`, `crates/transfer-cli`, `apps/app`)

---

## Environment Audit (Verified 2026-12-21)

### Host Hardware & OS
- **OS:** Microsoft Windows 10 Pro (Build 19045 / 22H2)
- **CPU:** AMD Ryzen 5 7500F (6 cores / 12 logical processors)
- **RAM:** ~32 GB
- **Storage:** `C:` 188.6 GB free, `D:` 100.9 GB free, `E:` 78.0 GB free
- **Workspace:** `e:\LAN RUST FILE TRANSFER APP` (Git initialized)

### Tooling Status

| Tool / SDK | Status | Details |
|---|---|---|
| `git` | **Installed** | `git version 2.49.0.windows.1` |
| `rustc` / `cargo` / `rustup` | **Installed** | `rustc 1.100.1 (20ddd0171 2026-11-25)` / `cargo 1.100.1 (3acc79c0c 2026-11-05)` |
| MSVC Build Tools / Windows SDK | **Installed** | `link.exe` verified working by Cargo |
| `python` / `node` / `dotnet` | **Installed** | Available on host |
| Android SDK / NDK / Java / `cargo-ndk` | **Installed (Phase 2)** | Temurin JDK `17.0.21.1`, `cmdline-tools`, `platform-tools`, `platforms;android-36`, `build-tools;36.0.0`, `ndk;29.0.14206865`, `cargo-ndk v4.1.2`, targets `aarch64-linux-android`, `armv7-linux-androideabi`, `x86_64-linux-android` |
| `iperf3` | **Missing** | Needed for Phase 3/8 LAN throughput baseline |
| `cargo-audit` / `cargo-deny` | **Missing** | Needed for CI & local security checks |
| macOS / Xcode | **Unavailable** | Host is Windows; macOS/iOS builds require macOS hardware or CI runner |

---

## Phase Tracker

- [x] **Phase 1 — Research and Architecture** *(Complete)*
- [x] **Phase 2 — Feasibility Spike** *(Complete for Windows + Android; awaiting approval for Phase 3)*
  - [x] Initialize Git repository & `.gitignore`
  - [x] Install Rustup stable minimal (`rustc 1.100.1`) + verify MSVC linker
  - [x] Scaffold Cargo workspace (`Cargo.toml` + `Cargo.lock`, 633 packages locked, MSRV `1.95`)
  - [x] Implement minimal spike in `transfer-core`, `platform`, `transfer-cli`, and `apps/app` (Slint 1.19.1)
  - [x] `cargo check --workspace` — **PASS**
  - [x] `cargo test --workspace` — **8/8 passed** (4 unit tests + 3 resume/corruption/mtime tests + live mDNS advertise/browse roundtrip)
  - [x] `cargo run -p transfer-cli -- selftest --size-mb 24` — **PASS** (QUIC TLS 1.3 pinned transfer, SQLite WAL checkpoint, full-file BLAKE3 verified)
  - [x] `cargo build -p lan-transfer-app` + launch smoke test — **PASS** (`AliveAfter3s=True`, window title `LAN File Transfer (Phase 2 Spike)`)
  - [x] Install Android JDK 17 + SDK API 36 + NDK `29.0.14206865` + `cargo-ndk v4.1.2` & set User env vars
  - [x] `cargo ndk -t arm64-v8a --platform 26 check -p transfer-core` — **PASS** (13.12s, zero errors)
- [x] **Phase 3 — Core Engine and CLI** *(Complete for Windows + Android; awaiting approval for Phase 4)*
  - [x] Add `config.rs`, `progress.rs` (4–10 Hz throttled snapshots + `TransferControl`), `conflict.rs` (`keep_both_path` + `.part`), and `manifest.rs` (iterative scanner, skips symlinks by default, empty dirs, case-insensitive collision check, depth/entry limits)
  - [x] Upgrade `protocol.rs` with paginated batch/manifest protocol frames (`BatchOffer`, `ManifestPage`, `ManifestComplete`, `BatchAccept`, `FileStart`, `FileResume`, `FileFinalize`, `FileFinalizeAck`, `BatchComplete`, `Cancel`)
  - [x] Upgrade `store.rs` to full SQLite schema v2 (`schema_meta`, `trusted_devices`, `transfers`, `transfer_entries`, `verified_chunks`, `pairing_attempts`, `settings`) with transactional manifest inserts & history listing
  - [x] Implement `send_batch_quic` / `recv_batch_quic` in `transfer.rs` with paginated manifests, empty dirs, conflict policies (`Ask`/`KeepBoth`/`Skip`/`Replace`), pause/cancel, per-entry chunk resume, source-mtime invalidation, per-chunk + full-file BLAKE3, atomic rename
  - [x] Upgrade `transfer-cli` (`send`, `recv`, `history`, `selftest`, `bench`)
  - [x] `cargo test --workspace` — **13/13 passed** (5 unit + 4 Phase 2 + 4 Phase 3 incl. 1,000 small files across paginated manifest)
  - [x] `cargo run --release -p transfer-cli -- selftest --size-mb 32` — **PASS**
  - [x] `cargo run --release -p transfer-cli -- bench --size-mb 64` — measured **162–188 MiB/s** loopback QUIC+TLS 1.3 disk-to-disk
  - [x] Phase 3 hardening (`phase3_hardening.rs`, `--release --include-ignored`): **5/5 passed** (cancel/pause, case-insensitive collision, concurrent batch transfers, **10,000 small files in 60.91s**; symlink creation skipped on Windows without Dev Mode/Admin `os error 1314`)
  - [x] Real two-process CLI test (`transfer-cli recv` + `send` + `history`) — **PASS** (`134.1 MiB/s`, SQLite history verified)
  - [x] **4.1 GiB (`4,401,922,048` B) streaming & RSS test (`--release`)** — **PASS** (`15.97s`, **262.8 MiB/s**, PeakRSS **Send=25.1 MB / Recv=19.7 MB**)
  - [x] `cargo ndk -t arm64-v8a --platform 26 check -p transfer-core` — **PASS** (1.14s)
- [x] **Phase 4 — Networking, Discovery, and Security** *(Complete for Windows + Android; awaiting approval for Phase 5)*
  - [x] Committed Phase 1–3 baseline (`5100b4a`)
  - [x] Added `trust.rs` (persistent trusted-device CRUD, `KeyChanged` warning detection, revocation, sliding-window pairing rate limiter: 5 failures / 300s)
  - [x] Added `pairing.rs` (128-bit CSPRNG `PairingToken` via `getrandom`, `Zeroize`, `subtle` constant-time eq, redacted `Debug`, `QrPairingOffer` encode/parse/expiry verification)
  - [x] Added `tcp_transport.rs` (`TcpTlsServer` + `connect_tcp_tls` via `tokio-rustls`, sharing `PinnedFingerprintVerifier` & `ControlMessage` framing with QUIC)
  - [x] Hardened `discovery.rs` (`browse_with_diagnostics` returning dual-stack IPv4/IPv6 addresses, sanitized names, dedup, actionable firewall/VLAN/permission hint)
  - [x] Added `pake.rs` (optional PIN pairing via `spake2 0.4.0` with explicit audit caveat, `Zeroize`, constant-time key confirmation)
  - [x] Added live wire QR pairing handshake (`send_pair_request_stream` / `handle_pair_request_stream`) enforcing rate limiting, expiry, cert-fingerprint match, and SQLite persistence
  - [x] Generalized batch transfer engine (`send_batch_stream` / `recv_batch_stream`) powering both QUIC and full Framed TCP+TLS batch transfers (`send_batch_tcp` / `recv_batch_tcp`)
  - [x] `cargo test --workspace` — **26 passed, 0 failed, 1 ignored** (all 9 `phase4_security` tests passed incl. TCP+TLS batch, live QR pairing, SPAKE2 PAKE)
  - [x] `cargo ndk -t arm64-v8a --platform 26 check -p transfer-core` — **PASS** (2.37s)
- [x] **Phase 5 — Windows Desktop Application** *(Complete; awaiting approval for Phase 6)*
  - [x] Expanded `platform/src/lib.rs` (`app_data_dir`, `default_receive_dir`, `default_device_name`, persistent `load_or_create_identity`)
  - [x] Built polished 6-screen Slint `1.19.1` UI (`Nearby Devices`, `Send Files`, `Incoming`, `Activity`, `History`, `Settings`, light/dark themes, `AboutSlint` attribution)
  - [x] Wired live background Tokio runtime, QUIC + TLS 1.3 listener, mDNS advertising/scanning, QR offer generator, throttled progress bar, pause/resume/cancel controls, conflict policy selector, SQLite history & trusted devices
  - [x] `cargo build --release -p lan-transfer-app` — **PASS** (`22.9 MB` standalone exe)
  - [x] Release launch smoke test — **PASS** (`AliveAfter3s=True`, `WindowTitle=LAN File Transfer`)
  - [x] Windows Credential Manager (`keyring 4.2.0` DPAPI) private-key storage verified (`identity_cert.json` on disk only, zero plaintext key)
  - [x] Explicit Accept/Decline incoming transfer consent gate wired (`oneshot::Sender<bool>`)
  - [x] Live GUI ↔ CLI mDNS discovery verified (`transfer-cli discover` found running `C4LYPSO [windows]` over IPv4 & IPv6)
  - [x] Packaged portable release archive via `scripts/package-windows.ps1` → `dist/lanxfer-windows-x64.zip` (**14.9 MB**)
  - [x] Merged polished **Direction B — Warm Everyday** UI (`tokens.slint`, `icons.slint`, `components.slint`, adaptive sidebar/bottom-nav, floating toast, cancel guard, clickable visibility pill, zero mocks/scenarios) into `apps/app/` (`lan-transfer-app.exe`)
- [x] **Phase 6 — Android Application** *(APK built & verified; awaiting real-device test)*
  - [x] Created `apps/android/` (`cdylib` reusing `apps/app/ui/main.slint` Direction B UI + `transfer-core` + `platform` + `qrcode`, excluded from desktop workspace checks)
  - [x] Gated desktop-only `rfd` dependency under desktop `cfg(target_os)` in `crates/platform/Cargo.toml`
  - [x] Created Gradle project shell `apps/android/android/` with `AndroidManifest.xml` (`INTERNET`, `ACCESS_NETWORK_STATE`, `ACCESS_WIFI_STATE`, `CHANGE_WIFI_MULTICAST_STATE`, `NEARBY_WIFI_DEVICES`, `ACCESS_LOCAL_NETWORK`, `POST_NOTIFICATIONS`, `FOREGROUND_SERVICE`, `FOREGROUND_SERVICE_DATA_SYNC`), Kotlin `MainActivity` (`MulticastLock` + runtime permissions), and `TransferService`
  - [x] Installed portable Gradle `8.10.2` and verified `scripts/build-android.ps1`
  - [x] Built `liblanxfer_android.so` (`arm64-v8a`, **32.8 MB**) via `cargo-ndk` (0 errors)
  - [x] Built real installable **`app-debug.apk` (33.6 MB)** via `gradle assembleDebug` (0 errors)
  - [ ] Real Android device testing (no device attached via `adb` yet)
- [ ] **Phase 7 — Hardening and Release** *(Next — awaiting approval)*

---

## Phase 2 Findings & Technical Notes

1. **MSRV bump:** `slint v1.19.1` requires Rust **1.95+** (`rfd v0.18.0` requires 1.92+). Workspace `rust-version` updated to `1.95`.
2. **Slint lint compatibility:** Slint's generated `ItemTreeVTable_static!` macro emits `#[allow(unsafe_code)]`, which conflicts with workspace-level `unsafe_code = "forbid"`. Kept `unsafe_code = "forbid"` in `transfer-core` and set `unsafe_code = "deny"` in `apps/app/Cargo.toml`.
3. **`rusqlite::Connection` thread safety:** Wrapped `Connection` in `std::sync::Mutex<Connection>` inside `TransferStore` so futures holding `&TransferStore` across `.await` remain `Send`.
4. **Quinn connection lifetime:** Dropping the server-side `quinn::Connection` right after `write_frame(FinalizeAck)` sends `CONNECTION_CLOSE(0)` before the client reads `FinalizeAck`; keeping the connection alive until the client closes cleanly resolved the race.
5. **`rustls 0.23.49` deprecation warnings:** `rustls::crypto::ring::default_provider()` is now deprecated ("no support for post-quantum algorithms") and `ServerConfig::builder()` / `ClientConfig::builder()` warn in favor of `builder_with_provider()`. Evaluate switching to `aws-lc-rs` in Phase 4/8.
6. **API updates verified against live crates:** `rcgen 0.14` uses `certified.signing_key.serialize_der()`; `mdns-sd 0.23` `get_addresses_v4()` yields owned `Ipv4Addr`; Quinn `write_all`/`read_exact` return Quinn error types mapped cleanly to `CoreError::Transport`.
