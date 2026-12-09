//! Google Earth `QuadtreePacket` parser (proto2 group framing + `provider == 0` default layer fallback).

use crate::error::{GehiError, Result};
use crate::proto::wire;
use crate::tile::{MIN_JPEG_DATE, PackedDate};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};

const LAYER_TYPE_IMAGERY: u32 = 0;
const LAYER_TYPE_IMAGERY_HISTORY: u32 = 3;
const MAX_NODE_INDEX: u32 = 400;
const MAX_DATES_PER_NODE: usize = 10_000;

/// Constructs the Google Earth TimeMachine quadtree packet URL (`qp-{path}-q.{epoch}`).
pub fn packet_url(path: &str, epoch: u32) -> String {
    format!("https://khmdb.google.com/flatfile?db=tm&qp-{path}-q.{epoch}")
}

/// A dated imagery record available for a Keyhole quadtree node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DatedTileRecord {
    pub packed_date: PackedDate,
    pub epoch: u32,
    pub provider: u32,
    /// True when `provider == 0` and the tile image must be fetched from the default `IMAGERY` layer on `kh.google.com`.
    pub is_default_layer: bool,
}

impl DatedTileRecord {
    /// Returns the Google Earth flatfile URL for fetching this dated tile JPEG.
    ///
    /// - Historical dated tile (`provider != 0` and `!is_default_layer`):
    ///   `https://khmdb.google.com/flatfile?db=tm&f1-{path}-i.{epoch}-{packed_date:x}`
    /// - Default layer fallback (`is_default_layer || provider == 0`):
    ///   `https://kh.google.com/flatfile?f1-{path}-i.{epoch}`
    pub fn asset_url(&self, path: &str) -> String {
        if self.is_default_layer || self.provider == 0 {
            format!("https://kh.google.com/flatfile?f1-{path}-i.{}", self.epoch)
        } else {
            format!(
                "https://khmdb.google.com/flatfile?db=tm&f1-{path}-i.{}-{}",
                self.epoch,
                self.packed_date.to_hex()
            )
        }
    }
}

/// Parsed node inside a `QuadtreePacket` indexed by Keyhole `subindex`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PacketNode {
    /// Child `qp-*` packet epoch (`0` means no child packet exists).
    pub cache_node_epoch: u32,
    /// Epoch of the default `QuadtreeLayer(type == IMAGERY)` layer (`0` if absent).
    pub default_imagery_epoch: u32,
    /// Deduplicated dated tiles sorted chronologically by `packed_date`.
    pub dated_tiles: Vec<DatedTileRecord>,
}

/// Parsed Google Earth `QuadtreePacket` mapping `subindex -> PacketNode`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuadtreePacket {
    pub packet_epoch: u32,
    pub nodes: HashMap<u32, PacketNode>,
}

/// Parses a decompressed `QuadtreePacket` proto2 buffer.
///
/// Protocol guarantees:
/// - Handles proto2 group framing (`#2 SparseQuadtreeNode`, wire types 3/4).
/// - Preserves `provider == 0` dated entries by linking them to `default_imagery_epoch` (`kh.google.com`).
/// - Skips sentinel dates `<= MIN_JPEG_DATE` (545) and invalid calendar dates.
/// - Skips `timed_tiles` (entries with field `#4` present).
/// - Deduplicates per-node entries by `PackedDate` and caps at 10,000 dates per node.
pub fn parse_quadtree_packet(decompressed: &[u8]) -> Result<QuadtreePacket> {
    let fields = wire::parse(decompressed)?;
    let packet_epoch = wire::int(&fields, 1).unwrap_or(0);
    let mut nodes = HashMap::new();

    for field in &fields {
        if field.number != 2 {
            continue;
        }
        let wire::Value::Group(group) = &field.value else {
            return Err(GehiError::protocol(
                "QuadtreePacket.#2 SparseQuadtreeNode must be a proto2 group (wire 3/4)",
            ));
        };

        let index = wire::int(group, 3)
            .ok_or_else(|| GehiError::protocol("SparseQuadtreeNode missing node index (#3)"))?;
        if index > MAX_NODE_INDEX {
            return Err(GehiError::protocol(format!(
                "SparseQuadtreeNode index {index} exceeds max {MAX_NODE_INDEX}"
            )));
        }

        let node_bytes = wire::bytes(group, 4)
            .ok_or_else(|| GehiError::protocol("SparseQuadtreeNode missing Node payload (#4)"))?;
        let node_fields = wire::parse(node_bytes)?;
        let cache_node_epoch = wire::int(&node_fields, 2).unwrap_or(0);

        // Pass 1: locate default IMAGERY layer epoch (type == 0) for provider == 0 fallback.
        let mut default_imagery_epoch: u32 = 0;
        let mut parsed_layers = Vec::new();
        for layer_bytes in wire::repeated_bytes(&node_fields, 3) {
            let layer_fields = wire::parse(layer_bytes)?;
            let layer_type = wire::int(&layer_fields, 1);
            if layer_type == Some(LAYER_TYPE_IMAGERY) && default_imagery_epoch == 0 {
                default_imagery_epoch = wire::int(&layer_fields, 2).unwrap_or(0);
            }
            parsed_layers.push((layer_type, layer_fields));
        }

        // Pass 2: collect dated tiles from IMAGERY_HISTORY layer(s) (type == 3).
        let mut dedup_dates: BTreeMap<PackedDate, DatedTileRecord> = BTreeMap::new();
        for (layer_type, layer_fields) in &parsed_layers {
            if *layer_type != Some(LAYER_TYPE_IMAGERY_HISTORY) {
                continue;
            }
            let Some(dates_layer_bytes) = wire::bytes(layer_fields, 4) else {
                continue;
            };
            let dates_layer = wire::parse(dates_layer_bytes)?;
            for dated_bytes in wire::repeated_bytes(&dates_layer, 1) {
                let dt = wire::parse(dated_bytes)?;

                // Skip timed_tiles (#4 present).
                if wire::has_field(&dt, 4) {
                    continue;
                }

                let Some(raw_date) = wire::int(&dt, 1) else {
                    continue;
                };
                if raw_date <= MIN_JPEG_DATE {
                    continue;
                }
                let Ok(packed_date) = PackedDate::from_packed(raw_date) else {
                    continue;
                };

                let provider = wire::int(&dt, 3).unwrap_or(0);
                if provider != 0 {
                    let epoch = wire::int(&dt, 2).unwrap_or(0);
                    if epoch == 0 {
                        continue;
                    }
                    dedup_dates.insert(
                        packed_date,
                        DatedTileRecord {
                            packed_date,
                            epoch,
                            provider,
                            is_default_layer: false,
                        },
                    );
                } else if default_imagery_epoch > 0 {
                    // When provider == 0, the tile's imagery lives in the default IMAGERY layer
                    // on kh.google.com (matching LibGoogleEarth TileNode.cs:76-85).
                    dedup_dates.insert(
                        packed_date,
                        DatedTileRecord {
                            packed_date,
                            epoch: default_imagery_epoch,
                            provider: 0,
                            is_default_layer: true,
                        },
                    );
                }

                if dedup_dates.len() > MAX_DATES_PER_NODE {
                    return Err(GehiError::budget_exceeded(format!(
                        "QuadtreePacket node {index} exceeds {MAX_DATES_PER_NODE} dated tiles"
                    )));
                }
            }
        }

        nodes.insert(
            index,
            PacketNode {
                cache_node_epoch,
                default_imagery_epoch,
                dated_tiles: dedup_dates.into_values().collect(),
            },
        );
    }

    Ok(QuadtreePacket {
        packet_epoch,
        nodes,
    })
}
