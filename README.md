# LanXfer

A fast, private LAN file transfer app built in Rust and Slint. Send files and folders straight between devices on the same Wi-Fi or Ethernet network—no cloud, no accounts, no relay servers.

## What it does

- **Direct encrypted transfers.** Everything runs over QUIC + TLS 1.3 (`quinn` / `rustls`) with a framed TCP+TLS fallback in the shared engine. Every chunk and every completed file is checked with BLAKE3.
- **No internet required.** Devices find each other locally over mDNS (`mdns-sd`), or you can type an `IP:port` directly.
- **Handles real folders and large files.** Streams in bounded chunks to `.part` files, saves verified chunk checkpoints in SQLite, preserves nested and empty directories, and renames atomically once complete.
- **Both sides stay in sync.** Pause, resume, or cancel from either the sender or the receiver and both screens update together.
- **Explicit approval & pairing.** Incoming transfers ask before saving. You can also pair devices with a 10-minute QR code or 4-digit code (scan, copy, or type it manually), pin their TLS 1.3 fingerprint, and revoke trusted devices anytime.
- **Cross-network internet transfers.** When devices are not on the same LAN, Windows and Android can pair with a 4-digit internet code and transfer over encrypted WebRTC data channels—native↔native, native↔browser, and browser↔browser. Direct peer-to-peer is tried first; blocked networks fall back to the free Cloudflare Realtime TURN relay (short-lived credentials issued by `turn-worker/`).
- **Conflict policies.** Choose *Ask*, *Keep Both*, *Skip Existing*, or *Replace Existing* right from Settings—updates the receiver live.
- **Android storage done properly.** Uses Android's Storage Access Framework for picking files/folders and choosing a persistent custom save folder so received files show up in Files and Gallery.

## Platform status

| Platform | Status | Notes |
| --- | --- | --- |
| **Windows (x64)** | Working & tested | Release `.exe`, drag-and-drop, Credential Manager (DPAPI), toast notifications, zip packaging |
| **Android (arm64-v8a)** | Working & tested | Tested on physical Xiaomi hardware; real two-way Wi-Fi transfers with Windows |
| **macOS (arm64)** | CI build configured | Built on GitHub Actions `macos-latest` (unsigned `.dmg`) |
| **iOS** | Compile check in CI | `transfer-core` and `platform` checked for device & simulator targets |
| **Linux** | Not yet tested | Core crate targets Linux; desktop packaging not verified yet |

## Layout

```text
Cargo.toml                 Workspace root (MSRV 1.95)
crates/
  transfer-core/           Protocol, QUIC/TCP+TLS transports, mDNS, pairing, SQLite store, streaming engine
  platform/                Data dirs, device identity, Credential Manager, desktop dialogs & notifications
  transfer-cli/            Headless CLI for testing, discovery checks, and benchmarks
apps/
  app/                     Desktop GUI (Slint) — also hosts the shared UI under apps/app/ui/
  android/                 Android cdylib + Gradle wrapper (reuses the same Slint UI)
scripts/                   Windows packaging, WiX spec, and Android build script
.github/workflows/ci.yml   CI builds for Windows, macOS/iOS, and Android
```

## Build & run

Requires Rust `1.95+` (needed by `slint 1.19`).

### Windows

```powershell
cargo build --release -p lan-transfer-app -p transfer-cli
.\target\release\lan-transfer-app.exe
```

To create a portable zip in `dist/`:

```powershell
powershell -ExecutionPolicy Bypass -File scripts/package-windows.ps1
```

### Android

Requires JDK 17, Android SDK (API 36), **NDK r30 (`30.0.16248370`)**, Gradle 8.10.2, and `cargo-ndk`:

```powershell
rustup target add aarch64-linux-android
cargo install cargo-ndk --locked
powershell -ExecutionPolicy Bypass -File scripts/build-android.ps1
```

The APK ends up at `apps/android/android/app/build/outputs/apk/debug/app-debug.apk`.

### CLI quick checks

```powershell
cargo run -p transfer-cli -- identity
cargo run -p transfer-cli -- discover
cargo run --release -p transfer-cli -- selftest --size-mb 32
cargo run --release -p transfer-cli -- bench --size-mb 64
```

### Tests

```powershell
cargo test --workspace
```

All 30 workspace tests pass (unit tests, resume/corruption checks, paginated manifests, path-safety/conflict checks, security/pairing tests, and 4-way sender/receiver pause-resume QUIC tests). The 10,000 small-file stress test is marked `#[ignore]` so normal runs stay fast—run it with `cargo test --release -- --ignored`.

## Pairing two devices

1. Open **Pair** on device A and tap **Generate**. A QR code and a 4-digit code are created and stay valid for **10 minutes**.
2. On device B, scan the QR code with the in-app scanner (or phone camera), or type the 4-digit code manually. You can also copy the code on device A and paste it on device B.
3. Both devices verify the TLS 1.3 fingerprint and save each other under **Settings → Trusted devices**.

## Cross-network transfers (`/send`, Windows, Android)

The static web app in `website/` (deployed at `/send`) and the native Windows/Android apps share the same internet transfer flow, so any two of them can exchange files across networks with a 4-digit code:

- **Pair over the internet.** In the native apps, open **Send** → *Internet pair* (or **Pair** → *Across the internet*) and either host a 4-digit internet code or enter the other device's code. The website shows its own 4-digit code and a join field on `/send`. Both sides exchange WebRTC offers/answers through the PeerJS signaling service; both tabs/apps must stay open during a transfer.
- **Bidirectional & queued.** Either side can send files while connected. Native sends flatten folders into per-file relative paths (`folder/file`); browser receives preserve those paths in the selected folder. Each file is offered, accepted, verified, and queued sequentially in both directions. Empty directories cannot be represented over the internet protocol and are skipped.
- **Same controls.** Incoming offers use the existing Accept/Decline gate, and pause/resume/cancel, conflict policies (*Ask*, *Keep Both*, *Skip*, *Replace*), BLAKE3 verification, notification, and history behave the same as LAN transfers. The status line shows whether the connection is **Direct** or **Relay (TURN)**.
- **Encrypted relay fallback.** WebRTC data channels are DTLS-encrypted end to end; payloads are hashed with streaming BLAKE3 and verified on completion. STUN discovers a direct path on the local network. If a direct connection is blocked (different networks, cellular/CGNAT, guest Wi-Fi, or iOS restrictions), both native and browser clients fall back to TURN relays using short-lived Cloudflare Realtime TURN credentials issued by the Worker in `turn-worker/` (free tier: 1,000 GB/month, then $0.05/GB); public TURN relays remain as a fallback if the Worker is unreachable. Direct connections never use a relay.
- **Save location:** On the website, Settings → Save folder lets Chromium browsers choose a destination folder (remembered across reloads). Without a custom folder, Chromium asks where to save each file on Accept. Browsers without the File System Access API (iOS Safari, Firefox) save to Downloads and offer a **Save to…** share-sheet button on completed files. On Android, a custom SAF save folder is supported for internet receives via internal staging and export, matching LAN behavior.

### Cloudflare TURN relay (`turn-worker/`)

The Worker in `turn-worker/` issues short-lived Cloudflare Realtime TURN credentials to the web client without exposing the TURN key to the browser. It is deployed at `https://lanxfer-turn.adobe-webdev2000.workers.dev/turn-credentials` and only allows the production site and localhost origins.

- One-time setup: create a TURN app in **Cloudflare Dashboard → Realtime → TURN Server**, then run from `turn-worker/`:
  - `npx wrangler deploy`
  - `npx wrangler secret put TURN_KEY_ID`
  - `npx wrangler secret put TURN_KEY_API_TOKEN`
- If you deploy under a different workers.dev subdomain, update `TURN_CREDENTIALS_URL` in `website/send.js`.

## Known limitations

- Android identity key currently lives in app-private storage (`allowBackup="false"`) rather than hardware-backed Keystore.
- Windows `.msi` requires WiX Toolset v4+ (`scripts/lanxfer.wxs` is included); Android builds are currently debug-signed APKs.
- macOS/iOS builds from CI are unsigned; real iPhone Bonjour and background behavior still need testing on physical Apple hardware.
- `rustls 0.23` currently uses `ring`, which emits upstream deprecation warnings about post-quantum support.
- Internet transfers are per-file (folders become multiple sequential offers), so empty directories are not recreated on the receiving side; LAN transfers still preserve them.

## License

Dual-licensed under [MIT](https://opensource.org/licenses/MIT) or [Apache-2.0](https://www.apache.org/licenses/LICENSE-2.0).
