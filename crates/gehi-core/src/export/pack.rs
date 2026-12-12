//! Unified single-AOI GeoPackage (`.gpkg`) and MBTiles 1.3 (`.mbtiles`) packing helpers
//! shared by both `gehi-cli` and `gehi-py`.

use crate::engine::{DateMatchPolicy, GehiEngine, ResolveOptions};
use crate::error::{GehiError, Result};
use crate::export::{
    GpkgRasterWriter, GpkgTileCrs, GpkgWriteReport, MbtilesOptions, MbtilesWriteReport,
    MbtilesWriter, keyhole_row_to_gpkg_row, sanitize_gpkg_table_name,
};
use crate::provider::{WaybackClient, WaybackRelease, aoi_to_xyz_tiles};
use crate::tile::{Aoi, PackedDate};
use std::path::Path;
use std::sync::Arc;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

const MAX_CONCURRENT_MBTILES_RENDERS: usize = 16;

/// Packs one or more Google Earth dated layers into a single lossless GeoPackage.
#[allow(clippy::too_many_arguments)]
pub async fn pack_google_gpkg(
    engine: &GehiEngine,
    aoi: &Aoi,
    zoom: u8,
    date_specs: &[(String, Option<PackedDate>)],
    match_policy: DateMatchPolicy,
    max_date_diff_days: Option<u32>,
    fallback_levels: u8,
    max_tiles: Option<usize>,
    out_path: &Path,
    overwrite: bool,
) -> Result<GpkgWriteReport> {
    let mut writer = GpkgRasterWriter::create(out_path, overwrite)?;
    for (label, target_date) in date_specs {
        let resolve_opts = ResolveOptions {
            target_date: *target_date,
            match_policy,
            max_date_diff_days,
            fallback_levels,
            max_tiles,
        };
        let plans = engine.resolve_tiles(aoi, zoom, &resolve_opts).await?;
        let fetched = engine.fetch_tiles(&plans, false).await?;

        let mut owned: Vec<(u32, u32, Vec<u8>)> = Vec::new();
        for item in fetched {
            if let Some(bytes) = item.jpeg_bytes {
                let row = keyhole_row_to_gpkg_row(zoom, item.plan.target_tile.row)?;
                owned.push((item.plan.target_tile.col, row, bytes));
            }
        }
        if owned.is_empty() {
            return Err(GehiError::no_data(format!(
                "No Google Earth tiles available for date '{label}' at zoom {zoom}"
            )));
        }
        let refs: Vec<(u32, u32, &[u8])> = owned
            .iter()
            .map(|(c, r, b)| (*c, *r, b.as_slice()))
            .collect();
        let table = sanitize_gpkg_table_name(&format!("ge_{label}_z{zoom}"));
        writer.add_layer(&table, GpkgTileCrs::Epsg4326Keyhole, zoom, &refs)?;
    }
    writer.finish()
}

/// Packs one or more Esri Wayback releases into a single lossless GeoPackage.
///
/// When `best_effort` is `true`, missing tiles (HTTP 404) are skipped as long as at least one tile
/// is fetched per release; when `false`, the first tile error aborts the pack.
pub async fn pack_wayback_gpkg(
    client: &WaybackClient,
    aoi: &Aoi,
    zoom: u8,
    releases: &[&WaybackRelease],
    out_path: &Path,
    overwrite: bool,
    best_effort: bool,
) -> Result<GpkgWriteReport> {
    let tiles = aoi_to_xyz_tiles(aoi, zoom)?;
    if tiles.is_empty() {
        return Err(GehiError::no_data(format!(
            "AOI produced zero Wayback tiles at zoom {zoom}"
        )));
    }
    let mut writer = GpkgRasterWriter::create(out_path, overwrite)?;
    for rel in releases {
        let fetched = client
            .fetch_tiles_concurrent(rel, &tiles, best_effort)
            .await?;
        let owned: Vec<(u32, u32, Vec<u8>)> = fetched
            .into_iter()
            .map(|(tile, bytes)| (tile.x, tile.y, bytes))
            .collect();
        if owned.is_empty() {
            return Err(GehiError::no_data(format!(
                "No Wayback tiles fetched for release {} ({})",
                rel.release_num,
                rel.release_date.to_iso()
            )));
        }
        let refs: Vec<(u32, u32, &[u8])> = owned
            .iter()
            .map(|(c, r, b)| (*c, *r, b.as_slice()))
            .collect();
        let table = sanitize_gpkg_table_name(&format!(
            "wb_{}_r{}_z{zoom}",
            rel.release_date.to_iso(),
            rel.release_num
        ));
        writer.add_layer(&table, GpkgTileCrs::Epsg3857WebMercator, zoom, &refs)?;
    }
    writer.finish()
}

/// Packs Google Earth imagery into an MBTiles 1.3 archive by concurrently rendering Web Mercator
/// XYZ tiles.
pub async fn pack_google_mbtiles(
    engine: Arc<GehiEngine>,
    aoi: &Aoi,
    zoom: u8,
    resolve_opts: &ResolveOptions,
    name: &str,
    out_path: &Path,
    overwrite: bool,
) -> Result<MbtilesWriteReport> {
    let xyz_tiles = aoi_to_xyz_tiles(aoi, zoom)?;
    if xyz_tiles.is_empty() {
        return Err(GehiError::no_data(format!(
            "AOI produced zero Web Mercator XYZ tiles at zoom {zoom}"
        )));
    }
    let mut writer = MbtilesWriter::create(
        out_path,
        MbtilesOptions {
            name: name.to_owned(),
            format: Some("png".to_owned()),
            description: Some("Google Earth Historical Imagery via GEHi".to_owned()),
            overwrite,
        },
    )?;

    let target_date = match resolve_opts.target_date {
        Some(d) => d,
        None => PackedDate::parse_iso("2099-12-31")?,
    };
    let effective_policy = if resolve_opts.target_date.is_some() {
        resolve_opts.match_policy
    } else {
        DateMatchPolicy::OnOrBefore
    };

    let sem = Arc::new(Semaphore::new(MAX_CONCURRENT_MBTILES_RENDERS));
    let mut join_set = JoinSet::new();
    for (idx, tile) in xyz_tiles.iter().copied().enumerate() {
        let permit = Arc::clone(&sem)
            .acquire_owned()
            .await
            .map_err(|_| GehiError::cancelled("MBTiles render semaphore closed"))?;
        let eng = Arc::clone(&engine);
        join_set.spawn(async move {
            let _permit = permit;
            let res = eng
                .render_xyz_tile(target_date, tile.z, tile.x, tile.y, effective_policy)
                .await;
            (idx, tile, res)
        });
    }

    let mut ordered: Vec<Option<(u32, u32, Vec<u8>)>> = vec![None; xyz_tiles.len()];
    while let Some(joined) = join_set.join_next().await {
        let (idx, tile, res) =
            joined.map_err(|e| GehiError::io(format!("MBTiles XYZ render task panicked: {e}")))?;
        match res {
            Ok(rendered) => {
                ordered[idx] = Some((tile.x, tile.y, rendered.png_bytes));
            }
            Err(err) => {
                join_set.abort_all();
                return Err(err);
            }
        }
    }

    let owned: Vec<(u32, u32, Vec<u8>)> = ordered.into_iter().flatten().collect();
    let refs: Vec<(u32, u32, &[u8])> = owned
        .iter()
        .map(|(c, r, b)| (*c, *r, b.as_slice()))
        .collect();
    writer.add_tiles(zoom, &refs)?;
    writer.finish()
}

/// Packs Esri Wayback imagery into an MBTiles 1.3 archive (lossless raw JPEG BLOBs).
#[allow(clippy::too_many_arguments)]
pub async fn pack_wayback_mbtiles(
    client: &WaybackClient,
    aoi: &Aoi,
    zoom: u8,
    release: &WaybackRelease,
    name: &str,
    out_path: &Path,
    overwrite: bool,
    best_effort: bool,
) -> Result<MbtilesWriteReport> {
    let xyz_tiles = aoi_to_xyz_tiles(aoi, zoom)?;
    if xyz_tiles.is_empty() {
        return Err(GehiError::no_data(format!(
            "AOI produced zero Wayback tiles at zoom {zoom}"
        )));
    }
    let mut writer = MbtilesWriter::create(
        out_path,
        MbtilesOptions {
            name: name.to_owned(),
            format: Some("jpg".to_owned()),
            description: Some(format!(
                "Esri World Imagery Wayback {} (#{})",
                release.release_date.to_iso(),
                release.release_num
            )),
            overwrite,
        },
    )?;

    let fetched = client
        .fetch_tiles_concurrent(release, &xyz_tiles, best_effort)
        .await?;
    let owned: Vec<(u32, u32, Vec<u8>)> = fetched
        .into_iter()
        .map(|(tile, bytes)| (tile.x, tile.y, bytes))
        .collect();
    if owned.is_empty() {
        return Err(GehiError::no_data(format!(
            "No Wayback tiles fetched for release {}",
            release.release_num
        )));
    }
    let refs: Vec<(u32, u32, &[u8])> = owned
        .iter()
        .map(|(c, r, b)| (*c, *r, b.as_slice()))
        .collect();
    writer.add_tiles(zoom, &refs)?;
    writer.finish()
}
