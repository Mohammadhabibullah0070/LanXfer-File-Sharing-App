//! Platform abstractions (Phase 2 feasibility spike: desktop file/folder pickers).

use std::path::PathBuf;

use thiserror::Error;

#[derive(Debug, Error)]
pub enum PlatformError {
    #[error("file picker not supported on this platform")]
    UnsupportedPicker,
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
