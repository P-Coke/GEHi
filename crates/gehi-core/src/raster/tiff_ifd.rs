use crate::error::{GehiError, Result};
use crate::raster::geotiff::{TAG_GEO_KEY_DIRECTORY, TAG_MODEL_PIXEL_SCALE, TAG_MODEL_TIEPOINT};
use flate2::read::ZlibDecoder;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use tiff_core::{Tag, TagValue};
use zune_jpeg::JpegDecoder;
use zune_jpeg::zune_core::bytestream::ZCursor;
use zune_jpeg::zune_core::colorspace::ColorSpace;
use zune_jpeg::zune_core::options::DecoderOptions;

pub const TAG_GEO_DOUBLE_PARAMS: u16 = 34736;
pub const TAG_GEO_ASCII_PARAMS: u16 = 34737;
const TAG_JPEG_TABLES: u16 = 347;

/// Spatial block layout of a TIFF IFD0 (either tiled or stripped).
#[derive(Debug, Clone)]
pub enum TiffLayout {
    Tiled {
        tile_w: usize,
        tile_h: usize,
        tiles_x: usize,
        tiles_y: usize,
        offsets: Vec<u64>,
        counts: Vec<u64>,
    },
    Stripped {
        rows_per_strip: usize,
        offsets: Vec<u64>,
        counts: Vec<u64>,
    },
}

/// File-backed streaming Classic/BigTIFF IFD0 reader.
///
/// Opens a GeoTIFF file using `Seek + Read` without loading the entire file into memory.
/// Supports Classic TIFF (42) and BigTIFF (43), Little Endian (`II`) and Big Endian (`MM`),
/// tiled and stripped layouts, Uncompressed (1), Deflate (8/32946 + horizontal predictor),
/// and JPEG (7, including shared `JPEGTables` tag 347).
pub struct TiffIfdReader {
    file: File,
    file_len: u64,
    pub width: u32,
    pub height: u32,
    pub bands: usize,
    pub compression: u16,
    pub predictor: u16,
    pub is_bigtiff: bool,
    pub layout: TiffLayout,
    pub model_pixel_scale: Option<Vec<f64>>,
    pub model_tiepoint: Option<Vec<f64>>,
    pub geo_key_directory: Option<Vec<u16>>,
    pub geo_double_params: Option<Vec<f64>>,
    pub geo_ascii_params: Option<String>,
    jpeg_tables: Option<Vec<u8>>,
    /// One-row decoded tile-band or strip cache so sequential stripe reads decode each block at most once.
    cached_band: Option<(usize, usize, Vec<u8>)>,
}

impl TiffIfdReader {
    /// Opens `path` and parses its Classic or BigTIFF IFD0 metadata and block index without reading
    /// image pixel payloads.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let mut file = File::open(path).map_err(|e| {
            GehiError::io(format!("Failed to open GeoTIFF '{}': {e}", path.display()))
        })?;
        let file_len = file
            .metadata()
            .map_err(|e| {
                GehiError::io(format!("Failed to stat GeoTIFF '{}': {e}", path.display()))
            })?
            .len();

        if file_len < 8 {
            return Err(GehiError::invalid_input("Source TIFF is too short"));
        }

        let mut hdr = [0u8; 16];
        file.read_exact(&mut hdr[..8])?;
        let le = match &hdr[0..2] {
            b"II" => true,
            b"MM" => false,
            _ => return Err(GehiError::invalid_input("Invalid TIFF byte order header")),
        };
        let version = read_u16_slice(&hdr, 2, le)?;
        let (is_bigtiff, ifd0_offset) = match version {
            42 => (false, u64::from(read_u32_slice(&hdr, 4, le)?)),
            43 => {
                if file_len < 16 {
                    return Err(GehiError::invalid_input("Truncated BigTIFF header"));
                }
                file.read_exact(&mut hdr[8..16])?;
                (true, read_u64_slice(&hdr, 8, le)?)
            }
            other => {
                return Err(GehiError::invalid_input(format!(
                    "Unsupported TIFF version: {other}"
                )));
            }
        };

        let entries = parse_ifd(&mut file, file_len, ifd0_offset, le, is_bigtiff)?;

        let width = get_u64_tag(&entries, 256, &mut file, file_len, le)?
            .ok_or_else(|| GehiError::invalid_input("TIFF missing ImageWidth (256)"))?
            as u32;
        let height = get_u64_tag(&entries, 257, &mut file, file_len, le)?
            .ok_or_else(|| GehiError::invalid_input("TIFF missing ImageLength (257)"))?
            as u32;
        let compression = get_u64_tag(&entries, 259, &mut file, file_len, le)?.unwrap_or(1) as u16;
        let bands = get_u64_tag(&entries, 277, &mut file, file_len, le)?.unwrap_or(3) as usize;
        let predictor = get_u64_tag(&entries, 317, &mut file, file_len, le)?.unwrap_or(1) as u16;

        let tile_w = get_u64_tag(&entries, 322, &mut file, file_len, le)?.map(|v| v as usize);
        let tile_h = get_u64_tag(&entries, 323, &mut file, file_len, le)?.map(|v| v as usize);

        let layout = if let (Some(tw), Some(th)) = (tile_w, tile_h) {
            if tw == 0 || th == 0 {
                return Err(GehiError::invalid_input(
                    "TIFF tile dimensions cannot be zero",
                ));
            }
            let offsets = get_u64_array_tag(&entries, 324, &mut file, file_len, le)?;
            let counts = get_u64_array_tag(&entries, 325, &mut file, file_len, le)?;
            if offsets.len() != counts.len() {
                return Err(GehiError::invalid_input(
                    "TIFF TileOffsets / TileByteCounts length mismatch",
                ));
            }
            let tiles_x = (width as usize).div_ceil(tw);
            let tiles_y = (height as usize).div_ceil(th);
            TiffLayout::Tiled {
                tile_w: tw,
                tile_h: th,
                tiles_x,
                tiles_y,
                offsets,
                counts,
            }
        } else {
            let offsets = get_u64_array_tag(&entries, 273, &mut file, file_len, le)?;
            let counts = get_u64_array_tag(&entries, 279, &mut file, file_len, le)?;
            if offsets.len() != counts.len() {
                return Err(GehiError::invalid_input(
                    "TIFF StripOffsets / StripByteCounts length mismatch",
                ));
            }
            let rows_per_strip = get_u64_tag(&entries, 278, &mut file, file_len, le)?
                .map(|v| (v as usize).max(1))
                .unwrap_or_else(|| (height as usize).max(1));
            TiffLayout::Stripped {
                rows_per_strip,
                offsets,
                counts,
            }
        };

        let model_pixel_scale =
            get_f64_array_tag(&entries, TAG_MODEL_PIXEL_SCALE, &mut file, file_len, le)?;
        let model_tiepoint =
            get_f64_array_tag(&entries, TAG_MODEL_TIEPOINT, &mut file, file_len, le)?;
        let geo_key_directory =
            get_u16_array_tag(&entries, TAG_GEO_KEY_DIRECTORY, &mut file, file_len, le)?;
        let geo_double_params =
            get_f64_array_tag(&entries, TAG_GEO_DOUBLE_PARAMS, &mut file, file_len, le)?;
        let geo_ascii_params = get_ascii_tag(&entries, TAG_GEO_ASCII_PARAMS, &mut file, file_len)?;
        let jpeg_tables = get_bytes_tag(&entries, TAG_JPEG_TABLES, &mut file, file_len)?;

        Ok(Self {
            file,
            file_len,
            width,
            height,
            bands,
            compression,
            predictor,
            is_bigtiff,
            layout,
            model_pixel_scale,
            model_tiepoint,
            geo_key_directory,
            geo_double_params,
            geo_ascii_params,
            jpeg_tables,
            cached_band: None,
        })
    }

    /// Computes the affine GeoTransform `[origin_x, pixel_w, 0.0, origin_y, 0.0, -pixel_h]`
    /// from `ModelPixelScaleTag` (33550) and `ModelTiepointTag` (33922), if present.
    pub fn geotransform(&self) -> Option<[f64; 6]> {
        let scale = self.model_pixel_scale.as_ref()?;
        let tie = self.model_tiepoint.as_ref()?;
        if scale.len() < 2 || tie.len() < 6 {
            return None;
        }
        let sx = scale[0];
        let sy = scale[1];
        let i_px = tie[0];
        let j_px = tie[1];
        let x_geo = tie[3];
        let y_geo = tie[4];
        let origin_x = x_geo - i_px * sx;
        let origin_y = y_geo + j_px * sy;
        Some([origin_x, sx, 0.0, origin_y, 0.0, -sy])
    }

    /// Extracts the EPSG code from `GeoKeyDirectoryTag` (34735) when stored inline in
    /// `ProjectedCSTypeGeoKey` (3072) or `GeographicTypeGeoKey` (2048).
    pub fn epsg_code(&self) -> Option<u32> {
        let keys = self.geo_key_directory.as_ref()?;
        if keys.len() < 4 {
            return None;
        }
        let num_keys = usize::from(keys[3]);
        let mut geographic: Option<u32> = None;
        for i in 0..num_keys {
            let base = 4 + i * 4;
            if base + 4 > keys.len() {
                break;
            }
            let key_id = keys[base];
            let tiff_tag_loc = keys[base + 1];
            let count = keys[base + 2];
            let val = keys[base + 3];
            if tiff_tag_loc == 0 && count == 1 && val > 0 && val != 32767 {
                if key_id == 3072 {
                    return Some(u32::from(val));
                }
                if key_id == 2048 {
                    geographic = Some(u32::from(val));
                }
            }
        }
        geographic
    }

    /// Returns all parsed GeoTIFF tags as `tiff_core::Tag` values ready to copy into an output TIFF.
    pub fn geo_tags(&self) -> Vec<Tag> {
        let mut tags = Vec::new();
        if let Some(vals) = &self.model_pixel_scale {
            tags.push(Tag::new(
                TAG_MODEL_PIXEL_SCALE,
                TagValue::Double(vals.clone()),
            ));
        }
        if let Some(vals) = &self.model_tiepoint {
            tags.push(Tag::new(TAG_MODEL_TIEPOINT, TagValue::Double(vals.clone())));
        }
        if let Some(vals) = &self.geo_key_directory {
            tags.push(Tag::new(
                TAG_GEO_KEY_DIRECTORY,
                TagValue::Short(vals.clone()),
            ));
        }
        if let Some(vals) = &self.geo_double_params {
            tags.push(Tag::new(
                TAG_GEO_DOUBLE_PARAMS,
                TagValue::Double(vals.clone()),
            ));
        }
        if let Some(s) = &self.geo_ascii_params {
            tags.push(Tag::new(TAG_GEO_ASCII_PARAMS, TagValue::Ascii(s.clone())));
        }
        tags
    }

    /// Reads and decodes a single raw tile or strip (`block_idx`) into a row-major interleaved
    /// `block_w * block_h * bands` pixel buffer.
    pub fn read_block_decoded(
        &mut self,
        block_idx: usize,
        block_w: usize,
        block_h: usize,
    ) -> Result<Vec<u8>> {
        let (off, cnt) = match &self.layout {
            TiffLayout::Tiled {
                offsets, counts, ..
            }
            | TiffLayout::Stripped {
                offsets, counts, ..
            } => {
                if block_idx >= offsets.len() {
                    return Ok(vec![0u8; block_w * block_h * self.bands]);
                }
                (offsets[block_idx], counts[block_idx])
            }
        };

        let expected = block_w * block_h * self.bands;
        if cnt == 0 {
            return Ok(vec![0u8; expected]);
        }
        if off.saturating_add(cnt) > self.file_len {
            return Err(GehiError::invalid_input(
                "TIFF tile/strip offset out of bounds",
            ));
        }

        let mut raw = vec![0u8; cnt as usize];
        self.file.seek(SeekFrom::Start(off))?;
        self.file.read_exact(&mut raw)?;

        let mut block = decompress_tiff_block(
            &raw,
            self.compression,
            block_w,
            block_h,
            self.bands,
            self.jpeg_tables.as_deref(),
        )?;
        if self.predictor == 2 && self.compression != 7 {
            undo_horizontal_differencing(&mut block, block_w, block_h, self.bands);
        }
        if block.len() < expected {
            block.resize(expected, 0);
        }
        Ok(block)
    }

    /// Streams rows `[y0 .. y0 + stripe_h]` (clamped to `self.height`) into `dst`.
    ///
    /// `dst` must have length `>= actual_h * width * bands`, where
    /// `actual_h = (self.height as usize).saturating_sub(y0).min(stripe_h)`.
    /// Sequential top-to-bottom reads cache the active tile-row or strip so every encoded block in
    /// the TIFF is read and decompressed at most once.
    pub fn read_stripe(&mut self, y0: usize, stripe_h: usize, dst: &mut [u8]) -> Result<usize> {
        let width = self.width as usize;
        let height = self.height as usize;
        let bands = self.bands;
        if y0 >= height || stripe_h == 0 {
            return Ok(0);
        }
        let actual_h = (height - y0).min(stripe_h);
        let row_bytes = width * bands;
        let needed = actual_h * row_bytes;
        if dst.len() < needed {
            return Err(GehiError::invalid_input(format!(
                "read_stripe destination buffer too small: got {}, need {needed}",
                dst.len()
            )));
        }
        dst[..needed].fill(0);

        match self.layout.clone() {
            TiffLayout::Tiled {
                tile_w,
                tile_h,
                tiles_x,
                tiles_y,
                ..
            } => {
                let first_ty = y0 / tile_h;
                let last_ty = ((y0 + actual_h - 1) / tile_h).min(tiles_y.saturating_sub(1));
                for ty in first_ty..=last_ty {
                    self.ensure_tile_row_cached(ty, tile_w, tile_h, tiles_x)?;
                    let (_, cached_h, cached_buf) =
                        self.cached_band.as_ref().expect("tile row cache populated");
                    let band_y0 = ty * tile_h;
                    let overlap_start = y0.max(band_y0);
                    let overlap_end = (y0 + actual_h).min(band_y0 + *cached_h);
                    for y in overlap_start..overlap_end {
                        let src_off = (y - band_y0) * row_bytes;
                        let dst_off = (y - y0) * row_bytes;
                        dst[dst_off..dst_off + row_bytes]
                            .copy_from_slice(&cached_buf[src_off..src_off + row_bytes]);
                    }
                }
            }
            TiffLayout::Stripped {
                rows_per_strip,
                offsets,
                ..
            } => {
                let num_strips = offsets.len();
                let first_s = y0 / rows_per_strip;
                let last_s =
                    ((y0 + actual_h - 1) / rows_per_strip).min(num_strips.saturating_sub(1));
                for strip_idx in first_s..=last_s {
                    self.ensure_strip_cached(strip_idx, rows_per_strip)?;
                    let (_, cached_h, cached_buf) =
                        self.cached_band.as_ref().expect("strip cache populated");
                    let band_y0 = strip_idx * rows_per_strip;
                    let overlap_start = y0.max(band_y0);
                    let overlap_end = (y0 + actual_h).min(band_y0 + *cached_h);
                    for y in overlap_start..overlap_end {
                        let src_off = (y - band_y0) * row_bytes;
                        let dst_off = (y - y0) * row_bytes;
                        dst[dst_off..dst_off + row_bytes]
                            .copy_from_slice(&cached_buf[src_off..src_off + row_bytes]);
                    }
                }
            }
        }

        Ok(actual_h)
    }

    fn ensure_tile_row_cached(
        &mut self,
        ty: usize,
        tile_w: usize,
        tile_h: usize,
        tiles_x: usize,
    ) -> Result<()> {
        if let Some((cached_idx, _, _)) = &self.cached_band
            && *cached_idx == ty
        {
            return Ok(());
        }
        let width = self.width as usize;
        let height = self.height as usize;
        let bands = self.bands;
        let y0 = ty * tile_h;
        let band_h = height.saturating_sub(y0).min(tile_h);
        let mut band_buf = vec![0u8; band_h * width * bands];

        for tx in 0..tiles_x {
            let block_idx = ty * tiles_x + tx;
            let block = self.read_block_decoded(block_idx, tile_w, tile_h)?;
            let x0 = tx * tile_w;
            let copy_w = width.saturating_sub(x0).min(tile_w);
            let copy_bytes = copy_w * bands;
            for ly in 0..band_h {
                let src_off = ly * tile_w * bands;
                let dst_off = (ly * width + x0) * bands;
                if src_off + copy_bytes <= block.len() {
                    band_buf[dst_off..dst_off + copy_bytes]
                        .copy_from_slice(&block[src_off..src_off + copy_bytes]);
                }
            }
        }
        self.cached_band = Some((ty, band_h, band_buf));
        Ok(())
    }

    fn ensure_strip_cached(&mut self, strip_idx: usize, rows_per_strip: usize) -> Result<()> {
        if let Some((cached_idx, _, _)) = &self.cached_band
            && *cached_idx == strip_idx
        {
            return Ok(());
        }
        let width = self.width as usize;
        let height = self.height as usize;
        let y0 = strip_idx * rows_per_strip;
        let strip_h = height.saturating_sub(y0).min(rows_per_strip);
        let block = self.read_block_decoded(strip_idx, width, strip_h)?;
        self.cached_band = Some((strip_idx, strip_h, block));
        Ok(())
    }
}

fn decompress_tiff_block(
    raw: &[u8],
    compression: u16,
    block_w: usize,
    block_h: usize,
    bands: usize,
    jpeg_tables: Option<&[u8]>,
) -> Result<Vec<u8>> {
    let expected = block_w * block_h * bands;
    match compression {
        1 => Ok(raw.to_vec()),
        8 | 32946 => {
            let mut decoder = ZlibDecoder::new(raw);
            let mut out = Vec::with_capacity(expected);
            decoder.read_to_end(&mut out).map_err(|e| {
                GehiError::invalid_input(format!("Failed to deflate-decompress TIFF block: {e}"))
            })?;
            Ok(out)
        }
        7 => decode_tiff_jpeg_block(raw, block_w, block_h, bands, jpeg_tables),
        50000 => zstd::stream::decode_all(std::io::Cursor::new(raw)).map_err(|e| {
            GehiError::invalid_input(format!("Failed to zstd-decompress TIFF block: {e}"))
        }),
        other => Err(GehiError::invalid_input(format!(
            "Pure-Rust TIFF reader does not support compression code {other}; install gdal_translate for full COG support"
        ))),
    }
}

fn decode_tiff_jpeg_block(
    raw: &[u8],
    block_w: usize,
    block_h: usize,
    bands: usize,
    jpeg_tables: Option<&[u8]>,
) -> Result<Vec<u8>> {
    // If JPEGTables (tag 347) is provided and the block omits DQT (0xFFDB), splice the table
    // segments immediately after SOI (0xFFD8) to form a standard standalone JPEG stream.
    let spliced: Vec<u8>;
    let jpeg_bytes: &[u8] = if let Some(tables) = jpeg_tables
        && tables.len() >= 4
        && tables[0] == 0xFF
        && tables[1] == 0xD8
        && raw.len() >= 2
        && raw[0] == 0xFF
        && raw[1] == 0xD8
        && !jpeg_has_dqt_marker(raw)
    {
        let tables_end = if tables[tables.len() - 2] == 0xFF && tables[tables.len() - 1] == 0xD9 {
            tables.len() - 2
        } else {
            tables.len()
        };
        spliced = [&raw[..2], &tables[2..tables_end], &raw[2..]].concat();
        &spliced
    } else {
        raw
    };

    let options = DecoderOptions::default().jpeg_set_out_colorspace(ColorSpace::RGB);
    let mut decoder = JpegDecoder::new_with_options(ZCursor::new(jpeg_bytes), options);
    decoder.decode_headers().map_err(|e| {
        GehiError::invalid_input(format!("Failed to decode JPEG TIFF block headers: {e}"))
    })?;
    let info = decoder.info().ok_or_else(|| {
        GehiError::invalid_input("JPEG TIFF block decoder did not populate dimensions")
    })?;
    let dec_w = usize::from(info.width);
    let dec_h = usize::from(info.height);
    let pixels = decoder.decode().map_err(|e| {
        GehiError::invalid_input(format!("Failed to decode JPEG TIFF block pixels: {e}"))
    })?;

    let dec_px = dec_w * dec_h;
    let src_bands = if dec_px > 0 && pixels.len().is_multiple_of(dec_px) {
        pixels.len() / dec_px
    } else {
        return Err(GehiError::invalid_input(format!(
            "Decoded JPEG TIFF block size {} does not match {dec_w}x{dec_h}",
            pixels.len()
        )));
    };

    if dec_w == block_w && dec_h == block_h && src_bands == bands {
        return Ok(pixels);
    }

    let mut out = vec![0u8; block_w * block_h * bands];
    let copy_w = dec_w.min(block_w);
    let copy_h = dec_h.min(block_h);
    for y in 0..copy_h {
        for x in 0..copy_w {
            let src_i = (y * dec_w + x) * src_bands;
            let dst_i = (y * block_w + x) * bands;
            match (src_bands, bands) {
                (3, 3) => {
                    out[dst_i..dst_i + 3].copy_from_slice(&pixels[src_i..src_i + 3]);
                }
                (3, 4) => {
                    out[dst_i..dst_i + 3].copy_from_slice(&pixels[src_i..src_i + 3]);
                    out[dst_i + 3] = 255;
                }
                (1, 3) => {
                    let g = pixels[src_i];
                    out[dst_i] = g;
                    out[dst_i + 1] = g;
                    out[dst_i + 2] = g;
                }
                (1, 4) => {
                    let g = pixels[src_i];
                    out[dst_i] = g;
                    out[dst_i + 1] = g;
                    out[dst_i + 2] = g;
                    out[dst_i + 3] = 255;
                }
                (4, 3) => {
                    out[dst_i..dst_i + 3].copy_from_slice(&pixels[src_i..src_i + 3]);
                }
                (4, 4) => {
                    out[dst_i..dst_i + 4].copy_from_slice(&pixels[src_i..src_i + 4]);
                }
                _ => {
                    let c = src_bands.min(bands);
                    out[dst_i..dst_i + c].copy_from_slice(&pixels[src_i..src_i + c]);
                }
            }
        }
    }
    Ok(out)
}

fn jpeg_has_dqt_marker(bytes: &[u8]) -> bool {
    let mut pos = 2usize;
    while pos + 1 < bytes.len() {
        if bytes[pos] != 0xFF {
            break;
        }
        while pos < bytes.len() && bytes[pos] == 0xFF {
            pos += 1;
        }
        if pos >= bytes.len() {
            break;
        }
        let marker = bytes[pos];
        pos += 1;
        if marker == 0xDB {
            return true;
        }
        if marker == 0xDA || marker == 0xD9 {
            break;
        }
        if marker == 0x00 || marker == 0x01 || (0xD0..=0xD8).contains(&marker) {
            continue;
        }
        if pos + 2 > bytes.len() {
            break;
        }
        let seg_len = u16::from_be_bytes([bytes[pos], bytes[pos + 1]]) as usize;
        if seg_len < 2 || pos + seg_len > bytes.len() {
            break;
        }
        pos += seg_len;
    }
    false
}

fn undo_horizontal_differencing(buf: &mut [u8], width: usize, height: usize, bands: usize) {
    let row_bytes = width * bands;
    for y in 0..height {
        let row_start = y * row_bytes;
        if row_start + row_bytes > buf.len() {
            break;
        }
        let row = &mut buf[row_start..row_start + row_bytes];
        for i in bands..row_bytes {
            row[i] = row[i].wrapping_add(row[i - bands]);
        }
    }
}

struct IfdEntry {
    tag: u16,
    field_type: u16,
    count: u64,
    value_offset: u64,
    inline_bytes: [u8; 8],
    is_big: bool,
}

fn parse_ifd(
    file: &mut File,
    file_len: u64,
    offset: u64,
    le: bool,
    is_big: bool,
) -> Result<Vec<IfdEntry>> {
    if offset >= file_len {
        return Err(GehiError::invalid_input("TIFF IFD offset out of bounds"));
    }
    file.seek(SeekFrom::Start(offset))?;
    let num_entries: usize = if is_big {
        let mut buf = [0u8; 8];
        file.read_exact(&mut buf)?;
        read_u64_slice(&buf, 0, le)?.min(4096) as usize
    } else {
        let mut buf = [0u8; 2];
        file.read_exact(&mut buf)?;
        usize::from(read_u16_slice(&buf, 0, le)?)
    };

    let entry_size = if is_big { 20usize } else { 12usize };
    let mut raw_entries = vec![0u8; num_entries * entry_size];
    file.read_exact(&mut raw_entries)
        .map_err(|_| GehiError::invalid_input("Truncated TIFF IFD entry table"))?;

    let mut entries = Vec::with_capacity(num_entries);
    for i in 0..num_entries {
        let cur = i * entry_size;
        let tag = read_u16_slice(&raw_entries, cur, le)?;
        let field_type = read_u16_slice(&raw_entries, cur + 2, le)?;
        let (count, value_offset, inline_bytes) = if is_big {
            let cnt = read_u64_slice(&raw_entries, cur + 4, le)?;
            let mut inline = [0u8; 8];
            inline.copy_from_slice(&raw_entries[cur + 12..cur + 20]);
            let val_off = read_u64_slice(&raw_entries, cur + 12, le)?;
            (cnt, val_off, inline)
        } else {
            let cnt = u64::from(read_u32_slice(&raw_entries, cur + 4, le)?);
            let mut inline = [0u8; 8];
            inline[..4].copy_from_slice(&raw_entries[cur + 8..cur + 12]);
            let val_off = u64::from(read_u32_slice(&raw_entries, cur + 8, le)?);
            (cnt, val_off, inline)
        };
        entries.push(IfdEntry {
            tag,
            field_type,
            count,
            value_offset,
            inline_bytes,
            is_big,
        });
    }
    Ok(entries)
}

fn type_byte_size(field_type: u16) -> Option<usize> {
    match field_type {
        1 | 2 | 6 | 7 => Some(1),
        3 | 8 => Some(2),
        4 | 9 | 11 => Some(4),
        5 | 10 | 12 | 16 | 17 | 18 => Some(8),
        _ => None,
    }
}

fn read_entry_bytes(entry: &IfdEntry, file: &mut File, file_len: u64) -> Result<Vec<u8>> {
    let elem_sz = type_byte_size(entry.field_type).ok_or_else(|| {
        GehiError::invalid_input(format!("Unsupported TIFF field type {}", entry.field_type))
    })?;
    let total = (entry.count as usize)
        .checked_mul(elem_sz)
        .ok_or_else(|| GehiError::invalid_input("TIFF tag size overflow"))?;
    let inline_cap = if entry.is_big { 8 } else { 4 };
    if total <= inline_cap {
        Ok(entry.inline_bytes[..total].to_vec())
    } else {
        if entry.value_offset.saturating_add(total as u64) > file_len {
            return Err(GehiError::invalid_input(
                "TIFF tag value offset out of bounds",
            ));
        }
        let mut buf = vec![0u8; total];
        file.seek(SeekFrom::Start(entry.value_offset))?;
        file.read_exact(&mut buf)?;
        Ok(buf)
    }
}

fn get_u64_tag(
    entries: &[IfdEntry],
    tag: u16,
    file: &mut File,
    file_len: u64,
    le: bool,
) -> Result<Option<u64>> {
    let Some(e) = entries.iter().find(|e| e.tag == tag) else {
        return Ok(None);
    };
    let slice = read_entry_bytes(e, file, file_len)?;
    let val = match e.field_type {
        3 => u64::from(read_u16_slice(&slice, 0, le)?),
        4 => u64::from(read_u32_slice(&slice, 0, le)?),
        16 => read_u64_slice(&slice, 0, le)?,
        other => {
            return Err(GehiError::invalid_input(format!(
                "Unexpected scalar integer TIFF field type {other} for tag {tag}"
            )));
        }
    };
    Ok(Some(val))
}

fn get_u64_array_tag(
    entries: &[IfdEntry],
    tag: u16,
    file: &mut File,
    file_len: u64,
    le: bool,
) -> Result<Vec<u64>> {
    let Some(e) = entries.iter().find(|e| e.tag == tag) else {
        return Ok(Vec::new());
    };
    let slice = read_entry_bytes(e, file, file_len)?;
    let cnt = e.count as usize;
    let mut out = Vec::with_capacity(cnt);
    for i in 0..cnt {
        let v = match e.field_type {
            3 => u64::from(read_u16_slice(&slice, i * 2, le)?),
            4 => u64::from(read_u32_slice(&slice, i * 4, le)?),
            16 => read_u64_slice(&slice, i * 8, le)?,
            other => {
                return Err(GehiError::invalid_input(format!(
                    "Unexpected integer array TIFF field type {other} for tag {tag}"
                )));
            }
        };
        out.push(v);
    }
    Ok(out)
}

fn get_u16_array_tag(
    entries: &[IfdEntry],
    tag: u16,
    file: &mut File,
    file_len: u64,
    le: bool,
) -> Result<Option<Vec<u16>>> {
    let Some(e) = entries.iter().find(|e| e.tag == tag) else {
        return Ok(None);
    };
    let slice = read_entry_bytes(e, file, file_len)?;
    let cnt = e.count as usize;
    let mut out = Vec::with_capacity(cnt);
    for i in 0..cnt {
        out.push(read_u16_slice(&slice, i * 2, le)?);
    }
    Ok(Some(out))
}

fn get_f64_array_tag(
    entries: &[IfdEntry],
    tag: u16,
    file: &mut File,
    file_len: u64,
    le: bool,
) -> Result<Option<Vec<f64>>> {
    let Some(e) = entries.iter().find(|e| e.tag == tag) else {
        return Ok(None);
    };
    let slice = read_entry_bytes(e, file, file_len)?;
    let cnt = e.count as usize;
    let mut out = Vec::with_capacity(cnt);
    for i in 0..cnt {
        let bits = read_u64_slice(&slice, i * 8, le)?;
        out.push(f64::from_bits(bits));
    }
    Ok(Some(out))
}

fn get_ascii_tag(
    entries: &[IfdEntry],
    tag: u16,
    file: &mut File,
    file_len: u64,
) -> Result<Option<String>> {
    let Some(e) = entries.iter().find(|e| e.tag == tag) else {
        return Ok(None);
    };
    let slice = read_entry_bytes(e, file, file_len)?;
    let trimmed = slice.strip_suffix(&[0]).unwrap_or(&slice);
    Ok(Some(String::from_utf8_lossy(trimmed).into_owned()))
}

fn get_bytes_tag(
    entries: &[IfdEntry],
    tag: u16,
    file: &mut File,
    file_len: u64,
) -> Result<Option<Vec<u8>>> {
    let Some(e) = entries.iter().find(|e| e.tag == tag) else {
        return Ok(None);
    };
    Ok(Some(read_entry_bytes(e, file, file_len)?))
}

fn read_u16_slice(data: &[u8], off: usize, le: bool) -> Result<u16> {
    if off + 2 > data.len() {
        return Err(GehiError::invalid_input("Unexpected EOF reading TIFF u16"));
    }
    let b = [data[off], data[off + 1]];
    Ok(if le {
        u16::from_le_bytes(b)
    } else {
        u16::from_be_bytes(b)
    })
}

fn read_u32_slice(data: &[u8], off: usize, le: bool) -> Result<u32> {
    if off + 4 > data.len() {
        return Err(GehiError::invalid_input("Unexpected EOF reading TIFF u32"));
    }
    let b = [data[off], data[off + 1], data[off + 2], data[off + 3]];
    Ok(if le {
        u32::from_le_bytes(b)
    } else {
        u32::from_be_bytes(b)
    })
}

fn read_u64_slice(data: &[u8], off: usize, le: bool) -> Result<u64> {
    if off + 8 > data.len() {
        return Err(GehiError::invalid_input("Unexpected EOF reading TIFF u64"));
    }
    let b = [
        data[off],
        data[off + 1],
        data[off + 2],
        data[off + 3],
        data[off + 4],
        data[off + 5],
        data[off + 6],
        data[off + 7],
    ];
    Ok(if le {
        u64::from_le_bytes(b)
    } else {
        u64::from_be_bytes(b)
    })
}
