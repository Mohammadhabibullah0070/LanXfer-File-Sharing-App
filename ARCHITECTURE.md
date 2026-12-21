# Architecture & Technical Proposal — Cross-Platform LAN File Transfer

> **Status:** Phase 1 Proposal (awaiting user approval). No application source code has been written yet.  
> **Target Date Verified:** 2026-12-21

---

## 1. Goals & Non-Goals

### Goals
- Direct, peer-to-peer LAN file transfer across **Windows, macOS, Linux, Android, and iOS** from a single Rust Cargo workspace.
- Works over Wi-Fi, Ethernet, mixed Wi-Fi/Ethernet, and IP-capable USB tethering with **no internet, cloud, accounts, or relay servers**.
- Supports any file type, single/multiple files, deeply nested folders, empty directories, and files **≥ 1 TiB** (64-bit sizes/offsets, bounded streaming I/O, never loading whole files or huge manifests into memory).
- Encrypted, mutually authenticated transfers (TLS 1.3 via Rustls) over an untrusted LAN.
- Native compiled UI (**Slint**), no Electron/WebView.
- Resumable transfers with SQLite checkpoints, per-chunk and full-file **BLAKE3** verification, atomic finalization (`filename.ext.part` → final name), and safe conflict handling.
- Performance objective: **≥ 80% of measured `iperf3` throughput** on controlled gigabit wired tests when hardware/storage are not bottlenecks (measured, never assumed).

### Non-Goals (Initial Release)
- Internet relay / NAT traversal / cloud sync.
- User accounts or telemetry.
- Compression (explicitly excluded for v1).
- Following symbolic links by default.
- Guaranteed unlimited background QUIC execution on iOS (forbidden by OS policy; we persist and resume safely).

---

## 2. Cargo Workspace Layout

```text
lan-transfer/
├── Cargo.toml                  # Workspace manifest, shared deps, lints, profiles
├── Cargo.lock                  # Committed for reproducible builds
├── crates/
│   ├── transfer-core/          # UI-independent engine: protocol, transport trait,
│   │                           # QUIC & framed-TCP+TLS impls, discovery trait,
│   │                           # pairing/auth, streaming pipeline, manifests,
│   │                           # state machine, SQLite store, BLAKE3 verifier
│   ├── platform/               # OS abstractions: FsSource/FsSink, secure key store,
│   │                           # native dialogs, permissions, notifications,
│   │                           # lifecycle hooks, disk-space & FAT32 checks
│   └── transfer-cli/           # Headless CLI for discovery diagnostics, transfers,
│                               # regression testing, and reproducible benchmarks
├── apps/
│   └── app/                    # Slint UI binary (desktop) + cdylib (Android) +
│                               # staticlib/xcframework (iOS), minimal Kotlin/Swift shims
│                               # under apps/app/android/ and apps/app/ios/
├── tests/                      # Cross-crate integration, fault-injection, security tests
├── fuzz/                       # cargo-fuzz targets (frame parser, manifest, path sanitizer)
├── docs/                       # Additional specs (created as needed in later phases)
├── scripts/                    # Packaging, benchmarking, and dev helper scripts
├── .github/workflows/          # CI/CD pipelines (fmt, clippy, test, audit, deny, builds)
├── ARCHITECTURE.md
├── SECURITY.md
├── DECISIONS.md
├── PROGRESS.md
└── README.md
```

### Dependency Direction
```text
apps/app ──────┬──► platform ──► transfer-core
transfer-cli ──┘
```
`transfer-core` has **zero** UI dependencies and minimal platform assumptions (abstracted via traits).

### Workspace-Wide Lint Policy
- `#![deny(clippy::unwrap_used, clippy::expect_used)]` in production library and app crates (tests exempt).
- `#![forbid(unsafe_code)]` in `transfer-core` (any unavoidable FFI lives behind small audited wrappers in `platform`).
- Explicit error enums (`thiserror`) in libraries; `anyhow` in `transfer-cli` / `apps/app` entrypoints.
- No suppressed warnings hiding defects.

---

## 3. Dependency Selection & Compatibility Matrix

Versions verified against crates.io / official docs on **2026-12-21**. Actual compilation remains **unverified** until Rust & platform SDKs are installed (Phase 2).

| Role | Crate | Version | MSRV | Win | macOS | Linux | Android | iOS | License | Notes |
|---|---|---|---|---|---|---|---|---|---|---|
| GUI | `slint` | `1.19.x` | Stable | Yes | Yes | Yes | Yes (`backend-android-activity-06`) | Yes (`winit`/UIKit scene delegate) | GPLv3 / **Royalty-Free*** / Commercial | *Royalty-Free covers commercial desktop/mobile/web with required Slint attribution (e.g. `AboutSlint`). Ambassador license is deprecated/replaced by Royalty-Free. |
| Async runtime | `tokio` | `1.55.x` | Stable | Yes | Yes | Yes | Yes | Yes | MIT | Use targeted features (`rt-multi-thread`, `net`, `fs`, `io-util`, `sync`, `time`, `macros`) instead of `full`. |
| Primary transport | `quinn` | `0.11.12` | 1.85+ | Yes | Yes | Yes | Yes | Yes | MIT / Apache-2.0 | Use `rustls-ring` initially for smoother Android/iOS cross-compilation (no CMake/Go needed). |
| TLS | `rustls` | `0.23.x` | 1.71+ | Yes | Yes | Yes | Yes | Yes | MIT / Apache-2.0 / ISC | Explicit `CryptoProvider` (`ring`). TLS 1.3 only, mutual auth via custom pinned verifier. |
| Self-signed cert / keygen | `rcgen` | `0.14.12` | Stable | Yes | Yes | Yes | Yes | Yes | MIT / Apache-2.0 | Generates persistent Ed25519 device identity cert. |
| Integrity hash | `blake3` | `1.8.9` | 1.85+ | Yes | Yes | Yes | Yes | Yes | CC0 / Apache-2.0 | Rust 2024 edition. Incremental streaming `Hasher` for full-file digest + per-chunk digest. |
| Persistence | `rusqlite` | `0.44.0` | 1.89+ | Yes | Yes | Yes | Yes | Yes | MIT | `features = ["bundled"]` embeds SQLite for consistent WAL/behavior across all 5 OSes. **Raises workspace MSRV to ≥ 1.89.** |
| Discovery | `mdns-sd` | `0.23.x` | Stable | Yes | Yes | Yes | Caveat† | Caveat† | MIT / Apache-2.0 | †Android requires `CHANGE_WIFI_MULTICAST_STATE` + `MulticastLock` + runtime permissions (see §9). iOS requires `NSLocalNetworkUsageDescription` + `NSBonjourServices` (+ multicast entitlement if needed). |
| PAKE (optional PIN) | `spake2` (eval `opaque-ke`) | Eval in Ph. 2 | Stable | Yes | Yes | Yes | Yes | Yes | MIT / Apache-2.0 | **Audit caveat:** `spake2` docs explicitly state no independent third-party audit. Documented in `SECURITY.md`. |
| Secure storage | `keyring` / `keyring-core` | `4.2.0` / `1.1.0` | Stable | Yes | Yes | Yes (Secret Service) | Shim‡ | Shim‡ | MIT / Apache-2.0 | ‡Android uses Keystore via Kotlin/JNI; iOS uses Keychain via Swift/C-ABI or `security-framework`. |
| Native file picker | `rfd` | `0.18.0` | Stable | Yes | Yes | Yes | Shim‡ | Shim‡ | MIT | Desktop dialogs only; Android uses SAF, iOS uses `UIDocumentPickerViewController`. |
| Logging | `tracing` | `0.1.45` | Stable | Yes | Yes | Yes | Yes | Yes | MIT | Structured logs; redact secrets/PINs/keys. |
| Lib errors | `thiserror` | `2.0.21` | Stable | Yes | Yes | Yes | Yes | Yes | MIT / Apache-2.0 | Strongly typed error hierarchies in `transfer-core` and `platform`. |
| App errors | `anyhow` | `1.0.105` | Stable | Yes | Yes | Yes | Yes | Yes | MIT / Apache-2.0 | Used at binary boundaries only. |
| CLI | `clap` | `4.6.10` | Stable | Yes | Yes | Yes | N/A | N/A | MIT / Apache-2.0 | Derive API for `transfer-cli`. |

### Crypto Backend Decision: `ring` vs `aws-lc-rs`
- **Initial choice:** `ring` (`rustls-ring`).
  - Rationale: simpler cross-compilation to Android (`cargo-ndk`) and iOS (`aarch64-apple-ios`) with pre-generated assembly and no CMake/Go requirement.
- **Alternative:** `aws-lc-rs` if FIPS compliance or ARM assembly benchmarks show a clear win in Phase 8 (note: non-FIPS `aws-lc-rs` still requires C/C++ compiler bindings).

---

## 4. Network & Transport Abstraction

Both transports carry the **exact same length-prefixed binary application protocol** and **TLS 1.3 mutual authentication**.

```rust
pub trait TransportListener: Send + Sync {
    async fn accept(&self) -> Result<Box<dyn PeerConnection>, TransportError>;
    fn local_addr(&self) -> Result<SocketAddr, TransportError>;
}

pub trait TransportConnector: Send + Sync {
    async fn connect(
        &self,
        addr: SocketAddr,
        expected_peer: Option<&DeviceId>,
    ) -> Result<Box<dyn PeerConnection>, TransportError>;
}

pub trait PeerConnection: Send + Sync {
    fn peer_identity(&self) -> &VerifiedPeerIdentity;
    fn remote_addr(&self) -> SocketAddr;
    async fn open_bi(&self) -> Result<(Box<dyn SendStream>, Box<dyn RecvStream>), TransportError>;
    async fn accept_bi(&self) -> Result<(Box<dyn SendStream>, Box<dyn RecvStream>), TransportError>;
    async fn close(&self, code: u32, reason: &str);
}
```

### Transport Implementations
1. **Primary: QUIC (`quinn` + `rustls` / TLS 1.3)**
   - Native multiplexed bidirectional streams (1 control stream + N concurrent data streams without head-of-line blocking).
   - Connection migration awareness for mobile Wi-Fi handoffs (still backed by SQLite resume).
   - Tunable `TransportConfig` stream/connection receive windows to honor the global memory budget.
2. **Fallback / Comparison: Framed TCP + `tokio-rustls` (TLS 1.3)**
   - Lightweight stream multiplexer (or pooled parallel TLS connections) implementing the same `open_bi`/`accept_bi` contract.
   - Essential where UDP is blocked/throttled by routers/firewalls or if benchmarks show QUIC CPU overhead prevents meeting the 80% `iperf3` target.

### ALPN Identifier
- `b"lanxfer/1"` (negotiated during TLS 1.3 handshake; version mismatch fails cleanly before application data).

---

## 5. Device Discovery

- **Service type:** `_lanxfer._udp.local.` (primary QUIC) and `_lanxfer._tcp.local.` (TCP fallback).
- **TXT records (non-sensitive metadata only):**
  - `v=1` (protocol version)
  - `id=<short-id>` (non-secret truncated hash of device public key fingerprint for dedup; never trusted for auth!)
  - `name=<device-display-name>` (sanitized UTF-8, truncated)
  - `os=<windows|macos|linux|android|ios>`
  - `port=<u16>` (fallback port if different)
- **Capabilities:**
  - Dynamic appear/disappear events, IPv4 & IPv6 dual-stack where supported.
  - Network interface change monitoring (re-announce / re-browse on Wi-Fi/Ethernet/tethering switches).
  - Deduplication by `id` + full verified fingerprint after TLS handshake.
  - Manual `IP:port` entry (works across VLANs or when multicast is blocked).
  - QR-code connection fallback payload (JSON or compact URI containing version, device fingerprint, reachable LAN IPs, ports, and ephemeral pairing token with TTL).
  - Diagnostics panel surfacing: bound interfaces, multicast socket status, permission state, firewall hint, and last discovery error.

---

## 6. Transfer Protocol & State Machine

### Wire Framing
Every control message on the control stream uses a bounded length-prefixed frame:

```text
+---------------+---------------+---------------+------------------------+
| magic (2 B)   | version (1 B) | msg_type (1 B)| payload_len (4 B BE)   |
+---------------+---------------+---------------+------------------------+
| payload (payload_len bytes, CBOR or compact binary, max 4 MiB default) |
+------------------------------------------------------------------------+
```

- Configurable limits enforced **before allocation**: `max_frame_size`, `max_manifest_page_items`, `max_path_depth`, `max_total_files`, `max_concurrent_streams`.
- Data streams carry a compact header (`transfer_id`, `file_index`, `chunk_index`, `offset`, `len`, `chunk_blake3`) followed by raw chunk bytes streamed directly into the bounded writer—no base64, no JSON wrapping.

### Paginated / Streamed Manifests
- For folders with 100k+ files, the sender never builds an unbounded in-memory manifest.
- `ManifestHeader` announces `transfer_id`, `total_files`, `total_bytes`, `chunk_size`, `page_count`, and optional directory count.
- `ManifestPage` messages stream batches (e.g. 256–512 entries per page) containing:
  - `entry_id: u64`
  - `kind: File | Dir` (symlinks omitted by default and logged/counted)
  - `rel_path: Vec<String>` (validated path components, never raw OS strings)
  - `size: u64`
  - `mtime_ns: i64` (used for source-change detection alongside size + quick re-check)
- Receiver persists each page directly into SQLite before requesting the next page.

### Key Control Messages
- `Hello` / `HelloAck` (capabilities, chunk size negotiation, transport limits)
- `PairRequest` / `PairChallenge` / `PairResponse` / `PairResult` (QR token or optional PAKE)
- `TransferOffer` / `ManifestPage` / `ManifestComplete`
- `TransferAccept` / `TransferDecline` (includes conflict decisions and destination free-space warning ack)
- `ResumeQuery` / `ResumeBitmap` (sender queries verified chunks already persisted by receiver)
- `ChunkComplete` / `FileFinalize` (`file_blake3`) / `FileVerifyResult`
- `Pause` / `Resume` / `Cancel` / `Error`

### Transfer State Machine

```mermaid
stateDiagram-v2
    [*] --> Draft
    Draft --> Offering: Send initiated
    Offering --> AwaitingApproval: Peer received offer
    AwaitingApproval --> Declined: User declined
    AwaitingApproval --> NegotiatingResume: User accepted
    NegotiatingResume --> Transferring: Verified chunk map exchanged
    Transferring --> Paused: User pause / recoverable disconnect
    Paused --> NegotiatingResume: Resume requested
    Transferring --> Verifying: All chunks received
    Verifying --> Completed: Full-file BLAKE3 verified & atomic rename
    Verifying --> Failed: Hash mismatch / disk error / source changed
    Transferring --> Failed: Unrecoverable error / source changed
    Failed --> NegotiatingResume: Retry (if recoverable & source valid)
    Transferring --> Cancelled: User cancel
    Paused --> Cancelled: User cancel
    AwaitingApproval --> Cancelled: Sender cancel
```

### Integrity & Atomic Finalization
- Each chunk (default 4 MiB, tunable 1–8 MiB) carries a **chunk BLAKE3** digest verified before marking `verified=1` in SQLite.
- On finalization, the receiver computes the **full-file BLAKE3 digest** incrementally by streaming the `.part` file (or strictly verified sequential hashing), **never** assuming concatenated chunk hashes equal the file's BLAKE3 hash.
- Incomplete data always resides in `<name>.part` in the app-managed staging area or target directory.
- Completed files are moved via atomic rename (same filesystem) after full-file hash verification.
- Existing destination files are **never silently overwritten** (conflict modes: `Ask`, `KeepBoth`, `Skip`, `Replace` with explicit approval).

---

## 7. SQLite Checkpoint Schema

WAL mode (`PRAGMA journal_mode = WAL; PRAGMA foreign_keys = ON; PRAGMA synchronous = NORMAL;` with `FULL` on final commit milestones).

```sql
CREATE TABLE schema_meta (
    version INTEGER PRIMARY KEY
);

CREATE TABLE trusted_devices (
    device_id       TEXT PRIMARY KEY,          -- hex SHA-256 of Ed25519 SPKI
    display_name    TEXT NOT NULL,
    os_type         TEXT NOT NULL,
    public_key_der  BLOB NOT NULL,
    first_paired_at INTEGER NOT NULL,
    last_seen_at    INTEGER NOT NULL,
    last_addr       TEXT,
    revoked         INTEGER NOT NULL DEFAULT 0,
    key_changed_at  INTEGER                    -- non-null if warning triggered
);

CREATE TABLE transfers (
    transfer_id     TEXT PRIMARY KEY,          -- UUIDv7 / random 128-bit hex
    direction       TEXT NOT NULL,             -- 'send' | 'recv'
    peer_device_id  TEXT NOT NULL,
    state           TEXT NOT NULL,             -- state machine value
    total_files     INTEGER NOT NULL,
    total_bytes     INTEGER NOT NULL,
    bytes_verified  INTEGER NOT NULL DEFAULT 0,
    chunk_size      INTEGER NOT NULL,
    dest_root_ref   TEXT,                      -- desktop path or opaque platform URI
    conflict_policy TEXT NOT NULL DEFAULT 'ask',
    error_code      TEXT,
    error_message   TEXT,
    created_at      INTEGER NOT NULL,
    updated_at      INTEGER NOT NULL,
    completed_at    INTEGER
);

CREATE TABLE transfer_entries (
    transfer_id     TEXT NOT NULL REFERENCES transfers(transfer_id) ON DELETE CASCADE,
    entry_id        INTEGER NOT NULL,
    kind            TEXT NOT NULL,             -- 'file' | 'dir'
    rel_path        TEXT NOT NULL,             -- normalized '/'-separated relative path
    size_bytes      INTEGER NOT NULL,
    src_mtime_ns    INTEGER,
    src_ref         TEXT,                      -- sender opaque source handle/path
    part_path       TEXT,                      -- receiver .part path
    final_path      TEXT,
    expected_blake3 BLOB,                      -- 32 bytes when known
    actual_blake3   BLOB,                      -- 32 bytes after verification
    state           TEXT NOT NULL,             -- pending|active|verifying|done|skipped|failed
    conflict_action TEXT,                      -- overwrite|keep_both|skip
    PRIMARY KEY (transfer_id, entry_id)
);

CREATE TABLE verified_chunks (
    transfer_id     TEXT NOT NULL,
    entry_id        INTEGER NOT NULL,
    chunk_index     INTEGER NOT NULL,
    offset_bytes    INTEGER NOT NULL,
    length_bytes    INTEGER NOT NULL,
    chunk_blake3    BLOB NOT NULL,             -- 32 bytes
    verified_at     INTEGER NOT NULL,
    PRIMARY KEY (transfer_id, entry_id, chunk_index),
    FOREIGN KEY (transfer_id, entry_id) REFERENCES transfer_entries(transfer_id, entry_id) ON DELETE CASCADE
);

CREATE TABLE pairing_attempts (
    peer_addr       TEXT NOT NULL,
    attempted_at    INTEGER NOT NULL,
    succeeded       INTEGER NOT NULL
);

CREATE TABLE settings (
    key             TEXT PRIMARY KEY,
    value           TEXT NOT NULL
);

CREATE INDEX idx_transfers_state ON transfers(state, updated_at);
CREATE INDEX idx_entries_state ON transfer_entries(transfer_id, state);
```

### Partial-File Validation on Resume
Before trusting `verified_chunks` after restart/disconnect:
1. Confirm `.part` file exists and its length is ≥ max(`offset_bytes + length_bytes`) or handle sparse/preallocated metadata explicitly.
2. Re-verify source `size_bytes` and `mtime_ns` (plus sample/full hash if suspicious) — if changed, invalidate entry state and notify user.
3. Re-hash boundary/suspected chunks (or all chunks if ungraceful crash flag is set) before skipping them.

---

## 8. Memory & Concurrency Strategy

- **Global Resource Budget:** Target **< 150 MB incremental transfer-engine RAM** during multi-GiB transfers, independent of file size.
- **Bounded Async Pipeline:**
  - Disk reader pool → bounded `tokio::sync::mpsc` channel → BLAKE3 chunk hasher → network sender.
  - Network receiver → bounded channel → chunk hasher → disk writer (`spawn_blocking` or dedicated I/O worker pool to avoid blocking Tokio executor).
- **Initial Tuning Defaults (to be benchmarked in Phase 3/8):**
  - Chunk size: **4 MiB** (sweep 1, 2, 4, 8 MiB).
  - Large files (≥ 64 MiB): **1–2 active streams**.
  - Small files (< 4 MiB): **4–8 concurrent streams**.
  - Transport receive window: bounded (e.g. 16–32 MiB per connection / 64 MiB global cap).
  - Channel capacities: derived from `byte_budget / chunk_size`, not arbitrary magic numbers.
- **UI Event Throttling:** Progress snapshots coalesced and emitted at **4–10 Hz** (100–250 ms interval) so Slint stays responsive.
- **Zero artificial delays:** No `sleep()` pacing, no busy-waits.

---

## 9. Platform Integration Matrix

| Capability | Windows | macOS | Linux | Android | iOS |
|---|---|---|---|---|---|
| UI backend | Slint (native) | Slint (native) | Slint (Wayland/X11) | Slint `backend-android-activity-06` (`cdylib`) | Slint `winit` / UIKit scene delegate (`staticlib`) |
| File pickers / folders | `rfd` + drag-and-drop | `rfd` + drag-and-drop | `rfd` (xdg-desktop-portal) + DnD | SAF (`ACTION_OPEN_DOCUMENT` / `OPEN_DOCUMENT_TREE`) | `UIDocumentPickerViewController` + security-scoped URLs |
| Filesystem model | Win32 long paths (`\\?\`), reserved names, case-insensitive | POSIX + APFS Unicode/case | POSIX + XDG dirs | Content URIs (`ContentResolver` FD) | Sandboxed app container + security-scoped URLs |
| Discovery | `mdns-sd` + firewall guidance | `mdns-sd` / Bonjour + Local Network perm | `mdns-sd` (note Avahi conflict if port 5353 shared) | `mdns-sd` / `NsdManager` + `MulticastLock` + `ACCESS_LOCAL_NETWORK` (API 37+ mandatory) | Bonjour + `NSLocalNetworkUsageDescription` + `NSBonjourServices` |
| Key storage | Windows Credential Manager (`keyring`) | macOS Keychain (`keyring`) | Secret Service / libsecret (`keyring`) | Android Keystore (Kotlin shim) | iOS Keychain (Swift shim) |
| Backgrounding | Runs normally | Runs normally | Runs normally | Foreground Service + ongoing notification | OS-limited; checkpoint & resume on suspension |
| Packaging | MSI / MSIX | Signed & notarized DMG | AppImage, `.deb`, Flatpak | APK / AAB (Gradle + `cargo-ndk`) | Xcode Archive (IPA) |

### Android Local Network Permissions (Verified 2026-12-21)
- **Android 13–16 (API 33–36):** Declare `INTERNET`, `ACCESS_WIFI_STATE`, `ACCESS_NETWORK_STATE`, `CHANGE_WIFI_MULTICAST_STATE`, and `ACCESS_NEARBY_WIFI_DEVICES` (`usesPermissionFlags="neverForLocation"`). `ACCESS_LOCAL_NETWORK` is opt-in through API 36.
- **Android 17+ (API 37+):** `android.permission.ACCESS_LOCAL_NETWORK` is **mandatory** for raw LAN sockets, `.local` queries, and `NsdManager` (belongs to `NEARBY_DEVICES` group). Failure silently drops packets or yields `EPERM`. Play Console requires a policy declaration. Also acquire a `WifiManager.MulticastLock` only while actively browsing/advertising.

### iOS Local Network & Background Constraints
- Must include `NSLocalNetworkUsageDescription` and `NSBonjourServices` (`_lanxfer._udp`, `_lanxfer._tcp`) in `Info.plist`.
- Multicast entitlement (`com.apple.developer.networking.multicast`) may be required for custom raw multicast beyond standard Bonjour.
- iOS suspends sockets shortly after entering background; transfers must checkpoint promptly on `sceneDidEnterBackground` and resume gracefully on foreground return.

---

## 10. Testing & Benchmarking Strategy

### Automated Test Suites
- **Unit & property tests:** Frame codec, path sanitization, conflict naming, state transitions, chunk bitmap math, BLAKE3 verification.
- **Mandatory scenario matrix:**
  - 10,000 small files
  - Deeply nested folders & empty directories
  - Unicode filenames, Windows reserved names (`CON`, `PRN`, `AUX`, `NUL`, `COM1`–`COM9`, `LPT1`–`LPT9`), long paths (>260 chars), case-insensitive collisions
  - Single file > 4 GiB (FAT32 warning + 64-bit offsets)
  - Multi-GiB sustained transfer with memory watermark check (< 150 MB incremental engine RAM)
  - Concurrent transfers
  - Path traversal (`../`, absolute paths, drive letters, `\\UNC`), symlink escapes, malformed/oversized manifests
  - Auth failures, expired pairing tokens, rate-limit lockouts, trusted-device key change warning
  - Disconnect/reconnect, process kill & restart resume, source file modification mid-transfer
  - Destination conflicts, simulated disk-full, corrupted `.part` file detection
- **Fuzzing (`cargo-fuzz`):** Frame header/body decoder, manifest parser, QR payload parser, path sanitizer.
- **Real-device testing:** Required for Android and iOS (simulators cannot validate real LAN multicast or background lifecycle).

### Benchmarks (`transfer-cli bench`)
- Measures: network-only vs disk-to-disk throughput, large sequential file, 10k small files, nested folders, chunk size sweep (1–8 MiB), stream concurrency sweep (1–8), CPU %, peak RSS, **QUIC vs framed TCP+TLS**.
- Baseline: `iperf3` on the same wired gigabit link (target ≥ 80% when disk/CPU aren't bottlenecks).

---

## 11. CI/CD & Distribution Plan

GitHub Actions workflows (`.github/workflows/`):
- `ci.yml`: `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test --workspace`, `cargo audit`, `cargo deny check`.
- `build-desktop.yml`: Matrix for Windows (`x86_64-pc-windows-msvc`), macOS (`aarch64-apple-darwin`, `x86_64-apple-darwin`), Linux (`x86_64-unknown-linux-gnu`).
- `build-android.yml`: `cargo-ndk` + Gradle APK build check (when Android runner/secrets configured).
- `build-ios.yml`: `macos-latest` runner building `aarch64-apple-ios` staticlib + Xcode build check.
- Release workflows add signing/notarization (Windows Authenticode, Apple Developer ID + notarization, Android keystore signing) and packaging (MSI/MSIX, DMG, AppImage/`.deb`/Flatpak, AAB, IPA).

---

## 12. Key Technical Risks & Mitigations

| Risk | Impact | Mitigation |
|---|---|---|
| Local dev machine currently lacks Rust, MSVC, Android SDK, and macOS/Xcode | Blocks Phase 2 builds | Install Rustup + MSVC Build Tools + Android SDK/NDK on Windows; use CI or macOS hardware for macOS/iOS. |
| QUIC throughput < 80% of gigabit `iperf3` or high CPU on mobile | Performance miss | Benchmark early in Phase 2/3; framed TCP+TLS shares the exact same protocol as a first-class fallback. |
| Android 17+ `ACCESS_LOCAL_NETWORK` & OEM Wi-Fi multicast filtering | Discovery failure | Request runtime permission properly, use `MulticastLock` only while scanning, provide manual IP:port & QR fallback. |
| iOS background suspension terminates active sockets | Interrupted transfers | Checkpoint every verified chunk in SQLite; clear UX messaging; automatic resume prompt on return. |
| `spake2` crate lacks formal third-party audit | Cryptographic risk for optional PIN pairing | Prefer QR pairing (high-entropy ephemeral token) by default; rate-limit & expire PIN attempts; document clearly; evaluate `opaque-ke` / audit options. |
| Linux port 5353 conflict with Avahi | mDNS bind issue | Use `SO_REUSEPORT` via `mdns-sd` where supported and surface clear diagnostics + manual fallback. |
| Slint mobile packaging friction (Android `cdylib`, iOS Xcode glue) | Integration delay | Validate both mobile shells in Phase 2 feasibility spike before building full UI. |
