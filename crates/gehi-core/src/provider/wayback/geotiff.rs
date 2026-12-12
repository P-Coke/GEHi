use super::{
    DEFAULT_DEFLATE_LEVEL, GeoCrs, WAYBACK_MAX_ZOOM, WEB_MERCATOR_HALF_WORLD,
    WEB_MERCATOR_WORLD_SPAN, WaybackClient, WaybackDownloadReport, WaybackRelease, WaybackTile,
    aoi_to_xyz_tiles, epsg3857_to_lon_lat, lon_lat_to_epsg3857,
};
use crate::error::{GehiError, Result};
use crate::raster::{
    Compression, RgbTile, TAG_GEO_KEY_DIRECTORY, TAG_MODEL_PIXEL_SCALE, TAG_MODEL_TIEPOINT,
    TILE_SIZE, validate_and_decode_jpeg,
};
use crate::tile::{Aoi, BBox};
use std::collections::HashMap;
use std::io::BufWriter;
use std::path::{Path, PathBuf};
use tempfile::NamedTempFile;
use tiff_core::{
    ByteOrder, ExtraSample, PhotometricInterpretation, PlanarConfiguration, Predictor, Tag,
    TagValue,
};
use tiff_writer::{ImageBuilder, JpegOptions, TiffVariant, TiffWriter, WriteOptions};

impl WaybackClient {
    /// Concurrently fetches AOI tiles for `release` at zoom `z` and streams them **row-stripe by
    /// row-stripe** (`O(width)` RAM) into a native `EPSG:3857` tiled GeoTIFF.
    #[allow(clippy::too_many_arguments)]
    pub async fn download_geotiff(
        &self,
        aoi: &Aoi,
        z: u8,
        release: &WaybackRelease,
        out_path: impl AsRef<Path>,
        compression: Compression,
        alpha: bool,
        clip_aoi: bool,
        overwrite: bool,
    ) -> Result<WaybackDownloadReport> {
        let out_path = out_path.as_ref().to_path_buf();
        validate_wayback_geotiff_args(&out_path, compression, alpha, overwrite)?;

        let xyz_tiles = aoi_to_xyz_tiles(aoi, z)?;
        if xyz_tiles.is_empty() {
            return Err(GehiError::no_data(format!(
                "AOI produced zero Wayback tiles at zoom {z}"
            )));
        }

        let grid = WebMercatorGridSpec::from_bbox(&aoi.bounds(), z)?;
        let bands: usize = if alpha { 4 } else { 3 };
        let tiles_down = grid.tiles_down();

        // Schedule each tile to enter on its first overlapping stripe and evict after its last.
        let mut stripe_enters: Vec<Vec<WaybackTile>> = vec![Vec::new(); tiles_down];
        let mut tile_last_stripe: HashMap<WaybackTile, usize> =
            HashMap::with_capacity(xyz_tiles.len());
        for &tile in &xyz_tiles {
            let tile_y0 = i64::from(tile.y) * (TILE_SIZE as i64);
            let tile_y1 = tile_y0 + (TILE_SIZE as i64);
            let oy0 = tile_y0.max(grid.raster_y0);
            let oy1 = tile_y1.min(grid.raster_y0 + i64::from(grid.height));
            if oy0 >= oy1 {
                continue;
            }
            let first_stripe = ((oy0 - grid.raster_y0) / (TILE_SIZE as i64)) as usize;
            let last_stripe = (((oy1 - 1) - grid.raster_y0) / (TILE_SIZE as i64)) as usize;
            if first_stripe < tiles_down {
                stripe_enters[first_stripe].push(tile);
                tile_last_stripe.insert(tile, last_stripe.min(tiles_down - 1));
            }
        }

        let (mut writer, handle) =
            init_wayback_tiff_writer(&out_path, &grid, compression, alpha, bands)?;
        let mut stripe_buf = Vec::new();
        let mut block_buf = vec![0u8; TILE_SIZE * TILE_SIZE * bands];
        let mut active_tiles: HashMap<WaybackTile, RgbTile> = HashMap::new();
        let mut tiles_written = 0usize;

        for (stripe_row, entering) in stripe_enters.into_iter().enumerate() {
            if !entering.is_empty() {
                let fetched = self
                    .fetch_tiles_concurrent(release, &entering, false)
                    .await?;
                for (tile, jpeg) in fetched {
                    let rgb = validate_and_decode_jpeg(&jpeg)?;
                    active_tiles.insert(tile, rgb);
                    tiles_written += 1;
                }
            }

            let stripe_tiles: Vec<(&WaybackTile, &RgbTile)> = active_tiles.iter().collect();
            write_wayback_stripe(
                &mut writer,
                &handle,
                &grid,
                aoi,
                stripe_row,
                bands,
                clip_aoi,
                &stripe_tiles,
                &mut stripe_buf,
                &mut block_buf,
            )?;

            active_tiles.retain(|tile, _| {
                tile_last_stripe
                    .get(tile)
                    .copied()
                    .is_some_and(|last| last > stripe_row)
            });
        }

        finalize_wayback_tiff(
            writer,
            out_path,
            overwrite,
            release,
            z,
            &grid,
            bands,
            tiles_written,
        )
    }
}

struct WebMercatorGridSpec {
    pixel_size_m: f64,
    raster_x0: i64,
    raster_x1: i64,
    raster_y0: i64,
    width: u32,
    height: u32,
    origin_x: f64,
    origin_y: f64,
    geotransform: [f64; 6],
}

impl WebMercatorGridSpec {
    fn from_bbox(bbox: &BBox, z: u8) -> Result<Self> {
        if z > WAYBACK_MAX_ZOOM {
            return Err(GehiError::invalid_input(format!(
                "Wayback zoom level {z} exceeds maximum supported zoom ({WAYBACK_MAX_ZOOM})"
            )));
        }
        if bbox.is_antimeridian_crossing() {
            return Err(GehiError::invalid_input(
                "EPSG:3857 GeoTIFF export does not support antimeridian-crossing bounding boxes directly; split the AOI across +/-180",
            ));
        }

        let global_px: u64 = (TILE_SIZE as u64) << z;
        let global_px_i64 = global_px as i64;
        let pixel_size_m = WEB_MERCATOR_WORLD_SPAN / (global_px as f64);

        let (min_mx, min_my) = lon_lat_to_epsg3857(bbox.west, bbox.south);
        let (max_mx, max_my) = lon_lat_to_epsg3857(bbox.east, bbox.north);

        let raster_x0 = (((min_mx + WEB_MERCATOR_HALF_WORLD) / pixel_size_m).floor() as i64)
            .clamp(0, global_px_i64 - 1);
        let raster_x1 = (((max_mx + WEB_MERCATOR_HALF_WORLD) / pixel_size_m).ceil() as i64)
            .clamp(raster_x0 + 1, global_px_i64);

        let raster_y0 = (((WEB_MERCATOR_HALF_WORLD - max_my) / pixel_size_m).floor() as i64)
            .clamp(0, global_px_i64 - 1);
        let raster_y1 = (((WEB_MERCATOR_HALF_WORLD - min_my) / pixel_size_m).ceil() as i64)
            .clamp(raster_y0 + 1, global_px_i64);

        let width = u32::try_from(raster_x1 - raster_x0).map_err(|_| {
            GehiError::budget_exceeded(format!(
                "Wayback raster width {} exceeds u32::MAX at zoom {z}",
                raster_x1 - raster_x0
            ))
        })?;
        let height = u32::try_from(raster_y1 - raster_y0).map_err(|_| {
            GehiError::budget_exceeded(format!(
                "Wayback raster height {} exceeds u32::MAX at zoom {z}",
                raster_y1 - raster_y0
            ))
        })?;

        let origin_x = -WEB_MERCATOR_HALF_WORLD + (raster_x0 as f64) * pixel_size_m;
        let origin_y = WEB_MERCATOR_HALF_WORLD - (raster_y0 as f64) * pixel_size_m;
        let geotransform = [origin_x, pixel_size_m, 0.0, origin_y, 0.0, -pixel_size_m];

        Ok(Self {
            pixel_size_m,
            raster_x0,
            raster_x1,
            raster_y0,
            width,
            height,
            origin_x,
            origin_y,
            geotransform,
        })
    }

    fn tiles_across(&self) -> usize {
        (self.width as usize).div_ceil(TILE_SIZE)
    }

    fn tiles_down(&self) -> usize {
        (self.height as usize).div_ceil(TILE_SIZE)
    }

    fn pixel_center_lon_lat(&self, px: u32, py: u32) -> (f64, f64) {
        let mx = self.origin_x + (f64::from(px) + 0.5) * self.pixel_size_m;
        let my = self.origin_y - (f64::from(py) + 0.5) * self.pixel_size_m;
        epsg3857_to_lon_lat(mx, my)
    }
}

fn validate_wayback_geotiff_args(
    out_path: &Path,
    compression: Compression,
    alpha: bool,
    overwrite: bool,
) -> Result<()> {
    if !overwrite && out_path.exists() {
        return Err(GehiError::io(format!(
            "Output file '{}' already exists (pass overwrite=true to replace)",
            out_path.display()
        )));
    }

    if alpha && matches!(compression, Compression::Jpeg { .. }) {
        return Err(GehiError::invalid_input(
            "JPEG-in-TIFF compression does not support 4-band RGBA alpha masks; use 3-band RGB or switch to Deflate/Zstd/Lzw",
        ));
    }

    if let Compression::Jpeg { quality } = compression
        && !(1..=100).contains(&quality)
    {
        return Err(GehiError::invalid_input(format!(
            "JPEG quality must be in 1..=100, got {quality}"
        )));
    }

    Ok(())
}

fn init_wayback_tiff_writer(
    out_path: &Path,
    grid: &WebMercatorGridSpec,
    compression: Compression,
    alpha: bool,
    bands: usize,
) -> Result<(
    TiffWriter<BufWriter<NamedTempFile>>,
    tiff_writer::ImageHandle,
)> {
    let parent_dir = match out_path.parent() {
        Some(p) if !p.as_os_str().is_empty() => {
            std::fs::create_dir_all(p).map_err(|e| {
                GehiError::io(format!(
                    "Failed to create parent directory '{}': {e}",
                    p.display()
                ))
            })?;
            p.to_path_buf()
        }
        _ => PathBuf::from("."),
    };

    let temp_file = NamedTempFile::new_in(&parent_dir).map_err(|e| {
        GehiError::io(format!(
            "Failed to create temporary GeoTIFF file in '{}': {e}",
            parent_dir.display()
        ))
    })?;

    let write_opts = WriteOptions {
        byte_order: ByteOrder::LittleEndian,
        variant: TiffVariant::Auto,
    };
    let buf_writer = BufWriter::with_capacity(1024 * 1024, temp_file);
    let mut writer = TiffWriter::new(buf_writer, write_opts)
        .map_err(|e| GehiError::io(format!("Failed to initialize TIFF writer: {e}")))?;

    let mut builder = ImageBuilder::new(grid.width, grid.height)
        .sample_type::<u8>()
        .samples_per_pixel(bands as u16)
        .planar_configuration(PlanarConfiguration::Chunky)
        .tiles(TILE_SIZE as u32, TILE_SIZE as u32);

    match compression {
        Compression::Jpeg { quality } => {
            builder = builder
                .photometric(PhotometricInterpretation::YCbCr)
                .jpeg_options(JpegOptions { quality });
        }
        Compression::Deflate => {
            builder = builder
                .photometric(PhotometricInterpretation::Rgb)
                .compression(tiff_core::Compression::Deflate)
                .deflate_level(DEFAULT_DEFLATE_LEVEL)
                .predictor(Predictor::Horizontal);
        }
        Compression::Zstd => {
            builder = builder
                .photometric(PhotometricInterpretation::Rgb)
                .compression(tiff_core::Compression::Zstd)
                .predictor(Predictor::Horizontal);
        }
        Compression::Lzw => {
            builder = builder
                .photometric(PhotometricInterpretation::Rgb)
                .compression(tiff_core::Compression::Lzw)
                .predictor(Predictor::Horizontal);
        }
        Compression::None => {
            builder = builder
                .photometric(PhotometricInterpretation::Rgb)
                .compression(tiff_core::Compression::None)
                .predictor(Predictor::None);
        }
    }

    if alpha {
        builder = builder.extra_samples(vec![ExtraSample::UnassociatedAlpha]);
    }

    builder = builder
        .tag(Tag::new(
            TAG_MODEL_PIXEL_SCALE,
            TagValue::Double(vec![grid.pixel_size_m, grid.pixel_size_m, 0.0]),
        ))
        .tag(Tag::new(
            TAG_MODEL_TIEPOINT,
            TagValue::Double(vec![0.0, 0.0, 0.0, grid.origin_x, grid.origin_y, 0.0]),
        ))
        .tag(Tag::new(
            TAG_GEO_KEY_DIRECTORY,
            TagValue::Short(GeoCrs::Epsg3857.geo_key_directory().to_vec()),
        ));

    let handle = writer
        .add_image(builder)
        .map_err(|e| GehiError::io(format!("Failed to add EPSG:3857 GeoTIFF IFD: {e}")))?;

    Ok((writer, handle))
}

#[allow(clippy::too_many_arguments)]
fn write_wayback_stripe(
    writer: &mut TiffWriter<BufWriter<NamedTempFile>>,
    handle: &tiff_writer::ImageHandle,
    grid: &WebMercatorGridSpec,
    aoi: &Aoi,
    stripe_row: usize,
    bands: usize,
    clip_aoi: bool,
    stripe_tiles: &[(&WaybackTile, &RgbTile)],
    stripe_buf: &mut Vec<u8>,
    block_buf: &mut [u8],
) -> Result<()> {
    let width = grid.width as usize;
    let tiles_across = grid.tiles_across();
    let stripe_h = ((grid.height as usize).saturating_sub(stripe_row * TILE_SIZE)).min(TILE_SIZE);
    let stripe_y0 = grid.raster_y0 + (stripe_row as i64) * (TILE_SIZE as i64);
    let stripe_y1 = stripe_y0 + (stripe_h as i64);

    let stripe_len = width * stripe_h * bands;
    if stripe_buf.len() != stripe_len {
        stripe_buf.resize(stripe_len, 0);
    }
    stripe_buf.fill(0);

    for &(tile, rgb) in stripe_tiles {
        let tile_x = i64::from(tile.x) * (TILE_SIZE as i64);
        let tile_y = i64::from(tile.y) * (TILE_SIZE as i64);

        let ox0 = tile_x.max(grid.raster_x0);
        let ox1 = (tile_x + TILE_SIZE as i64).min(grid.raster_x1);
        let oy0 = tile_y.max(stripe_y0);
        let oy1 = (tile_y + TILE_SIZE as i64).min(stripe_y1);

        if ox0 >= ox1 || oy0 >= oy1 {
            continue;
        }

        let src_x0 = (ox0 - tile_x) as usize;
        let dst_x0 = (ox0 - grid.raster_x0) as usize;
        let copy_w = (ox1 - ox0) as usize;

        for gy in oy0..oy1 {
            let src_y = (gy - tile_y) as usize;
            let dst_y = (gy - stripe_y0) as usize;
            let src_row_base = (src_y * TILE_SIZE + src_x0) * 3;
            let dst_row_base = (dst_y * width + dst_x0) * bands;

            if bands == 3 {
                let src_slice = &rgb.data[src_row_base..src_row_base + copy_w * 3];
                stripe_buf[dst_row_base..dst_row_base + copy_w * 3].copy_from_slice(src_slice);
            } else {
                let src_slice = &rgb.data[src_row_base..src_row_base + copy_w * 3];
                let dst_slice = &mut stripe_buf[dst_row_base..dst_row_base + copy_w * 4];
                for (s_px, d_px) in src_slice
                    .as_chunks::<3>()
                    .0
                    .iter()
                    .zip(dst_slice.as_chunks_mut::<4>().0.iter_mut())
                {
                    d_px[0] = s_px[0];
                    d_px[1] = s_px[1];
                    d_px[2] = s_px[2];
                    d_px[3] = 255;
                }
            }
        }
    }

    if clip_aoi {
        let py_base = (stripe_row * TILE_SIZE) as u32;
        for local_y in 0..stripe_h {
            let py = py_base + (local_y as u32);
            let row_off = local_y * width * bands;
            for px in 0..width {
                let idx = row_off + px * bands;
                if bands == 4 && stripe_buf[idx + 3] == 0 {
                    continue;
                }
                let (lon, lat) = grid.pixel_center_lon_lat(px as u32, py);
                if !aoi.contains_point(lon, lat) {
                    stripe_buf[idx] = 0;
                    stripe_buf[idx + 1] = 0;
                    stripe_buf[idx + 2] = 0;
                    if bands == 4 {
                        stripe_buf[idx + 3] = 0;
                    }
                }
            }
        }
    }

    for tx in 0..tiles_across {
        let x_off = tx * TILE_SIZE;
        let block_w = (width - x_off).min(TILE_SIZE);
        let row_bytes = block_w * bands;
        if block_w < TILE_SIZE || stripe_h < TILE_SIZE {
            block_buf.fill(0);
        }
        for local_y in 0..stripe_h {
            let src_off = (local_y * width + x_off) * bands;
            let dst_off = local_y * TILE_SIZE * bands;
            block_buf[dst_off..dst_off + row_bytes]
                .copy_from_slice(&stripe_buf[src_off..src_off + row_bytes]);
        }

        let block_index = stripe_row * tiles_across + tx;
        writer
            .write_block(handle, block_index, block_buf)
            .map_err(|e| {
                GehiError::io(format!(
                    "Failed to write EPSG:3857 GeoTIFF block {block_index} ({tx},{stripe_row}): {e}"
                ))
            })?;
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn finalize_wayback_tiff(
    writer: TiffWriter<BufWriter<NamedTempFile>>,
    out_path: PathBuf,
    overwrite: bool,
    release: &WaybackRelease,
    z: u8,
    grid: &WebMercatorGridSpec,
    bands: usize,
    tiles_written: usize,
) -> Result<WaybackDownloadReport> {
    let buf_writer = writer
        .finish()
        .map_err(|e| GehiError::io(format!("Failed to finalize EPSG:3857 GeoTIFF: {e}")))?;

    let temp_file = buf_writer.into_inner().map_err(|e| {
        GehiError::io(format!(
            "Failed to flush EPSG:3857 GeoTIFF buffer: {}",
            e.error()
        ))
    })?;

    temp_file
        .as_file()
        .sync_all()
        .map_err(|e| GehiError::io(format!("Failed to sync EPSG:3857 GeoTIFF temp file: {e}")))?;

    let bytes_written = temp_file.as_file().metadata().map(|m| m.len()).unwrap_or(0);

    if overwrite {
        temp_file.persist(&out_path).map_err(|e| {
            GehiError::io(format!(
                "Failed to atomically persist EPSG:3857 GeoTIFF to '{}': {}",
                out_path.display(),
                e.error
            ))
        })?;
    } else {
        temp_file.persist_noclobber(&out_path).map_err(|e| {
            GehiError::io(format!(
                "Failed to persist EPSG:3857 GeoTIFF without overwrite to '{}': {}",
                out_path.display(),
                e.error
            ))
        })?;
    }

    Ok(WaybackDownloadReport {
        path: out_path,
        release_num: release.release_num,
        release_date: release.release_date,
        item_title: release.item_title.clone(),
        zoom: z,
        width: grid.width,
        height: grid.height,
        bands,
        tiles_written,
        bytes_written,
        geotransform: grid.geotransform,
        crs: GeoCrs::Epsg3857.as_str().to_string(),
    })
}

/// Writes a pure-Rust **native `EPSG:3857` 256x256 tiled GeoTIFF** from decoded Wayback tiles.
///
/// - Emits exact Web Mercator GeoTIFF tags (`33550` ModelPixelScale in meters, `33922`
///   ModelTiepoint in EPSG:3857 meters, `34735` GeoKeyDirectoryTag for `EPSG:3857` /
///   `Linear_Meter`).
/// - Buckets input tiles by `tile.y` (`O(N)` compositing) and uses atomic persistence
///   (`persist_noclobber` when `!overwrite`, `persist` when `overwrite`).
#[allow(clippy::too_many_arguments)]
pub fn write_wayback_geotiff(
    aoi: &Aoi,
    z: u8,
    release: &WaybackRelease,
    tiles: &[(WaybackTile, RgbTile)],
    out_path: impl AsRef<Path>,
    compression: Compression,
    alpha: bool,
    clip_aoi: bool,
    overwrite: bool,
) -> Result<WaybackDownloadReport> {
    let out_path = out_path.as_ref().to_path_buf();
    validate_wayback_geotiff_args(&out_path, compression, alpha, overwrite)?;

    for (tile, _) in tiles {
        if tile.z != z {
            return Err(GehiError::invalid_input(format!(
                "Wayback tile ({}/{}/{}) zoom does not match requested zoom {z}",
                tile.z, tile.x, tile.y
            )));
        }
    }

    let grid = WebMercatorGridSpec::from_bbox(&aoi.bounds(), z)?;
    let bands: usize = if alpha { 4 } else { 3 };
    let (mut writer, handle) =
        init_wayback_tiff_writer(&out_path, &grid, compression, alpha, bands)?;

    // Index tiles by Web Mercator tile row `tile.y` so each stripe scans only overlapping rows.
    let mut rows_by_tile_y: HashMap<i64, Vec<usize>> = HashMap::new();
    for (idx, (tile, _)) in tiles.iter().enumerate() {
        rows_by_tile_y
            .entry(i64::from(tile.y))
            .or_default()
            .push(idx);
    }

    let tiles_down = grid.tiles_down();
    let mut stripe_buf = Vec::new();
    let mut block_buf = vec![0u8; TILE_SIZE * TILE_SIZE * bands];
    let mut stripe_tiles: Vec<(&WaybackTile, &RgbTile)> = Vec::new();

    for stripe_row in 0..tiles_down {
        let stripe_h =
            ((grid.height as usize).saturating_sub(stripe_row * TILE_SIZE)).min(TILE_SIZE);
        let stripe_y0 = grid.raster_y0 + (stripe_row as i64) * (TILE_SIZE as i64);
        let stripe_y1 = stripe_y0 + (stripe_h as i64);
        let min_ty = stripe_y0.div_euclid(TILE_SIZE as i64);
        let max_ty = (stripe_y1 - 1).div_euclid(TILE_SIZE as i64);

        stripe_tiles.clear();
        for ty in min_ty..=max_ty {
            if let Some(indices) = rows_by_tile_y.get(&ty) {
                for &idx in indices {
                    stripe_tiles.push((&tiles[idx].0, &tiles[idx].1));
                }
            }
        }

        write_wayback_stripe(
            &mut writer,
            &handle,
            &grid,
            aoi,
            stripe_row,
            bands,
            clip_aoi,
            &stripe_tiles,
            &mut stripe_buf,
            &mut block_buf,
        )?;
    }

    finalize_wayback_tiff(
        writer,
        out_path,
        overwrite,
        release,
        z,
        &grid,
        bands,
        tiles.len(),
    )
}
