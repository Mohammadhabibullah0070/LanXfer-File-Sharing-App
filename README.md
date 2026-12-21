# Cross-Platform LAN File Transfer

A production-grade, peer-to-peer LAN file transfer application built with a shared Rust engine and native **Slint** UI targeting **Windows, macOS, Linux, Android, and iOS**.

> **Current Status:** Phase 1 (Research & Architecture) complete. **Awaiting explicit approval before Phase 2.** No application source code has been created yet.

---

## Key Capabilities (Planned)

- **Direct LAN transfers** over Wi-Fi, Ethernet, mixed networks, and USB tethering (no cloud, accounts, or relay servers).
- **Large files & folders:** Single/multiple files, deeply nested folders, empty directories, and files ≥ 1 TiB using bounded streaming I/O (target < 150 MB incremental engine memory).
- **Secure by default:** TLS 1.3 mutual authentication (`rustls` + `ring`), persistent Ed25519 device identity pinning, QR pairing (default), optional PAKE PIN pairing, no plaintext mode.
- **Reliable & resumable:** SQLite WAL checkpoints, `.part` staging, per-chunk and full-file BLAKE3 verification, atomic rename, safe conflict handling.
- **Dual transport abstraction:** QUIC (`quinn`) primary with framed TCP + TLS 1.3 fallback sharing the same wire protocol.

---

## Documentation Index

- [ARCHITECTURE.md](ARCHITECTURE.md) — Workspace layout, dependency matrix, protocol, state machine, SQLite schema, memory strategy, platform integration, testing, and risks.
- [SECURITY.md](SECURITY.md) — Threat model, trust boundaries, pairing modes, cryptography, filesystem security, and privacy commitments.
- [DECISIONS.md](DECISIONS.md) — Architectural decision records (ADR-001 through ADR-010).
- [PROGRESS.md](PROGRESS.md) — Environment audit, phase tracker, verification status, and blockers.

---

## Prerequisites for Phase 2 (Windows Host)

The initial environment audit found no Rust or platform build SDKs installed yet. Before starting Phase 2 on this machine:

1. **Git:** Already installed (`2.49.0`). Initialize repository when ready.
2. **Rust stable (≥ 1.89):** Install via `rustup` (required by `rusqlite 0.44`).
3. **MSVC Build Tools:** Install Visual Studio Build Tools ("Desktop development with C++") and Windows SDK.
4. **Optional for Android spike:** JDK 17+, Android SDK/NDK, `cargo-ndk`.
5. **Optional for benchmarks / security checks:** `iperf3`, `cargo-audit`, `cargo-deny`.
6. **macOS / iOS builds:** Require a macOS host with Xcode or CI (`macos-latest`).

---

## Development Phases

1. **Phase 1 — Research and architecture** *(Complete)*
2. **Phase 2 — Feasibility spike** *(Next — awaiting approval)*
3. **Phase 3 — Core engine and CLI**
4. **Phase 4 — Networking, discovery, and security**
5. **Phase 5 — Desktop applications**
6. **Phase 6 — Android application**
7. **Phase 7 — iOS application**
8. **Phase 8 — Hardening and release**
