//! Shared filesystem, atomic JSON persistence, and safe path/filename utilities.

use crate::error::{GehiError, Result};
use serde::Serialize;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use tempfile::NamedTempFile;

/// Ensures `path`'s parent directory exists and returns it (or `"."` if `path` has no parent).
pub fn ensure_parent_dir(path: &Path) -> Result<PathBuf> {
    match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => {
            std::fs::create_dir_all(p).map_err(|e| {
                GehiError::io(format!(
                    "Failed to create parent directory '{}': {e}",
                    p.display()
                ))
            })?;
            Ok(p.to_path_buf())
        }
        _ => Ok(PathBuf::from(".")),
    }
}

/// Atomically writes pretty-printed JSON to `path` via `NamedTempFile` + `sync_all` + persist.
///
/// When `overwrite` is `false`, uses `persist_noclobber` and returns `ErrorCode::Io` if the target
/// already exists.
pub fn write_json_atomic<T: Serialize>(path: &Path, value: &T, overwrite: bool) -> Result<()> {
    let parent = ensure_parent_dir(path)?;
    let payload = serde_json::to_vec_pretty(value).map_err(|e| {
        GehiError::io(format!(
            "Failed to serialize JSON '{}': {e}",
            path.display()
        ))
    })?;
    let mut tmp = NamedTempFile::new_in(&parent)?;
    tmp.write_all(&payload)?;
    tmp.as_file().sync_all()?;
    if overwrite {
        tmp.persist(path).map_err(|e| {
            GehiError::io(format!(
                "Failed to persist JSON file '{}': {}",
                path.display(),
                e.error
            ))
        })?;
    } else {
        tmp.persist_noclobber(path).map_err(|e| {
            GehiError::io(format!(
                "Failed to persist JSON file '{}' without overwrite: {}",
                path.display(),
                e.error
            ))
        })?;
    }
    Ok(())
}

/// Validates that a user-supplied relative output template cannot escape the target directory
/// (rejecting empty strings, NUL bytes, leading slashes, absolute prefixes, or `..` components).
pub fn validate_relative_template(template: &str) -> Result<()> {
    let trimmed = template.trim();
    if trimmed.is_empty() {
        return Err(GehiError::invalid_input("format_template cannot be empty"));
    }
    if trimmed.contains('\0') {
        return Err(GehiError::invalid_input(
            "format_template cannot contain NUL bytes",
        ));
    }
    if trimmed.starts_with('/') || trimmed.starts_with('\\') {
        return Err(GehiError::invalid_input(
            "format_template must be a relative path",
        ));
    }
    for comp in Path::new(trimmed).components() {
        match comp {
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(GehiError::invalid_input(format!(
                    "Unsafe path component in format_template '{trimmed}': path traversal and absolute paths are forbidden"
                )));
            }
            Component::CurDir | Component::Normal(_) => {}
        }
    }
    Ok(())
}

/// Sanitizes an arbitrary identifier into a safe filename component (`[A-Za-z0-9._-]`),
/// returning `fallback` if the cleaned result would be empty.
pub fn sanitize_filename_component(raw: &str, fallback: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        fallback.to_owned()
    } else {
        cleaned
    }
}
