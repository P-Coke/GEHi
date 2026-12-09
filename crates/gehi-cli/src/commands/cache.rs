use crate::commands::CommandExecution;
use crate::commands::args::{
    CacheArgs, CacheSubcommand, CliCacheClearScope, CliCacheMode, GlobalArgs,
};
use crate::commands::helpers::{build_engine_config, fail_early};
use crate::output::{CacheClearOutput, CommandOutput};
use gehi_core::{CacheClearScope, CacheConfig, CacheMode, GehiEngine, GehiError};

pub async fn exec_cache(
    global: &GlobalArgs,
    args: &CacheArgs,
    warnings: &mut Vec<String>,
) -> CommandExecution {
    let cache_dir = global
        .cache_dir
        .clone()
        .unwrap_or_else(|| CacheConfig::default().dir);
    let tiles_sqlite_exists = cache_dir.join("tiles.sqlite").exists();
    let configured_mode: CacheMode = global.cache.into();

    // Inspect/prune/clear existing tiles.sqlite if it ALREADY exists on disk,
    // while NEVER creating tiles.sqlite when absent in default MetaOnly mode!
    let mode_override = match &args.action {
        CacheSubcommand::Stats => {
            if global.cache != CliCacheMode::Off && tiles_sqlite_exists {
                Some(CacheMode::Full)
            } else {
                None
            }
        }
        CacheSubcommand::Prune(_) => {
            if global.cache != CliCacheMode::Off && tiles_sqlite_exists {
                Some(CacheMode::Full)
            } else {
                None
            }
        }
        CacheSubcommand::Clear(c) => {
            if global.cache != CliCacheMode::Off
                && matches!(c.scope, CliCacheClearScope::All | CliCacheClearScope::Tiles)
                && tiles_sqlite_exists
            {
                Some(CacheMode::Full)
            } else {
                None
            }
        }
    };

    let cfg = match build_engine_config(global, warnings, mode_override, None) {
        Ok(c) => c,
        Err(e) => return fail_early(e, warnings),
    };
    let effective_dir = cfg.cache.dir.clone();
    let engine = match GehiEngine::new(cfg) {
        Ok(e) => e,
        Err(e) => return fail_early(e, warnings),
    };

    let res = match &args.action {
        CacheSubcommand::Stats => engine.cache_stats().await.map(|mut stats| {
            // Preserve the user's configured mode while still reporting existing tiles.sqlite size.
            stats.mode = configured_mode;
            CommandOutput::CacheStats(stats)
        }),
        CacheSubcommand::Prune(p) => {
            if !p.max_gb.is_finite() || p.max_gb < 0.0 {
                Err(GehiError::invalid_input(format!(
                    "--max-gb must be a non-negative finite number, got {}",
                    p.max_gb
                )))
            } else {
                let max_bytes = (p.max_gb * 1024.0 * 1024.0 * 1024.0).round() as u64;
                engine
                    .cache_prune(max_bytes)
                    .await
                    .map(CommandOutput::CachePrune)
            }
        }
        CacheSubcommand::Clear(c) => {
            let clear_res = match c.scope {
                CliCacheClearScope::All => engine.cache_clear(CacheClearScope::All).await,
                CliCacheClearScope::Meta => {
                    match engine.cache_clear(CacheClearScope::DbRoot).await {
                        Ok(()) => engine.cache_clear(CacheClearScope::Packets).await,
                        Err(e) => Err(e),
                    }
                }
                CliCacheClearScope::Tiles => engine.cache_clear(CacheClearScope::Tiles).await,
                CliCacheClearScope::Dbroot => engine.cache_clear(CacheClearScope::DbRoot).await,
                CliCacheClearScope::Packets => engine.cache_clear(CacheClearScope::Packets).await,
                CliCacheClearScope::Negative => engine.cache_clear(CacheClearScope::Negative).await,
            };
            clear_res.map(|()| {
                CommandOutput::CacheClear(CacheClearOutput {
                    scope: c.scope.as_str().to_owned(),
                    cleared: true,
                    dir: effective_dir,
                })
            })
        }
    };

    let _ = engine.flush().await;
    let metrics = Some(engine.metrics());

    CommandExecution {
        result: res,
        warnings: std::mem::take(warnings),
        metrics,
    }
}
