//! `dbRoot.v5` loading, Single-Flight refresh, caching, and provider copyright lookup.

use crate::egress::FetchOutcome;
use crate::engine::GehiEngine;
use crate::engine::types::{DbRootInfo, LoadedDbRoot};
use crate::error::{GehiError, Result};
use crate::proto::{DBROOT_URL, parse_encrypted_dbroot};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{SystemTime, UNIX_EPOCH};

impl GehiEngine {
    /// Loads or refreshes `dbRoot.v5` and returns its [`DbRootInfo`].
    pub async fn dbroot_info(&self, force_refresh: bool) -> Result<DbRootInfo> {
        let loaded = self.ensure_dbroot(force_refresh).await?;
        Ok(loaded.info)
    }

    /// Looks up a cached provider copyright string by `provider_id` (requires `dbRoot` to have been loaded).
    pub fn provider_copyright(&self, provider_id: u32) -> Option<String> {
        let guard = self
            .dbroot_sync
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard
            .as_ref()
            .and_then(|root| root.providers.get(&provider_id).cloned())
    }

    pub(crate) fn dbroot_url(&self) -> String {
        match &self.config.base_url_override {
            Some(base) => format!(
                "{}/dbRoot.v5?db=tm&hl=en&gl=us&output=proto",
                base.trim_end_matches('/')
            ),
            None => DBROOT_URL.to_owned(),
        }
    }

    pub(crate) async fn ensure_dbroot(&self, force_refresh: bool) -> Result<LoadedDbRoot> {
        let ttl = self.config.cache.dbroot_ttl_secs;

        if !force_refresh {
            let guard = self.dbroot.read().await;
            if let Some(ref loaded) = *guard {
                let now = unix_now_secs();
                if now.saturating_sub(loaded.info.fetched_at) < ttl {
                    self.telemetry
                        .dbroot_cache_hits
                        .fetch_add(1, Ordering::Relaxed);
                    let mut out = loaded.clone();
                    out.info.from_cache = true;
                    return Ok(out);
                }
            }
        }

        // Single-Flight lock so concurrent callers do not duplicate dbRoot fetches.
        let _refresh_guard = self.dbroot_refresh_lock.lock().await;

        if !force_refresh {
            let guard = self.dbroot.read().await;
            if let Some(ref loaded) = *guard {
                let now = unix_now_secs();
                if now.saturating_sub(loaded.info.fetched_at) < ttl {
                    self.telemetry
                        .dbroot_cache_hits
                        .fetch_add(1, Ordering::Relaxed);
                    let mut out = loaded.clone();
                    out.info.from_cache = true;
                    return Ok(out);
                }
            }
        }

        let cached_opt = self.cache.get_dbroot().await?;
        if !force_refresh
            && let Some(ref cached) = cached_opt
            && !cached.is_stale
        {
            let parsed = Arc::new(parse_encrypted_dbroot(&cached.raw_bytes)?);
            let info = DbRootInfo {
                root_id: parsed.root_id.clone(),
                quadtree_version: parsed.quadtree_version,
                provider_count: parsed.providers.len(),
                last_modified: cached.last_modified.clone(),
                fetched_at: cached.fetched_at,
                from_cache: true,
            };
            let loaded = LoadedDbRoot {
                parsed: Arc::clone(&parsed),
                info,
            };
            self.store_loaded_dbroot(&loaded).await;
            self.telemetry
                .dbroot_cache_hits
                .fetch_add(1, Ordering::Relaxed);
            return Ok(loaded);
        }

        let ims = cached_opt.as_ref().and_then(|c| c.last_modified.as_deref());
        let url = self.dbroot_url();
        self.telemetry
            .dbroot_fetches
            .fetch_add(1, Ordering::Relaxed);

        match self.egress.fetch_bytes(&url, ims, true).await? {
            FetchOutcome::NotModified => {
                let cached = cached_opt.ok_or_else(|| {
                    GehiError::protocol("Received 304 Not Modified for dbRoot without cached copy")
                })?;
                let parsed = Arc::new(parse_encrypted_dbroot(&cached.raw_bytes)?);
                self.cache
                    .put_dbroot(cached.raw_bytes.clone(), cached.last_modified.clone())
                    .await?;
                let now = unix_now_secs();
                let info = DbRootInfo {
                    root_id: parsed.root_id.clone(),
                    quadtree_version: parsed.quadtree_version,
                    provider_count: parsed.providers.len(),
                    last_modified: cached.last_modified,
                    fetched_at: now,
                    from_cache: true,
                };
                let loaded = LoadedDbRoot { parsed, info };
                self.store_loaded_dbroot(&loaded).await;
                Ok(loaded)
            }
            FetchOutcome::Bytes {
                data,
                last_modified,
                ..
            } => {
                let raw = data.to_vec();
                let parsed = Arc::new(parse_encrypted_dbroot(&raw)?);
                self.cache.put_dbroot(raw, last_modified.clone()).await?;
                let now = unix_now_secs();
                let info = DbRootInfo {
                    root_id: parsed.root_id.clone(),
                    quadtree_version: parsed.quadtree_version,
                    provider_count: parsed.providers.len(),
                    last_modified,
                    fetched_at: now,
                    from_cache: false,
                };
                let loaded = LoadedDbRoot { parsed, info };
                self.store_loaded_dbroot(&loaded).await;
                Ok(loaded)
            }
            FetchOutcome::NotFound => Err(GehiError::protocol(format!(
                "dbRoot.v5 returned HTTP 404 from {url}"
            ))),
        }
    }

    pub(crate) async fn store_loaded_dbroot(&self, loaded: &LoadedDbRoot) {
        *self.dbroot.write().await = Some(loaded.clone());
        *self.dbroot_sync.write().unwrap_or_else(|p| p.into_inner()) =
            Some(Arc::clone(&loaded.parsed));
    }
}

pub(crate) fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}
