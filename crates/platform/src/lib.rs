//! Platform abstractions for desktop & mobile hosts.
//! Active focus: Windows (`ADR-011`). On Windows, private identity keys are stored in
//! **Windows Credential Manager** via `keyring` (DPAPI-backed).

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;
use transfer_core::identity::{DeviceIdentity, fingerprint_of_cert};

#[cfg(windows)]
const KEYRING_SERVICE: &str = "com.lanxfer.app";
#[cfg(windows)]
const KEYRING_ACCOUNT: &str = "device-identity-key";

#[derive(Debug, Error)]
pub enum PlatformError {
    #[error("file picker not supported on this platform")]
    UnsupportedPicker,
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("serialization error: {0}")]
    Serialization(#[from] serde_json::Error),
    #[error("identity error: {0}")]
    Identity(String),
    #[error("secure credential store error: {0}")]
    KeyStore(String),
}

#[cfg(windows)]
#[derive(Serialize, Deserialize)]
struct StoredCertOnly {
    cert_der: Vec<u8>,
}

/// Default application-private data directory (SQLite DB, cert metadata, staging).
pub fn app_data_dir() -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(base) = std::env::var_os("LOCALAPPDATA") {
            return PathBuf::from(base).join("LanXfer");
        }
    }
    #[cfg(not(windows))]
    {
        if let Some(base) = std::env::var_os("XDG_DATA_HOME") {
            return PathBuf::from(base).join("lanxfer");
        }
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home).join(".local/share/lanxfer");
        }
    }
    std::env::temp_dir().join("lanxfer-data")
}

/// Default destination directory for received files.
pub fn default_receive_dir() -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(profile) = std::env::var_os("USERPROFILE") {
            return PathBuf::from(profile).join("Downloads").join("LanXfer");
        }
    }
    #[cfg(not(windows))]
    {
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home).join("Downloads/LanXfer");
        }
    }
    std::env::temp_dir().join("lanxfer-received")
}

/// Human-friendly default device name.
pub fn default_device_name() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| format!("LanXfer-{}", std::env::consts::OS))
}

/// Load the persistent Ed25519 device identity or generate & store one.
/// On Windows, the private key is stored in **Windows Credential Manager** (DPAPI);
/// only the non-secret public certificate DER is written to `data_dir/identity_cert.json`.
pub fn load_or_create_identity(
    data_dir: &Path,
    device_name: &str,
) -> Result<DeviceIdentity, PlatformError> {
    std::fs::create_dir_all(data_dir)?;
    let cert_path = data_dir.join("identity_cert.json");

    #[cfg(windows)]
    {
        let entry = keyring::Entry::new(KEYRING_SERVICE, KEYRING_ACCOUNT)
            .map_err(|e| PlatformError::KeyStore(e.to_string()))?;
        if cert_path.exists()
            && let Ok(key_pkcs8_der) = entry.get_secret()
        {
            let bytes = std::fs::read(&cert_path)?;
            let stored: StoredCertOnly = serde_json::from_slice(&bytes)?;
            let fingerprint = fingerprint_of_cert(&stored.cert_der);
            return Ok(DeviceIdentity {
                cert_der: stored.cert_der,
                key_pkcs8_der,
                fingerprint,
            });
        }
        let id = DeviceIdentity::generate(device_name)
            .map_err(|e| PlatformError::Identity(e.to_string()))?;
        entry
            .set_secret(&id.key_pkcs8_der)
            .map_err(|e| PlatformError::KeyStore(e.to_string()))?;
        let cert_only = StoredCertOnly {
            cert_der: id.cert_der.clone(),
        };
        std::fs::write(&cert_path, serde_json::to_vec_pretty(&cert_only)?)?;
        // Remove legacy plaintext key file if it existed.
        let legacy = data_dir.join("identity.json");
        if legacy.exists() {
            let _ = std::fs::remove_file(legacy);
        }
        return Ok(id);
    }

    #[cfg(not(windows))]
    {
        #[derive(Serialize, Deserialize)]
        struct LegacyIdentity {
            cert_der: Vec<u8>,
            key_pkcs8_der: Vec<u8>,
        }
        let path = data_dir.join("identity.json");
        if path.exists() {
            let bytes = std::fs::read(&path)?;
            let stored: LegacyIdentity = serde_json::from_slice(&bytes)?;
            let fingerprint = fingerprint_of_cert(&stored.cert_der);
            return Ok(DeviceIdentity {
                cert_der: stored.cert_der,
                key_pkcs8_der: stored.key_pkcs8_der,
                fingerprint,
            });
        }
        let id = DeviceIdentity::generate(device_name)
            .map_err(|e| PlatformError::Identity(e.to_string()))?;
        let stored = LegacyIdentity {
            cert_der: id.cert_der.clone(),
            key_pkcs8_der: id.key_pkcs8_der.clone(),
        };
        std::fs::write(&path, serde_json::to_vec_pretty(&stored)?)?;
        let _ = cert_path;
        Ok(id)
    }
}

/// Open a native file picker and return selected files.
pub fn pick_files() -> Result<Vec<PathBuf>, PlatformError> {
    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    {
        Ok(rfd::FileDialog::new().pick_files().unwrap_or_default())
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    {
        Err(PlatformError::UnsupportedPicker)
    }
}

/// Open a native folder picker and return the chosen folder, if any.
pub fn pick_folder() -> Result<Option<PathBuf>, PlatformError> {
    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    {
        Ok(rfd::FileDialog::new().pick_folder())
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    {
        Err(PlatformError::UnsupportedPicker)
    }
}

/// Show a best-effort native OS toast notification (non-blocking, never panics).
pub fn notify_user(title: &str, body: &str) {
    #[cfg(windows)]
    {
        let title_owned = title.to_owned();
        let body_owned = body.to_owned();
        std::thread::spawn(move || {
            let _ = notify_rust::Notification::new()
                .appname("LanXfer")
                .summary(&title_owned)
                .body(&body_owned)
                .show();
        });
    }
    #[cfg(not(windows))]
    {
        let _ = (title, body);
    }
}
