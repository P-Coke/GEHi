use crate::error::{GehiError, Result};
use crate::tile::MAX_LEVEL;
use rusqlite::{Connection, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use tempfile::{Builder, TempPath};

/// OGC GeoPackage 1.2 SQLite application_id (`0x47504B47` = `"GPKG"`).
const GPKG_APPLICATION_ID: i32 = 1_196_444_487;
/// OGC GeoPackage 1.2.0 user_version (`10200`).
const GPKG_USER_VERSION: i32 = 10_200;
/// Half-world extent in meters for EPSG:3857 Web Mercator.
pub const WEB_MERCATOR_HALF_WORLD_M: f64 = 20_037_508.342_789_244;

const WKT_EPSG_4326: &str = r#"GEOGCS["WGS 84",DATUM["WGS_1984",SPHEROID["WGS 84",6378137,298.257223563,AUTHORITY["EPSG","7030"]],AUTHORITY["EPSG","6326"]],PRIMEM["Greenwich",0,AUTHORITY["EPSG","8901"]],UNIT["degree",0.0174532925199433,AUTHORITY["EPSG","9122"]],AXIS["Latitude",NORTH],AXIS["Longitude",EAST],AUTHORITY["EPSG","4326"]]"#;

const WKT_EPSG_3857: &str = r#"PROJCS["WGS 84 / Pseudo-Mercator",GEOGCS["WGS 84",DATUM["WGS_1984",SPHEROID["WGS 84",6378137,298.257223563,AUTHORITY["EPSG","7030"]],AUTHORITY["EPSG","6326"]],PRIMEM["Greenwich",0,AUTHORITY["EPSG","8901"]],UNIT["degree",0.0174532925199433,AUTHORITY["EPSG","9122"]],AUTHORITY["EPSG","4326"]],PROJECTION["Mercator_1SP"],PARAMETER["central_meridian",0],PARAMETER["scale_factor",1],PARAMETER["false_easting",0],PARAMETER["false_northing",0],UNIT["metre",1,AUTHORITY["EPSG","9001"]],AXIS["Easting",EAST],AXIS["Northing",NORTH],EXTENSION["PROJ4","+proj=merc +a=6378137 +b=6378137 +lat_ts=0 +lon_0=0 +x_0=0 +y_0=0 +k=1 +units=m +nadgrids=@null +wktext +no_defs"],AUTHORITY["EPSG","3857"]]"#;

/// Tile matrix CRS supported by [`GpkgRasterWriter`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum GpkgTileCrs {
    /// Google Earth Keyhole Plate Carrée (`EPSG:4326`, 360° × 360° square matrix `[-180, 180]^2`).
    Epsg4326Keyhole,
    /// Standard Slippy Map / Esri Wayback Web Mercator (`EPSG:3857`, `[-20037508.342789244, 20037508.342789244]^2`).
    Epsg3857WebMercator,
}

impl GpkgTileCrs {
    pub const fn srs_id(self) -> i32 {
        match self {
            Self::Epsg4326Keyhole => 4326,
            Self::Epsg3857WebMercator => 3857,
        }
    }

    /// Matrix set bounds `(min_x, min_y, max_x, max_y)` in CRS units.
    pub const fn matrix_bounds(self) -> (f64, f64, f64, f64) {
        match self {
            Self::Epsg4326Keyhole => (-180.0, -180.0, 180.0, 180.0),
            Self::Epsg3857WebMercator => (
                -WEB_MERCATOR_HALF_WORLD_M,
                -WEB_MERCATOR_HALF_WORLD_M,
                WEB_MERCATOR_HALF_WORLD_M,
                WEB_MERCATOR_HALF_WORLD_M,
            ),
        }
    }

    /// Full span of one world matrix axis in CRS units.
    pub const fn world_span(self) -> f64 {
        match self {
            Self::Epsg4326Keyhole => 360.0,
            Self::Epsg3857WebMercator => 2.0 * WEB_MERCATOR_HALF_WORLD_M,
        }
    }
}

/// Sanitizes an arbitrary label into a valid SQLite/GeoPackage raster table name
/// (`[A-Za-z_][A-Za-z0-9_]*`, max 128 bytes).
pub fn sanitize_gpkg_table_name(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 4);
    for c in raw.chars() {
        if c.is_ascii_alphanumeric() || c == '_' {
            out.push(c);
        } else {
            out.push('_');
        }
    }
    let prefixed = if out.is_empty() || out.as_bytes()[0].is_ascii_digit() {
        format!("img_{out}")
    } else {
        out
    };
    if prefixed.len() > 128 {
        prefixed[..128].to_owned()
    } else {
        prefixed
    }
}

/// Converts a Keyhole row (increasing northward) at `zoom` to an OGC GeoPackage tile row
/// (increasing southward from north): `tile_row_from_north = (2^zoom - 1) - keyhole_row`.
#[inline]
pub fn keyhole_row_to_gpkg_row(zoom: u8, keyhole_row: u32) -> Result<u32> {
    if zoom > MAX_LEVEL {
        return Err(GehiError::invalid_input(format!(
            "Zoom level {zoom} exceeds MAX_LEVEL ({MAX_LEVEL})"
        )));
    }
    let max_idx = (1u64 << zoom) - 1;
    if u64::from(keyhole_row) > max_idx {
        return Err(GehiError::invalid_input(format!(
            "Keyhole row {keyhole_row} out of range [0, {max_idx}] at zoom {zoom}"
        )));
    }
    Ok((max_idx - u64::from(keyhole_row)) as u32)
}

/// Summary for one historical raster layer written into a GeoPackage.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GpkgLayerReport {
    pub table_name: String,
    pub srs_id: i32,
    pub zoom: u8,
    pub tiles_written: usize,
    pub min_x: f64,
    pub min_y: f64,
    pub max_x: f64,
    pub max_y: f64,
}

/// Final summary returned by [`GpkgRasterWriter::finish`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GpkgWriteReport {
    pub path: PathBuf,
    pub layers: Vec<GpkgLayerReport>,
    pub total_tiles: usize,
    pub bytes_written: u64,
}

/// Lossless OGC GeoPackage 1.2 multi-temporal raster tile writer.
///
/// Stores raw JPEG/PNG tile bytes directly as SQLite BLOBs with **zero decode and zero re-encode**.
/// Multiple historical dates (layers) can be added to a single `.gpkg` file via [`Self::add_layer`],
/// and each layer is exposed as a standard GDAL/QGIS GeoPackage raster subdataset.
pub struct GpkgRasterWriter {
    path: PathBuf,
    overwrite: bool,
    // `conn` is always dropped before `temp_path` (both in `finish` and in `Drop`)
    // so SQLite releases its file handle before the temp file is renamed or deleted on Windows.
    conn: Option<Connection>,
    temp_path: Option<TempPath>,
    layers: Vec<GpkgLayerReport>,
}

impl Drop for GpkgRasterWriter {
    fn drop(&mut self) {
        drop(self.conn.take());
        drop(self.temp_path.take());
    }
}

impl GpkgRasterWriter {
    /// Creates or opens an OGC GeoPackage 1.2 file for writing raster tile layers.
    ///
    /// Builds the SQLite database in a sibling temporary file with high-speed in-memory
    /// journaling (`PRAGMA journal_mode = MEMORY; synchronous = OFF; page_size = 8192`) and
    /// atomically swaps it into `path` on [`Self::finish`]. If dropped before [`Self::finish`],
    /// the temporary file is deleted and any pre-existing target file is left untouched.
    ///
    /// When `overwrite == false` and `path` already exists, returns [`crate::ErrorCode::Io`].
    pub fn create(path: impl AsRef<Path>, overwrite: bool) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        if !overwrite && path.exists() {
            return Err(GehiError::io(format!(
                "GeoPackage output already exists: '{}' (pass overwrite=true to replace)",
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
            .unwrap_or("output.gpkg");
        let temp_path = Builder::new()
            .prefix(&format!(".{file_stem}.gehi-tmp-"))
            .suffix(".tmp")
            .tempfile_in(parent)
            .map_err(|e| {
                GehiError::io(format!(
                    "Failed to create temporary GeoPackage in '{}': {e}",
                    parent.display()
                ))
            })?
            .into_temp_path();

        let conn = Connection::open(&temp_path).map_err(|e| {
            GehiError::io(format!(
                "Failed to open temporary GeoPackage '{}': {e}",
                temp_path.display()
            ))
        })?;

        // `page_size` MUST be set before any page is written (before application_id/tables).
        conn.execute_batch(&format!(
            "PRAGMA page_size = 8192;
             PRAGMA journal_mode = MEMORY;
             PRAGMA synchronous = OFF;
             PRAGMA temp_store = MEMORY;
             PRAGMA locking_mode = EXCLUSIVE;
             PRAGMA application_id = {GPKG_APPLICATION_ID};
             PRAGMA user_version = {GPKG_USER_VERSION};
             PRAGMA foreign_keys = ON;"
        ))
        .map_err(|e| GehiError::io(format!("Failed to initialize GeoPackage PRAGMAs: {e}")))?;

        init_gpkg_core_tables(&conn)?;

        Ok(Self {
            path,
            overwrite,
            conn: Some(conn),
            temp_path: Some(temp_path),
            layers: Vec::new(),
        })
    }

    /// Adds a lossless raster tile layer (e.g. one historical date) to this GeoPackage in a single
    /// SQLite transaction.
    ///
    /// Each entry in `tiles` is `(tile_column, tile_row_from_north, raw_jpeg_or_png_bytes)`.
    /// For Google Earth Keyhole tiles (where row increases northward), convert `keyhole_row` via
    /// [`keyhole_row_to_gpkg_row`].
    pub fn add_layer(
        &mut self,
        table_name: &str,
        crs: GpkgTileCrs,
        zoom: u8,
        tiles: &[(u32, u32, &[u8])],
    ) -> Result<GpkgLayerReport> {
        validate_table_name(table_name)?;
        if zoom > MAX_LEVEL {
            return Err(GehiError::invalid_input(format!(
                "Zoom level {zoom} exceeds MAX_LEVEL ({MAX_LEVEL})"
            )));
        }
        if tiles.is_empty() {
            return Err(GehiError::invalid_input(format!(
                "Cannot write empty tile layer '{table_name}' into GeoPackage"
            )));
        }

        let matrix_dim = 1u64 << zoom;
        let tile_size = 256u32;
        let (mat_min_x, mat_min_y, mat_max_x, mat_max_y) = crs.matrix_bounds();
        let world_span = crs.world_span();
        let tile_span = world_span / (matrix_dim as f64);
        let pixel_size = tile_span / f64::from(tile_size);

        let mut min_x = f64::INFINITY;
        let mut min_y = f64::INFINITY;
        let mut max_x = f64::NEG_INFINITY;
        let mut max_y = f64::NEG_INFINITY;

        for &(col, row, data) in tiles {
            if u64::from(col) >= matrix_dim || u64::from(row) >= matrix_dim {
                return Err(GehiError::invalid_input(format!(
                    "Tile ({col}, {row}) out of range [0, {matrix_dim}) at zoom {zoom}"
                )));
            }
            if data.is_empty() {
                return Err(GehiError::invalid_input(format!(
                    "Tile ({col}, {row}) has empty byte payload"
                )));
            }
            let tx0 = mat_min_x + f64::from(col) * tile_span;
            let tx1 = tx0 + tile_span;
            let ty1 = mat_max_y - f64::from(row) * tile_span;
            let ty0 = ty1 - tile_span;
            min_x = min_x.min(tx0);
            max_x = max_x.max(tx1);
            min_y = min_y.min(ty0);
            max_y = max_y.max(ty1);
        }

        // Clamp geographic content bounds to valid latitude [-90, 90] for GDAL/QGIS friendliness.
        if matches!(crs, GpkgTileCrs::Epsg4326Keyhole) {
            min_y = min_y.max(-90.0);
            max_y = max_y.min(90.0);
        }

        let srs_id = crs.srs_id();
        let quoted_table = quote_ident(table_name);

        let conn = self
            .conn
            .as_mut()
            .ok_or_else(|| GehiError::io("GeoPackage writer is already closed"))?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| {
                GehiError::io(format!(
                    "Failed to begin GeoPackage transaction for '{table_name}': {e}"
                ))
            })?;

        tx.execute_batch(&format!(
            "CREATE TABLE IF NOT EXISTS {quoted_table} (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                zoom_level INTEGER NOT NULL,
                tile_column INTEGER NOT NULL,
                tile_row INTEGER NOT NULL,
                tile_data BLOB NOT NULL,
                UNIQUE (zoom_level, tile_column, tile_row)
            );"
        ))
        .map_err(|e| {
            GehiError::io(format!(
                "Failed to create GeoPackage tile table '{table_name}': {e}"
            ))
        })?;

        tx.execute(
            "INSERT INTO gpkg_contents (table_name, data_type, identifier, description, min_x, min_y, max_x, max_y, srs_id)
             VALUES (?1, 'tiles', ?1, '', ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(table_name) DO UPDATE SET
                 min_x = MIN(gpkg_contents.min_x, excluded.min_x),
                 min_y = MIN(gpkg_contents.min_y, excluded.min_y),
                 max_x = MAX(gpkg_contents.max_x, excluded.max_x),
                 max_y = MAX(gpkg_contents.max_y, excluded.max_y),
                 last_change = strftime('%Y-%m-%dT%H:%M:%fZ','now')",
            params![table_name, min_x, min_y, max_x, max_y, srs_id],
        )
        .map_err(|e| {
            GehiError::io(format!(
                "Failed to register '{table_name}' in gpkg_contents: {e}"
            ))
        })?;

        tx.execute(
            "INSERT OR IGNORE INTO gpkg_tile_matrix_set (table_name, srs_id, min_x, min_y, max_x, max_y)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![table_name, srs_id, mat_min_x, mat_min_y, mat_max_x, mat_max_y],
        )
        .map_err(|e| {
            GehiError::io(format!(
                "Failed to register '{table_name}' in gpkg_tile_matrix_set: {e}"
            ))
        })?;

        tx.execute(
            "INSERT OR REPLACE INTO gpkg_tile_matrix
                (table_name, zoom_level, matrix_width, matrix_height, tile_width, tile_height, pixel_x_size, pixel_y_size)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                table_name,
                i64::from(zoom),
                matrix_dim as i64,
                matrix_dim as i64,
                i64::from(tile_size),
                i64::from(tile_size),
                pixel_size,
                pixel_size
            ],
        )
        .map_err(|e| {
            GehiError::io(format!(
                "Failed to register '{table_name}' zoom {zoom} in gpkg_tile_matrix: {e}"
            ))
        })?;

        {
            let insert_sql = format!(
                "INSERT OR REPLACE INTO {quoted_table} (zoom_level, tile_column, tile_row, tile_data)
                 VALUES (?1, ?2, ?3, ?4)"
            );
            let mut stmt = tx.prepare(&insert_sql).map_err(|e| {
                GehiError::io(format!(
                    "Failed to prepare tile insert statement for '{table_name}': {e}"
                ))
            })?;

            for &(col, row, data) in tiles {
                stmt.execute(params![
                    i64::from(zoom),
                    i64::from(col),
                    i64::from(row),
                    data
                ])
                .map_err(|e| {
                    GehiError::io(format!(
                        "Failed to insert tile ({col},{row}) into '{table_name}': {e}"
                    ))
                })?;
            }
        }

        tx.commit().map_err(|e| {
            GehiError::io(format!(
                "Failed to commit GeoPackage layer '{table_name}': {e}"
            ))
        })?;

        let report = GpkgLayerReport {
            table_name: table_name.to_string(),
            srs_id,
            zoom,
            tiles_written: tiles.len(),
            min_x,
            min_y,
            max_x,
            max_y,
        };
        self.layers.push(report.clone());
        Ok(report)
    }

    /// Closes the SQLite database cleanly, atomically swaps the temporary file into the target
    /// `.gpkg` path, and returns the final write report.
    pub fn finish(mut self) -> Result<GpkgWriteReport> {
        if let Some(conn) = self.conn.take() {
            conn.close().map_err(|(_, e)| {
                GehiError::io(format!(
                    "Failed to close temporary GeoPackage '{}': {e}",
                    self.path.display()
                ))
            })?;
        }

        let temp_path = self
            .temp_path
            .take()
            .ok_or_else(|| GehiError::io("GeoPackage temporary file already finalized"))?;

        let persist_res = if self.overwrite {
            temp_path.persist(&self.path)
        } else {
            temp_path.persist_noclobber(&self.path)
        };
        persist_res.map_err(|e| {
            GehiError::io(format!(
                "Failed to atomically finalize GeoPackage '{}': {}",
                self.path.display(),
                e.error
            ))
        })?;

        let bytes_written = std::fs::metadata(&self.path).map(|m| m.len()).unwrap_or(0);
        let total_tiles = self.layers.iter().map(|l| l.tiles_written).sum();

        Ok(GpkgWriteReport {
            path: self.path.clone(),
            layers: std::mem::take(&mut self.layers),
            total_tiles,
            bytes_written,
        })
    }
}

fn init_gpkg_core_tables(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS gpkg_spatial_ref_sys (
            srs_name TEXT NOT NULL,
            srs_id INTEGER NOT NULL PRIMARY KEY,
            organization TEXT NOT NULL,
            organization_coordsys_id INTEGER NOT NULL,
            definition TEXT NOT NULL,
            description TEXT
        );
        CREATE TABLE IF NOT EXISTS gpkg_contents (
            table_name TEXT NOT NULL PRIMARY KEY,
            data_type TEXT NOT NULL,
            identifier TEXT UNIQUE,
            description TEXT DEFAULT '',
            last_change DATETIME NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now')),
            min_x DOUBLE,
            min_y DOUBLE,
            max_x DOUBLE,
            max_y DOUBLE,
            srs_id INTEGER,
            CONSTRAINT fk_gc_r_srs_id FOREIGN KEY (srs_id) REFERENCES gpkg_spatial_ref_sys(srs_id)
        );
        CREATE TABLE IF NOT EXISTS gpkg_tile_matrix_set (
            table_name TEXT NOT NULL PRIMARY KEY,
            srs_id INTEGER NOT NULL,
            min_x DOUBLE NOT NULL,
            min_y DOUBLE NOT NULL,
            max_x DOUBLE NOT NULL,
            max_y DOUBLE NOT NULL,
            CONSTRAINT fk_gtms_table_name FOREIGN KEY (table_name) REFERENCES gpkg_contents(table_name),
            CONSTRAINT fk_gtms_srs FOREIGN KEY (srs_id) REFERENCES gpkg_spatial_ref_sys(srs_id)
        );
        CREATE TABLE IF NOT EXISTS gpkg_tile_matrix (
            table_name TEXT NOT NULL,
            zoom_level INTEGER NOT NULL,
            matrix_width INTEGER NOT NULL,
            matrix_height INTEGER NOT NULL,
            tile_width INTEGER NOT NULL,
            tile_height INTEGER NOT NULL,
            pixel_x_size DOUBLE NOT NULL,
            pixel_y_size DOUBLE NOT NULL,
            CONSTRAINT pk_ttm PRIMARY KEY (table_name, zoom_level),
            CONSTRAINT fk_tmm_table_name FOREIGN KEY (table_name) REFERENCES gpkg_contents(table_name)
        );",
    )
    .map_err(|e| GehiError::io(format!("Failed to create OGC GeoPackage metadata tables: {e}")))?;

    let srs_rows: &[(&str, i32, &str, i32, &str, &str)] = &[
        (
            "Undefined cartesian SRS",
            -1,
            "NONE",
            -1,
            "undefined",
            "undefined cartesian coordinate reference system",
        ),
        (
            "Undefined geographic SRS",
            0,
            "NONE",
            0,
            "undefined",
            "undefined geographic coordinate reference system",
        ),
        (
            "WGS 84 geodetic",
            4326,
            "EPSG",
            4326,
            WKT_EPSG_4326,
            "longitude/latitude coordinates in decimal degrees on the WGS 84 spheroid",
        ),
        (
            "WGS 84 / Pseudo-Mercator",
            3857,
            "EPSG",
            3857,
            WKT_EPSG_3857,
            "Spherical Mercator projection coordinate system",
        ),
    ];

    for &(name, srs_id, org, org_id, def, desc) in srs_rows {
        conn.execute(
            "INSERT OR IGNORE INTO gpkg_spatial_ref_sys
                (srs_name, srs_id, organization, organization_coordsys_id, definition, description)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![name, srs_id, org, org_id, def, desc],
        )
        .map_err(|e| GehiError::io(format!("Failed to seed SRS {srs_id} in GeoPackage: {e}")))?;
    }

    Ok(())
}

fn validate_table_name(name: &str) -> Result<()> {
    if name.is_empty() || name.len() > 128 {
        return Err(GehiError::invalid_input(format!(
            "Invalid GeoPackage layer table name '{name}': must be 1..=128 characters"
        )));
    }
    let first = name.as_bytes()[0];
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return Err(GehiError::invalid_input(format!(
            "Invalid GeoPackage layer table name '{name}': must start with an ASCII letter or '_'"
        )));
    }
    if !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
        return Err(GehiError::invalid_input(format!(
            "Invalid GeoPackage layer table name '{name}': only ASCII letters, digits, and '_' are allowed"
        )));
    }
    if name.to_ascii_lowercase().starts_with("gpkg_")
        || name.to_ascii_lowercase().starts_with("sqlite_")
    {
        return Err(GehiError::invalid_input(format!(
            "Invalid GeoPackage layer table name '{name}': reserved prefix"
        )));
    }
    Ok(())
}

fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}
