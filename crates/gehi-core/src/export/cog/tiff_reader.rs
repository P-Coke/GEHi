use crate::error::{GehiError, Result};
use crate::raster::geotiff::{TAG_GEO_KEY_DIRECTORY, TAG_MODEL_PIXEL_SCALE, TAG_MODEL_TIEPOINT};
use flate2::read::ZlibDecoder;
use std::io::Read;
use std::path::Path;
use tiff_core::{Tag, TagValue};

const TAG_GEO_DOUBLE_PARAMS: u16 = 34736;
const TAG_GEO_ASCII_PARAMS: u16 = 34737;

// Minimal pure-Rust GeoTIFF reader (Classic + BigTIFF, tiled/stripped,
// Uncompressed + Deflate + HorizontalDifferencing) for the pure-Rust overview
// fallback when GDAL binaries are unavailable.
// ============================================================================

pub(super) struct DecodedGeoTiff {
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) bands: usize,
    pub(super) pixels: Vec<u8>,
    pub(super) geo_tags: Vec<Tag>,
}

pub(super) fn read_geotiff_rgba_or_rgb(
    path: &Path,
    max_raster_bytes: Option<u64>,
) -> Result<DecodedGeoTiff> {
    let data = std::fs::read(path).map_err(|e| {
        GehiError::io(format!(
            "Failed to read source GeoTIFF '{}': {e}",
            path.display()
        ))
    })?;
    if data.len() < 8 {
        return Err(GehiError::invalid_input("Source TIFF is too short"));
    }

    let le = match &data[0..2] {
        b"II" => true,
        b"MM" => false,
        _ => return Err(GehiError::invalid_input("Invalid TIFF byte order header")),
    };
    let version = read_u16(&data, 2, le)?;
    let (is_big, ifd0_offset) = match version {
        42 => (false, u64::from(read_u32(&data, 4, le)?)),
        43 => {
            if data.len() < 16 {
                return Err(GehiError::invalid_input("Truncated BigTIFF header"));
            }
            (true, read_u64(&data, 8, le)?)
        }
        other => {
            return Err(GehiError::invalid_input(format!(
                "Unsupported TIFF version: {other}"
            )));
        }
    };

    let entries = parse_ifd(&data, ifd0_offset, le, is_big)?;

    let width = get_u64_tag(&entries, 256, &data, le)?
        .ok_or_else(|| GehiError::invalid_input("TIFF missing ImageWidth (256)"))?
        as u32;
    let height = get_u64_tag(&entries, 257, &data, le)?
        .ok_or_else(|| GehiError::invalid_input("TIFF missing ImageLength (257)"))?
        as u32;
    let compression = get_u64_tag(&entries, 259, &data, le)?.unwrap_or(1) as u16;
    let bands = get_u64_tag(&entries, 277, &data, le)?.unwrap_or(3) as usize;
    let predictor = get_u64_tag(&entries, 317, &data, le)?.unwrap_or(1) as u16;

    if bands != 3 && bands != 4 {
        return Err(GehiError::invalid_input(format!(
            "Pure-Rust overview fallback supports 3-band RGB or 4-band RGBA 8-bit GeoTIFFs, got {bands} bands"
        )));
    }

    let total_bytes = (width as usize)
        .checked_mul(height as usize)
        .and_then(|v| v.checked_mul(bands))
        .ok_or_else(|| GehiError::budget_exceeded("GeoTIFF pixel buffer size overflow"))?;
    if let Some(limit) = max_raster_bytes
        && limit > 0
        && (total_bytes as u64) > limit
    {
        return Err(GehiError::budget_exceeded(format!(
            "Pure-Rust overview fallback requires {total_bytes} uncompressed bytes ({width}x{height}x{bands}), exceeding max_raster_bytes ({limit})"
        ))
        .with_hint(
            "Install GDAL (`gdal_translate`) for streaming COG generation, reduce AOI/zoom, or raise max_raster_bytes.",
        ));
    }
    let mut pixels = vec![0u8; total_bytes];

    let tile_w = get_u64_tag(&entries, 322, &data, le)?.map(|v| v as usize);
    let tile_h = get_u64_tag(&entries, 323, &data, le)?.map(|v| v as usize);

    if let (Some(tw), Some(th)) = (tile_w, tile_h) {
        let offsets = get_u64_array_tag(&entries, 324, &data, le)?;
        let counts = get_u64_array_tag(&entries, 325, &data, le)?;
        if offsets.len() != counts.len() {
            return Err(GehiError::invalid_input(
                "TIFF TileOffsets / TileByteCounts length mismatch",
            ));
        }
        let tiles_x = (width as usize).div_ceil(tw);
        let tiles_y = (height as usize).div_ceil(th);
        for ty in 0..tiles_y {
            let y0 = ty * th;
            let copy_h = (height as usize - y0).min(th);
            for tx in 0..tiles_x {
                let block_idx = ty * tiles_x + tx;
                if block_idx >= offsets.len() {
                    break;
                }
                let off = offsets[block_idx] as usize;
                let cnt = counts[block_idx] as usize;
                if cnt == 0 {
                    continue;
                }
                if off.saturating_add(cnt) > data.len() {
                    return Err(GehiError::invalid_input("TIFF tile offset out of bounds"));
                }
                let expected = tw * th * bands;
                let mut block =
                    decompress_tiff_block(&data[off..off + cnt], compression, expected)?;
                if predictor == 2 {
                    undo_horizontal_differencing(&mut block, tw, th, bands);
                }
                let x0 = tx * tw;
                let copy_w = (width as usize - x0).min(tw);
                let row_bytes = copy_w * bands;
                for ly in 0..copy_h {
                    let src_off = ly * tw * bands;
                    let dst_off = ((y0 + ly) * (width as usize) + x0) * bands;
                    if src_off + row_bytes <= block.len() {
                        pixels[dst_off..dst_off + row_bytes]
                            .copy_from_slice(&block[src_off..src_off + row_bytes]);
                    }
                }
            }
        }
    } else {
        let offsets = get_u64_array_tag(&entries, 273, &data, le)?;
        let counts = get_u64_array_tag(&entries, 279, &data, le)?;
        let rows_per_strip = get_u64_tag(&entries, 278, &data, le)?
            .map(|v| v as usize)
            .unwrap_or(height as usize);
        for (strip_idx, (&off_u64, &cnt_u64)) in offsets.iter().zip(counts.iter()).enumerate() {
            let y0 = strip_idx * rows_per_strip;
            if y0 >= height as usize {
                break;
            }
            let strip_h = (height as usize - y0).min(rows_per_strip);
            let off = off_u64 as usize;
            let cnt = cnt_u64 as usize;
            if cnt == 0 {
                continue;
            }
            if off.saturating_add(cnt) > data.len() {
                return Err(GehiError::invalid_input("TIFF strip offset out of bounds"));
            }
            let expected = (width as usize) * strip_h * bands;
            let mut strip = decompress_tiff_block(&data[off..off + cnt], compression, expected)?;
            if predictor == 2 {
                undo_horizontal_differencing(&mut strip, width as usize, strip_h, bands);
            }
            let copy_len = expected.min(strip.len());
            let dst_off = y0 * (width as usize) * bands;
            pixels[dst_off..dst_off + copy_len].copy_from_slice(&strip[..copy_len]);
        }
    }

    // Preserve GeoTIFF tags if present.
    let mut geo_tags = Vec::new();
    if let Some(vals) = get_f64_array_tag(&entries, TAG_MODEL_PIXEL_SCALE, &data, le)? {
        geo_tags.push(Tag::new(TAG_MODEL_PIXEL_SCALE, TagValue::Double(vals)));
    }
    if let Some(vals) = get_f64_array_tag(&entries, TAG_MODEL_TIEPOINT, &data, le)? {
        geo_tags.push(Tag::new(TAG_MODEL_TIEPOINT, TagValue::Double(vals)));
    }
    if let Some(vals) = get_u16_array_tag(&entries, TAG_GEO_KEY_DIRECTORY, &data, le)? {
        geo_tags.push(Tag::new(TAG_GEO_KEY_DIRECTORY, TagValue::Short(vals)));
    }
    if let Some(vals) = get_f64_array_tag(&entries, TAG_GEO_DOUBLE_PARAMS, &data, le)? {
        geo_tags.push(Tag::new(TAG_GEO_DOUBLE_PARAMS, TagValue::Double(vals)));
    }
    if let Some(s) = get_ascii_tag(&entries, TAG_GEO_ASCII_PARAMS, &data)? {
        geo_tags.push(Tag::new(TAG_GEO_ASCII_PARAMS, TagValue::Ascii(s)));
    }

    Ok(DecodedGeoTiff {
        width,
        height,
        bands,
        pixels,
        geo_tags,
    })
}

fn decompress_tiff_block(raw: &[u8], compression: u16, expected_len: usize) -> Result<Vec<u8>> {
    match compression {
        1 => Ok(raw.to_vec()),
        8 | 32946 => {
            let mut decoder = ZlibDecoder::new(raw);
            let mut out = Vec::with_capacity(expected_len);
            decoder.read_to_end(&mut out).map_err(|e| {
                GehiError::invalid_input(format!("Failed to deflate-decompress TIFF block: {e}"))
            })?;
            Ok(out)
        }
        other => Err(GehiError::invalid_input(format!(
            "Pure-Rust overview fallback does not support TIFF compression code {other}; install gdal_translate for full COG support"
        ))),
    }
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

fn parse_ifd(data: &[u8], offset: u64, le: bool, is_big: bool) -> Result<Vec<IfdEntry>> {
    let pos = offset as usize;
    let (num_entries, mut cur) = if is_big {
        (read_u64(data, pos, le)? as usize, pos + 8)
    } else {
        (usize::from(read_u16(data, pos, le)?), pos + 2)
    };

    let entry_size = if is_big { 20 } else { 12 };
    let mut entries = Vec::with_capacity(num_entries);
    for _ in 0..num_entries {
        if cur + entry_size > data.len() {
            return Err(GehiError::invalid_input("Truncated TIFF IFD entry"));
        }
        let tag = read_u16(data, cur, le)?;
        let field_type = read_u16(data, cur + 2, le)?;
        let (count, value_offset, inline_bytes) = if is_big {
            let cnt = read_u64(data, cur + 4, le)?;
            let mut inline = [0u8; 8];
            inline.copy_from_slice(&data[cur + 12..cur + 20]);
            let val_off = read_u64(data, cur + 12, le)?;
            (cnt, val_off, inline)
        } else {
            let cnt = u64::from(read_u32(data, cur + 4, le)?);
            let mut inline = [0u8; 8];
            inline[..4].copy_from_slice(&data[cur + 8..cur + 12]);
            let val_off = u64::from(read_u32(data, cur + 8, le)?);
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
        cur += entry_size;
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

fn entry_raw_slice<'a>(entry: &'a IfdEntry, data: &'a [u8]) -> Result<&'a [u8]> {
    let elem_sz = type_byte_size(entry.field_type).ok_or_else(|| {
        GehiError::invalid_input(format!("Unsupported TIFF field type {}", entry.field_type))
    })?;
    let total = (entry.count as usize)
        .checked_mul(elem_sz)
        .ok_or_else(|| GehiError::invalid_input("TIFF tag size overflow"))?;
    let inline_cap = if entry.is_big { 8 } else { 4 };
    if total <= inline_cap {
        Ok(&entry.inline_bytes[..total])
    } else {
        let start = entry.value_offset as usize;
        if start.saturating_add(total) > data.len() {
            return Err(GehiError::invalid_input(
                "TIFF tag value offset out of bounds",
            ));
        }
        Ok(&data[start..start + total])
    }
}

fn get_u64_tag(entries: &[IfdEntry], tag: u16, data: &[u8], le: bool) -> Result<Option<u64>> {
    let Some(e) = entries.iter().find(|e| e.tag == tag) else {
        return Ok(None);
    };
    let slice = entry_raw_slice(e, data)?;
    let val = match e.field_type {
        3 => u64::from(read_u16(slice, 0, le)?),
        4 => u64::from(read_u32(slice, 0, le)?),
        16 => read_u64(slice, 0, le)?,
        other => {
            return Err(GehiError::invalid_input(format!(
                "Unexpected scalar integer TIFF field type {other} for tag {tag}"
            )));
        }
    };
    Ok(Some(val))
}

fn get_u64_array_tag(entries: &[IfdEntry], tag: u16, data: &[u8], le: bool) -> Result<Vec<u64>> {
    let Some(e) = entries.iter().find(|e| e.tag == tag) else {
        return Ok(Vec::new());
    };
    let slice = entry_raw_slice(e, data)?;
    let cnt = e.count as usize;
    let mut out = Vec::with_capacity(cnt);
    for i in 0..cnt {
        let v = match e.field_type {
            3 => u64::from(read_u16(slice, i * 2, le)?),
            4 => u64::from(read_u32(slice, i * 4, le)?),
            16 => read_u64(slice, i * 8, le)?,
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
    data: &[u8],
    le: bool,
) -> Result<Option<Vec<u16>>> {
    let Some(e) = entries.iter().find(|e| e.tag == tag) else {
        return Ok(None);
    };
    let slice = entry_raw_slice(e, data)?;
    let cnt = e.count as usize;
    let mut out = Vec::with_capacity(cnt);
    for i in 0..cnt {
        out.push(read_u16(slice, i * 2, le)?);
    }
    Ok(Some(out))
}

fn get_f64_array_tag(
    entries: &[IfdEntry],
    tag: u16,
    data: &[u8],
    le: bool,
) -> Result<Option<Vec<f64>>> {
    let Some(e) = entries.iter().find(|e| e.tag == tag) else {
        return Ok(None);
    };
    let slice = entry_raw_slice(e, data)?;
    let cnt = e.count as usize;
    let mut out = Vec::with_capacity(cnt);
    for i in 0..cnt {
        let bits = read_u64(slice, i * 8, le)?;
        out.push(f64::from_bits(bits));
    }
    Ok(Some(out))
}

fn get_ascii_tag(entries: &[IfdEntry], tag: u16, data: &[u8]) -> Result<Option<String>> {
    let Some(e) = entries.iter().find(|e| e.tag == tag) else {
        return Ok(None);
    };
    let slice = entry_raw_slice(e, data)?;
    let trimmed = slice.strip_suffix(&[0]).unwrap_or(slice);
    Ok(Some(String::from_utf8_lossy(trimmed).into_owned()))
}

fn read_u16(data: &[u8], off: usize, le: bool) -> Result<u16> {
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

fn read_u32(data: &[u8], off: usize, le: bool) -> Result<u32> {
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

fn read_u64(data: &[u8], off: usize, le: bool) -> Result<u64> {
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
