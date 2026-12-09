use crate::error::{GehiError, Result};
use std::ops::Deref;
use std::sync::{Arc, Mutex};
use zune_jpeg::JpegDecoder;
use zune_jpeg::zune_core::bytestream::ZCursor;
use zune_jpeg::zune_core::colorspace::ColorSpace;
use zune_jpeg::zune_core::options::DecoderOptions;

/// Standard Keyhole tile width and height in pixels.
pub const TILE_SIZE: usize = 256;

/// Exact byte length of a decoded 256x256 RGB8 tile (`256 * 256 * 3 = 196_608`).
pub const RGB_TILE_BYTES: usize = TILE_SIZE * TILE_SIZE * 3;

/// Default maximum number of reusable 196 KiB RGB tile buffers retained by [`TileBufferPool`]
/// (`256 * 196_608 ≈ 48 MiB`).
pub const DEFAULT_TILE_POOL_CAPACITY: usize = 256;

/// Thread-safe bounded pool of reusable `196_608`-byte (`256x256x3`) RGB8 tile buffers.
///
/// Paired with [`validate_and_decode_jpeg_pooled`] and [`PooledRgbTile`], this eliminates
/// repeated 196 KiB heap allocations during high-throughput JPEG tile decoding.
#[derive(Debug, Clone)]
pub struct TileBufferPool {
    inner: Arc<Mutex<Vec<Vec<u8>>>>,
    max_buffers: usize,
}

impl Default for TileBufferPool {
    fn default() -> Self {
        Self::new(DEFAULT_TILE_POOL_CAPACITY)
    }
}

impl TileBufferPool {
    /// Creates a new pool retaining at most `max_buffers` reusable 196 KiB tile buffers.
    pub fn new(max_buffers: usize) -> Self {
        Self {
            inner: Arc::new(Mutex::new(Vec::with_capacity(max_buffers.min(64)))),
            max_buffers,
        }
    }

    /// Acquires a `RGB_TILE_BYTES`-length buffer from the pool, or allocates a fresh one if empty.
    pub fn acquire(&self) -> Vec<u8> {
        let reused = self.inner.lock().ok().and_then(|mut guard| guard.pop());
        match reused {
            Some(mut buf) => {
                buf.resize(RGB_TILE_BYTES, 0);
                buf
            }
            None => vec![0u8; RGB_TILE_BYTES],
        }
    }

    /// Returns a buffer to the pool if its capacity is at least `RGB_TILE_BYTES` and the pool
    /// has not reached `max_buffers`.
    pub fn release(&self, buf: Vec<u8>) {
        if self.max_buffers == 0 || buf.capacity() < RGB_TILE_BYTES {
            return;
        }
        if let Ok(mut guard) = self.inner.lock()
            && guard.len() < self.max_buffers
        {
            guard.push(buf);
        }
    }

    /// Number of idle buffers currently cached in the pool.
    pub fn len(&self) -> usize {
        self.inner.lock().map(|g| g.len()).unwrap_or(0)
    }

    /// Returns `true` if no idle buffers are currently cached in the pool.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Configured upper bound on cached buffers.
    pub fn max_buffers(&self) -> usize {
        self.max_buffers
    }
}

/// RAII wrapper around an [`RgbTile`] whose `196_608`-byte buffer is automatically returned to
/// its originating [`TileBufferPool`] when dropped.
#[derive(Debug)]
pub struct PooledRgbTile {
    tile: Option<RgbTile>,
    pool: TileBufferPool,
}

impl PooledRgbTile {
    /// Borrows the underlying [`RgbTile`].
    #[inline]
    pub fn as_rgb_tile(&self) -> &RgbTile {
        self.tile
            .as_ref()
            .expect("PooledRgbTile inner tile is present until Drop or into_rgb_tile")
    }

    /// Detaches the [`RgbTile`] from the pool so the caller takes ownership of its buffer.
    pub fn into_rgb_tile(mut self) -> RgbTile {
        self.tile
            .take()
            .expect("PooledRgbTile inner tile is present until Drop or into_rgb_tile")
    }
}

impl Deref for PooledRgbTile {
    type Target = RgbTile;

    #[inline]
    fn deref(&self) -> &Self::Target {
        self.as_rgb_tile()
    }
}

impl AsRef<RgbTile> for PooledRgbTile {
    #[inline]
    fn as_ref(&self) -> &RgbTile {
        self.as_rgb_tile()
    }
}

impl PartialEq for PooledRgbTile {
    fn eq(&self, other: &Self) -> bool {
        self.as_rgb_tile() == other.as_rgb_tile()
    }
}

impl PartialEq<RgbTile> for PooledRgbTile {
    fn eq(&self, other: &RgbTile) -> bool {
        self.as_rgb_tile() == other
    }
}

impl Drop for PooledRgbTile {
    fn drop(&mut self) {
        if let Some(tile) = self.tile.take() {
            self.pool.release(tile.data);
        }
    }
}

/// Minimal JPEG header metadata parsed from SOF/APP14 markers without decoding pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JpegHeaderInfo {
    pub width: u16,
    pub height: u16,
    pub components: u8,
    /// Horizontal and vertical luma-to-chroma subsampling factors (`[2, 2]` for 4:2:0,
    /// `[2, 1]` for 4:2:2, `[1, 1]` for 4:4:4 or grayscale).
    pub ycbcr_subsampling: [u16; 2],
    /// `true` if the JPEG explicitly signals RGB (Adobe APP14 transform 0 or component IDs `'R','G','B'`).
    pub is_rgb: bool,
}

/// Parses JPEG framing and SOF header metadata without allocating or decoding pixel data.
///
/// Validates SOI (`0xFF 0xD8`), EOI (`0xFF 0xD9`), and SOF frame dimensions/components/subsampling.
pub fn inspect_jpeg_header(bytes: &[u8]) -> Result<JpegHeaderInfo> {
    let trimmed = validate_jpeg_bytes(bytes)?;
    let mut pos = 2usize; // Skip SOI (0xFF 0xD8)
    let mut adobe_transform: Option<u8> = None;

    while pos + 1 < trimmed.len() {
        // Skip fill 0xFF bytes before marker.
        if trimmed[pos] != 0xFF {
            return Err(GehiError::protocol(format!(
                "Malformed JPEG stream: expected marker prefix 0xFF at offset {pos}"
            )));
        }
        while pos < trimmed.len() && trimmed[pos] == 0xFF {
            pos += 1;
        }
        if pos >= trimmed.len() {
            break;
        }
        let marker = trimmed[pos];
        pos += 1;

        // Standalone markers without length field.
        if marker == 0x00 || marker == 0x01 || (0xD0..=0xD9).contains(&marker) {
            if marker == 0xD9 {
                break;
            }
            continue;
        }

        if pos + 2 > trimmed.len() {
            return Err(GehiError::protocol(
                "Malformed JPEG stream: truncated marker length",
            ));
        }
        let seg_len = u16::from_be_bytes([trimmed[pos], trimmed[pos + 1]]) as usize;
        if seg_len < 2 || pos + seg_len > trimmed.len() {
            return Err(GehiError::protocol(format!(
                "Malformed JPEG stream: invalid segment length {seg_len} for marker 0xFF{marker:02X}"
            )));
        }
        let seg_data = &trimmed[pos + 2..pos + seg_len];

        // Adobe APP14 marker ("Adobe\0" + version/flags + transform byte at offset 11).
        if marker == 0xEE && seg_data.len() >= 12 && &seg_data[0..5] == b"Adobe" {
            adobe_transform = Some(seg_data[11]);
        }

        // SOF0..SOF3, SOF5..SOF7, SOF9..SOF11, SOF13..SOF15 (exclude DHT=0xC4, JPG=0xC8, DAC=0xCC).
        let is_sof = (0xC0..=0xCF).contains(&marker) && !matches!(marker, 0xC4 | 0xC8 | 0xCC);
        if is_sof {
            if seg_data.len() < 6 {
                return Err(GehiError::protocol(
                    "Malformed JPEG stream: truncated SOF segment",
                ));
            }
            let height = u16::from_be_bytes([seg_data[1], seg_data[2]]);
            let width = u16::from_be_bytes([seg_data[3], seg_data[4]]);
            let components = seg_data[5];
            let needed = 6 + usize::from(components) * 3;
            if seg_data.len() < needed {
                return Err(GehiError::protocol(
                    "Malformed JPEG stream: truncated SOF component table",
                ));
            }

            let mut comp_ids = [0u8; 4];
            let mut max_h = 1u8;
            let mut max_v = 1u8;
            let mut min_h = u8::MAX;
            let mut min_v = u8::MAX;
            for (i, comp_entry) in seg_data[6..needed].as_chunks::<3>().0.iter().enumerate() {
                if let Some(slot) = comp_ids.get_mut(i) {
                    *slot = comp_entry[0];
                }
                let hv = comp_entry[1];
                let h = (hv >> 4).max(1);
                let v = (hv & 0x0F).max(1);
                max_h = max_h.max(h);
                max_v = max_v.max(v);
                min_h = min_h.min(h);
                min_v = min_v.min(v);
            }
            let ycbcr_subsampling = if components == 3 {
                [
                    u16::from((max_h / min_h.max(1)).max(1)),
                    u16::from((max_v / min_v.max(1)).max(1)),
                ]
            } else {
                [1, 1]
            };
            let is_rgb = components == 3
                && (adobe_transform == Some(0)
                    || (comp_ids[0] == b'R' && comp_ids[1] == b'G' && comp_ids[2] == b'B'));

            return Ok(JpegHeaderInfo {
                width,
                height,
                components,
                ycbcr_subsampling,
                is_rgb,
            });
        }

        // Start of Scan: stop scanning metadata markers.
        if marker == 0xDA {
            break;
        }

        pos += seg_len;
    }

    Err(GehiError::protocol(
        "Malformed JPEG stream: missing SOF header marker",
    ))
}

/// Decoded 256x256 interleaved 8-bit RGB tile buffer (row-major, top-to-bottom, left-to-right).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RgbTile {
    pub data: Vec<u8>,
}

impl RgbTile {
    /// Wraps a raw RGB8 buffer after verifying it is exactly `256 * 256 * 3` bytes.
    pub fn new(data: Vec<u8>) -> Result<Self> {
        if data.len() != RGB_TILE_BYTES {
            return Err(GehiError::invalid_input(format!(
                "RgbTile requires exactly {RGB_TILE_BYTES} bytes (256x256x3), got {}",
                data.len()
            )));
        }
        Ok(Self { data })
    }

    /// Creates a 256x256 tile filled with a single solid RGB color.
    pub fn solid(r: u8, g: u8, b: u8) -> Self {
        let mut data = Vec::with_capacity(RGB_TILE_BYTES);
        for _ in 0..(TILE_SIZE * TILE_SIZE) {
            data.push(r);
            data.push(g);
            data.push(b);
        }
        Self { data }
    }

    /// Returns the `[R, G, B]` pixel at `(x, y)` where `(0, 0)` is the top-left (north-west) pixel.
    #[inline]
    pub fn pixel(&self, x: usize, y: usize) -> [u8; 3] {
        debug_assert!(x < TILE_SIZE && y < TILE_SIZE);
        let idx = (y * TILE_SIZE + x) * 3;
        [self.data[idx], self.data[idx + 1], self.data[idx + 2]]
    }

    /// Returns the underlying RGB8 byte slice.
    #[inline]
    pub fn as_slice(&self) -> &[u8] {
        &self.data
    }
}

/// Strictly validates JPEG framing (SOI `0xFF 0xD8`, EOI `0xFF 0xD9` ignoring trailing ASCII
/// whitespace) and rejects HTML/XML/JSON soft-block payloads before decoding.
///
/// Returns the trimmed JPEG slice ending in `0xFF 0xD9`.
pub fn validate_jpeg_bytes(bytes: &[u8]) -> Result<&[u8]> {
    if bytes.len() < 4 {
        return Err(GehiError::protocol(format!(
            "Invalid JPEG tile: payload too short ({} bytes)",
            bytes.len()
        )));
    }

    // Detect common non-JPEG HTTP soft-block responses (HTML error/captcha pages, XML, JSON).
    let lead_trimmed = trim_leading_ascii_ws(bytes);
    if looks_like_html_or_text(lead_trimmed) {
        let preview_len = lead_trimmed.len().min(64);
        let preview = String::from_utf8_lossy(&lead_trimmed[..preview_len]);
        return Err(GehiError::protocol(format!(
            "Invalid JPEG tile: received HTML/text response instead of JPEG (prefix: {preview:?})"
        ))
        .with_hint(
            "Upstream returned an HTML/text payload (possible soft-block or proxy error page).",
        ));
    }

    if bytes[0] != 0xFF || bytes[1] != 0xD8 {
        return Err(GehiError::protocol(format!(
            "Invalid JPEG tile: missing SOI marker 0xFFD8 (got 0x{:02X}{:02X})",
            bytes[0], bytes[1]
        )));
    }

    let trimmed = trim_trailing_ascii_ws(bytes);
    if trimmed.len() < 4 || trimmed[trimmed.len() - 2] != 0xFF || trimmed[trimmed.len() - 1] != 0xD9
    {
        let tail = if trimmed.len() >= 2 {
            format!(
                "0x{:02X}{:02X}",
                trimmed[trimmed.len() - 2],
                trimmed[trimmed.len() - 1]
            )
        } else {
            "too short".to_string()
        };
        return Err(GehiError::protocol(format!(
            "Invalid JPEG tile: truncated or missing EOI marker 0xFFD9 (tail: {tail})"
        )));
    }

    Ok(trimmed)
}

/// Strictly validates a Keyhole JPEG tile payload and decodes it via `zune-jpeg` into a
/// `256x256` RGB8 [`RgbTile`].
///
/// - Rejects HTML/non-JPEG payloads and truncated JPEGs missing SOI/EOI markers.
/// - Enforces `width == 256 && height == 256` from the JPEG header prior to pixel allocation.
/// - Expands 8-bit grayscale (`Luma`) JPEGs to RGB8 (`[g, g, g]`).
pub fn validate_and_decode_jpeg(bytes: &[u8]) -> Result<RgbTile> {
    let trimmed = validate_jpeg_bytes(bytes)?;

    let options = DecoderOptions::default().jpeg_set_out_colorspace(ColorSpace::RGB);
    let mut decoder = JpegDecoder::new_with_options(ZCursor::new(trimmed), options);

    decoder
        .decode_headers()
        .map_err(|e| GehiError::protocol(format!("JPEG header decode failed: {e}")))?;

    let info = decoder.info().ok_or_else(|| {
        GehiError::protocol("JPEG decoder did not populate image dimensions after header decode")
    })?;

    if usize::from(info.width) != TILE_SIZE || usize::from(info.height) != TILE_SIZE {
        return Err(GehiError::protocol(format!(
            "Unexpected Keyhole JPEG dimensions: got {}x{}, expected {TILE_SIZE}x{TILE_SIZE}",
            info.width, info.height
        )));
    }

    let pixels = decoder
        .decode()
        .map_err(|e| GehiError::protocol(format!("JPEG pixel decode failed: {e}")))?;

    const PIXEL_COUNT: usize = TILE_SIZE * TILE_SIZE;
    match pixels.len() {
        RGB_TILE_BYTES => Ok(RgbTile { data: pixels }),
        PIXEL_COUNT => {
            // Grayscale (Luma) JPEG -> expand to RGB8.
            let mut rgb = Vec::with_capacity(RGB_TILE_BYTES);
            for g in pixels {
                rgb.push(g);
                rgb.push(g);
                rgb.push(g);
            }
            Ok(RgbTile { data: rgb })
        }
        len if len == PIXEL_COUNT * 4 => {
            let mut rgb = Vec::with_capacity(RGB_TILE_BYTES);
            for chunk in pixels.as_chunks::<4>().0 {
                rgb.push(chunk[0]);
                rgb.push(chunk[1]);
                rgb.push(chunk[2]);
            }
            Ok(RgbTile { data: rgb })
        }
        other => Err(GehiError::protocol(format!(
            "Decoded JPEG byte length {other} does not match 256x256 RGB ({RGB_TILE_BYTES}) or Luma ({PIXEL_COUNT})"
        ))),
    }
}

/// Strictly validates a Keyhole JPEG tile payload and decodes it via `zune-jpeg` directly into a
/// buffer borrowed from `pool` (`decoder.decode_into(&mut buf)`), returning a [`PooledRgbTile`]
/// whose 196 KiB buffer is automatically recycled on drop.
///
/// Produces bit-identical pixels to [`validate_and_decode_jpeg`] while eliminating per-tile
/// 196 KiB heap allocations.
pub fn validate_and_decode_jpeg_pooled(
    bytes: &[u8],
    pool: &TileBufferPool,
) -> Result<PooledRgbTile> {
    let trimmed = validate_jpeg_bytes(bytes)?;

    let options = DecoderOptions::default().jpeg_set_out_colorspace(ColorSpace::RGB);
    let mut decoder = JpegDecoder::new_with_options(ZCursor::new(trimmed), options);

    decoder
        .decode_headers()
        .map_err(|e| GehiError::protocol(format!("JPEG header decode failed: {e}")))?;

    let info = decoder.info().ok_or_else(|| {
        GehiError::protocol("JPEG decoder did not populate image dimensions after header decode")
    })?;

    if usize::from(info.width) != TILE_SIZE || usize::from(info.height) != TILE_SIZE {
        return Err(GehiError::protocol(format!(
            "Unexpected Keyhole JPEG dimensions: got {}x{}, expected {TILE_SIZE}x{TILE_SIZE}",
            info.width, info.height
        )));
    }

    const PIXEL_COUNT: usize = TILE_SIZE * TILE_SIZE;
    let out_size = decoder.output_buffer_size().ok_or_else(|| {
        GehiError::protocol("JPEG decoder did not report output buffer size after header decode")
    })?;

    let mut buf = pool.acquire();
    match out_size {
        RGB_TILE_BYTES => {
            if let Err(e) = decoder.decode_into(&mut buf) {
                pool.release(buf);
                return Err(GehiError::protocol(format!(
                    "JPEG pixel decode failed: {e}"
                )));
            }
            Ok(PooledRgbTile {
                tile: Some(RgbTile { data: buf }),
                pool: pool.clone(),
            })
        }
        PIXEL_COUNT => {
            // Grayscale (Luma) JPEG -> decode into temporary luma slice and expand into pooled RGB buffer.
            let pixels = match decoder.decode() {
                Ok(p) => p,
                Err(e) => {
                    pool.release(buf);
                    return Err(GehiError::protocol(format!(
                        "JPEG pixel decode failed: {e}"
                    )));
                }
            };
            if pixels.len() != PIXEL_COUNT {
                pool.release(buf);
                return Err(GehiError::protocol(format!(
                    "Decoded grayscale JPEG byte length {} does not match {PIXEL_COUNT}",
                    pixels.len()
                )));
            }
            for (g, dst_px) in pixels
                .into_iter()
                .zip(buf.as_chunks_mut::<3>().0.iter_mut())
            {
                dst_px[0] = g;
                dst_px[1] = g;
                dst_px[2] = g;
            }
            Ok(PooledRgbTile {
                tile: Some(RgbTile { data: buf }),
                pool: pool.clone(),
            })
        }
        len if len == PIXEL_COUNT * 4 => {
            let pixels = match decoder.decode() {
                Ok(p) => p,
                Err(e) => {
                    pool.release(buf);
                    return Err(GehiError::protocol(format!(
                        "JPEG pixel decode failed: {e}"
                    )));
                }
            };
            if pixels.len() != PIXEL_COUNT * 4 {
                pool.release(buf);
                return Err(GehiError::protocol(format!(
                    "Decoded 4-channel JPEG byte length {} does not match {}",
                    pixels.len(),
                    PIXEL_COUNT * 4
                )));
            }
            for (src_px, dst_px) in pixels
                .as_chunks::<4>()
                .0
                .iter()
                .zip(buf.as_chunks_mut::<3>().0.iter_mut())
            {
                dst_px[0] = src_px[0];
                dst_px[1] = src_px[1];
                dst_px[2] = src_px[2];
            }
            Ok(PooledRgbTile {
                tile: Some(RgbTile { data: buf }),
                pool: pool.clone(),
            })
        }
        other => {
            pool.release(buf);
            Err(GehiError::protocol(format!(
                "Decoded JPEG byte length {other} does not match 256x256 RGB ({RGB_TILE_BYTES}) or Luma ({PIXEL_COUNT})"
            )))
        }
    }
}

fn trim_leading_ascii_ws(mut bytes: &[u8]) -> &[u8] {
    while let Some((&first, rest)) = bytes.split_first() {
        if matches!(first, b' ' | b'\t' | b'\r' | b'\n') {
            bytes = rest;
        } else {
            break;
        }
    }
    bytes
}

fn trim_trailing_ascii_ws(mut bytes: &[u8]) -> &[u8] {
    while let Some((&last, rest)) = bytes.split_last() {
        if matches!(last, b' ' | b'\t' | b'\r' | b'\n') {
            bytes = rest;
        } else {
            break;
        }
    }
    bytes
}

fn looks_like_html_or_text(lead_trimmed: &[u8]) -> bool {
    if lead_trimmed.is_empty() {
        return false;
    }
    if lead_trimmed[0] == b'<' || lead_trimmed[0] == b'{' {
        return true;
    }
    let prefix_len = lead_trimmed.len().min(16);
    let prefix_lower: Vec<u8> = lead_trimmed[..prefix_len]
        .iter()
        .map(u8::to_ascii_lowercase)
        .collect();
    prefix_lower.starts_with(b"<!doctype")
        || prefix_lower.starts_with(b"<html")
        || prefix_lower.starts_with(b"http/")
}
