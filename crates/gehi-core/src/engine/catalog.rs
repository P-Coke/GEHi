//! Structured "查片 → 挑片 → 下片" Catalog & Declarative Selection Compiler (`engine/catalog.rs`).
//!
//! - `query_catalog`: runs ONE joint BFS `qp-*` packet pass across all features simultaneously,
//!   evaluating per-feature × date coverage, provider attribution, and regex/substring filters.
//! - CSV exporters: `write_catalog_csv` (long-format selectable table) and `write_coverage_matrix_csv`
//!   (feature × year matrix).
//! - Declarative Selection Compiler: compiles `SelectionRule`s or a human-edited `catalog.csv`
//!   (`select == 1`) into `Vec<BatchDownloadTask>`.

use crate::bfs::fetch_packets_bfs;
use crate::engine::GehiEngine;
use crate::engine::config::{DownloadOptions, ImagerySource};
use crate::engine::resolve::{date_in_range, signed_days_diff, validate_fallback_levels};
use crate::engine::types::{BatchDownloadTask, FeatureSpec};
use crate::error::{GehiError, Result};
use crate::fs_util::{ensure_parent_dir, sanitize_filename_component};
use crate::tile::{KeyholeTile, PackedDate};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use tempfile::NamedTempFile;

/// Options for [`GehiEngine::query_catalog`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CatalogOptions {
    pub zoom: u8,
    pub date_from: Option<PackedDate>,
    pub date_to: Option<PackedDate>,
    pub min_coverage: f64,
    pub provider_include: Option<Vec<String>>,
    pub provider_exclude: Option<Vec<String>>,
    pub source: ImagerySource,
    /// Ancestor fallback levels when querying quadtree packets (default `0`).
    #[serde(default)]
    pub fallback_levels: u8,
    /// Optional guardrail override on total tiles across all features.
    #[serde(default)]
    pub max_tiles: Option<usize>,
    /// Disables the `max_tiles` guardrail when explicitly set to `true`.
    #[serde(default)]
    pub force_no_limit: bool,
}

impl Default for CatalogOptions {
    fn default() -> Self {
        Self {
            zoom: 16,
            date_from: None,
            date_to: None,
            min_coverage: 0.0,
            provider_include: None,
            provider_exclude: None,
            source: ImagerySource::GoogleEarth,
            fallback_levels: 0,
            max_tiles: None,
            force_no_limit: false,
        }
    }
}

/// Single `(feature, date)` row in [`CatalogReport`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CatalogEntry {
    pub feature_id: String,
    pub source: ImagerySource,
    pub date: String,
    pub packed_date: PackedDate,
    pub year: u16,
    pub month: u8,
    pub provider_id: u32,
    pub provider_name: String,
    pub coverage_ratio: f64,
    pub exact_tiles: usize,
    pub total_tiles: usize,
    pub zoom: u8,
    pub select: bool,
}

/// Per-feature summary inside [`CatalogReport`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CatalogFeatureSummary {
    pub feature_id: String,
    pub total_tiles: usize,
    pub dates_available: usize,
    pub best_coverage_ratio: f64,
}

/// Multi-feature historical imagery catalog returned by [`GehiEngine::query_catalog`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CatalogReport {
    pub source: ImagerySource,
    pub zoom: u8,
    pub feature_count: usize,
    pub total_tiles_unique: usize,
    pub qp_requests_http: u64,
    pub qp_cache_hits: u64,
    pub features: Vec<CatalogFeatureSummary>,
    pub entries: Vec<CatalogEntry>,
}

impl CatalogReport {
    /// Writes a long-format CSV suitable for Excel/pandas inspection and `select == 1` editing:
    /// `feature_id,source,date,year,month,provider_id,provider_name,coverage_ratio,exact_tiles,total_tiles,zoom,select`
    pub fn write_catalog_csv(&self, path: impl AsRef<Path>) -> Result<PathBuf> {
        let path = path.as_ref();
        let parent = ensure_parent_dir(path)?;
        let tmp = NamedTempFile::new_in(&parent)?;
        {
            let mut wtr = csv::Writer::from_writer(tmp.as_file());
            wtr.write_record([
                "feature_id",
                "source",
                "date",
                "year",
                "month",
                "provider_id",
                "provider_name",
                "coverage_ratio",
                "exact_tiles",
                "total_tiles",
                "zoom",
                "select",
            ])
            .map_err(|e| GehiError::io(format!("Failed to write catalog CSV header: {e}")))?;

            for entry in &self.entries {
                wtr.write_record([
                    entry.feature_id.as_str(),
                    entry.source.as_str(),
                    entry.date.as_str(),
                    &entry.year.to_string(),
                    &format!("{:02}", entry.month),
                    &entry.provider_id.to_string(),
                    entry.provider_name.as_str(),
                    &format!("{:.4}", entry.coverage_ratio),
                    &entry.exact_tiles.to_string(),
                    &entry.total_tiles.to_string(),
                    &entry.zoom.to_string(),
                    if entry.select { "1" } else { "0" },
                ])
                .map_err(|e| GehiError::io(format!("Failed to write catalog CSV row: {e}")))?;
            }
            wtr.flush()
                .map_err(|e| GehiError::io(format!("Failed to flush catalog CSV: {e}")))?;
        }
        tmp.as_file().sync_all()?;
        tmp.persist(path).map_err(|e| {
            GehiError::io(format!(
                "Failed to persist catalog CSV '{}': {}",
                path.display(),
                e.error
            ))
        })?;
        Ok(path.to_path_buf())
    }

    /// Writes a wide coverage matrix CSV: rows = `feature_id`, columns = sorted `year`s,
    /// cells = `YYYY-MM-DD (cov%)` for the best coverage date in that year (empty if none).
    pub fn write_coverage_matrix_csv(&self, path: impl AsRef<Path>) -> Result<PathBuf> {
        let path = path.as_ref();
        let parent = ensure_parent_dir(path)?;

        let mut years: BTreeSet<u16> = BTreeSet::new();
        let mut best_by_cell: HashMap<(&str, u16), &CatalogEntry> = HashMap::new();
        for entry in &self.entries {
            years.insert(entry.year);
            best_by_cell
                .entry((entry.feature_id.as_str(), entry.year))
                .and_modify(|cur| {
                    if entry.coverage_ratio > cur.coverage_ratio
                        || (entry.coverage_ratio == cur.coverage_ratio
                            && entry.packed_date > cur.packed_date)
                    {
                        *cur = entry;
                    }
                })
                .or_insert(entry);
        }
        let sorted_years: Vec<u16> = years.into_iter().collect();

        let tmp = NamedTempFile::new_in(&parent)?;
        {
            let mut wtr = csv::Writer::from_writer(tmp.as_file());
            let mut header = Vec::with_capacity(1 + sorted_years.len());
            header.push("feature_id".to_owned());
            for y in &sorted_years {
                header.push(y.to_string());
            }
            wtr.write_record(&header).map_err(|e| {
                GehiError::io(format!("Failed to write coverage matrix CSV header: {e}"))
            })?;

            for feat in &self.features {
                let mut row = Vec::with_capacity(1 + sorted_years.len());
                row.push(feat.feature_id.clone());
                for &y in &sorted_years {
                    if let Some(best) = best_by_cell.get(&(feat.feature_id.as_str(), y)) {
                        row.push(format!(
                            "{} ({:.0}%)",
                            best.date,
                            best.coverage_ratio * 100.0
                        ));
                    } else {
                        row.push(String::new());
                    }
                }
                wtr.write_record(&row).map_err(|e| {
                    GehiError::io(format!("Failed to write coverage matrix CSV row: {e}"))
                })?;
            }
            wtr.flush()
                .map_err(|e| GehiError::io(format!("Failed to flush coverage matrix CSV: {e}")))?;
        }
        tmp.as_file().sync_all()?;
        tmp.persist(path).map_err(|e| {
            GehiError::io(format!(
                "Failed to persist coverage matrix CSV '{}': {}",
                path.display(),
                e.error
            ))
        })?;
        Ok(path.to_path_buf())
    }

    /// Merges another [`CatalogReport`] (for example, an Esri Wayback catalog) into `self`,
    /// promoting `self.source` to [`ImagerySource::All`] when sources differ.
    pub fn merge(&mut self, other: CatalogReport) {
        if self.source != other.source {
            self.source = ImagerySource::All;
        }
        self.total_tiles_unique = self.total_tiles_unique.max(other.total_tiles_unique);
        self.qp_requests_http = self.qp_requests_http.saturating_add(other.qp_requests_http);
        self.qp_cache_hits = self.qp_cache_hits.saturating_add(other.qp_cache_hits);

        let mut summary_idx: HashMap<String, usize> = self
            .features
            .iter()
            .enumerate()
            .map(|(i, f)| (f.feature_id.clone(), i))
            .collect();
        for f in other.features {
            if let Some(&idx) = summary_idx.get(&f.feature_id) {
                let s = &mut self.features[idx];
                s.total_tiles = s.total_tiles.max(f.total_tiles);
                s.dates_available = s.dates_available.saturating_add(f.dates_available);
                if f.best_coverage_ratio > s.best_coverage_ratio {
                    s.best_coverage_ratio = f.best_coverage_ratio;
                }
            } else {
                summary_idx.insert(f.feature_id.clone(), self.features.len());
                self.features.push(f);
            }
        }
        self.feature_count = self.features.len();
        self.entries.extend(other.entries);
    }
}

/// Strategy for picking date(s) within a date window or year.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WindowPick {
    /// Pick the single date with highest `coverage_ratio` (ties prefer latest date).
    #[default]
    BestCoverage,
    /// Pick the single date closest in calendar days to the target date.
    ClosestTo(PackedDate),
    /// Pick the chronologically latest date in the window.
    Latest,
    /// Select all dates in the window meeting `min_coverage`.
    All,
}

/// Declarative date selection rule compiled against a [`CatalogReport`].
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SelectionRule {
    /// Select specific exact dates.
    ExactDates(Vec<PackedDate>),
    /// Select from an inclusive date window `[from, to]`.
    DateWindow {
        from: PackedDate,
        to: PackedDate,
        #[serde(default)]
        pick: WindowPick,
        #[serde(default)]
        min_coverage: f64,
    },
    /// Select per-year across `from_year..=to_year` with optional `(month, day)` seasonal window.
    Yearly {
        from_year: u16,
        to_year: u16,
        season_from: Option<(u8, u8)>,
        season_to: Option<(u8, u8)>,
        #[serde(default)]
        pick: WindowPick,
        #[serde(default)]
        min_coverage: f64,
    },
    /// Select up to the `n` most recent dates meeting `min_coverage`, ordered newest-first.
    LatestN {
        n: usize,
        #[serde(default)]
        min_coverage: f64,
    },
}

/// Associates a [`SelectionRule`] with either a specific `feature_id` or all features (`None`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FeatureSelectionRule {
    pub feature_id: Option<String>,
    pub rule: SelectionRule,
}

impl FeatureSelectionRule {
    pub fn global(rule: SelectionRule) -> Self {
        Self {
            feature_id: None,
            rule,
        }
    }

    pub fn for_feature(feature_id: impl Into<String>, rule: SelectionRule) -> Self {
        Self {
            feature_id: Some(feature_id.into()),
            rule,
        }
    }
}

impl GehiEngine {
    /// Queries historical imagery availability across ALL `features` in ONE **joint BFS `qp-*` packet pass**.
    ///
    /// Evaluates each `feature × date` coverage ratio, resolves provider names from `dbRoot.v5`,
    /// and applies optional `provider_include` / `provider_exclude` regex/substring filters.
    pub async fn query_catalog(
        &self,
        features: &[FeatureSpec],
        opts: &CatalogOptions,
    ) -> Result<CatalogReport> {
        validate_fallback_levels(opts.fallback_levels)?;
        if features.is_empty() {
            return Ok(CatalogReport {
                source: opts.source,
                zoom: opts.zoom,
                feature_count: 0,
                total_tiles_unique: 0,
                qp_requests_http: 0,
                qp_cache_hits: 0,
                features: Vec::new(),
                entries: Vec::new(),
            });
        }

        let include_matchers = compile_provider_matchers(opts.provider_include.as_deref())?;
        let exclude_matchers = compile_provider_matchers(opts.provider_exclude.as_deref())?;

        // Enumerate tiles per feature and deduplicate globally for ONE joint BFS packet pass.
        let effective_max = self.effective_max_tiles(opts.max_tiles, opts.force_no_limit);
        let mut feature_tiles: Vec<Vec<KeyholeTile>> = Vec::with_capacity(features.len());
        let mut unique_tiles_set: HashSet<String> = HashSet::new();
        let mut unique_tiles: Vec<KeyholeTile> = Vec::new();
        let mut total_tiles_sum: usize = 0;

        for feat in features {
            let tiles = feat.aoi.tiles_for_zoom(opts.zoom)?;
            total_tiles_sum = total_tiles_sum.saturating_add(tiles.len());
            if let Some(max_t) = effective_max
                && total_tiles_sum > max_t
            {
                return Err(GehiError::budget_exceeded(format!(
                    "Catalog query across {} features requires >= {total_tiles_sum} tiles at zoom {}, exceeding max_tiles guardrail ({max_t})",
                    features.len(),
                    opts.zoom
                ))
                .with_hint(
                    "Lower zoom, split features into smaller batches, or raise CatalogOptions::max_tiles / force_no_limit.",
                ));
            }
            for t in &tiles {
                if unique_tiles_set.insert(t.path.clone()) {
                    unique_tiles.push(t.clone());
                }
            }
            feature_tiles.push(tiles);
        }

        let loaded = self.ensure_dbroot(false).await?;
        let tree = fetch_packets_bfs(
            &self.packet_fetcher,
            loaded.parsed.quadtree_version,
            &loaded.parsed.keystream,
            &unique_tiles,
            opts.fallback_levels,
            None,
        )
        .await?;

        let mut feature_summaries = Vec::with_capacity(features.len());
        let mut entries = Vec::new();

        for (feat, tiles) in features.iter().zip(feature_tiles.iter()) {
            let total_tiles = tiles.len();
            // Map PackedDate -> (exact_tile_count, provider_id -> count)
            let mut per_date: BTreeMap<PackedDate, (usize, HashMap<u32, usize>)> = BTreeMap::new();

            for tile in tiles {
                let resolved =
                    tree.resolve_tile_with_fallback(tile, opts.fallback_levels, |node| {
                        node.dated_tiles
                            .iter()
                            .any(|r| date_in_range(r.packed_date, opts.date_from, opts.date_to))
                    });
                let Some((_, node)) = resolved else {
                    continue;
                };

                // Count each date at most once per tile even if multiple epochs share a date.
                let mut tile_seen_dates: HashSet<PackedDate> = HashSet::new();
                for rec in &node.dated_tiles {
                    if !date_in_range(rec.packed_date, opts.date_from, opts.date_to) {
                        continue;
                    }
                    if !tile_seen_dates.insert(rec.packed_date) {
                        continue;
                    }
                    let entry = per_date
                        .entry(rec.packed_date)
                        .or_insert_with(|| (0, HashMap::new()));
                    entry.0 += 1;
                    *entry.1.entry(rec.provider).or_insert(0) += 1;
                }
            }

            let denom = total_tiles.max(1) as f64;
            let mut feat_dates = 0usize;
            let mut feat_best_cov = 0.0f64;

            for (packed_date, (exact_tiles, prov_counts)) in per_date {
                let coverage_ratio = exact_tiles as f64 / denom;
                if coverage_ratio < opts.min_coverage {
                    continue;
                }

                // Dominant provider for this (feature, date).
                let provider_id = prov_counts
                    .into_iter()
                    .max_by(|a, b| a.1.cmp(&b.1).then_with(|| b.0.cmp(&a.0)))
                    .map(|(pid, _)| pid)
                    .unwrap_or(0);
                let provider_name = loaded
                    .parsed
                    .providers
                    .get(&provider_id)
                    .cloned()
                    .unwrap_or_default();

                if !provider_allowed(
                    provider_id,
                    &provider_name,
                    include_matchers.as_deref(),
                    exclude_matchers.as_deref(),
                ) {
                    continue;
                }

                feat_dates += 1;
                if coverage_ratio > feat_best_cov {
                    feat_best_cov = coverage_ratio;
                }

                entries.push(CatalogEntry {
                    feature_id: feat.id.clone(),
                    source: if opts.source == ImagerySource::All {
                        ImagerySource::GoogleEarth
                    } else {
                        opts.source
                    },
                    date: packed_date.to_iso(),
                    packed_date,
                    year: packed_date.year() as u16,
                    month: packed_date.month() as u8,
                    provider_id,
                    provider_name,
                    coverage_ratio,
                    exact_tiles,
                    total_tiles,
                    zoom: opts.zoom,
                    select: false,
                });
            }

            feature_summaries.push(CatalogFeatureSummary {
                feature_id: feat.id.clone(),
                total_tiles,
                dates_available: feat_dates,
                best_coverage_ratio: feat_best_cov,
            });
        }

        Ok(CatalogReport {
            source: opts.source,
            zoom: opts.zoom,
            feature_count: features.len(),
            total_tiles_unique: unique_tiles.len(),
            qp_requests_http: tree.stats.qp_requests_http,
            qp_cache_hits: tree.stats.qp_cache_hits,
            features: feature_summaries,
            entries,
        })
    }
}

/// Compiles a [`CatalogReport`] + declarative [`FeatureSelectionRule`]s into concrete [`BatchDownloadTask`]s.
///
/// For dual-source catalogs (`source = ImagerySource::All`), prefers [`ImagerySource::GoogleEarth`]
/// and automatically falls back to [`ImagerySource::EsriWayback`] when the preferred source has no
/// matching imagery in a feature/window. Output paths follow
/// `<out_dir>/<safe_feature_id>_<YYYY-MM-DD>_z<zoom>.tif`.
pub fn compile_selection(
    catalog: &CatalogReport,
    features: &[FeatureSpec],
    rules: &[FeatureSelectionRule],
    out_dir: impl AsRef<Path>,
    base_options: &DownloadOptions,
) -> Result<Vec<BatchDownloadTask>> {
    let default_preferred = if catalog.source == ImagerySource::EsriWayback {
        ImagerySource::EsriWayback
    } else {
        ImagerySource::GoogleEarth
    };
    compile_selection_with_preferred_source(
        catalog,
        features,
        rules,
        out_dir,
        base_options,
        default_preferred,
    )
}

/// Like [`compile_selection`], allowing the caller to specify which [`ImagerySource`] takes
/// priority when compiling a dual-source (`ImagerySource::All`) catalog.
pub fn compile_selection_with_preferred_source(
    catalog: &CatalogReport,
    features: &[FeatureSpec],
    rules: &[FeatureSelectionRule],
    out_dir: impl AsRef<Path>,
    base_options: &DownloadOptions,
    preferred_source: ImagerySource,
) -> Result<Vec<BatchDownloadTask>> {
    let out_dir = out_dir.as_ref();
    let feature_map: HashMap<&str, &FeatureSpec> =
        features.iter().map(|f| (f.id.as_str(), f)).collect();
    let concrete_pref = if preferred_source == ImagerySource::EsriWayback {
        ImagerySource::EsriWayback
    } else {
        ImagerySource::GoogleEarth
    };

    // Group catalog entries by feature_id.
    let mut entries_by_feat: HashMap<&str, Vec<&CatalogEntry>> = HashMap::new();
    for entry in &catalog.entries {
        entries_by_feat
            .entry(entry.feature_id.as_str())
            .or_default()
            .push(entry);
    }

    // Map (feature_id, date) -> resolved ImagerySource (preferring `concrete_pref` on collisions).
    let mut selected_map: BTreeMap<(String, PackedDate), ImagerySource> = BTreeMap::new();
    let mut record_pick = |fid: &str, date: PackedDate, src: ImagerySource| {
        let concrete = if src == ImagerySource::EsriWayback {
            ImagerySource::EsriWayback
        } else {
            ImagerySource::GoogleEarth
        };
        selected_map
            .entry((fid.to_owned(), date))
            .and_modify(|cur| {
                if concrete == concrete_pref {
                    *cur = concrete;
                }
            })
            .or_insert(concrete);
    };

    for fsr in rules {
        let target_feature_ids: Vec<&str> = match &fsr.feature_id {
            Some(fid) => vec![fid.as_str()],
            None => features.iter().map(|f| f.id.as_str()).collect(),
        };

        for fid in target_feature_ids {
            let feat_entries = entries_by_feat
                .get(fid)
                .map(|v| v.as_slice())
                .unwrap_or(&[]);
            let (pref_entries, fb_entries): (Vec<&CatalogEntry>, Vec<&CatalogEntry>) = feat_entries
                .iter()
                .copied()
                .partition(|e| e.source == concrete_pref);
            let is_dual = !pref_entries.is_empty() && !fb_entries.is_empty()
                || catalog.source == ImagerySource::All;

            match &fsr.rule {
                SelectionRule::ExactDates(dates) => {
                    for &d in dates {
                        let chosen_src = if pref_entries.iter().any(|e| e.packed_date == d) {
                            concrete_pref
                        } else if let Some(fb) = fb_entries.iter().find(|e| e.packed_date == d) {
                            fb.source
                        } else {
                            concrete_pref
                        };
                        record_pick(fid, d, chosen_src);
                    }
                }
                SelectionRule::DateWindow {
                    from,
                    to,
                    pick,
                    min_coverage,
                } => {
                    fn filter_win<'a>(
                        pool: &[&'a CatalogEntry],
                        from: PackedDate,
                        to: PackedDate,
                        min_coverage: f64,
                    ) -> Vec<&'a CatalogEntry> {
                        pool.iter()
                            .copied()
                            .filter(|e| {
                                e.packed_date >= from
                                    && e.packed_date <= to
                                    && e.coverage_ratio >= min_coverage
                            })
                            .collect()
                    }
                    let picked = if is_dual {
                        let p = filter_win(&pref_entries, *from, *to, *min_coverage);
                        if !p.is_empty() {
                            apply_window_pick(&p, *pick)
                        } else {
                            let fb = filter_win(&fb_entries, *from, *to, *min_coverage);
                            apply_window_pick(&fb, *pick)
                        }
                    } else {
                        let all = filter_win(feat_entries, *from, *to, *min_coverage);
                        apply_window_pick(&all, *pick)
                    };
                    for e in picked {
                        record_pick(fid, e.packed_date, e.source);
                    }
                }
                SelectionRule::Yearly {
                    from_year,
                    to_year,
                    season_from,
                    season_to,
                    pick,
                    min_coverage,
                } => {
                    fn filter_yr<'a>(
                        pool: &[&'a CatalogEntry],
                        year: u16,
                        season_from: Option<(u8, u8)>,
                        season_to: Option<(u8, u8)>,
                        min_coverage: f64,
                    ) -> Vec<&'a CatalogEntry> {
                        pool.iter()
                            .copied()
                            .filter(|e| {
                                e.year == year
                                    && e.coverage_ratio >= min_coverage
                                    && matches_season(e.packed_date, season_from, season_to)
                            })
                            .collect()
                    }
                    for year in *from_year..=*to_year {
                        let picked = if is_dual {
                            let p = filter_yr(
                                &pref_entries,
                                year,
                                *season_from,
                                *season_to,
                                *min_coverage,
                            );
                            if !p.is_empty() {
                                apply_window_pick(&p, *pick)
                            } else {
                                let fb = filter_yr(
                                    &fb_entries,
                                    year,
                                    *season_from,
                                    *season_to,
                                    *min_coverage,
                                );
                                apply_window_pick(&fb, *pick)
                            }
                        } else {
                            let all = filter_yr(
                                feat_entries,
                                year,
                                *season_from,
                                *season_to,
                                *min_coverage,
                            );
                            apply_window_pick(&all, *pick)
                        };
                        for e in picked {
                            record_pick(fid, e.packed_date, e.source);
                        }
                    }
                }
                SelectionRule::LatestN { n, min_coverage } => {
                    if *n == 0 {
                        continue;
                    }
                    fn pick_latest<'a>(
                        pool: &[&'a CatalogEntry],
                        already: &HashSet<PackedDate>,
                        limit: usize,
                        min_coverage: f64,
                    ) -> Vec<&'a CatalogEntry> {
                        let mut sorted: Vec<&'a CatalogEntry> = pool
                            .iter()
                            .copied()
                            .filter(|e| {
                                e.coverage_ratio >= min_coverage
                                    && !already.contains(&e.packed_date)
                            })
                            .collect();
                        sorted.sort_by(|a, b| {
                            b.packed_date
                                .cmp(&a.packed_date)
                                .then_with(|| b.coverage_ratio.total_cmp(&a.coverage_ratio))
                        });
                        let mut out = Vec::with_capacity(limit);
                        let mut seen_d = HashSet::new();
                        for e in sorted {
                            if seen_d.insert(e.packed_date) {
                                out.push(e);
                                if out.len() >= limit {
                                    break;
                                }
                            }
                        }
                        out
                    }

                    if is_dual {
                        let mut taken_dates = HashSet::new();
                        let primary = pick_latest(&pref_entries, &taken_dates, *n, *min_coverage);
                        for e in &primary {
                            taken_dates.insert(e.packed_date);
                            record_pick(fid, e.packed_date, e.source);
                        }
                        if primary.len() < *n {
                            let rem = *n - primary.len();
                            for e in pick_latest(&fb_entries, &taken_dates, rem, *min_coverage) {
                                record_pick(fid, e.packed_date, e.source);
                            }
                        }
                    } else {
                        let empty = HashSet::new();
                        for e in pick_latest(feat_entries, &empty, *n, *min_coverage) {
                            record_pick(fid, e.packed_date, e.source);
                        }
                    }
                }
            }
        }
    }

    let mut tasks = Vec::with_capacity(selected_map.len());
    for ((fid, date), source) in selected_map {
        let feat = feature_map.get(fid.as_str()).ok_or_else(|| {
            GehiError::invalid_input(format!("Selection referenced unknown feature_id '{fid}'"))
        })?;
        let mut opts = base_options.clone();
        opts.target_date = Some(date);
        let safe_id = sanitize_filename_component(&fid, "feature");
        let date_iso = date.to_iso();
        let out_path = out_dir.join(format!("{safe_id}_{date_iso}_z{}.tif", catalog.zoom));
        tasks.push(BatchDownloadTask {
            id: format!("{fid}@{date_iso}"),
            aoi: feat.aoi.clone(),
            zoom: catalog.zoom,
            out_path,
            options: opts,
            source,
        });
    }

    Ok(tasks)
}

/// Reads a (possibly human-edited) `catalog.csv` and compiles every row with `select == 1`
/// (or `true`/`yes`) into [`BatchDownloadTask`]s.
pub fn compile_from_catalog_csv(
    csv_path: impl AsRef<Path>,
    features: &[FeatureSpec],
    out_dir: impl AsRef<Path>,
    base_options: &DownloadOptions,
) -> Result<Vec<BatchDownloadTask>> {
    let csv_path = csv_path.as_ref();
    let out_dir = out_dir.as_ref();
    let feature_map: HashMap<&str, &FeatureSpec> =
        features.iter().map(|f| (f.id.as_str(), f)).collect();

    let mut rdr = csv::Reader::from_path(csv_path).map_err(|e| {
        GehiError::io(format!(
            "Failed to open catalog CSV '{}': {e}",
            csv_path.display()
        ))
    })?;

    #[derive(Deserialize)]
    struct CsvRow {
        feature_id: String,
        #[serde(default)]
        source: Option<String>,
        date: String,
        zoom: u8,
        select: String,
    }

    let mut seen: BTreeSet<(String, PackedDate, u8)> = BTreeSet::new();
    let mut tasks = Vec::new();

    for (row_idx, rec) in rdr.deserialize::<CsvRow>().enumerate() {
        let row = rec.map_err(|e| {
            GehiError::invalid_input(format!(
                "Invalid row {} in catalog CSV '{}': {e}",
                row_idx + 2,
                csv_path.display()
            ))
        })?;

        let sel = row.select.trim().to_ascii_lowercase();
        if !matches!(sel.as_str(), "1" | "true" | "yes" | "y" | "x") {
            continue;
        }

        let date = PackedDate::parse_iso(&row.date)?;
        if !seen.insert((row.feature_id.clone(), date, row.zoom)) {
            continue;
        }

        let feat = feature_map.get(row.feature_id.as_str()).ok_or_else(|| {
            GehiError::invalid_input(format!(
                "Catalog CSV row {} references unknown feature_id '{}'",
                row_idx + 2,
                row.feature_id
            ))
        })?;

        let source = match row.source.as_deref() {
            Some(raw) if !raw.trim().is_empty() => match ImagerySource::parse_str(raw) {
                Ok(ImagerySource::EsriWayback) => ImagerySource::EsriWayback,
                _ => ImagerySource::GoogleEarth,
            },
            _ => ImagerySource::GoogleEarth,
        };

        let mut opts = base_options.clone();
        opts.target_date = Some(date);
        let safe_id = sanitize_filename_component(&row.feature_id, "feature");
        let date_iso = date.to_iso();
        let out_path = out_dir.join(format!("{safe_id}_{date_iso}_z{}.tif", row.zoom));
        tasks.push(BatchDownloadTask {
            id: format!("{}@{date_iso}", row.feature_id),
            aoi: feat.aoi.clone(),
            zoom: row.zoom,
            out_path,
            options: opts,
            source,
        });
    }

    Ok(tasks)
}

fn apply_window_pick<'a>(entries: &[&'a CatalogEntry], pick: WindowPick) -> Vec<&'a CatalogEntry> {
    if entries.is_empty() {
        return Vec::new();
    }
    match pick {
        WindowPick::All => entries.to_vec(),
        WindowPick::BestCoverage => entries
            .iter()
            .copied()
            .max_by(|a, b| {
                a.coverage_ratio
                    .total_cmp(&b.coverage_ratio)
                    .then_with(|| a.packed_date.cmp(&b.packed_date))
            })
            .into_iter()
            .collect(),
        WindowPick::Latest => entries
            .iter()
            .copied()
            .max_by_key(|e| e.packed_date)
            .into_iter()
            .collect(),
        WindowPick::ClosestTo(target) => entries
            .iter()
            .copied()
            .min_by(|a, b| {
                let da = signed_days_diff(a.packed_date, target).abs();
                let db = signed_days_diff(b.packed_date, target).abs();
                da.cmp(&db)
                    .then_with(|| b.coverage_ratio.total_cmp(&a.coverage_ratio))
                    .then_with(|| b.packed_date.cmp(&a.packed_date))
            })
            .into_iter()
            .collect(),
    }
}

fn matches_season(
    date: PackedDate,
    season_from: Option<(u8, u8)>,
    season_to: Option<(u8, u8)>,
) -> bool {
    let md = (date.month() as u8, date.day() as u8);
    match (season_from, season_to) {
        (Some(from), Some(to)) => {
            if from <= to {
                md >= from && md <= to
            } else {
                // Wrap-around season (e.g. Nov 15 .. Feb 15).
                md >= from || md <= to
            }
        }
        (Some(from), None) => md >= from,
        (None, Some(to)) => md <= to,
        (None, None) => true,
    }
}

fn compile_provider_matchers(patterns: Option<&[String]>) -> Result<Option<Vec<Regex>>> {
    let Some(pats) = patterns else {
        return Ok(None);
    };
    if pats.is_empty() {
        return Ok(None);
    }
    let mut compiled = Vec::with_capacity(pats.len());
    for p in pats {
        let re = Regex::new(&format!("(?i){p}")).map_err(|e| {
            GehiError::invalid_input(format!("Invalid provider filter regex '{p}': {e}"))
        })?;
        compiled.push(re);
    }
    Ok(Some(compiled))
}

fn provider_allowed(
    provider_id: u32,
    provider_name: &str,
    include: Option<&[Regex]>,
    exclude: Option<&[Regex]>,
) -> bool {
    let id_str = provider_id.to_string();
    let matches_any = |list: &[Regex]| {
        list.iter()
            .any(|re| re.is_match(provider_name) || re.is_match(&id_str))
    };

    if let Some(inc) = include
        && !matches_any(inc)
    {
        return false;
    }
    if let Some(exc) = exclude
        && matches_any(exc)
    {
        return false;
    }
    true
}
