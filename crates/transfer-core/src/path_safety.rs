use std::path::{Path, PathBuf};

use crate::{CoreError, Result};

const WINDOWS_RESERVED: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// Validate untrusted relative path components from a peer manifest and join onto `root`.
///
/// Rejects absolute paths, traversal (`..`), `.`, empty segments, null bytes, control chars,
/// drive-letter prefixes, path separators inside a component, trailing dots/spaces, and
/// Windows reserved device names.
pub fn safe_join(root: &Path, components: &[String]) -> Result<PathBuf> {
    if components.is_empty() {
        return Err(CoreError::InvalidPath("empty path components".into()));
    }
    if components.len() > 64 {
        return Err(CoreError::InvalidPath("path depth exceeds limit (64)".into()));
    }

    let mut out = root.to_path_buf();
    for seg in components {
        validate_component(seg)?;
        out.push(seg);
    }
    Ok(out)
}

pub fn validate_component(seg: &str) -> Result<()> {
    if seg.is_empty() {
        return Err(CoreError::InvalidPath("empty component".into()));
    }
    if seg == "." || seg == ".." {
        return Err(CoreError::InvalidPath(format!("traversal segment: {seg:?}")));
    }
    if seg.contains('/') || seg.contains('\\') || seg.contains('\0') {
        return Err(CoreError::InvalidPath(format!(
            "illegal separator or NUL in segment: {seg:?}"
        )));
    }
    if seg.chars().any(|c| c.is_control()) {
        return Err(CoreError::InvalidPath(format!(
            "control character in segment: {seg:?}"
        )));
    }
    if seg.ends_with('.') || seg.ends_with(' ') {
        return Err(CoreError::InvalidPath(format!(
            "trailing dot or space in segment: {seg:?}"
        )));
    }
    // Reject drive letter prefixes like "C:" or colon-bearing streams.
    if seg.contains(':') {
        return Err(CoreError::InvalidPath(format!(
            "colon not allowed in segment: {seg:?}"
        )));
    }
    let stem = seg.split('.').next().unwrap_or(seg).to_ascii_uppercase();
    if WINDOWS_RESERVED.contains(&stem.as_str()) {
        return Err(CoreError::InvalidPath(format!(
            "Windows reserved filename: {seg:?}"
        )));
    }
    Ok(())
}

/// Split a local relative path into validated UTF-8 components.
pub fn relative_components(rel: &Path) -> Result<Vec<String>> {
    if rel.is_absolute() {
        return Err(CoreError::InvalidPath(format!(
            "absolute path not allowed: {}",
            rel.display()
        )));
    }
    let mut parts = Vec::new();
    for comp in rel.components() {
        match comp {
            std::path::Component::Normal(os) => {
                let s = os.to_str().ok_or_else(|| {
                    CoreError::InvalidPath("non-UTF-8 path component".into())
                })?;
                validate_component(s)?;
                parts.push(s.to_owned());
            }
            _ => {
                return Err(CoreError::InvalidPath(format!(
                    "disallowed path component in {}",
                    rel.display()
                )));
            }
        }
    }
    if parts.is_empty() {
        return Err(CoreError::InvalidPath("empty relative path".into()));
    }
    Ok(parts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_normal_nested_path() {
        let p = safe_join(Path::new("/tmp/recv"), &["dir".into(), "sub".into(), "file.txt".into()]);
        assert!(p.is_ok());
    }

    #[test]
    fn rejects_traversal_and_reserved_names() {
        let root = Path::new("/tmp/recv");
        assert!(safe_join(root, &["..".into(), "etc".into(), "passwd".into()]).is_err());
        assert!(safe_join(root, &["C:".into(), "Windows".into()]).is_err());
        assert!(safe_join(root, &["CON.txt".into()]).is_err());
        assert!(safe_join(root, &["a/b".into()]).is_err());
        assert!(safe_join(root, &["trailing.".into()]).is_err());
        assert!(safe_join(root, &["nul\0byte".into()]).is_err());
    }
}
