# Architectural Decision Records (DECISIONS.md)

Every significant technical decision is recorded here with its context, choice, alternatives considered, and consequences.

---

### ADR-001: Single Rust Cargo Workspace with Shared `transfer-core`
- **Status:** Accepted (Phase 1 proposal)
- **Context:** Need maximum code sharing across Windows, macOS, Linux, Android, and iOS without duplicating protocol or transfer logic.
- **Decision:** Use a single workspace (`transfer-core`, `platform`, `transfer-cli`, `apps/app`). Keep `transfer-core` UI-independent.
- **Alternatives:** Separate native apps with duplicated logic (high drift/bug risk); Electron/WebView (explicitly disallowed, higher memory/overhead).
- **Consequences:** Minimal Kotlin/Swift shims only for OS APIs unavailable in Rust (SAF, Android Keystore, MulticastLock, Foreground Service, iOS Document Picker, Keychain, UIKit scene hooks).

---

### ADR-002: Slint (`1.19.x`) for Native Cross-Platform UI
- **Status:** Accepted (Phase 1 proposal — verify mobile builds in Phase 2)
- **Context:** Requires compiled native UI supporting Windows, macOS, Linux, Android, and iOS.
- **Decision:** Use Slint `1.19.x` (`backend-android-activity-06` on Android; `winit`/UIKit scene delegate on iOS).
- **Alternatives:** egui (less native look/mobile polish); iced (less mature mobile support); Flutter/SwiftUI/Compose (violates single Rust codebase preference).
- **Consequences:** Under Slint's **Royalty-Free License**, commercial desktop/mobile distribution is free **provided Slint attribution is included** (e.g. `AboutSlint` widget). GPLv3 and paid Commercial licenses are also available.

---

### ADR-003: Transport Abstraction — QUIC (`quinn`) Primary, Framed TCP+TLS Fallback
- **Status:** Accepted (Phase 1 proposal)
- **Context:** QUIC provides multiplexed streams without HoL blocking and TLS 1.3 natively, but UDP may be blocked on some networks or hit CPU bottlenecks on lower-end devices.
- **Decision:** Abstract behind `TransportListener` / `TransportConnector` / `PeerConnection` traits. Implement both `quinn` (`0.11.12`) and framed TCP + `tokio-rustls` carrying the identical wire protocol.
- **Consequences:** Slightly more upfront trait design, but protects against QUIC performance regressions or restrictive Wi-Fi networks.

---

### ADR-004: `ring` Crypto Provider for `rustls` (Initial Choice)
- **Status:** Accepted (Phase 1 proposal — revisit if FIPS/benchmarks dictate)
- **Context:** `rustls 0.23+` requires choosing between `ring` and `aws-lc-rs`.
- **Decision:** Start with `rustls-ring` (`quinn` default feature).
- **Alternatives:** `aws-lc-rs` (adds C/C++ build complexity on Android/iOS cross-compile; needed mainly for FIPS).
- **Consequences:** Simpler `cargo-ndk` and Xcode cross-compilation.

---

### ADR-005: `rusqlite` (`0.44.0`) with `bundled` Feature
- **Status:** Accepted (Phase 1 proposal)
- **Context:** Transfer checkpoints must be reliable and identical across all 5 OSes (Android/iOS system SQLite versions vary widely).
- **Decision:** Use `rusqlite = { version = "0.44", features = ["bundled"] }`.
- **Consequences:** Consistent SQLite behavior and WAL support everywhere. Sets workspace MSRV to **Rust 1.89+**.

---

### ADR-006: Full-File BLAKE3 Verification Separate from Chunk Digests
- **Status:** Accepted (Phase 1 proposal)
- **Context:** Concatenating per-chunk BLAKE3 hashes does **not** equal the BLAKE3 hash of the entire file.
- **Decision:** Verify individual chunk digests on receipt for fast retry/checkpointing, and compute/verify the full-file incremental BLAKE3 digest on the finalized `.part` file before atomic rename.
- **Consequences:** Small extra sequential read/hash pass on completion (overlapped where safe); strong end-to-end integrity guarantee.

---

### ADR-007: Paginated / Streamed Manifests (No Folder Zipping)
- **Status:** Accepted (Phase 1 proposal)
- **Context:** Large directory trees (100k+ files) must not exhaust RAM or require temporary ZIP archives.
- **Decision:** Stream `ManifestPage` batches into SQLite before accepting/transferring files; reject symlinks by default.
- **Consequences:** Bounded memory regardless of folder size or file count.

---

### ADR-008: QR Token Pairing Default; Optional PAKE with Audit Caveat
- **Status:** Accepted (Phase 1 proposal — finalize crate in Phase 2/4)
- **Context:** PIN pairing needs PAKE to prevent offline dictionary attacks, but `spake2` explicitly lacks an independent third-party audit.
- **Decision:** Make high-entropy QR pairing the recommended default. Provide optional PIN pairing via established PAKE (`spake2` vs `opaque-ke` evaluated in Phase 2/4) with strict rate limiting, TTL, and documented audit status.
- **Consequences:** Zero custom crypto while remaining transparent about dependency audit posture.

---

### ADR-009: Android `ACCESS_LOCAL_NETWORK` (API 37+) Strategy
- **Status:** Accepted (Phase 1 proposal)
- **Context:** Android 17 (API 37+) enforces `ACCESS_LOCAL_NETWORK` for LAN sockets, `.local` mDNS, and `NsdManager`.
- **Decision:** Declare `ACCESS_LOCAL_NETWORK` in `AndroidManifest.xml`, request it dynamically at runtime on API 37+, retain `ACCESS_NEARBY_WIFI_DEVICES` (`neverForLocation`) + `CHANGE_WIFI_MULTICAST_STATE` for older APIs, and acquire `MulticastLock` only during active discovery.
- **Consequences:** Requires Google Play declaration when targeting API 37+; prevents silent packet drops on modern Android.

---

### ADR-010: No Compression in v1
- **Status:** Accepted (Phase 1 proposal)
- **Context:** Requirement explicitly excludes compression in initial release; most large files on LAN are already compressed (media, archives), and compression adds CPU/memory overhead.
- **Decision:** Transmit raw chunk bytes over TLS 1.3. Keep protocol header extensible (`flags` field) if ever revisited.

---

### ADR-011: Active Scope — Windows & Android First (macOS/iOS/Linux Deferred)
- **Status:** Accepted (2026-12-21, user direction)
- **Context:** No macOS, iOS, or Linux test hardware is currently available on the development host.
- **Decision:** Focus active implementation, verification, and packaging on **Windows** (`x86_64-pc-windows-msvc`) and **Android** (`arm64-v8a`, `armeabi-v7a`, `x86_64`). Keep `transfer-core` OS-independent and `platform` trait-based so macOS, iOS, and Linux can be added later without architectural changes.
- **Consequences:** macOS, iOS, and Linux remain explicitly marked **Deferred / unverified** until hardware or CI runners are available.
