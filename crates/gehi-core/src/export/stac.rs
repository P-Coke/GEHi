use crate::engine::DownloadReport;
use crate::error::{GehiError, Result};
use crate::fs_util::{sanitize_filename_component, write_json_atomic};
use crate::provider::{WaybackDownloadReport, epsg3857_to_lon_lat};
use crate::raster::{TiffIfdReader, bounds_from_geotransform, inspect_geotiff_metadata};
use crate::tile::BBox;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::path::{Component, Path, PathBuf};

pub const STAC_VERSION: &str = "1.0.0";
pub const PROJ_EXTENSION_URI: &str =
    "https://stac-extensions.github.io/projection/v1.1.0/schema.json";

/// Input metadata describing a single GeoTIFF/COG asset to serialize as a STAC 1.0.0 Item.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StacItemInput {
    pub id: String,
    pub asset_path: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thumbnail_path: Option<PathBuf>,
    pub source: String,
    /// ISO date (`YYYY-MM-DD`) or RFC 3339 timestamp (`YYYY-MM-DDTHH:MM:SSZ`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub datetime: Option<String>,
    pub crs: String,
    pub width: u32,
    pub height: u32,
    pub bands: usize,
    /// GDAL 6-element GeoTransform `[origin_x, pixel_w, rot_x, origin_y, rot_y, pixel_h]`.
    pub geotransform: [f64; 6],
    /// Geographic WGS84 (`EPSG:4326`) bounding box `[west, south, east, north]`.
    pub bbox_wgs84: BBox,
    #[serde(default)]
    pub is_cog: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effective_compression: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exact_date_ratio: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zoom: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_num: Option<u32>,
}

impl StacItemInput {
    /// Builds a [`StacItemInput`] from a Google Earth [`DownloadReport`].
    pub fn from_download_report(
        id: impl Into<String>,
        report: &DownloadReport,
        is_cog: bool,
    ) -> Self {
        let bbox_wgs84 = bounds_to_wgs84(&report.crs, report.bounds);
        let datetime = report
            .actual_dates
            .last()
            .cloned()
            .or_else(|| report.provenance.target_date.clone());
        Self {
            id: id.into(),
            asset_path: report.out_path.clone(),
            thumbnail_path: report.preview_png_path.clone(),
            source: "google_earth".to_owned(),
            datetime,
            crs: report.crs.clone(),
            width: report.width,
            height: report.height,
            bands: report.bands,
            geotransform: report.geotransform,
            bbox_wgs84,
            is_cog,
            effective_compression: (!report.effective_compression.is_empty())
                .then(|| report.effective_compression.clone()),
            exact_date_ratio: Some(report.exact_date_ratio),
            zoom: Some(report.provenance.zoom),
            release_num: None,
        }
    }

    /// Builds a [`StacItemInput`] from an Esri Wayback [`WaybackDownloadReport`].
    pub fn from_wayback_report(
        id: impl Into<String>,
        report: &WaybackDownloadReport,
        is_cog: bool,
    ) -> Self {
        let native_bbox =
            bounds_from_geotransform(report.width, report.height, &report.geotransform);
        let bbox_wgs84 = bounds_to_wgs84(&report.crs, native_bbox);
        Self {
            id: id.into(),
            asset_path: report.path.clone(),
            thumbnail_path: report.preview_png_path.clone(),
            source: "esri_wayback".to_owned(),
            datetime: Some(report.release_date.to_iso()),
            crs: report.crs.clone(),
            width: report.width,
            height: report.height,
            bands: report.bands,
            geotransform: report.geotransform,
            bbox_wgs84,
            is_cog,
            effective_compression: (!report.effective_compression.is_empty())
                .then(|| report.effective_compression.clone()),
            exact_date_ratio: Some(1.0),
            zoom: Some(report.zoom),
            release_num: Some(report.release_num),
        }
    }

    /// Builds a [`StacItemInput`] by inspecting an existing GeoTIFF on disk via [`TiffIfdReader`].
    pub fn from_geotiff_path(
        id: Option<String>,
        path: impl AsRef<Path>,
        source: impl Into<String>,
        datetime: Option<String>,
        is_cog: bool,
    ) -> Result<Self> {
        let path = path.as_ref();
        let reader = TiffIfdReader::open(path)?;
        let meta = inspect_geotiff_metadata(path, None)?;
        let epsg = reader.epsg_code().unwrap_or(4326);
        let crs = format!("EPSG:{epsg}");
        let bbox_wgs84 = bounds_to_wgs84(&crs, meta.bounds);
        let derived_id = id.unwrap_or_else(|| {
            path.file_stem()
                .and_then(|s| s.to_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("item")
                .to_owned()
        });
        let comp = match reader.compression {
            1 => "none",
            7 => "jpeg",
            8 | 32946 => "deflate",
            5 => "lzw",
            50000 => "zstd",
            _ => "unknown",
        };
        Ok(Self {
            id: derived_id,
            asset_path: path.to_path_buf(),
            thumbnail_path: None,
            source: source.into(),
            datetime,
            crs,
            width: meta.width,
            height: meta.height,
            bands: reader.bands,
            geotransform: meta.geotransform,
            bbox_wgs84,
            is_cog,
            effective_compression: Some(comp.to_owned()),
            exact_date_ratio: None,
            zoom: None,
            release_num: None,
        })
    }
}

/// Report returned after writing a single STAC 1.0.0 Item JSON file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StacItemReport {
    pub id: String,
    pub path: PathBuf,
    pub stac_version: String,
}

/// Report returned after writing a STAC 1.0.0 Collection directory (`collection.json` + `items/*.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StacCollectionReport {
    pub id: String,
    pub out_dir: PathBuf,
    pub collection_path: PathBuf,
    pub item_paths: Vec<PathBuf>,
    pub item_count: usize,
    pub stac_version: String,
}

/// Builds a standards-compliant STAC 1.0.0 Item JSON value (with `proj:*` v1.1.0 extension).
pub fn build_stac_item_json(
    input: &StacItemInput,
    item_path: &Path,
    collection_rel_href: Option<(&str, &str)>,
) -> Value {
    let item_dir = item_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));

    let dt = normalize_stac_datetime(input.datetime.as_deref());
    let b = input.bbox_wgs84;
    let bbox = json!([b.west, b.south, b.east, b.north]);
    let geometry = json!({
        "type": "Polygon",
        "coordinates": [[
            [b.west, b.south],
            [b.east, b.south],
            [b.east, b.north],
            [b.west, b.north],
            [b.west, b.south]
        ]]
    });

    // STAC Projection Extension `proj:transform` uses affine order:
    // [a, b, c, d, e, f] = [pixel_w, rot_x, origin_x, rot_y, pixel_h, origin_y].
    let gt = input.geotransform;
    let proj_transform = json!([gt[1], gt[2], gt[0], gt[4], gt[5], gt[3]]);
    let proj_epsg = parse_epsg_code(&input.crs);

    let mut props = Map::new();
    props.insert("datetime".to_owned(), Value::String(dt));
    props.insert(
        "proj:epsg".to_owned(),
        match proj_epsg {
            Some(code) => json!(code),
            None => Value::Null,
        },
    );
    props.insert("proj:shape".to_owned(), json!([input.height, input.width]));
    props.insert("proj:transform".to_owned(), proj_transform);
    props.insert("gehi:source".to_owned(), json!(input.source));
    props.insert("gehi:crs".to_owned(), json!(input.crs));
    props.insert("gehi:bands".to_owned(), json!(input.bands));
    if let Some(ref comp) = input.effective_compression {
        props.insert("gehi:effective_compression".to_owned(), json!(comp));
    }
    if let Some(ratio) = input.exact_date_ratio {
        props.insert("gehi:exact_date_ratio".to_owned(), json!(ratio));
    }
    if let Some(z) = input.zoom {
        props.insert("gehi:zoom".to_owned(), json!(z));
    }
    if let Some(rel) = input.release_num {
        props.insert("gehi:release_num".to_owned(), json!(rel));
    }

    let media_type = if input.is_cog {
        "image/tiff; application=geotiff; profile=cloud-optimized"
    } else {
        "image/tiff; application=geotiff"
    };
    let mut assets = Map::new();
    assets.insert(
        "visual".to_owned(),
        json!({
            "href": relative_posix_href(item_dir, &input.asset_path),
            "type": media_type,
            "roles": ["data", "visual"],
            "title": "GeoTIFF Imagery"
        }),
    );
    if let Some(ref thumb) = input.thumbnail_path {
        assets.insert(
            "thumbnail".to_owned(),
            json!({
                "href": relative_posix_href(item_dir, thumb),
                "type": "image/png",
                "roles": ["thumbnail"],
                "title": "Preview PNG"
            }),
        );
    }

    let mut links = Vec::new();
    if let Some(file_name) = item_path.file_name().and_then(|s| s.to_str()) {
        links.push(json!({
            "rel": "self",
            "href": format!("./{file_name}"),
            "type": "application/geo+json"
        }));
    }
    if let Some((_, coll_href)) = collection_rel_href {
        links.push(json!({
            "rel": "collection",
            "href": coll_href,
            "type": "application/json"
        }));
        links.push(json!({
            "rel": "parent",
            "href": coll_href,
            "type": "application/json"
        }));
        links.push(json!({
            "rel": "root",
            "href": coll_href,
            "type": "application/json"
        }));
    }

    let mut item = Map::new();
    item.insert("type".to_owned(), json!("Feature"));
    item.insert("stac_version".to_owned(), json!(STAC_VERSION));
    item.insert("stac_extensions".to_owned(), json!([PROJ_EXTENSION_URI]));
    item.insert("id".to_owned(), json!(input.id));
    if let Some((coll_id, _)) = collection_rel_href {
        item.insert("collection".to_owned(), json!(coll_id));
    }
    item.insert("geometry".to_owned(), geometry);
    item.insert("bbox".to_owned(), bbox);
    item.insert("properties".to_owned(), Value::Object(props));
    item.insert("links".to_owned(), Value::Array(links));
    item.insert("assets".to_owned(), Value::Object(assets));

    Value::Object(item)
}

/// Atomically writes a single STAC 1.0.0 Item JSON file to `out_path`.
pub fn write_stac_item(
    input: &StacItemInput,
    out_path: impl AsRef<Path>,
    overwrite: bool,
) -> Result<StacItemReport> {
    let out_path = out_path.as_ref();
    if !overwrite && out_path.exists() {
        return Err(GehiError::io(format!(
            "STAC item '{}' already exists (pass overwrite=true to replace)",
            out_path.display()
        )));
    }
    let doc = build_stac_item_json(input, out_path, None);
    write_json_atomic(out_path, &doc, overwrite)?;
    Ok(StacItemReport {
        id: input.id.clone(),
        path: out_path.to_path_buf(),
        stac_version: STAC_VERSION.to_owned(),
    })
}

/// Atomically writes a STAC 1.0.0 Collection (`<out_dir>/collection.json` and
/// `<out_dir>/items/<safe_id>.json`) aggregating spatiotemporal extents across `items`.
pub fn write_stac_collection(
    collection_id: &str,
    title: &str,
    description: &str,
    items: &[StacItemInput],
    out_dir: impl AsRef<Path>,
    overwrite: bool,
) -> Result<StacCollectionReport> {
    let out_dir = out_dir.as_ref();
    let items_dir = out_dir.join("items");
    let collection_path = out_dir.join("collection.json");

    if !overwrite && collection_path.exists() {
        return Err(GehiError::io(format!(
            "STAC collection '{}' already exists (pass overwrite=true to replace)",
            collection_path.display()
        )));
    }
    std::fs::create_dir_all(&items_dir)?;

    let mut min_w = f64::INFINITY;
    let mut min_s = f64::INFINITY;
    let mut max_e = f64::NEG_INFINITY;
    let mut max_n = f64::NEG_INFINITY;
    let mut min_dt: Option<String> = None;
    let mut max_dt: Option<String> = None;
    let mut item_paths = Vec::with_capacity(items.len());
    let mut links = vec![
        json!({
            "rel": "self",
            "href": "./collection.json",
            "type": "application/json"
        }),
        json!({
            "rel": "root",
            "href": "./collection.json",
            "type": "application/json"
        }),
    ];

    for (idx, item) in items.iter().enumerate() {
        let safe_name = sanitize_filename_component(&item.id, &format!("item_{idx}"));
        let item_file = items_dir.join(format!("{safe_name}.json"));
        let doc = build_stac_item_json(
            item,
            &item_file,
            Some((collection_id, "../collection.json")),
        );
        write_json_atomic(&item_file, &doc, overwrite)?;
        item_paths.push(item_file);

        let b = item.bbox_wgs84;
        min_w = min_w.min(b.west);
        min_s = min_s.min(b.south);
        max_e = max_e.max(b.east);
        max_n = max_n.max(b.north);

        let dt = normalize_stac_datetime(item.datetime.as_deref());
        min_dt = Some(match min_dt {
            Some(cur) if cur <= dt => cur,
            _ => dt.clone(),
        });
        max_dt = Some(match max_dt {
            Some(cur) if cur >= dt => cur,
            _ => dt,
        });

        links.push(json!({
            "rel": "item",
            "href": format!("./items/{safe_name}.json"),
            "type": "application/geo+json",
            "title": item.id
        }));
    }

    let spatial_bbox = if items.is_empty() {
        json!([[-180.0, -90.0, 180.0, 90.0]])
    } else {
        json!([[min_w, min_s, max_e, max_n]])
    };
    let temporal_interval = json!([[min_dt, max_dt]]);

    let collection = json!({
        "type": "Collection",
        "stac_version": STAC_VERSION,
        "id": collection_id,
        "title": title,
        "description": description,
        "license": "proprietary",
        "extent": {
            "spatial": { "bbox": spatial_bbox },
            "temporal": { "interval": temporal_interval }
        },
        "links": links
    });

    write_json_atomic(&collection_path, &collection, overwrite)?;

    Ok(StacCollectionReport {
        id: collection_id.to_owned(),
        out_dir: out_dir.to_path_buf(),
        collection_path,
        item_count: item_paths.len(),
        item_paths,
        stac_version: STAC_VERSION.to_owned(),
    })
}

fn normalize_stac_datetime(raw: Option<&str>) -> String {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        Some(s) if s.len() == 10 && s.as_bytes()[4] == b'-' && s.as_bytes()[7] == b'-' => {
            format!("{s}T00:00:00Z")
        }
        Some(s) => s.to_owned(),
        None => Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string(),
    }
}

fn parse_epsg_code(crs: &str) -> Option<u32> {
    let trimmed = crs.trim();
    let (auth, code) = trimmed.split_once(':')?;
    if auth.eq_ignore_ascii_case("EPSG") {
        code.parse::<u32>().ok()
    } else {
        None
    }
}

fn bounds_to_wgs84(crs: &str, bounds: BBox) -> BBox {
    if crs.trim().eq_ignore_ascii_case("EPSG:3857") {
        let (west, south) = epsg3857_to_lon_lat(bounds.west, bounds.south);
        let (east, north) = epsg3857_to_lon_lat(bounds.east, bounds.north);
        BBox {
            west,
            south,
            east,
            north,
        }
    } else {
        bounds
    }
}

/// Computes a POSIX-style relative path from `base_dir` to `target` when possible, falling back
/// to POSIX-normalized absolute path when on different drives/roots.
fn relative_posix_href(base_dir: &Path, target: &Path) -> String {
    let base_abs = canonicalize_or_abs(base_dir);
    let target_abs = canonicalize_or_abs(target);

    let base_comps: Vec<Component<'_>> = base_abs.components().collect();
    let target_comps: Vec<Component<'_>> = target_abs.components().collect();

    let mut common = 0usize;
    while common < base_comps.len()
        && common < target_comps.len()
        && base_comps[common] == target_comps[common]
    {
        common += 1;
    }

    if common == 0 {
        return target_abs.to_string_lossy().replace('\\', "/");
    }

    let mut parts: Vec<String> = Vec::new();
    for _ in common..base_comps.len() {
        parts.push("..".to_owned());
    }
    for comp in &target_comps[common..] {
        if let Component::Normal(os) = comp {
            parts.push(os.to_string_lossy().into_owned());
        }
    }

    if parts.is_empty() {
        ".".to_owned()
    } else if !parts[0].starts_with('.') {
        format!("./{}", parts.join("/"))
    } else {
        parts.join("/")
    }
}

fn canonicalize_or_abs(path: &Path) -> PathBuf {
    let abs = if path.is_absolute() {
        normalize_lexical(path)
    } else {
        match std::env::current_dir() {
            Ok(cwd) => normalize_lexical(&cwd.join(path)),
            Err(_) => normalize_lexical(path),
        }
    };

    if let Ok(canon) = std::fs::canonicalize(&abs) {
        return strip_win_verbatim_prefix(canon);
    }

    // Walk up to the nearest existing ancestor so symlinks (e.g. macOS `/var` -> `/private/var`)
    // and Windows 8.3 short paths (`RUNNER~1` -> `runneradmin`) are canonicalized consistently
    // even when the target file itself does not exist on disk yet.
    let mut cur = abs.as_path();
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    while let Some(parent) = cur.parent() {
        if let Some(name) = cur.file_name() {
            tail.push(name.to_os_string());
        }
        if let Ok(canon_parent) = std::fs::canonicalize(parent) {
            let mut resolved = strip_win_verbatim_prefix(canon_parent);
            for comp in tail.into_iter().rev() {
                resolved.push(comp);
            }
            return resolved;
        }
        cur = parent;
    }

    abs
}

fn strip_win_verbatim_prefix(p: PathBuf) -> PathBuf {
    let s = p.to_string_lossy();
    if let Some(stripped) = s.strip_prefix(r"\\?\") {
        PathBuf::from(stripped)
    } else {
        p
    }
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}
