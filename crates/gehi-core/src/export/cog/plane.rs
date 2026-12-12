use crate::error::{GehiError, Result};
use crate::raster::tiff_ifd::TiffIfdReader;
use std::fs::File;
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;
use tempfile::NamedTempFile;

/// Readable pyramid level backed either by the source GeoTIFF (IFD0), an in-memory buffer,
/// or a temporary raw row-major file when a level exceeds `max_raster_bytes`.
pub(super) enum RasterPlane {
    Tiff(Box<TiffIfdReader>),
    InMemory {
        width: usize,
        height: usize,
        bands: usize,
        pixels: Vec<u8>,
    },
    TempFile {
        width: usize,
        height: usize,
        bands: usize,
        file: File,
        _guard: tempfile::TempPath,
    },
}

impl RasterPlane {
    pub(super) fn width(&self) -> usize {
        match self {
            Self::Tiff(r) => r.width as usize,
            Self::InMemory { width, .. } | Self::TempFile { width, .. } => *width,
        }
    }

    pub(super) fn height(&self) -> usize {
        match self {
            Self::Tiff(r) => r.height as usize,
            Self::InMemory { height, .. } | Self::TempFile { height, .. } => *height,
        }
    }

    pub(super) fn bands(&self) -> usize {
        match self {
            Self::Tiff(r) => r.bands,
            Self::InMemory { bands, .. } | Self::TempFile { bands, .. } => *bands,
        }
    }

    /// Reads rows `[y0 .. y0 + count]` (clamped to height) into `dst`.
    pub(super) fn read_rows(&mut self, y0: usize, count: usize, dst: &mut [u8]) -> Result<usize> {
        match self {
            Self::Tiff(reader) => reader.read_stripe(y0, count, dst),
            Self::InMemory {
                width,
                height,
                bands,
                pixels,
            } => {
                if y0 >= *height || count == 0 {
                    return Ok(0);
                }
                let actual = (*height - y0).min(count);
                let row_bytes = *width * *bands;
                let byte_len = actual * row_bytes;
                let src_off = y0 * row_bytes;
                dst[..byte_len].copy_from_slice(&pixels[src_off..src_off + byte_len]);
                Ok(actual)
            }
            Self::TempFile {
                width,
                height,
                bands,
                file,
                ..
            } => {
                if y0 >= *height || count == 0 {
                    return Ok(0);
                }
                let actual = (*height - y0).min(count);
                let row_bytes = *width * *bands;
                let byte_len = actual * row_bytes;
                let src_off = (y0 as u64) * (row_bytes as u64);
                file.seek(SeekFrom::Start(src_off))?;
                file.read_exact(&mut dst[..byte_len])?;
                Ok(actual)
            }
        }
    }
}

/// Sequential row-major writer for an intermediate pyramid level, automatically spilling to a
/// temporary file in `spill_dir` when the level exceeds `ram_budget`.
pub(super) enum RasterPlaneSink {
    InMemory {
        width: usize,
        height: usize,
        bands: usize,
        pixels: Vec<u8>,
    },
    TempFile {
        width: usize,
        height: usize,
        bands: usize,
        writer: BufWriter<File>,
        guard: tempfile::TempPath,
    },
}

impl RasterPlaneSink {
    pub(super) fn create(
        width: usize,
        height: usize,
        bands: usize,
        ram_budget: Option<u64>,
        spill_dir: &Path,
    ) -> Result<Self> {
        let total_bytes = width
            .checked_mul(height)
            .and_then(|v| v.checked_mul(bands))
            .ok_or_else(|| {
                GehiError::budget_exceeded("Overview pyramid level byte size overflow")
            })?;

        let use_disk =
            matches!(ram_budget, Some(limit) if limit > 0 && (total_bytes as u64) > limit);
        if use_disk {
            let tmp = NamedTempFile::new_in(spill_dir)?;
            let (file, guard) = tmp.into_parts();
            Ok(Self::TempFile {
                width,
                height,
                bands,
                writer: BufWriter::new(file),
                guard,
            })
        } else {
            Ok(Self::InMemory {
                width,
                height,
                bands,
                pixels: Vec::with_capacity(total_bytes),
            })
        }
    }

    pub(super) fn append_rows(&mut self, bytes: &[u8]) -> Result<()> {
        match self {
            Self::InMemory { pixels, .. } => {
                pixels.extend_from_slice(bytes);
                Ok(())
            }
            Self::TempFile { writer, .. } => {
                writer.write_all(bytes)?;
                Ok(())
            }
        }
    }

    pub(super) fn finish(self) -> Result<RasterPlane> {
        match self {
            Self::InMemory {
                width,
                height,
                bands,
                pixels,
            } => Ok(RasterPlane::InMemory {
                width,
                height,
                bands,
                pixels,
            }),
            Self::TempFile {
                width,
                height,
                bands,
                writer,
                guard,
            } => {
                let mut file = writer.into_inner().map_err(|e| {
                    GehiError::io(format!(
                        "Failed to flush overview spill temp file: {}",
                        e.error()
                    ))
                })?;
                file.seek(SeekFrom::Start(0))?;
                Ok(RasterPlane::TempFile {
                    width,
                    height,
                    bands,
                    file,
                    _guard: guard,
                })
            }
        }
    }
}
