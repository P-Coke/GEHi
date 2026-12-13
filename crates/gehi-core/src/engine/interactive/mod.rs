//! Interactive real-time tile rendering, Tile Identify metadata probes, viewport QA grids,
//! and point-centered filmstrip patch rendering for desktop GIS clients (e.g. QGIS).

mod inspect;
mod render;

use crate::bfs::BfsPacketTree;
use crate::engine::config::DateMatchPolicy;
use crate::engine::resolve::select_date_candidates;
use crate::error::{GehiError, Result};
use crate::proto::{DatedTileRecord, DbRoot, PacketNode};
use crate::raster::{RenderedXyzPixels, encode_rgb_jpeg, encode_rgba_png_fast};
use crate::tile::{BBox, KeyholeTile, MAX_LEVEL, PackedDate};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Output image encoding selector for interactive XYZ tile & patch rendering.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum XyzOutputFormat {
    /// Emit TurboJPEG SIMD JPEG when every pixel is opaque, or fast RGBA PNG if any pixel is transparent.
    #[default]
    Auto,
    /// Always emit TurboJPEG SIMD JPEG (uncovered pixels rendered black).
    Jpeg,
    /// Always emit fast-Deflate RGBA PNG.
    Png,
}

impl XyzOutputFormat {
    pub fn parse_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "jpg" | "jpeg" => Ok(Self::Jpeg),
            "png" => Ok(Self::Png),
            other => Err(GehiError::invalid_input(format!(
                "Unknown tile format '{other}'; expected one of: auto, jpg, jpeg, png"
            ))),
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Jpeg => "jpg",
            Self::Png => "png",
        }
    }
}

/// Fine-grained options controlling real-time interactive XYZ rendering, Zoom Lock,
/// provider filtering, and global default-layer fallback.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct XyzRenderOptions {
    /// Target date (`None` = newest available imagery).
    pub target_date: Option<PackedDate>,
    /// Date matching strategy (`OnOrBefore`, `Exact`, `Closest`, `OnOrAfter`).
    pub match_policy: DateMatchPolicy,
    /// Ancestor zoom fallback depth (`0..=8`; default `6`).
    pub fallback_levels: u8,
    /// Optional calendar-day window limit around `target_date`.
    pub max_date_diff_days: Option<u32>,
    /// Optional explicit Keyhole zoom override ("Zoom Lock"). Capped to `z + 2` per single XYZ tile
    /// to prevent exponential tile explosion when zoomed far out.
    pub source_zoom_override: Option<u8>,
    /// Relative zoom offset applied to `z` when `source_zoom_override` is `None` (e.g. `+1` or `-1`).
    pub zoom_offset: i8,
    /// When `true` and `match_policy != Exact`, falls back to Keyhole's `default_imagery_epoch`
    /// (`kh.google.com`) if no historical `dated_tiles` cover a tile (prevents black oceans/global view).
    pub allow_default_layer_fallback: bool,
    /// When `true`, skips historical dated layers and serves only Google Earth's default imagery layer.
    pub default_layer_only: bool,
    /// Optional case-insensitive regex/substring allow-list matched against `dbRoot` provider copyrights.
    #[serde(default)]
    pub provider_include: Vec<String>,
    /// Optional case-insensitive regex/substring deny-list matched against `dbRoot` provider copyrights.
    #[serde(default)]
    pub provider_exclude: Vec<String>,
    /// Output image encoding (`Auto`, `Jpeg`, `Png`).
    pub output_format: XyzOutputFormat,
    /// TurboJPEG encoding quality (`40..=100`, default `88`).
    pub jpeg_quality: u8,
    /// Output XYZ tile dimension in pixels (`256` default, or `512` for HiDPI / QGIS `tilePixelRatio=2`
    /// 4× fewer HTTP requests mode).
    #[serde(default = "default_xyz_tile_size")]
    pub tile_size: u32,
}

const fn default_xyz_tile_size() -> u32 {
    256
}

impl Default for XyzRenderOptions {
    fn default() -> Self {
        Self {
            target_date: None,
            match_policy: DateMatchPolicy::OnOrBefore,
            fallback_levels: 6,
            max_date_diff_days: None,
            source_zoom_override: None,
            zoom_offset: 0,
            allow_default_layer_fallback: true,
            default_layer_only: false,
            provider_include: Vec::new(),
            provider_exclude: Vec::new(),
            output_format: XyzOutputFormat::Auto,
            jpeg_quality: 88,
            tile_size: 256,
        }
    }
}

/// Encoded XYZ tile (or point patch) ready for direct HTTP response & L1 caching.
#[derive(Debug, Clone)]
pub struct EncodedXyzTile {
    pub z: u8,
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
    pub bytes: Vec<u8>,
    pub content_type: &'static str,
    pub has_transparency: bool,
    pub source_tiles: usize,
    pub actual_dates: Vec<String>,
    pub min_got_level: Option<u8>,
    pub max_got_level: Option<u8>,
    pub used_default_layer: bool,
}

/// Unified metadata report returned by Tile Identify probes for both Google Earth and Esri Wayback.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TileIdentifyReport {
    pub source: String,
    pub lon: f64,
    pub lat: f64,
    pub requested_zoom: u8,
    pub effective_zoom: u8,
    pub target_date: Option<String>,
    pub match_policy: DateMatchPolicy,
    pub found: bool,
    pub target_tile_id: String,
    pub got_tile_id: Option<String>,
    pub got_level: Option<u8>,
    pub is_fallback_zoom: bool,
    pub fallback_depth: u8,
    pub is_default_layer: bool,
    pub actual_date: Option<String>,
    pub date_diff_days: Option<i64>,
    pub epoch: Option<u32>,
    pub provider_id: Option<u32>,
    pub copyright: Option<String>,
    pub release_num: Option<u32>,
    pub item_title: Option<String>,
    pub tile_bounds: BBox,
    pub available_dates: Vec<String>,
    pub qp_requests_http: u64,
    pub qp_cache_hits: u64,
}

/// Viewport tile metadata inspection result (GeoJSON FeatureCollection + summary counts) for QA overlays.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ViewportQaGrid {
    pub source: String,
    pub requested_zoom: u8,
    pub effective_zoom: u8,
    pub target_date: Option<String>,
    pub match_policy: DateMatchPolicy,
    pub total_tiles: usize,
    pub resolved_tiles: usize,
    pub fallback_tiles: usize,
    pub default_layer_tiles: usize,
    pub missing_tiles: usize,
    pub unique_dates: Vec<String>,
    pub geojson: serde_json::Value,
}

#[derive(Debug, Clone)]
pub(super) struct ResolvedInteractiveNode {
    pub(super) got_tile: KeyholeTile,
    pub(super) candidates: Vec<DatedTileRecord>,
    pub(super) is_fallback_zoom: bool,
    pub(super) is_default_layer: bool,
    pub(super) copyright: Option<String>,
}

pub(super) struct ProviderFilter {
    include: Vec<PatternRule>,
    exclude: Vec<PatternRule>,
}

enum PatternRule {
    Regex(Regex),
    Substring(String),
}

impl PatternRule {
    fn compile(raw: &str) -> Self {
        let trimmed = raw.trim();
        match Regex::new(&format!("(?i){trimmed}")) {
            Ok(re) => Self::Regex(re),
            Err(_) => Self::Substring(trimmed.to_ascii_lowercase()),
        }
    }

    fn matches(&self, text: &str) -> bool {
        match self {
            Self::Regex(re) => re.is_match(text),
            Self::Substring(sub) => text.to_ascii_lowercase().contains(sub),
        }
    }
}

impl ProviderFilter {
    pub(super) fn new(include: &[String], exclude: &[String]) -> Self {
        Self {
            include: include
                .iter()
                .filter(|s| !s.trim().is_empty())
                .map(|s| PatternRule::compile(s))
                .collect(),
            exclude: exclude
                .iter()
                .filter(|s| !s.trim().is_empty())
                .map(|s| PatternRule::compile(s))
                .collect(),
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.include.is_empty() && self.exclude.is_empty()
    }

    pub(super) fn accepts(&self, dbroot: &DbRoot, provider_id: u32) -> bool {
        if self.is_empty() {
            return true;
        }
        let label = dbroot
            .providers
            .get(&provider_id)
            .map(String::as_str)
            .unwrap_or("");
        if !self.include.is_empty() && !self.include.iter().any(|r| r.matches(label)) {
            return false;
        }
        if self.exclude.iter().any(|r| r.matches(label)) {
            return false;
        }
        true
    }
}

/// Validates supported XYZ tile dimensions (`256` or `512`).
pub fn validate_xyz_tile_size(tile_size: u32) -> Result<u32> {
    match tile_size {
        256 | 512 => Ok(tile_size),
        other => Err(GehiError::invalid_input(format!(
            "Unsupported tile_size {other}; expected 256 or 512"
        ))),
    }
}

/// Computes the effective Keyhole source zoom for an interactive request.
///
/// When `bound_for_single_tile` is `true`, clamps upward overrides to at most `view_z + 2`
/// so locking `z=18` while zoomed out to global `z=4` never explodes into thousands of tiles
/// inside a single 256×256 slippy tile.
pub fn compute_effective_source_zoom(
    view_z: u8,
    source_zoom_override: Option<u8>,
    zoom_offset: i8,
    bound_for_single_tile: bool,
) -> u8 {
    let raw = match source_zoom_override {
        Some(locked) => locked.min(MAX_LEVEL),
        None => {
            let shifted = i16::from(view_z) + i16::from(zoom_offset.clamp(-4, 2));
            shifted.clamp(0, i16::from(MAX_LEVEL)) as u8
        }
    };
    if bound_for_single_tile {
        raw.min(view_z.saturating_add(2)).min(MAX_LEVEL)
    } else {
        raw
    }
}

fn select_filtered_historical_candidates(
    dbroot: &DbRoot,
    node: &PacketNode,
    opts: &XyzRenderOptions,
    provider_filter: &ProviderFilter,
) -> Vec<DatedTileRecord> {
    if node.dated_tiles.is_empty() {
        return Vec::new();
    }
    if provider_filter.is_empty() {
        return select_date_candidates(
            &node.dated_tiles,
            opts.target_date,
            opts.match_policy,
            opts.max_date_diff_days,
        );
    }
    let filtered: Vec<DatedTileRecord> = node
        .dated_tiles
        .iter()
        .filter(|r| provider_filter.accepts(dbroot, r.provider))
        .cloned()
        .collect();
    select_date_candidates(
        &filtered,
        opts.target_date,
        opts.match_policy,
        opts.max_date_diff_days,
    )
}

fn synthetic_default_record(node: &PacketNode) -> Option<DatedTileRecord> {
    if node.default_imagery_epoch == 0 {
        return None;
    }
    Some(DatedTileRecord {
        packed_date: PackedDate(0),
        epoch: node.default_imagery_epoch,
        provider: 0,
        is_default_layer: true,
    })
}

/// Two-pass Google Earth Pro-exact node resolution:
/// 1. Unless `default_layer_only`, walk `target_tile` up to `fallback_levels` preferring historical dated tiles.
/// 2. If Pass 1 yields nothing and `allow_default_layer_fallback && match_policy != Exact` (or `default_layer_only`),
///    walk `target_tile` up to `fallback_levels` for `default_imagery_epoch > 0` (`kh.google.com`).
pub(super) fn resolve_interactive_node(
    dbroot: &DbRoot,
    tree: &BfsPacketTree,
    target_tile: &KeyholeTile,
    opts: &XyzRenderOptions,
    provider_filter: &ProviderFilter,
) -> Option<ResolvedInteractiveNode> {
    if !opts.default_layer_only {
        // Single-pass ancestor walk: computes `select_filtered_historical_candidates` at most
        // once per visited level (no double-evaluation after predicate match).
        let mut current = target_tile.clone();
        for depth in 0..=opts.fallback_levels {
            if let Some(node) = tree.get_node(&current) {
                let candidates =
                    select_filtered_historical_candidates(dbroot, node, opts, provider_filter);
                if !candidates.is_empty() {
                    let primary = &candidates[0];
                    let is_default = primary.is_default_layer || primary.provider == 0;
                    let copyright = if primary.provider != 0 {
                        dbroot.providers.get(&primary.provider).cloned()
                    } else {
                        None
                    };
                    let is_fallback_zoom = current.level < target_tile.level;
                    return Some(ResolvedInteractiveNode {
                        got_tile: current,
                        candidates,
                        is_fallback_zoom,
                        is_default_layer: is_default,
                        copyright,
                    });
                }
            }
            if depth == opts.fallback_levels || current.level <= 2 {
                break;
            }
            match current.parent() {
                Some(parent) => current = parent,
                None => break,
            }
        }
    }

    let allow_default = opts.default_layer_only
        || (opts.allow_default_layer_fallback && opts.match_policy != DateMatchPolicy::Exact);
    if allow_default
        && let Some((got_tile, node)) =
            tree.resolve_tile_with_fallback(target_tile, opts.fallback_levels, |n| {
                n.default_imagery_epoch > 0
            })
        && let Some(rec) = synthetic_default_record(node)
    {
        let is_fallback_zoom = got_tile.level < target_tile.level;
        return Some(ResolvedInteractiveNode {
            got_tile,
            candidates: vec![rec],
            is_fallback_zoom,
            is_default_layer: true,
            copyright: None,
        });
    }

    None
}

/// Encodes `RenderedXyzPixels` according to `XyzOutputFormat`, using TurboJPEG SIMD for opaque
/// tiles in `Auto`/`Jpeg` mode and fast-Deflate PNG when transparency is present or `Png` is forced.
pub fn encode_rendered_pixels(
    pixels: &RenderedXyzPixels,
    format: XyzOutputFormat,
    jpeg_quality: u8,
) -> Result<(Vec<u8>, &'static str, bool)> {
    let has_transparency = pixels.has_transparency();
    match format {
        XyzOutputFormat::Jpeg => {
            let bytes = encode_rgb_jpeg(&pixels.rgb, pixels.width, pixels.height, jpeg_quality)?;
            Ok((bytes, "image/jpeg", false))
        }
        XyzOutputFormat::Png => {
            let rgba = pixels.to_rgba();
            let bytes = encode_rgba_png_fast(&rgba, pixels.width, pixels.height)?;
            Ok((bytes, "image/png", has_transparency))
        }
        XyzOutputFormat::Auto => {
            if has_transparency {
                let rgba = pixels.to_rgba();
                let bytes = encode_rgba_png_fast(&rgba, pixels.width, pixels.height)?;
                Ok((bytes, "image/png", true))
            } else {
                let bytes =
                    encode_rgb_jpeg(&pixels.rgb, pixels.width, pixels.height, jpeg_quality)?;
                Ok((bytes, "image/jpeg", false))
            }
        }
    }
}

/// Helper to build a provider-id -> copyright map for API responses.
pub fn provider_copyright_map(dbroot: &DbRoot, provider_ids: &[u32]) -> HashMap<u32, String> {
    let mut map = HashMap::new();
    for &id in provider_ids {
        if let Some(c) = dbroot.providers.get(&id) {
            map.insert(id, c.clone());
        }
    }
    map
}
