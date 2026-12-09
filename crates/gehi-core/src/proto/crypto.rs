//! Keyhole XOR keystream decryption and zlib packet decompression.

use crate::error::{GehiError, Result};
use flate2::read::ZlibDecoder;
use std::io::Read;

/// Maximum valid Keyhole XOR key length (64 KiB).
pub const MAX_KEY_LEN: usize = 65_536;
/// Maximum allowed decompressed packet size (32 MiB).
pub const MAX_DECOMPRESSED_SIZE: usize = 32 * 1024 * 1024;

const PACKET_MAGIC_LE: u32 = 0x7468_dead;
const PACKET_MAGIC_BE: u32 = 0xadde_6874;

/// Pre-expanded periodic Keyhole XOR keystream enabling fast 64-bit word XOR decryption.
#[derive(Debug, Clone)]
pub struct Keystream {
    bytes: Vec<u8>,
    words: Vec<u64>,
}

impl Keystream {
    /// Validates `key` and pre-expands the exact periodic Keyhole XOR stream starting from `off = 16`.
    pub fn from_key(key: &[u8]) -> Result<Self> {
        validate_key(key)?;
        let mut bytes = Vec::with_capacity(key.len());
        let mut off = 16usize;
        let max_period = key.len().saturating_mul(3);

        loop {
            for _ in 0..8 {
                bytes.push(key[off]);
                off += 1;
            }
            if (off & 7) == 0 {
                off += 16;
            }
            if off >= key.len() {
                off = (off + 8) % 24;
            }
            if off == 16 {
                break;
            }
            if bytes.len() >= max_period {
                return Err(GehiError::protocol(
                    "Keyhole XOR keystream failed to close period",
                ));
            }
        }

        debug_assert!(bytes.len().is_multiple_of(8));
        let words: Vec<u64> = bytes
            .as_chunks::<8>()
            .0
            .iter()
            .map(|c| u64::from_ne_bytes(*c))
            .collect();

        Ok(Self { bytes, words })
    }

    /// Period length of the expanded keystream in bytes (always a positive multiple of 8).
    pub fn period_len(&self) -> usize {
        self.bytes.len()
    }

    /// Decrypts (or encrypts, since XOR is involutive) `buf` in place using 64-bit chunks.
    pub fn decrypt_in_place(&self, buf: &mut [u8]) {
        let period = self.bytes.len();
        if buf.is_empty() || period == 0 {
            return;
        }
        let words = &self.words;
        for cycle in buf.chunks_mut(period) {
            let (chunks, rem) = cycle.as_chunks_mut::<8>();
            for (dst, &word) in chunks.iter_mut().zip(words.iter()) {
                let v = u64::from_ne_bytes(*dst) ^ word;
                *dst = v.to_ne_bytes();
            }
            if !rem.is_empty() {
                let byte_off = chunks.len() * 8;
                let rem_len = rem.len();
                for (b, &k) in rem
                    .iter_mut()
                    .zip(&self.bytes[byte_off..byte_off + rem_len])
                {
                    *b ^= k;
                }
            }
        }
    }
}

/// Reference byte-by-byte Keyhole XOR decryption matching `DbRoot.cs:208-218`.
pub fn decrypt_reference_in_place(key: &[u8], buf: &mut [u8]) -> Result<()> {
    validate_key(key)?;
    let mut off = 16usize;
    for b in buf.iter_mut() {
        *b ^= key[off];
        off += 1;
        if (off & 7) == 0 {
            off += 16;
        }
        if off >= key.len() {
            off = (off + 8) % 24;
        }
    }
    Ok(())
}

fn validate_key(key: &[u8]) -> Result<()> {
    if key.len() < 24 || !key.len().is_multiple_of(8) || key.len() > MAX_KEY_LEN {
        return Err(GehiError::protocol(format!(
            "Invalid Keyhole XOR key length {} (expected 24..={MAX_KEY_LEN} and multiple of 8)",
            key.len()
        )));
    }
    Ok(())
}

/// Decompresses a Keyhole zlib-packed buffer (8-byte magic + expanded-size header followed by zlib stream).
///
/// Supports both little-endian (`0x7468dead`) and big-endian (`0xadde6874`) headers and enforces
/// `expanded_size <= 32 MiB` and exact output length match.
pub fn unpack_zlib(data: &[u8]) -> Result<Vec<u8>> {
    if data.len() < 8 {
        return Err(GehiError::protocol(format!(
            "Keyhole zlib buffer too short ({} bytes; need >= 8)",
            data.len()
        )));
    }

    let magic = u32::from_le_bytes(data[0..4].try_into().expect("4 bytes"));
    let expected_len = if magic == PACKET_MAGIC_LE {
        u32::from_le_bytes(data[4..8].try_into().expect("4 bytes")) as usize
    } else if magic == PACKET_MAGIC_BE {
        u32::from_be_bytes(data[4..8].try_into().expect("4 bytes")) as usize
    } else {
        return Err(GehiError::protocol(format!(
            "Invalid Keyhole zlib header magic: 0x{magic:08x}"
        )));
    };

    if expected_len > MAX_DECOMPRESSED_SIZE {
        return Err(GehiError::budget_exceeded(format!(
            "Keyhole zlib expanded size {expected_len} exceeds limit {MAX_DECOMPRESSED_SIZE}"
        )));
    }

    let mut decoder = ZlibDecoder::new(&data[8..]).take((expected_len as u64) + 1);
    let mut out = Vec::with_capacity(expected_len.min(1024 * 1024));
    decoder
        .read_to_end(&mut out)
        .map_err(|e| GehiError::protocol(format!("Keyhole zlib decompression failed: {e}")))?;

    if out.len() != expected_len {
        return Err(GehiError::protocol(format!(
            "Keyhole zlib decompressed length mismatch: expected {expected_len}, got {}",
            out.len()
        )));
    }
    Ok(out)
}
