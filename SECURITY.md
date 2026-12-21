# Security Model & Threat Analysis

> **Status:** Phase 1 Design (awaiting approval). No cryptography or networking code has been implemented yet.

---

## 1. Security Posture

Treat **every local network** (home Wi-Fi, office LAN, public hotspot, shared VLAN) as **untrusted and potentially hostile**.

### Non-Negotiable Principles
- **No plaintext mode.** Every control and data byte travels over TLS 1.3.
- **No unauthenticated transfers.** Mutual TLS authentication with pinned Ed25519 device identities.
- **No custom cryptography.** Standard, reviewed primitives only (`rustls`, `ring`, `blake3`, `rcgen`, and evaluated PAKE crate).
- **Explicit user consent** before accepting transfers from untrusted devices (showing sender identity, file count, file list preview, and total size).
- **Zero cloud / zero telemetry / zero mandatory accounts.**

---

## 2. Assets & Trust Boundaries

| Asset | Sensitivity | Storage |
|---|---|---|
| Device Ed25519 private key | **Critical** | Platform secure storage (Windows Credential Manager / macOS Keychain / Linux Secret Service / Android Keystore / iOS Keychain) |
| Trusted-device public key pin table | High | SQLite (`trusted_devices`) protected by OS app-private permissions |
| Ephemeral pairing token / PIN | High (short-lived) | RAM only, zeroized after use (`zeroize`), **never logged** |
| Transfer metadata & filenames | Medium | SQLite in app-private data dir (user-clearable) |
| Partial transferred files (`.part`) | Medium–High | App-private staging or destination dir; never exposed as complete |

### Trust Boundaries
1. **LAN socket ↔ TLS 1.3 boundary** (untrusted bytes → authenticated peer).
2. **Peer wire messages ↔ Protocol decoder** (length limits, strict typing, fuzz targets).
3. **Untrusted manifest paths ↔ Local filesystem** (path traversal, symlink escape, reserved names, case collisions).
4. **Rust core ↔ Platform shims (Kotlin/Swift)** (minimal surface, validated inputs).

---

## 3. Threat Model & Mitigations

| Threat | Attack Vector | Mitigation |
|---|---|---|
| **Passive eavesdropping** | Sniffing Wi-Fi/LAN traffic | TLS 1.3 encryption with ephemeral ECDHE forward secrecy (`rustls` + `ring`). |
| **Active MITM / impersonation** | Rogue ARP/DNS/mDNS spoofing advertising same device name | Self-signed Ed25519 cert bound to persistent `DeviceId` (SHA-256 of SPKI). Certificate fingerprint pinning on all trusted peers. Discovery TXT records are **never** trusted for identity. |
| **Trusted-device key substitution** | Attacker replaces a peer's cert with a new key | Hard block + prominent UI warning showing old vs new fingerprint. User must explicitly re-pair and approve rotation. |
| **Brute-force pairing PIN** | Automated PIN guessing on LAN | Pairing window TTL (e.g. 2 min), per-IP and global exponential rate limiting persisted in `pairing_attempts`, session abort after max failed attempts (e.g. 5). |
| **Replay attacks** | Replaying captured pairing/transfer frames | TLS 1.3 fresh session keys + random per-transfer `transfer_id` + single-use ephemeral pairing nonces bound to TLS exporter material. |
| **Unwanted spam / phishing transfers** | Nearby attacker sends malicious files | Transfers from untrusted peers require explicit acceptance UI showing sender, file list, count, and total size. Rate-limit incoming offers. |
| **Path traversal / arbitrary write** | Manifest entry `../../.ssh/authorized_keys`, `/etc/passwd`, `C:\Windows\...`, `\\server\share` | Reject absolute paths, drive letters, UNC paths, `..`, `.`, null bytes, and control chars. Build target path strictly from validated components beneath destination root. |
| **Symlink escape** | Symlink pointing outside root followed during read or write | Default: **never follow symlinks**. Check `symlink_metadata()` before opening on desktop POSIX/Windows. |
| **Windows reserved / malformed filenames** | `CON`, `NUL`, `COM1.txt`, trailing dots/spaces, >260 chars | Detect and sanitize or reject with clear error; use `\\?\` extended-length paths on Windows. |
| **Case-insensitive collision** | Sender sends `file.txt` and `File.txt` to Windows/macOS | Detect normalized-case collisions in manifest ingestion; prompt or apply deterministic conflict policy. Never silently overwrite. |
| **Resource exhaustion / DoS** | Huge `payload_len`, 10M manifest entries, endless open streams | Enforce pre-allocation caps (`max_frame_size`, `max_manifest_page_items`, `max_path_depth`, `max_total_files`, `max_concurrent_streams`, global buffer budget). |
| **Partial-file / disk tampering** | Corrupted `.part` or modified source during resume | Verify chunk BLAKE3 before checkpointing; verify full-file BLAKE3 before atomic rename; invalidate entry on source size/mtime mismatch. |
| **Secret leakage in logs** | Logging pairing PINs, QR tokens, or private keys | Redact sensitive fields at type level (custom `Debug` impls); never emit secrets to `tracing`. |

---

## 4. Pairing Modes

1. **QR Code Pairing (Default / Recommended)**
   - Receiver/initiator displays a QR code containing:
     - Protocol version
     - Device fingerprint (full SHA-256 of Ed25519 SPKI)
     - Reachable LAN IP(s) and port(s)
     - High-entropy single-use ephemeral pairing token (128+ bits, 120s TTL)
   - Scanner connects over TLS 1.3, pins the exact fingerprint from the QR code (eliminating MITM), and proves knowledge of the ephemeral token bound to the TLS session exporter.
2. **Optional PIN Pairing (PAKE)**
   - Used when no camera is available.
   - Must use an established PAKE protocol bound to the TLS 1.3 session (`spake2` or `opaque-ke`).
   - **Important Audit Note:** Research on 2026-12-21 confirmed that the RustCrypto `spake2` crate explicitly warns it has **not** received an independent third-party audit. Before shipping PIN pairing in production, we will:
     - Clearly document this limitation.
     - Evaluate `opaque-ke` (IETF RFC 9807 standard path) vs `spake2` during Phase 2/4.
     - Enforce strict rate limiting, short TTLs, and single-use session binding.
3. **Device Management**
   - List all trusted devices with fingerprint, first paired date, and last seen.
   - One-click **Revoke** immediately drops active connections and removes pin from SQLite.

---

## 5. Privacy Commitments

- No account creation, login, or cloud backend.
- No analytics, crash upload, or file-content telemetry.
- Local discovery only broadcasts minimal metadata (`v`, truncated `id`, `name`, `os`, `port`).
- Users can clear transfer history, purge orphaned `.part` files, export/reset diagnostics logs, and revoke all trusted devices from Settings.

---

## 6. Known Limitations (Phase 1)

- On Linux desktops without a running Secret Service daemon (e.g., minimal headless setups), `keyring` requires a documented fallback policy (fail closed or user-unlocked encrypted keystore file — decided in Phase 4).
- Physical access to an unlocked device allows extracting files already saved to user-chosen destination folders.
- `spake2` third-party audit gap noted above.
