//! Raw tile dumping and Tier-3 low-level packet/tile accessors.

use crate::engine::GehiEngine;
use crate::engine::config::DumpOptions;
use crate::engine::download::{emit_progress, write_json_atomic};
use crate::engine::resolve::{check_cancelled, validate_fallback_levels};
use crate::engine::types::{DumpReport, ProgressCallback, ProgressPhase};
use crate::error::{GehiError, Result};
use crate::proto::QuadtreePacket;
use crate::tile::{Aoi, KeyholeTile, PackedDate};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

impl GehiEngine {
    /// Dumps validated raw tile JPEGs into `out_dir/{z}/{col}/{row}.jpg` with an optional `manifest.json`.
    pub async fn dump_tiles(
        &self,
        aoi: &Aoi,
        zoom: u8,
        out_dir: &Path,
        opts: &DumpOptions,
        cancel: Option<Arc<AtomicBool>>,
        progress: Option<ProgressCallback>,
    ) -> Result<DumpReport> {
        let started = Instant::now();
        check_cancelled(cancel.as_ref())?;
        validate_fallback_levels(opts.fallback_levels)?;

        let tiles =
            self.enumerate_tiles_with_budget(aoi, zoom, opts.max_tiles, opts.force_no_limit)?;
        let loaded = self.ensure_dbroot(false).await?;
        let (plans, _) = self
            .resolve_tiles_from_list(
                &loaded.parsed,
                &tiles,
                opts.target_date,
                opts.match_policy,
                opts.max_date_diff_days,
                opts.fallback_levels,
                cancel.as_ref(),
                false,
            )
            .await?;
        check_cancelled(cancel.as_ref())?;

        std::fs::create_dir_all(out_dir)?;
        let fetched = self.fetch_tiles(&plans, false).await?;
        check_cancelled(cancel.as_ref())?;

        let total_tiles = fetched.len();
        let mut written_tiles = 0usize;
        let mut cached_tiles = 0usize;
        let mut missing_tiles = 0usize;
        let mut bytes_written = 0u64;
        let mut manifest_entries = Vec::with_capacity(total_tiles);

        for (i, item) in fetched.iter().enumerate() {
            check_cancelled(cancel.as_ref())?;
            if let Some(ref jpeg) = item.jpeg_bytes {
                let rel_dir = out_dir
                    .join(item.plan.target_tile.level.to_string())
                    .join(item.plan.target_tile.col.to_string());
                std::fs::create_dir_all(&rel_dir)?;
                let tile_file = rel_dir.join(format!("{}.jpg", item.plan.target_tile.row));
                std::fs::write(&tile_file, jpeg)?;
                written_tiles += 1;
                if item.from_cache {
                    cached_tiles += 1;
                }
                bytes_written += jpeg.len() as u64;
                manifest_entries.push(serde_json::json!({
                    "target_path": item.plan.target_tile.path,
                    "got_path": item.plan.got_tile.as_ref().map(|t| t.path.as_str()),
                    "row": item.plan.target_tile.row,
                    "col": item.plan.target_tile.col,
                    "level": item.plan.target_tile.level,
                    "date": item.actual_record.as_ref().map(|r| r.packed_date.to_iso()),
                    "epoch": item.actual_record.as_ref().map(|r| r.epoch),
                    "provider": item.actual_record.as_ref().map(|r| r.provider),
                    "file": format!("{}/{}/{}.jpg", item.plan.target_tile.level, item.plan.target_tile.col, item.plan.target_tile.row),
                }));
            } else {
                missing_tiles += 1;
            }

            if (i + 1) % 32 == 0 || i + 1 == total_tiles {
                emit_progress(
                    progress.as_ref(),
                    ProgressPhase::FetchingTiles,
                    i + 1,
                    total_tiles,
                    missing_tiles,
                    cached_tiles,
                    bytes_written,
                    format!("Dumped {}/{total_tiles} tiles", i + 1),
                );
            }
        }

        let manifest_path = if opts.write_manifest {
            let path = out_dir.join("manifest.json");
            let manifest = serde_json::json!({
                "tool": "gehi",
                "version": env!("CARGO_PKG_VERSION"),
                "zoom": zoom,
                "total_tiles": total_tiles,
                "written_tiles": written_tiles,
                "missing_tiles": missing_tiles,
                "tiles": manifest_entries,
            });
            write_json_atomic(&path, &manifest, true)?;
            Some(path)
        } else {
            None
        };

        self.cache.flush().await?;

        Ok(DumpReport {
            out_dir: out_dir.to_path_buf(),
            total_tiles,
            written_tiles,
            cached_tiles,
            missing_tiles,
            bytes_written,
            manifest_path,
            elapsed_ms: started.elapsed().as_millis() as u64,
        })
    }

    /// Fetches, decrypts, decompresses, and parses a single `qp-*` [`QuadtreePacket`].
    pub async fn get_packet(&self, prefix: &str, epoch: u32) -> Result<Arc<QuadtreePacket>> {
        let loaded = self.ensure_dbroot(false).await?;
        self.packet_fetcher
            .fetch_packet(prefix, epoch, &loaded.parsed.keystream)
            .await
    }

    /// Fetches, decrypts, and strictly validates a single raw Keyhole JPEG tile.
    pub async fn fetch_raw_tile(
        &self,
        path: &str,
        epoch: u32,
        packed_date: Option<PackedDate>,
        is_default_layer: bool,
    ) -> Result<Vec<u8>> {
        KeyholeTile::validate_path(path)?;
        if epoch == 0 {
            return Err(GehiError::invalid_input("Tile epoch must be > 0"));
        }
        if !is_default_layer && packed_date.is_none() {
            return Err(GehiError::invalid_input(
                "packed_date is required when is_default_layer is false",
            ));
        }

        let loaded = self.ensure_dbroot(false).await?;
        match self
            .fetch_single_tile_record(
                path,
                epoch,
                packed_date,
                is_default_layer,
                &loaded.parsed.keystream,
                false,
            )
            .await?
        {
            Some((bytes, _, _)) => Ok(bytes),
            None => Err(GehiError::no_data(format!(
                "Tile not found: path={path}, epoch={epoch}"
            ))),
        }
    }
}
