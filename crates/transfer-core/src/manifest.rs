use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use serde::{Deserialize, Serialize};

use crate::config::EngineConfig;
use crate::path_safety::{relative_components, validate_component};
use crate::{CoreError, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryKind {
    File,
    Dir,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManifestEntry {
    pub entry_id: u64,
    pub kind: EntryKind,
    pub rel_path: Vec<String>,
    pub size_bytes: u64,
    pub mtime_ns: i64,
}

/// Summary collected during a bounded streaming walk of source files/folders.
#[derive(Debug, Clone, Default)]
pub struct ScanStats {
    pub total_entries: u64,
    pub total_files: u64,
    pub total_dirs: u64,
    pub total_bytes: u64,
    pub skipped_symlinks: u64,
}

/// Streamed entry paired with its absolute local source path (sender-side only).
#[derive(Debug, Clone)]
pub struct LocalManifestEntry {
    pub entry: ManifestEntry,
    pub abs_path: PathBuf,
}

fn mtime_ns_of(meta: &std::fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .and_then(|d| i64::try_from(d.as_nanos()).ok())
        .unwrap_or(0)
}

/// Walk a set of user-selected source paths (files and/or folders) iteratively without
/// loading an unbounded manifest into RAM.
///
/// - Skips symbolic links by default (`config.follow_symlinks == false`).
/// - Preserves empty directories as `EntryKind::Dir` entries.
/// - Detects case-insensitive relative path collisions (important for Windows/macOS).
/// - Enforces `max_total_entries` and `max_path_depth`.
pub fn scan_sources(
    sources: &[PathBuf],
    config: &EngineConfig,
    mut on_entry: impl FnMut(LocalManifestEntry) -> Result<()>,
) -> Result<ScanStats> {
    let mut stats = ScanStats::default();
    let mut next_id: u64 = 1;
    let mut seen_lower: HashSet<String> = HashSet::new();
    let mut seen_abs: HashSet<PathBuf> = HashSet::new();

    for src in sources {
        let abs_key = normalize_abs_key(src);
        let meta = std::fs::symlink_metadata(src)?;
        if meta.file_type().is_symlink() && !config.follow_symlinks {
            stats.skipped_symlinks += 1;
            continue;
        }
        let base_name = src
            .file_name()
            .ok_or_else(|| CoreError::InvalidPath(format!("missing name: {}", src.display())))?;
        let base_str = base_name
            .to_str()
            .ok_or_else(|| CoreError::InvalidPath("non-UTF-8 source name".into()))?;
        validate_component(base_str)?;

        if meta.is_file() {
            if !seen_abs.insert(abs_key) {
                continue;
            }
            let rel = vec![base_str.to_owned()];
            check_and_insert_collision(&mut seen_lower, &rel)?;
            check_entry_limit(stats.total_entries + 1, config.max_total_entries)?;
            let size = meta.len();
            let entry = LocalManifestEntry {
                entry: ManifestEntry {
                    entry_id: next_id,
                    kind: EntryKind::File,
                    rel_path: rel,
                    size_bytes: size,
                    mtime_ns: mtime_ns_of(&meta),
                },
                abs_path: src.clone(),
            };
            next_id += 1;
            stats.total_entries += 1;
            stats.total_files += 1;
            stats.total_bytes = stats.total_bytes.saturating_add(size);
            on_entry(entry)?;
        } else if meta.is_dir() {
            let parent = src.parent().unwrap_or_else(|| Path::new(""));
            let mut queue: VecDeque<PathBuf> = VecDeque::new();
            queue.push_back(src.clone());

            while let Some(dir_path) = queue.pop_front() {
                let rel_path = dir_path.strip_prefix(parent).map_err(|_| {
                    CoreError::InvalidPath(format!("strip_prefix failed for {}", dir_path.display()))
                })?;
                let rel_parts = relative_components(rel_path)?;
                if rel_parts.len() > config.max_path_depth {
                    return Err(CoreError::LimitExceeded(format!(
                        "path depth {} exceeds limit {}",
                        rel_parts.len(),
                        config.max_path_depth
                    )));
                }
                check_and_insert_collision(&mut seen_lower, &rel_parts)?;
                check_entry_limit(stats.total_entries + 1, config.max_total_entries)?;

                let dmeta = std::fs::symlink_metadata(&dir_path)?;
                let dir_entry = LocalManifestEntry {
                    entry: ManifestEntry {
                        entry_id: next_id,
                        kind: EntryKind::Dir,
                        rel_path: rel_parts,
                        size_bytes: 0,
                        mtime_ns: mtime_ns_of(&dmeta),
                    },
                    abs_path: dir_path.clone(),
                };
                next_id += 1;
                stats.total_entries += 1;
                stats.total_dirs += 1;
                on_entry(dir_entry)?;

                let read_dir = std::fs::read_dir(&dir_path)?;
                let mut children: Vec<PathBuf> = Vec::new();
                for item in read_dir {
                    let item = item?;
                    children.push(item.path());
                }
                children.sort();

                for child in children {
                    let cmeta = std::fs::symlink_metadata(&child)?;
                    if cmeta.file_type().is_symlink() && !config.follow_symlinks {
                        stats.skipped_symlinks += 1;
                        continue;
                    }
                    if cmeta.is_dir() {
                        queue.push_back(child);
                    } else if cmeta.is_file() {
                        if !seen_abs.insert(normalize_abs_key(&child)) {
                            continue;
                        }
                        let crel = child.strip_prefix(parent).map_err(|_| {
                            CoreError::InvalidPath(format!(
                                "strip_prefix failed for {}",
                                child.display()
                            ))
                        })?;
                        let cparts = relative_components(crel)?;
                        if cparts.len() > config.max_path_depth {
                            return Err(CoreError::LimitExceeded(format!(
                                "path depth {} exceeds limit {}",
                                cparts.len(),
                                config.max_path_depth
                            )));
                        }
                        check_and_insert_collision(&mut seen_lower, &cparts)?;
                        check_entry_limit(stats.total_entries + 1, config.max_total_entries)?;

                        let size = cmeta.len();
                        let entry = LocalManifestEntry {
                            entry: ManifestEntry {
                                entry_id: next_id,
                                kind: EntryKind::File,
                                rel_path: cparts,
                                size_bytes: size,
                                mtime_ns: mtime_ns_of(&cmeta),
                            },
                            abs_path: child,
                        };
                        next_id += 1;
                        stats.total_entries += 1;
                        stats.total_files += 1;
                        stats.total_bytes = stats.total_bytes.saturating_add(size);
                        on_entry(entry)?;
                    }
                }
            }
        }
    }

    Ok(stats)
}

fn check_entry_limit(count: u64, limit: u64) -> Result<()> {
    if count > limit {
        return Err(CoreError::LimitExceeded(format!(
            "entry count {count} exceeds configured limit {limit}"
        )));
    }
    Ok(())
}

fn normalize_abs_key(path: &Path) -> PathBuf {
    let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    if cfg!(windows) {
        PathBuf::from(resolved.to_string_lossy().to_lowercase())
    } else {
        resolved
    }
}

fn check_and_insert_collision(seen_lower: &mut HashSet<String>, rel_parts: &[String]) -> Result<()> {
    let key = rel_parts.join("/").to_lowercase();
    if !seen_lower.insert(key.clone()) {
        return Err(CoreError::Conflict(format!(
            "case-insensitive path collision detected: {key}"
        )));
    }
    Ok(())
}
