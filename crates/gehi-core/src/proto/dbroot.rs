//! Google Earth `dbRoot.v5` TimeMachine parser.

use crate::error::{GehiError, Result};
use crate::proto::crypto::{Keystream, unpack_zlib};
use crate::proto::wire;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::sync::Arc;

/// Canonical Google Earth TimeMachine `dbRoot.v5` endpoint.
pub const DBROOT_URL: &str = "https://khmdb.google.com/dbRoot.v5?db=tm&hl=en&gl=us&output=proto";

/// Parsed Google Earth TimeMachine `dbRoot` metadata and pre-expanded XOR keystream.
#[derive(Debug, Clone)]
pub struct DbRoot {
    /// Lowercase SHA-256 hex digest of the raw `EncryptedDbRootProto` bytes.
    pub root_id: String,
    /// Root quadtree epoch (`DatabaseVersionProto.quadtree_version`, always `> 0`).
    pub quadtree_version: u32,
    /// Raw XOR encryption key extracted from `EncryptedDbRootProto.#2`.
    pub key: Vec<u8>,
    /// Pre-expanded periodic XOR keystream for fast decryption of packets and tiles.
    pub keystream: Arc<Keystream>,
    /// Map of `provider_id -> copyright string`.
    pub providers: BTreeMap<u32, String>,
}

/// Parses a raw `EncryptedDbRootProto` response from Google Earth's `dbRoot.v5` endpoint.
pub fn parse_encrypted_dbroot(raw: &[u8]) -> Result<DbRoot> {
    if raw.is_empty() {
        return Err(GehiError::protocol("Empty dbRoot.v5 response"));
    }
    let root_id = sha256_hex(raw);

    let enc_fields = wire::parse(raw)?;
    let key = wire::bytes(&enc_fields, 2)
        .ok_or_else(|| GehiError::protocol("EncryptedDbRootProto missing encryption_data (#2)"))?
        .to_vec();
    let enc_data = wire::bytes(&enc_fields, 3)
        .ok_or_else(|| GehiError::protocol("EncryptedDbRootProto missing dbroot_data (#3)"))?;

    let keystream = Arc::new(Keystream::from_key(&key)?);
    let mut decrypted = enc_data.to_vec();
    keystream.decrypt_in_place(&mut decrypted);

    let decompressed = unpack_zlib(&decrypted)?;
    let root_fields = wire::parse(&decompressed)?;

    let version_bytes = wire::bytes(&root_fields, 13)
        .ok_or_else(|| GehiError::protocol("DbRootProto missing database_version (#13)"))?;
    let version_fields = wire::parse(version_bytes)?;
    let quadtree_version = wire::int(&version_fields, 1)
        .filter(|&v| v > 0)
        .ok_or_else(|| GehiError::protocol("DbRootProto missing positive quadtree_version (#1)"))?;

    let mut string_table: BTreeMap<u32, String> = BTreeMap::new();
    for entry_bytes in wire::repeated_bytes(&root_fields, 8) {
        let entry = wire::parse(entry_bytes)?;
        if let (Some(id), Some(val_bytes)) = (wire::int(&entry, 1), wire::bytes(&entry, 2))
            && let Ok(text) = std::str::from_utf8(val_bytes)
        {
            string_table.insert(id, text.to_owned());
        }
    }

    let mut providers: BTreeMap<u32, String> = BTreeMap::new();
    for prov_bytes in wire::repeated_bytes(&root_fields, 3) {
        let prov = wire::parse(prov_bytes)?;
        if let (Some(id), Some(copy_bytes)) = (wire::int(&prov, 1), wire::bytes(&prov, 2)) {
            let copy = wire::parse(copy_bytes)?;
            let text = wire::bytes(&copy, 2)
                .and_then(|b| std::str::from_utf8(b).ok())
                .map(str::to_owned)
                .or_else(|| wire::int(&copy, 1).and_then(|sid| string_table.get(&sid).cloned()));
            if let Some(text) = text {
                providers.insert(id, text);
            }
        }
    }

    Ok(DbRoot {
        root_id,
        quadtree_version,
        key,
        keystream,
        providers,
    })
}

fn sha256_hex(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    let mut s = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}
