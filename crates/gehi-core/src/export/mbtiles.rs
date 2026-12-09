use crate::error::{GehiError, Result};
use crate::tile::MAX_LEVEL;
use rusqlite::{Connection, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use tempfile::{Builder, TempPath};

/// Converts an XYZ slippy-map tile row (`xyz_y`, increasing southward from north) into an MBTiles
/// TMS tile row (`tms_y`, increasing northward from south): `tms_y = (2^zoom - 1) - xyz_y`.
#[inline]
pub fn xyz_y_to_tms_y(zoom: u8, xyz_y: u32) -> Result<u32> {
    if zoom > MAX_LEVEL {
        return Err(GehiError::invalid_input(format!(
            "Zoom level {zoom} exceeds MAX_LEVEL ({MAX_LEVEL})"
        )));
    }
    let max_idx = (1u64 << zoom) - 1;
    if u64::from(xyz_y) > max_idx {
        return Err(GehiError::invalid_input(format!(
            "XYZ tile row {xyz_y} out of range [0, {max_idx}] at zoom {zoom}"
        )));
    }
    Ok((max_idx - u64::from(xyz_y)) as u32)
}

/// Converts an XYZ Web Mercator tile `(z, x, xyz_y)` to its WGS84 `(west, south, east, north)` bounds.
fn xyz_tile_wgs84_bounds(zoom: u8, x: u32, xyz_y: u32) -> (f64, f64, f64, f64) {
    let n = (1u64 << zoom) as f64;
    let west = (f64::from(x) / n) * 360.0 - 180.0;
    let east = (f64::from(x + 1) / n) * 360.0 - 180.0;
    let north = (std::f64::consts::PI * (1.0 - 2.0 * f64::from(xyz_y) / n))
        .sinh()
        .atan()
        .to_degrees();
    let south = (std::f64::consts::PI * (1.0 - 2.0 * f64::from(xyz_y + 1) / n))
        .sinh()
        .atan()
        .to_degrees();
    (west, south, east, north)
}

/// Metadata options for an MBTiles 1.3 archive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MbtilesOptions {
    pub name: String,
    /// Image tile format (`"jpg"` or `"png"`). When `None`, auto-detected from the first tile's magic bytes.
    pub format: Option<String>,
    pub description: Option<String>,
    pub overwrite: bool,
}

impl Default for MbtilesOptions {
    fn default() -> Self {
        Self {
            name: "gehi_imagery".to_string(),
            format: None,
            description: None,
            overwrite: false,
        }
    }
}

/// Final summary returned by [`MbtilesWriter::finish`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MbtilesWriteReport {
    pub path: PathBuf,
    pub format: String,
    pub minzoom: u8,
    pub maxzoom: u8,
    pub bounds: [f64; 4],
    pub total_tiles: usize,
    pub bytes_written: u64,
}

/// MBTiles 1.3 lossless tile writer backed by bundled `rusqlite`.
pub struct MbtilesWriter {
    path: PathBuf,
    // `conn` is always dropped before `temp_path` (both in `finish` and in `Drop`)
    // so SQLite releases its file handle before the temp file is renamed or deleted on Windows.
    conn: Option<Connection>,
    temp_path: Option<TempPath>,
    options: MbtilesOptions,
    detected_format: Option<String>,
    minzoom: Option<u8>,
    maxzoom: Option<u8>,
    min_lon: f64,
    min_lat: f64,
    max_lon: f64,
    max_lat: f64,
    total_tiles: usize,
}

impl Drop for MbtilesWriter {
    fn drop(&mut self) {
        drop(self.conn.take());
        drop(self.temp_path.take());
    }
}

impl MbtilesWriter {
    /// Creates a new MBTiles 1.3 database at `path`.
    ///
    /// Builds the SQLite database in a sibling temporary file with high-speed in-memory
    /// journaling (`PRAGMA journal_mode = MEMORY; synchronous = OFF; page_size = 8192`) and
    /// atomically swaps it into `path` on [`Self::finish`]. If dropped before [`Self::finish`],
    /// the temporary file is deleted and any pre-existing target file is left untouched.
    pub fn create(path: impl AsRef<Path>, options: MbtilesOptions) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        if !options.overwrite && path.exists() {
            return Err(GehiError::io(format!(
                "MBTiles output already exists: '{}' (pass overwrite=true to replace)",
                path.display()
            )));
        }

        let parent = match path.parent() {
            Some(p) if !p.as_os_str().is_empty() => {
                std::fs::create_dir_all(p)?;
                p
            }
            _ => Path::new("."),
        };

        let file_stem = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("output.mbtiles");
        let temp_path = Builder::new()
            .prefix(&format!(".{file_stem}.gehi-tmp-"))
            .suffix(".tmp")
            .tempfile_in(parent)
            .map_err(|e| {
                GehiError::io(format!(
                    "Failed to create temporary MBTiles in '{}': {e}",
                    parent.display()
                ))
            })?
            .into_temp_path();

        let conn = Connection::open(&temp_path).map_err(|e| {
            GehiError::io(format!(
                "Failed to open temporary MBTiles '{}': {e}",
                temp_path.display()
            ))
        })?;

        // `page_size` MUST be set before any tables are created.
        conn.execute_batch(
            "PRAGMA page_size = 8192;
             PRAGMA journal_mode = MEMORY;
             PRAGMA synchronous = OFF;
             PRAGMA temp_store = MEMORY;
             PRAGMA locking_mode = EXCLUSIVE;
             CREATE TABLE IF NOT EXISTS metadata (
                 name TEXT PRIMARY KEY,
                 value TEXT
             );
             CREATE TABLE IF NOT EXISTS tiles (
                 zoom_level INTEGER NOT NULL,
                 tile_column INTEGER NOT NULL,
                 tile_row INTEGER NOT NULL,
                 tile_data BLOB NOT NULL
             );
             CREATE UNIQUE INDEX IF NOT EXISTS tile_index
                 ON tiles (zoom_level, tile_column, tile_row);",
        )
        .map_err(|e| GehiError::io(format!("Failed to initialize MBTiles schema: {e}")))?;

        Ok(Self {
            path,
            conn: Some(conn),
            temp_path: Some(temp_path),
            options,
            detected_format: None,
            minzoom: None,
            maxzoom: None,
            min_lon: f64::INFINITY,
            min_lat: f64::INFINITY,
            max_lon: f64::NEG_INFINITY,
            max_lat: f64::NEG_INFINITY,
            total_tiles: 0,
        })
    }

    /// Inserts a batch of XYZ tiles `(col, xyz_y, raw_bytes)` at `zoom` into the MBTiles archive,
    /// applying the standard TMS Y-flip (`tms_y = (2^zoom - 1) - xyz_y`).
    pub fn add_tiles(&mut self, zoom: u8, tiles: &[(u32, u32, &[u8])]) -> Result<usize> {
        if zoom > MAX_LEVEL {
            return Err(GehiError::invalid_input(format!(
                "Zoom level {zoom} exceeds MAX_LEVEL ({MAX_LEVEL})"
            )));
        }
        if tiles.is_empty() {
            return Ok(0);
        }

        let max_idx = (1u64 << zoom) - 1;
        let conn = self
            .conn
            .as_mut()
            .ok_or_else(|| GehiError::io("MBTiles writer is already closed"))?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| GehiError::io(format!("Failed to begin MBTiles transaction: {e}")))?;

        {
            let mut stmt = tx
                .prepare(
                    "INSERT OR REPLACE INTO tiles (zoom_level, tile_column, tile_row, tile_data)
                     VALUES (?1, ?2, ?3, ?4)",
                )
                .map_err(|e| {
                    GehiError::io(format!("Failed to prepare MBTiles insert statement: {e}"))
                })?;

            for &(col, xyz_y, data) in tiles {
                if u64::from(col) > max_idx {
                    return Err(GehiError::invalid_input(format!(
                        "MBTiles column {col} out of range [0, {max_idx}] at zoom {zoom}"
                    )));
                }
                if data.is_empty() {
                    return Err(GehiError::invalid_input(format!(
                        "MBTiles tile ({col}, {xyz_y}) at zoom {zoom} has empty payload"
                    )));
                }
                if self.detected_format.is_none() {
                    self.detected_format = detect_tile_format(data).map(ToString::to_string);
                }

                let tms_y = xyz_y_to_tms_y(zoom, xyz_y)?;
                stmt.execute(params![
                    i64::from(zoom),
                    i64::from(col),
                    i64::from(tms_y),
                    data
                ])
                .map_err(|e| {
                    GehiError::io(format!(
                        "Failed to insert MBTiles tile ({zoom}/{col}/{xyz_y}): {e}"
                    ))
                })?;

                let (w, s, e, n) = xyz_tile_wgs84_bounds(zoom, col, xyz_y);
                self.min_lon = self.min_lon.min(w);
                self.min_lat = self.min_lat.min(s);
                self.max_lon = self.max_lon.max(e);
                self.max_lat = self.max_lat.max(n);
            }
        }

        tx.commit()
            .map_err(|e| GehiError::io(format!("Failed to commit MBTiles batch: {e}")))?;

        self.minzoom = Some(self.minzoom.map_or(zoom, |m| m.min(zoom)));
        self.maxzoom = Some(self.maxzoom.map_or(zoom, |m| m.max(zoom)));
        self.total_tiles += tiles.len();

        Ok(tiles.len())
    }

    /// Writes MBTiles 1.3 `metadata` rows, closes the SQLite database cleanly, and atomically
    /// swaps the temporary file into the target `.mbtiles` path.
    pub fn finish(mut self) -> Result<MbtilesWriteReport> {
        if self.total_tiles == 0 {
            return Err(GehiError::invalid_input(
                "Cannot finalize MBTiles archive with 0 tiles",
            ));
        }

        let format = self
            .options
            .format
            .clone()
            .or(self.detected_format.clone())
            .unwrap_or_else(|| "jpg".to_string());
        let minzoom = self.minzoom.unwrap_or(0);
        let maxzoom = self.maxzoom.unwrap_or(0);
        let bounds = [self.min_lon, self.min_lat, self.max_lon, self.max_lat];
        let bounds_str = format!(
            "{:.8},{:.8},{:.8},{:.8}",
            bounds[0], bounds[1], bounds[2], bounds[3]
        );
        let center_lon = 0.5 * (bounds[0] + bounds[2]);
        let center_lat = 0.5 * (bounds[1] + bounds[3]);
        let center_str = format!("{center_lon:.8},{center_lat:.8},{maxzoom}");

        let mut meta_rows: Vec<(&str, String)> = vec![
            ("name", self.options.name.clone()),
            ("format", format.clone()),
            ("bounds", bounds_str),
            ("center", center_str),
            ("minzoom", minzoom.to_string()),
            ("maxzoom", maxzoom.to_string()),
            ("type", "baselayer".to_string()),
            ("version", "1.3".to_string()),
        ];
        if let Some(desc) = &self.options.description {
            meta_rows.push(("description", desc.clone()));
        }

        let conn = self
            .conn
            .take()
            .ok_or_else(|| GehiError::io("MBTiles writer is already closed"))?;
        {
            let mut stmt = conn
                .prepare("INSERT OR REPLACE INTO metadata (name, value) VALUES (?1, ?2)")
                .map_err(|e| {
                    GehiError::io(format!("Failed to prepare MBTiles metadata insert: {e}"))
                })?;
            for (k, v) in meta_rows {
                stmt.execute(params![k, v]).map_err(|e| {
                    GehiError::io(format!("Failed to write MBTiles metadata '{k}': {e}"))
                })?;
            }
        }

        conn.close().map_err(|(_, e)| {
            GehiError::io(format!(
                "Failed to close temporary MBTiles '{}': {e}",
                self.path.display()
            ))
        })?;

        let temp_path = self
            .temp_path
            .take()
            .ok_or_else(|| GehiError::io("MBTiles temporary file already finalized"))?;

        let persist_res = if self.options.overwrite {
            temp_path.persist(&self.path)
        } else {
            temp_path.persist_noclobber(&self.path)
        };
        persist_res.map_err(|e| {
            GehiError::io(format!(
                "Failed to atomically finalize MBTiles '{}': {}",
                self.path.display(),
                e.error
            ))
        })?;

        let bytes_written = std::fs::metadata(&self.path).map(|m| m.len()).unwrap_or(0);

        Ok(MbtilesWriteReport {
            path: self.path.clone(),
            format,
            minzoom,
            maxzoom,
            bounds,
            total_tiles: self.total_tiles,
            bytes_written,
        })
    }
}

fn detect_tile_format(data: &[u8]) -> Option<&'static str> {
    if data.len() >= 8 && data[..8] == [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A] {
        Some("png")
    } else if data.len() >= 3 && data[0] == 0xFF && data[1] == 0xD8 && data[2] == 0xFF {
        Some("jpg")
    } else if data.len() >= 12 && &data[0..4] == b"RIFF" && &data[8..12] == b"WEBP" {
        Some("webp")
    } else {
        None
    }
}
