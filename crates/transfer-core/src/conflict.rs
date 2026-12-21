use std::path::{Path, PathBuf};

/// Generate a non-colliding sibling path: `report.pdf` -> `report (1).pdf`, `report (2).pdf`, ...
pub fn keep_both_path(original: &Path) -> PathBuf {
    if !original.exists() {
        return original.to_path_buf();
    }
    let parent = original.parent().unwrap_or_else(|| Path::new("."));
    let stem = original
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_owned());
    let ext = original.extension().map(|e| e.to_string_lossy().into_owned());

    for n in 1u64..=100_000 {
        let candidate_name = match &ext {
            Some(e) if !e.is_empty() => format!("{stem} ({n}).{e}"),
            _ => format!("{stem} ({n})"),
        };
        let candidate = parent.join(candidate_name);
        if !candidate.exists() {
            return candidate;
        }
    }
    parent.join(format!("{stem} (copy)"))
}

/// Build the temporary staging `.part` path for a destination file.
pub fn part_path_for(final_path: &Path) -> PathBuf {
    final_path.with_extension(match final_path.extension() {
        Some(ext) => format!("{}.part", ext.to_string_lossy()),
        None => "part".to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_unique_keep_both_name() {
        let dir = std::env::temp_dir().join(format!(
            "lanxfer-conflict-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::create_dir_all(&dir);
        let p = dir.join("doc.txt");
        std::fs::write(&p, b"1").unwrap();
        let c1 = keep_both_path(&p);
        assert_eq!(c1.file_name().and_then(|s| s.to_str()), Some("doc (1).txt"));
        std::fs::write(&c1, b"2").unwrap();
        let c2 = keep_both_path(&p);
        assert_eq!(c2.file_name().and_then(|s| s.to_str()), Some("doc (2).txt"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
