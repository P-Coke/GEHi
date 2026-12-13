use crate::error::{GehiError, Result};
use crate::provider::wayback::{
    WEB_MERCATOR_HALF_WORLD, WEB_MERCATOR_MAX_LAT, WEB_MERCATOR_RADIUS, WEB_MERCATOR_WORLD_SPAN,
};
use crate::raster::decode::{RgbTile, TILE_SIZE};
use crate::tile::{BBox, KeyholeTile, MAX_LEVEL};
use std::cell::RefCell;
use std::f64::consts::PI;

thread_local! {
    /// Per-worker-thread reusable TurboJPEG SIMD compressor (`tjhandle`) to avoid
    /// repeated `tjInitCompress`/`tjDestroy` overhead on hot tile-serving paths.
    static TJ_COMPRESSOR: RefCell<Option<turbojpeg::Compressor>> = const { RefCell::new(None) };
}

/// Output of fast separable tile/patch reprojection.
///
/// Stores packed RGB8 (`width * height * 3`) directly so opaque satellite tiles encode via
/// TurboJPEG SIMD with zero RGBA→RGB conversion. When any pixel is uncovered (`alpha == 0`),
/// `alpha` holds the `width * height` mask (`0` or `255`) for fast RGBA PNG encoding.
#[derive(Debug, Clone)]
pub struct RenderedXyzPixels {
    pub width: u32,
    pub height: u32,
    pub rgb: Vec<u8>,
    pub alpha: Option<Vec<u8>>,
}

impl RenderedXyzPixels {
    /// Returns `true` if at least one pixel is transparent (uncovered by any source tile).
    #[inline]
    pub fn has_transparency(&self) -> bool {
        self.alpha.is_some()
    }

    /// Materializes an interleaved RGBA8 buffer (`width * height * 4`).
    pub fn to_rgba(&self) -> Vec<u8> {
        let count = (self.width as usize) * (self.height as usize);
        let mut rgba = Vec::with_capacity(count * 4);
        match &self.alpha {
            Some(alpha) => {
                for (px, &a) in self.rgb.as_chunks::<3>().0.iter().zip(alpha.iter()) {
                    rgba.push(px[0]);
                    rgba.push(px[1]);
                    rgba.push(px[2]);
                    rgba.push(a);
                }
            }
            None => {
                for px in self.rgb.as_chunks::<3>().0 {
                    rgba.push(px[0]);
                    rgba.push(px[1]);
                    rgba.push(px[2]);
                    rgba.push(255);
                }
            }
        }
        rgba
    }
}

/// Computes the geographic EPSG:4326 bounding box `(west, south, east, north)` of a Web Mercator
/// (EPSG:3857) XYZ slippy tile `(z, x, y)`.
pub fn xyz_tile_bounds(z: u8, x: u32, y: u32) -> Result<BBox> {
    validate_xyz(z, x, y)?;
    let scale = (1u64 << z) as f64;
    let west = (f64::from(x) / scale) * 360.0 - 180.0;
    let east = (f64::from(x + 1) / scale) * 360.0 - 180.0;
    let north = (PI * (1.0 - 2.0 * f64::from(y) / scale))
        .sinh()
        .atan()
        .to_degrees();
    let south = (PI * (1.0 - 2.0 * f64::from(y + 1) / scale))
        .sinh()
        .atan()
        .to_degrees();
    BBox::new(west, south, east, north)
}

/// Computes the geographic EPSG:4326 bounding box and pixel-center `(lons, lats)` arrays for a
/// Web Mercator (`EPSG:3857`) square patch of `size × size` pixels centered on `(lon, lat)` at `z`.
pub fn point_patch_grid(
    lon: f64,
    lat: f64,
    z: u8,
    size: u32,
) -> Result<(BBox, Vec<f64>, Vec<f64>)> {
    if !lon.is_finite() || !lat.is_finite() || lon.abs() > 180.0 || lat.abs() > 90.0 {
        return Err(GehiError::invalid_input(format!(
            "Invalid point coordinates: lon={lon}, lat={lat}"
        )));
    }
    if z > MAX_LEVEL {
        return Err(GehiError::invalid_input(format!(
            "Zoom level {z} exceeds MAX_LEVEL ({MAX_LEVEL})"
        )));
    }
    if size == 0 || size > 1024 {
        return Err(GehiError::invalid_input(format!(
            "Patch size {size} out of supported range 1..=1024"
        )));
    }

    let lat_clamped = lat.clamp(-WEB_MERCATOR_MAX_LAT, WEB_MERCATOR_MAX_LAT);
    let cx = lon * WEB_MERCATOR_HALF_WORLD / 180.0;
    let cy = ((PI / 4.0 + lat_clamped.to_radians() / 2.0).tan().ln()) * WEB_MERCATOR_RADIUS;
    let m_per_px = WEB_MERCATOR_WORLD_SPAN / (256.0 * (1u64 << z) as f64);
    let half = f64::from(size) * 0.5 * m_per_px;

    let min_mx = (cx - half).clamp(-WEB_MERCATOR_HALF_WORLD, WEB_MERCATOR_HALF_WORLD);
    let max_mx = (cx + half).clamp(-WEB_MERCATOR_HALF_WORLD, WEB_MERCATOR_HALF_WORLD);
    let min_my = (cy - half).clamp(-WEB_MERCATOR_HALF_WORLD, WEB_MERCATOR_HALF_WORLD);
    let max_my = (cy + half).clamp(-WEB_MERCATOR_HALF_WORLD, WEB_MERCATOR_HALF_WORLD);

    let west = (min_mx / WEB_MERCATOR_HALF_WORLD * 180.0).clamp(-180.0, 180.0);
    let east = (max_mx / WEB_MERCATOR_HALF_WORLD * 180.0).clamp(-180.0, 180.0);
    let south = (2.0 * (min_my / WEB_MERCATOR_RADIUS).exp().atan() - PI / 2.0)
        .to_degrees()
        .clamp(-WEB_MERCATOR_MAX_LAT, WEB_MERCATOR_MAX_LAT);
    let north = (2.0 * (max_my / WEB_MERCATOR_RADIUS).exp().atan() - PI / 2.0)
        .to_degrees()
        .clamp(-WEB_MERCATOR_MAX_LAT, WEB_MERCATOR_MAX_LAT);
    let bounds = BBox::new(west, south, east, north)?;

    let s = size as usize;
    let mut lons = Vec::with_capacity(s);
    let mut lats = Vec::with_capacity(s);
    for px in 0..s {
        let mx = cx - half + (px as f64 + 0.5) * m_per_px;
        let mx = mx.clamp(-WEB_MERCATOR_HALF_WORLD, WEB_MERCATOR_HALF_WORLD);
        lons.push((mx / WEB_MERCATOR_HALF_WORLD * 180.0).clamp(-180.0, 180.0));
    }
    for py in 0..s {
        let my = cy + half - (py as f64 + 0.5) * m_per_px;
        let my = my.clamp(-WEB_MERCATOR_HALF_WORLD, WEB_MERCATOR_HALF_WORLD);
        let lat_deg = (2.0 * (my / WEB_MERCATOR_RADIUS).exp().atan() - PI / 2.0)
            .to_degrees()
            .clamp(-WEB_MERCATOR_MAX_LAT, WEB_MERCATOR_MAX_LAT);
        lats.push(lat_deg);
    }

    Ok((bounds, lons, lats))
}

/// Renders a 256×256 Web Mercator (EPSG:3857) XYZ slippy tile `(z, x, y)` using separable 16.16
/// fixed-point bilinear reprojection from one or more Keyhole Plate Carrée (`EPSG:4326`) tiles.
///
/// Produces packed RGB8 directly when every pixel is covered (fast path for TurboJPEG SIMD),
/// and tracks an alpha mask only when uncovered pixels exist.
pub fn render_xyz_pixels_fast(
    z: u8,
    x: u32,
    y: u32,
    tiles: &[(KeyholeTile, &RgbTile)],
) -> Result<RenderedXyzPixels> {
    render_xyz_pixels_fast_sized(z, x, y, TILE_SIZE as u32, tiles)
}

/// Renders a `tile_size × tile_size` (`256` or `512`) Web Mercator (`EPSG:3857`) XYZ slippy tile
/// `(z, x, y)` using separable 16.16 fixed-point bilinear reprojection with zero heap allocations
/// for the coordinate lookup tables.
pub fn render_xyz_pixels_fast_sized(
    z: u8,
    x: u32,
    y: u32,
    tile_size: u32,
    tiles: &[(KeyholeTile, &RgbTile)],
) -> Result<RenderedXyzPixels> {
    validate_xyz(z, x, y)?;
    let scale = (1u64 << z) as f64;
    let x_f = f64::from(x);
    let y_f = f64::from(y);

    match tile_size {
        256 => {
            let mut lons = [0.0f64; 256];
            let mut lats = [0.0f64; 256];
            for i in 0..256 {
                let frac = (i as f64 + 0.5) / 256.0;
                lons[i] = ((x_f + frac) / scale) * 360.0 - 180.0;
                lats[i] = (PI * (1.0 - 2.0 * (y_f + frac) / scale))
                    .sinh()
                    .atan()
                    .to_degrees();
            }
            Ok(render_separable_grid(&lons, &lats, tiles))
        }
        512 => {
            let mut lons = [0.0f64; 512];
            let mut lats = [0.0f64; 512];
            for i in 0..512 {
                let frac = (i as f64 + 0.5) / 512.0;
                lons[i] = ((x_f + frac) / scale) * 360.0 - 180.0;
                lats[i] = (PI * (1.0 - 2.0 * (y_f + frac) / scale))
                    .sinh()
                    .atan()
                    .to_degrees();
            }
            Ok(render_separable_grid(&lons, &lats, tiles))
        }
        other => Err(GehiError::invalid_input(format!(
            "Unsupported XYZ tile_size {other}; expected 256 or 512"
        ))),
    }
}

/// Renders a `lons.len() × lats.len()` grid from Keyhole Plate Carrée tiles using separable
/// fixed-point bilinear interpolation (`lons` must be ascending, `lats` must be descending).
pub fn render_separable_grid(
    lons: &[f64],
    lats: &[f64],
    tiles: &[(KeyholeTile, &RgbTile)],
) -> RenderedXyzPixels {
    let width = lons.len();
    let height = lats.len();
    let pixel_count = width * height;
    let mut rgb = vec![0u8; pixel_count * 3];

    if tiles.is_empty() || pixel_count == 0 {
        return RenderedXyzPixels {
            width: width as u32,
            height: height as u32,
            rgb,
            alpha: if pixel_count == 0 {
                None
            } else {
                Some(vec![0u8; pixel_count])
            },
        };
    }

    struct PreparedTile<'a> {
        level: u8,
        row: f64,
        col: f64,
        size: f64,
        west: f64,
        south: f64,
        east: f64,
        north: f64,
        data: &'a [u8],
    }

    let mut prepared: Vec<PreparedTile<'_>> = Vec::with_capacity(tiles.len());
    for (tile, rgb_tile) in tiles {
        let b = tile.bounds();
        prepared.push(PreparedTile {
            level: tile.level,
            row: f64::from(tile.row),
            col: f64::from(tile.col),
            size: (1u64 << tile.level) as f64,
            west: b.west,
            south: b.south,
            east: b.east,
            north: b.north,
            data: rgb_tile.as_slice(),
        });
    }
    // Painter's order: coarsest ancestor first, finest native tile last so finer levels overwrite.
    prepared.sort_by_key(|t| t.level);

    #[derive(Clone, Copy)]
    struct Sample1D {
        i0: usize,
        i1: usize,
        w: u32,
        inv_w: u32,
    }

    let mut x_lut: Vec<Sample1D> = Vec::with_capacity(width);
    let mut y_lut: Vec<Sample1D> = Vec::with_capacity(height);
    let mut alpha_mask: Option<Vec<u8>> = None;
    let mut fully_covered = false;

    for src in &prepared {
        // Find contiguous intersecting column range [px0..px1) (lons is ascending).
        let px0 = lons.partition_point(|&lon| lon < src.west);
        let px1 = lons.partition_point(|&lon| lon <= src.east);
        if px0 >= px1 {
            continue;
        }
        // Find contiguous intersecting row range [py0..py1) (lats is descending).
        let py0 = lats.partition_point(|&lat| lat > src.north);
        let py1 = lats.partition_point(|&lat| lat >= src.south);
        if py0 >= py1 {
            continue;
        }

        let covers_all = px0 == 0 && px1 == width && py0 == 0 && py1 == height;
        if covers_all {
            fully_covered = true;
            alpha_mask = None;
        } else if !fully_covered {
            let mask = alpha_mask.get_or_insert_with(|| vec![0u8; pixel_count]);
            for py in py0..py1 {
                let row_off = py * width;
                mask[row_off + px0..row_off + px1].fill(255);
            }
        }

        // Precompute 1D separable X lookup table for [px0..px1).
        x_lut.clear();
        for &lon in &lons[px0..px1] {
            let fx = (((lon + 180.0) / 360.0) * src.size - src.col) * 256.0 - 0.5;
            let ix = fx.floor();
            let w = ((fx - ix) * 256.0).round().clamp(0.0, 256.0) as u32;
            let x0 = ix.clamp(0.0, 255.0) as usize;
            let x1 = (ix + 1.0).clamp(0.0, 255.0) as usize;
            x_lut.push(Sample1D {
                i0: x0 * 3,
                i1: x1 * 3,
                w,
                inv_w: 256 - w,
            });
        }

        // Precompute 1D separable Y lookup table for [py0..py1).
        y_lut.clear();
        for &lat in &lats[py0..py1] {
            let fy = (src.row + 1.0 - ((lat + 180.0) / 360.0) * src.size) * 256.0 - 0.5;
            let iy = fy.floor();
            let w = ((fy - iy) * 256.0).round().clamp(0.0, 256.0) as u32;
            let y0 = iy.clamp(0.0, 255.0) as usize;
            let y1 = (iy + 1.0).clamp(0.0, 255.0) as usize;
            y_lut.push(Sample1D {
                i0: y0 * TILE_SIZE * 3,
                i1: y1 * TILE_SIZE * 3,
                w,
                inv_w: 256 - w,
            });
        }

        let src_data = src.data;
        for (ry, sy) in y_lut.iter().enumerate() {
            let dst_row_start = ((py0 + ry) * width + px0) * 3;
            let row0 = &src_data[sy.i0..sy.i0 + TILE_SIZE * 3];
            let row1 = &src_data[sy.i1..sy.i1 + TILE_SIZE * 3];
            let wy = sy.w;
            let inv_wy = sy.inv_w;

            let dst_slice = &mut rgb[dst_row_start..dst_row_start + x_lut.len() * 3];
            for (dst_px, sx) in dst_slice
                .as_chunks_mut::<3>()
                .0
                .iter_mut()
                .zip(x_lut.iter())
            {
                let wx = sx.w;
                let inv_wx = sx.inv_w;
                let x0 = sx.i0;
                let x1 = sx.i1;

                let top_r = u32::from(row0[x0]) * inv_wx + u32::from(row0[x1]) * wx;
                let bot_r = u32::from(row1[x0]) * inv_wx + u32::from(row1[x1]) * wx;
                dst_px[0] = ((top_r * inv_wy + bot_r * wy + 32_768) >> 16) as u8;

                let top_g = u32::from(row0[x0 + 1]) * inv_wx + u32::from(row0[x1 + 1]) * wx;
                let bot_g = u32::from(row1[x0 + 1]) * inv_wx + u32::from(row1[x1 + 1]) * wx;
                dst_px[1] = ((top_g * inv_wy + bot_g * wy + 32_768) >> 16) as u8;

                let top_b = u32::from(row0[x0 + 2]) * inv_wx + u32::from(row0[x1 + 2]) * wx;
                let bot_b = u32::from(row1[x0 + 2]) * inv_wx + u32::from(row1[x1 + 2]) * wx;
                dst_px[2] = ((top_b * inv_wy + bot_b * wy + 32_768) >> 16) as u8;
            }
        }
    }

    // If multiple tiles collectively covered 100% of pixels, drop the alpha mask so JPEG fast-path applies.
    let alpha = if fully_covered {
        None
    } else {
        match alpha_mask {
            Some(mask) if mask.contains(&0) => Some(mask),
            Some(_) => None,
            None => Some(vec![0u8; pixel_count]),
        }
    };

    RenderedXyzPixels {
        width: width as u32,
        height: height as u32,
        rgb,
        alpha,
    }
}

/// Renders a 256×256 RGBA8 Web Mercator (EPSG:3857) XYZ slippy tile `(z, x, y)` by bilinearly
/// reprojecting from one or more Keyhole Plate Carrée (EPSG:4326) [`RgbTile`]s.
///
/// Pixels not covered by any supplied Keyhole tile remain transparent (`[0, 0, 0, 0]`).
/// When multiple tiles cover the same point (e.g. mixed native and parent-fallback levels),
/// the highest-resolution (largest `level`) tile is sampled.
pub fn render_xyz_rgba(
    z: u8,
    x: u32,
    y: u32,
    tiles: &[(KeyholeTile, &RgbTile)],
) -> Result<Vec<u8>> {
    let rendered = render_xyz_pixels_fast(z, x, y, tiles)?;
    Ok(rendered.to_rgba())
}

/// Encodes an interleaved RGB8 buffer into JPEG bytes using libjpeg-turbo SIMD (`Subsamp::Sub2x2`)
/// with a thread-local reusable `turbojpeg::Compressor`.
pub fn encode_rgb_jpeg(rgb: &[u8], width: u32, height: u32, quality: u8) -> Result<Vec<u8>> {
    if width == 0 || height == 0 {
        return Err(GehiError::invalid_input(
            "encode_rgb_jpeg requires positive width and height",
        ));
    }
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|v| v.checked_mul(3))
        .ok_or_else(|| GehiError::budget_exceeded("RGB JPEG buffer size overflow"))?;
    if rgb.len() != expected {
        return Err(GehiError::invalid_input(format!(
            "Expected {expected} RGB bytes for {width}x{height}, got {}",
            rgb.len()
        )));
    }
    let q = i32::from(quality.clamp(1, 100));
    let pitch = (width as usize) * 3;
    let image = turbojpeg::Image {
        pixels: rgb,
        width: width as usize,
        pitch,
        height: height as usize,
        format: turbojpeg::PixelFormat::RGB,
    };

    TJ_COMPRESSOR.with(|cell| {
        let mut slot = cell.borrow_mut();
        let compressor = match slot.as_mut() {
            Some(c) => c,
            None => {
                let c = turbojpeg::Compressor::new()
                    .map_err(|e| GehiError::io(format!("TurboJPEG compressor init failed: {e}")))?;
                slot.insert(c)
            }
        };
        compressor
            .set_quality(q)
            .map_err(|e| GehiError::io(format!("TurboJPEG set_quality failed: {e}")))?;
        compressor
            .set_subsamp(turbojpeg::Subsamp::Sub2x2)
            .map_err(|e| GehiError::io(format!("TurboJPEG set_subsamp failed: {e}")))?;
        compressor
            .compress_to_vec(image)
            .map_err(|e| GehiError::io(format!("TurboJPEG compress failed: {e}")))
    })
}

/// Encodes an interleaved RGBA8 pixel buffer into an in-memory PNG byte vector (standard compression).
pub fn encode_rgba_png(rgba: &[u8], width: u32, height: u32) -> Result<Vec<u8>> {
    encode_rgba_png_inner(rgba, width, height, png::Compression::Default, None)
}

/// Encodes an interleaved RGBA8 pixel buffer into an in-memory PNG byte vector optimized for
/// low-latency local loopback tile serving (`Compression::Fast` + `FilterType::Sub`).
pub fn encode_rgba_png_fast(rgba: &[u8], width: u32, height: u32) -> Result<Vec<u8>> {
    encode_rgba_png_inner(
        rgba,
        width,
        height,
        png::Compression::Fast,
        Some(png::FilterType::Sub),
    )
}

fn encode_rgba_png_inner(
    rgba: &[u8],
    width: u32,
    height: u32,
    compression: png::Compression,
    filter: Option<png::FilterType>,
) -> Result<Vec<u8>> {
    if width == 0 || height == 0 {
        return Err(GehiError::invalid_input(
            "encode_rgba_png requires positive width and height",
        ));
    }
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|v| v.checked_mul(4))
        .ok_or_else(|| GehiError::budget_exceeded("RGBA PNG buffer size overflow"))?;
    if rgba.len() != expected {
        return Err(GehiError::invalid_input(format!(
            "Expected {expected} RGBA bytes for {width}x{height}, got {}",
            rgba.len()
        )));
    }

    let mut out = Vec::with_capacity(rgba.len() / 2);
    {
        let mut encoder = png::Encoder::new(&mut out, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(compression);
        if let Some(f) = filter {
            encoder.set_filter(f);
        }
        let mut writer = encoder
            .write_header()
            .map_err(|e| GehiError::io(format!("PNG header encode failed: {e}")))?;
        writer
            .write_image_data(rgba)
            .map_err(|e| GehiError::io(format!("PNG image encode failed: {e}")))?;
        writer
            .finish()
            .map_err(|e| GehiError::io(format!("PNG finalize failed: {e}")))?;
    }
    Ok(out)
}

/// Decodes encoded JPEG or PNG tile bytes into tightly-packed RGBA8 `(width, height, rgba)` pixels.
pub fn decode_encoded_xyz_to_rgba(bytes: &[u8], content_type: &str) -> Result<(u32, u32, Vec<u8>)> {
    if content_type.eq_ignore_ascii_case("image/png") || bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
        decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::ALPHA);
        let mut reader = decoder
            .read_info()
            .map_err(|e| GehiError::protocol(format!("Failed to read PNG header: {e}")))?;
        let mut buf = vec![0u8; reader.output_buffer_size()];
        let info = reader
            .next_frame(&mut buf)
            .map_err(|e| GehiError::protocol(format!("Failed to decode PNG frame: {e}")))?;
        let raw = &buf[..info.buffer_size()];
        let rgba = match info.color_type {
            png::ColorType::Rgba => raw.to_vec(),
            png::ColorType::Rgb => {
                let mut out = Vec::with_capacity((info.width * info.height * 4) as usize);
                for px in raw.as_chunks::<3>().0 {
                    out.extend_from_slice(&[px[0], px[1], px[2], 255]);
                }
                out
            }
            png::ColorType::GrayscaleAlpha => {
                let mut out = Vec::with_capacity((info.width * info.height * 4) as usize);
                for px in raw.as_chunks::<2>().0 {
                    out.extend_from_slice(&[px[0], px[0], px[0], px[1]]);
                }
                out
            }
            png::ColorType::Grayscale => {
                let mut out = Vec::with_capacity((info.width * info.height * 4) as usize);
                for &g in raw {
                    out.extend_from_slice(&[g, g, g, 255]);
                }
                out
            }
            other => {
                return Err(GehiError::protocol(format!(
                    "Unsupported PNG color type {other:?}"
                )));
            }
        };
        return Ok((info.width, info.height, rgba));
    }

    let opts = zune_jpeg::zune_core::options::DecoderOptions::default()
        .jpeg_set_out_colorspace(zune_jpeg::zune_core::colorspace::ColorSpace::RGBA);
    let mut decoder = zune_jpeg::JpegDecoder::new_with_options(std::io::Cursor::new(bytes), opts);
    let rgba = decoder
        .decode()
        .map_err(|e| GehiError::protocol(format!("Failed to decode JPEG tile: {e}")))?;
    let (w, h) = decoder
        .dimensions()
        .ok_or_else(|| GehiError::protocol("Missing JPEG dimensions after decode"))?;
    Ok((w as u32, h as u32, rgba))
}

fn validate_xyz(z: u8, x: u32, y: u32) -> Result<()> {
    if z > MAX_LEVEL {
        return Err(GehiError::invalid_input(format!(
            "XYZ zoom level {z} exceeds MAX_LEVEL ({MAX_LEVEL})"
        )));
    }
    let limit = 1u64 << z;
    if u64::from(x) >= limit || u64::from(y) >= limit {
        return Err(GehiError::invalid_input(format!(
            "XYZ tile ({z}/{x}/{y}) out of bounds (0..{})",
            limit - 1
        )));
    }
    Ok(())
}
