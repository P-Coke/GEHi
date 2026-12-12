//! Unified discovery and CLI safety helpers for optional external GDAL/OGR binaries
//! (`gdalwarp`, `gdalinfo`, `gdal_translate`, `gdaladdo`, `ogr2ogr`).

use crate::error::{GehiError, Result};
use std::path::{Path, PathBuf};

/// Returns the platform executable filename for a GDAL/OGR tool (`.exe` on Windows).
fn exe_filename(base_name: &str) -> String {
    if cfg!(windows) && !base_name.to_ascii_lowercase().ends_with(".exe") {
        format!("{base_name}.exe")
    } else {
        base_name.to_owned()
    }
}

/// Discovers an external GDAL/OGR binary using deterministic precedence:
/// 1. `explicit_bin` (if provided, must exist as a file — never falls back silently)
/// 2. Sibling directory of `sibling_of` (e.g. `gdalinfo` next to an explicit `gdalwarp`)
/// 3. `env_var` (if provided and non-empty, e.g. `GDALWARP_BIN`, `OGR2OGR_BIN`)
/// 4. `GEHI_TEST_GDAL_BIN` directory override (if set)
/// 5. `PATH` entries
/// 6. `CONDA_PREFIX` (`Library/bin` and `bin`)
pub fn discover_tool(
    env_var: Option<&str>,
    base_name: &str,
    explicit_bin: Option<&Path>,
    sibling_of: Option<&Path>,
) -> Option<PathBuf> {
    if let Some(p) = explicit_bin {
        return p.is_file().then(|| p.to_path_buf());
    }

    let exe_name = exe_filename(base_name);

    if let Some(sib) = sibling_of
        && let Some(dir) = sib.parent()
    {
        let candidate = dir.join(&exe_name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }

    if let Some(var) = env_var
        && let Some(env_bin) = std::env::var_os(var)
        && !env_bin.is_empty()
    {
        let candidate = PathBuf::from(env_bin);
        if candidate.is_file() {
            return Some(candidate);
        }
    }

    if let Some(test_dir) = std::env::var_os("GEHI_TEST_GDAL_BIN")
        && !test_dir.is_empty()
    {
        let candidate = PathBuf::from(test_dir).join(&exe_name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }

    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join(&exe_name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    if let Some(conda_prefix) = std::env::var_os("CONDA_PREFIX") {
        let base = PathBuf::from(conda_prefix);
        for rel in [
            Path::new("Library").join("bin").join(&exe_name),
            Path::new("bin").join(&exe_name),
        ] {
            let candidate = base.join(rel);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    None
}

/// Discovers an external `gdalwarp` binary from `explicit_bin`, `GDALWARP_BIN`, `PATH`, or `CONDA_PREFIX`.
pub fn discover_gdalwarp(explicit_bin: Option<&Path>) -> Option<PathBuf> {
    discover_tool(Some("GDALWARP_BIN"), "gdalwarp", explicit_bin, None)
}

/// Discovers an external `gdalinfo` binary (preferring a sibling of `sibling_of`, e.g. `gdalwarp`).
pub fn discover_gdalinfo(sibling_of: Option<&Path>) -> Option<PathBuf> {
    discover_tool(Some("GDALINFO_BIN"), "gdalinfo", None, sibling_of)
}

/// Discovers an external `gdal_translate` binary from `explicit_bin`, `GDAL_TRANSLATE_BIN`, `PATH`, or `CONDA_PREFIX`.
pub fn discover_gdal_translate(explicit_bin: Option<&Path>) -> Option<PathBuf> {
    discover_tool(
        Some("GDAL_TRANSLATE_BIN"),
        "gdal_translate",
        explicit_bin,
        None,
    )
}

/// Discovers an external `gdaladdo` binary from `explicit_bin`, `GDALADDO_BIN`, `PATH`, or `CONDA_PREFIX`.
pub fn discover_gdaladdo(explicit_bin: Option<&Path>) -> Option<PathBuf> {
    discover_tool(Some("GDALADDO_BIN"), "gdaladdo", explicit_bin, None)
}

/// Discovers an external `ogr2ogr` binary from `explicit_bin`, `OGR2OGR_BIN`, `PATH`, or `CONDA_PREFIX`.
pub fn discover_ogr2ogr(explicit_bin: Option<&Path>) -> Option<PathBuf> {
    discover_tool(Some("OGR2OGR_BIN"), "ogr2ogr", explicit_bin, None)
}

/// Rejects paths starting with `-` (or whose filename starts with `-`) to prevent CLI flag injection.
pub fn validate_safe_cli_path(path: &Path, label: &str) -> Result<()> {
    let raw = path.to_string_lossy();
    if raw.starts_with('-')
        || path
            .file_name()
            .is_some_and(|n| n.to_string_lossy().starts_with('-'))
    {
        return Err(GehiError::invalid_input(format!(
            "Invalid {label} path '{}': paths starting with '-' are rejected for CLI safety",
            path.display()
        )));
    }
    Ok(())
}
