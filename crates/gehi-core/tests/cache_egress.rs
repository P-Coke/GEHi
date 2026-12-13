use gehi_core::cache::{BbrWarmState, CacheClearScope, CacheConfig, CacheManager, CacheMode};
use gehi_core::egress::{
    AimdConfig, AimdController, AimdPhase, EgressConfig, EgressPool, FetchOutcome,
    egress_proxy_key, is_html_soft_block, redact_proxy_url, validate_google_url,
};
use gehi_core::error::ErrorCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

// ---------------------------------------------------------------------------
// 1. URL Allowlist Tests
// ---------------------------------------------------------------------------

#[test]
fn allowlist_accepts_all_four_canonical_google_endpoints() {
    let valid_urls = [
        "https://khmdb.google.com/dbRoot.v5?db=tm&hl=en&gl=us&output=proto",
        "https://khmdb.google.com:443/dbRoot.v5?db=tm&hl=en&gl=us&output=proto",
        "https://khmdb.google.com/flatfile?db=tm&qp-0-q.1024",
        "https://khmdb.google.com/flatfile?db=tm&qp-0301-q.42",
        "https://khmdb.google.com/flatfile?db=tm&qp-0301320302212323-q.999999",
        "https://khmdb.google.com/flatfile?db=tm&f1-0301320302212323-i.500-fc123",
        "https://khmdb.google.com/flatfile?db=tm&f1-0-i.1-222",
        "https://kh.google.com/flatfile?f1-0301320302212323-i.999",
        "https://kh.google.com:443/flatfile?f1-0-i.77",
    ];

    for url in valid_urls {
        assert!(
            validate_google_url(url).is_ok(),
            "expected valid URL to pass allowlist: {url}"
        );
    }
}

#[test]
fn allowlist_rejects_malformed_and_disallowed_urls() {
    let invalid_urls = [
        // Wrong scheme
        "http://khmdb.google.com/dbRoot.v5?db=tm&hl=en&gl=us&output=proto",
        "http://kh.google.com/flatfile?f1-0-i.10",
        "file:///etc/passwd",
        // Non-443 ports
        "https://khmdb.google.com:8443/dbRoot.v5?db=tm&hl=en&gl=us&output=proto",
        "https://kh.google.com:80/flatfile?f1-0-i.10",
        // Userinfo and fragments
        "https://user:pass@khmdb.google.com/dbRoot.v5?db=tm&hl=en&gl=us&output=proto",
        "https://khmdb.google.com/flatfile?db=tm&qp-0-q.10#frag",
        // Disallowed hosts
        "https://evil.com/flatfile?db=tm&qp-0-q.10",
        "https://khmdb.google.com.evil.com/flatfile?db=tm&qp-0-q.10",
        "https://127.0.0.1/flatfile?db=tm&qp-0-q.10",
        // Wrong host/path combinations
        "https://kh.google.com/dbRoot.v5?db=tm&hl=en&gl=us&output=proto",
        "https://kh.google.com/flatfile?db=tm&qp-0-q.10",
        "https://kh.google.com/flatfile?db=tm&f1-0-i.10",
        "https://kh.google.com/flatfile?f1-0-i.10-fc12",
        "https://khmdb.google.com/flatfile?f1-0-i.10",
        "https://khmdb.google.com/flatfile?db=tm&f1-0-i.10",
        // Path traversal / obfuscation / extra query params
        "https://khmdb.google.com/foo/../dbRoot.v5?db=tm&hl=en&gl=us&output=proto",
        "https://khmdb.google.com/flatfile?db=tm&qp-0-q.10&extra=1",
        "https://khmdb.google.com/flatfile?db=tm&qp-%30-q.10",
        // Bad quadtree paths, epochs, hex
        "https://khmdb.google.com/flatfile?db=tm&qp-102-q.10",
        "https://khmdb.google.com/flatfile?db=tm&qp-045-q.10",
        "https://khmdb.google.com/flatfile?db=tm&qp-0-q.0",
        "https://khmdb.google.com/flatfile?db=tm&qp-0-q.010",
        "https://khmdb.google.com/flatfile?db=tm&f1-0-i.10-FC12",
        "https://khmdb.google.com/flatfile?db=tm&f1-0-i.10-0",
        "https://khmdb.google.com/flatfile?db=tm&qp-0-q.10 ",
        "",
    ];

    for url in invalid_urls {
        let err = validate_google_url(url)
            .expect_err(&format!("expected allowlist to reject URL: {url}"));
        assert_eq!(err.code, ErrorCode::InvalidInput);
    }
}

// ---------------------------------------------------------------------------
// 2. BBR-Inspired AIMD Controller Tests
// ---------------------------------------------------------------------------

/// Helper: pushes `samples` completed requests uniformly across `window_dur` starting after `start`.
fn feed_aimd_window(
    ctrl: &mut AimdController,
    start: Instant,
    window_dur: Duration,
    samples: usize,
    rtt_ms: f64,
    bytes_per_req: u64,
) -> Instant {
    assert!(samples >= 1);
    let step_ns = (window_dur.as_nanos() / samples as u128).max(1);
    let mut ts = start;
    for i in 1..=samples {
        ts = if i == samples {
            start + window_dur
        } else {
            start + Duration::from_nanos((step_ns * i as u128) as u64)
        };
        assert!(ctrl.try_acquire_at(ts));
        ctrl.on_success_at(ts, rtt_ms, bytes_per_req);
    }
    ts
}

#[test]
fn aimd_fast_startup_ramps_to_128_within_8_ticks() {
    let t0 = Instant::now();
    let cfg = AimdConfig::default();
    assert_eq!(cfg.min_concurrency, 16);
    assert_eq!(cfg.initial_concurrency, 48);
    assert_eq!(cfg.max_concurrency, 512);
    assert_eq!(cfg.ramp_interval_ms, 300);
    assert_eq!(EgressConfig::default().connections, 8);

    let mut ctrl = AimdController::new_at("direct", cfg, t0);
    assert_eq!(ctrl.window(), 48);
    assert_eq!(ctrl.phase(), AimdPhase::Startup);

    // Simulate 6 healthy 300ms windows with rising throughput, including loaded proxy RTT
    // rising to 2.5x rtt_min (40ms -> 100ms) while throughput keeps scaling.
    let mut t = t0;
    for tick in 1..=6u64 {
        let bytes_per_req = 20_000 + tick * 8_000;
        let rtt_ms = if tick <= 2 { 40.0 } else { 100.0 };
        t = feed_aimd_window(
            &mut ctrl,
            t,
            Duration::from_millis(300),
            10,
            rtt_ms,
            bytes_per_req,
        );
    }

    assert_eq!(ctrl.phase(), AimdPhase::Startup);
    assert!(
        ctrl.window() >= 128,
        "expected fast Startup to reach W >= 128 within 6 ticks even with loaded RTT, got W = {}",
        ctrl.window()
    );
    let snap = ctrl.snapshot_at(t);
    assert_eq!(snap.phase, AimdPhase::Startup);
    assert!(snap.peak_bytes_per_sec > 0.0);
}

#[test]
fn aimd_plateau_preserves_best_window_and_cruise_probe_recovers() {
    let t0 = Instant::now();
    let cfg = AimdConfig {
        min_concurrency: 16,
        initial_concurrency: 48,
        max_concurrency: 512,
        rtt_knee_factor: 2.2,
        ramp_interval_ms: 300,
        ..AimdConfig::default()
    };
    let mut ctrl = AimdController::new_at("direct", cfg, t0);

    // 4 Startup windows with rising throughput: establishes peak at a high window (> 90).
    let mut t = t0;
    for tick in 1..=4u64 {
        t = feed_aimd_window(
            &mut ctrl,
            t,
            Duration::from_millis(300),
            20,
            50.0,
            40_000 + tick * 20_000,
        );
    }
    assert_eq!(ctrl.phase(), AimdPhase::Startup);
    let best_win_before_plateau = ctrl.window();
    assert!(
        best_win_before_plateau >= 90,
        "expected ramp >= 90, got {best_win_before_plateau}"
    );

    // Push RTT above knee (300ms vs 50ms min) while throughput STILL rises -> must STAY in Startup!
    t = feed_aimd_window(&mut ctrl, t, Duration::from_millis(300), 20, 300.0, 200_000);
    assert!(ctrl.rtt_ewma_ms() > ctrl.rtt_min_ms() * 2.2);
    assert_eq!(
        ctrl.phase(),
        AimdPhase::Startup,
        "RTT alone must NOT exit Startup while throughput is still scaling"
    );
    let peak_win = ctrl.window();

    // 3 consecutive bandwidth plateau windows (< 94% of peak) -> transitions to Cruise
    // and NEVER shrinks below best_window_for_peak (which is at least best_win_before_plateau).
    for _ in 0..3 {
        t = feed_aimd_window(&mut ctrl, t, Duration::from_millis(300), 20, 300.0, 120_000);
    }
    assert_eq!(ctrl.phase(), AimdPhase::Cruise);
    let cruise_base = ctrl.window();
    assert!(
        cruise_base >= best_win_before_plateau && cruise_base <= peak_win,
        "Cruise must preserve best_window_for_peak (got {cruise_base}, expected >= {best_win_before_plateau})"
    );

    // Advance 3s in Cruise without throttles -> triggers probe (+max(12, W/4)).
    // Use 8 samples so the evaluation lands cleanly at the end of the window with 0 leftover samples.
    t += Duration::from_secs(3);
    t = feed_aimd_window(&mut ctrl, t, Duration::from_millis(300), 8, 100.0, 120_000);
    let expected_probe = (cruise_base + (cruise_base / 4).max(12)).min(512);
    assert_eq!(
        ctrl.window(),
        expected_probe,
        "Cruise must probe +max(12, W/4) after 3s without throttles"
    );

    // Unproductive probe -> reverts cleanly to cruise_base without shrinking below it.
    t = feed_aimd_window(&mut ctrl, t, Duration::from_millis(300), 8, 100.0, 100_000);
    assert_eq!(ctrl.phase(), AimdPhase::Cruise);
    assert_eq!(ctrl.window(), cruise_base);

    // 3s later, probe again — this time bandwidth breaks out (> peak * 1.03) -> re-enters Startup!
    t += Duration::from_secs(3);
    t = feed_aimd_window(&mut ctrl, t, Duration::from_millis(300), 8, 100.0, 120_000);
    assert_eq!(ctrl.window(), expected_probe);
    let _t_after = feed_aimd_window(&mut ctrl, t, Duration::from_millis(300), 20, 100.0, 400_000);
    assert_eq!(
        ctrl.phase(),
        AimdPhase::Startup,
        "Productive Cruise probe (> 1.03x peak) must re-enter Startup"
    );
    assert_eq!(ctrl.window(), expected_probe);
}

#[test]
fn aimd_plateau_switches_startup_to_cruise() {
    let t0 = Instant::now();
    let mut ctrl = AimdController::new_at("direct", AimdConfig::default(), t0);

    // Establish peak throughput during Startup (100KB * 20 / 0.3s = 6.67 MB/s).
    let mut t = t0;
    for _ in 0..3 {
        t = feed_aimd_window(&mut ctrl, t, Duration::from_millis(300), 20, 40.0, 100_000);
    }
    assert_eq!(ctrl.phase(), AimdPhase::Startup);

    // 1st and 2nd drop windows (< 94% of peak): still Startup, pauses ramping.
    let win_before_drop = ctrl.window();
    for _ in 0..2 {
        t = feed_aimd_window(&mut ctrl, t, Duration::from_millis(300), 20, 40.0, 60_000);
        assert_eq!(ctrl.phase(), AimdPhase::Startup);
        assert_eq!(ctrl.window(), win_before_drop);
    }

    // 3rd consecutive drop window (< 94% of peak): switches to Cruise.
    let _t3 = feed_aimd_window(&mut ctrl, t, Duration::from_millis(300), 20, 40.0, 60_000);
    assert_eq!(ctrl.phase(), AimdPhase::Cruise);
}

#[test]
fn aimd_not_found_applies_zero_window_penalty() {
    let t0 = Instant::now();
    let mut ctrl = AimdController::new_at("direct", AimdConfig::default(), t0);

    // Establish baseline RTT.
    assert!(ctrl.try_acquire_at(t0));
    ctrl.on_success_at(t0 + Duration::from_millis(40), 40.0, 10_000);
    let win_before = ctrl.window();
    let rtt_min_before = ctrl.rtt_min_ms();

    for i in 1..=50 {
        let ts = t0 + Duration::from_millis(40 + i * 5);
        assert!(ctrl.try_acquire_at(ts));
        ctrl.on_not_found_at(ts, 2.0);
    }

    let snap = ctrl.snapshot_at(t0 + Duration::from_secs(1));
    assert_eq!(snap.window, win_before, "404 must never shrink window");
    assert_eq!(
        snap.rtt_min_ms, rtt_min_before,
        "404 must not perturb rtt_min"
    );
    assert_eq!(snap.not_found_events, 50);
    assert_eq!(snap.throttle_events, 0);
    assert!(!snap.in_cooldown);
    assert!(!snap.circuit_open);
}

#[test]
fn aimd_throttle_multiplicative_decrease_cooldown_and_circuit_breaker() {
    let t0 = Instant::now();
    let cfg = AimdConfig {
        min_concurrency: 8,
        initial_concurrency: 40,
        max_concurrency: 256,
        circuit_breaker_threshold: 5,
        base_cooldown_ms: 1_000,
        max_cooldown_ms: 30_000,
        circuit_open_ms: 60_000,
        ..AimdConfig::default()
    };
    let mut ctrl = AimdController::new_at("proxy-a", cfg, t0);

    // 1st throttle: 40 -> 20 and exits Startup immediately
    assert_eq!(ctrl.phase(), AimdPhase::Startup);
    assert!(ctrl.try_acquire_at(t0));
    ctrl.on_throttle_at(t0);
    assert_eq!(ctrl.window(), 20);
    assert_eq!(ctrl.phase(), AimdPhase::Cruise);
    assert!(ctrl.is_in_cooldown_at(t0 + Duration::from_millis(100)));
    assert!(!ctrl.is_circuit_open_at(t0));

    // 2nd throttle: 20 -> 10
    let t1 = t0 + Duration::from_secs(2);
    assert!(ctrl.try_acquire_at(t1));
    ctrl.on_throttle_at(t1);
    assert_eq!(ctrl.window(), 10);

    // 3rd throttle: 10 -> max(8, 5) = 8
    let t2 = t1 + Duration::from_secs(5);
    assert!(ctrl.try_acquire_at(t2));
    ctrl.on_throttle_at(t2);
    assert_eq!(ctrl.window(), 8);

    // 4th throttle: stays clamped at min_concurrency (8)
    let t3 = t2 + Duration::from_secs(10);
    assert!(ctrl.try_acquire_at(t3));
    ctrl.on_throttle_at(t3);
    assert_eq!(ctrl.window(), 8);
    assert!(!ctrl.is_circuit_open_at(t3));

    // 5th consecutive throttle: trips circuit breaker!
    let t4 = t3 + Duration::from_secs(20);
    assert!(ctrl.try_acquire_at(t4));
    ctrl.on_throttle_at(t4);
    assert!(ctrl.is_circuit_open_at(t4 + Duration::from_secs(1)));
    assert!(!ctrl.try_acquire_at(t4 + Duration::from_secs(30)));

    // After 60s circuit open window expires, half-open acquisition succeeds.
    let t5 = t4 + Duration::from_secs(61);
    assert!(!ctrl.is_circuit_open_at(t5));
    assert!(ctrl.try_acquire_at(t5));
    assert_eq!(ctrl.window(), 8);
    ctrl.release_cancelled();
    assert_eq!(ctrl.inflight(), 0);
}

// ---------------------------------------------------------------------------
// 3. 3-Tier Cache & 64-Task Concurrency Stress Tests
// ---------------------------------------------------------------------------

#[tokio::test]
async fn cache_meta_only_is_default_and_never_creates_tiles_sqlite() {
    assert_eq!(CacheConfig::default().mode, CacheMode::MetaOnly);

    let tmp = TempDir::new().expect("tempdir");
    let cfg = CacheConfig {
        dir: tmp.path().to_path_buf(),
        ..CacheConfig::default()
    };
    let cache = Arc::new(CacheManager::new(cfg.clone()).expect("open MetaOnly cache"));
    assert_eq!(cache.mode(), CacheMode::MetaOnly);

    // 64 concurrent tokio tasks hammering packets, tiles, dbroot, and negative 404 cache.
    let mut handles = Vec::with_capacity(64);
    for task_id in 0..64u32 {
        let cache = Arc::clone(&cache);
        handles.push(tokio::spawn(async move {
            for i in 0..16u32 {
                let path = format!("0{}{}{}", task_id % 4, (task_id / 4) % 4, i % 4);
                let epoch = 1000 + task_id * 100 + i;
                let pkt_bytes = format!("pkt-{task_id}-{i}").into_bytes();
                cache
                    .put_packet(&path, epoch, pkt_bytes.clone())
                    .await
                    .expect("put_packet");
                let got_pkt = cache
                    .get_packet(&path, epoch)
                    .await
                    .expect("get_packet")
                    .expect("packet in L1");
                assert_eq!(got_pkt.as_slice(), pkt_bytes.as_slice());

                let tile_bytes = format!("tile-{task_id}-{i}").into_bytes();
                cache
                    .put_tile(&path, epoch, 0xFC12, false, tile_bytes.clone())
                    .await
                    .expect("put_tile");
                let got_tile = cache
                    .get_tile(&path, epoch, 0xFC12, false)
                    .await
                    .expect("get_tile")
                    .expect("tile in L1");
                assert_eq!(got_tile.as_slice(), tile_bytes.as_slice());

                let missing_url =
                    format!("https://khmdb.google.com/flatfile?db=tm&qp-{path}-q.{epoch}");
                cache.mark_missing(&missing_url).await;
                assert!(cache.is_missing(&missing_url).await);
            }
        }));
    }

    for h in handles {
        h.await.expect("task join");
    }

    cache
        .put_dbroot(
            b"dbroot-payload-v5".to_vec(),
            Some("Mon, 01 Jan 2026 00:00:00 GMT".into()),
        )
        .await
        .expect("put_dbroot");
    cache.flush().await.expect("flush");

    let stats = cache.stats().await.expect("stats");
    assert_eq!(stats.total_sqlite_lock_errors, 0);
    assert!(stats.l2_meta.is_some());
    assert!(stats.l3_tiles.is_none());

    assert!(
        tmp.path().join("meta.sqlite").exists(),
        "meta.sqlite must exist in MetaOnly mode"
    );
    assert!(
        !tmp.path().join("tiles.sqlite").exists(),
        "tiles.sqlite MUST NOT be created in default MetaOnly mode"
    );

    drop(cache);

    // Re-open fresh instance (cold L1): verify L2 packets & dbroot persist, while tiles do NOT persist.
    let reopened = CacheManager::new(cfg).expect("reopen MetaOnly");
    let dbroot = reopened
        .get_dbroot()
        .await
        .expect("get_dbroot")
        .expect("dbroot persisted");
    assert_eq!(dbroot.raw_bytes, b"dbroot-payload-v5");

    for task_id in 0..64u32 {
        for i in 0..16u32 {
            let path = format!("0{}{}{}", task_id % 4, (task_id / 4) % 4, i % 4);
            let epoch = 1000 + task_id * 100 + i;
            let expected_pkt = format!("pkt-{task_id}-{i}").into_bytes();
            let got_pkt = reopened
                .get_packet(&path, epoch)
                .await
                .expect("readback packet")
                .expect("packet persisted in meta.sqlite");
            assert_eq!(got_pkt.as_slice(), expected_pkt.as_slice());

            let got_tile = reopened
                .get_tile(&path, epoch, 0xFC12, false)
                .await
                .expect("readback tile");
            assert!(
                got_tile.is_none(),
                "tiles must not be persisted to disk in MetaOnly mode"
            );
        }
    }
    assert!(!tmp.path().join("tiles.sqlite").exists());
}

#[tokio::test]
async fn cache_full_mode_64_tasks_100_percent_integrity_and_zero_locks() {
    let tmp = TempDir::new().expect("tempdir");
    let cfg = CacheConfig {
        dir: tmp.path().to_path_buf(),
        mode: CacheMode::Full,
        ..CacheConfig::default()
    };
    let cache = Arc::new(CacheManager::new(cfg.clone()).expect("open Full cache"));

    let mut handles = Vec::with_capacity(64);
    for task_id in 0..64u32 {
        let cache = Arc::clone(&cache);
        handles.push(tokio::spawn(async move {
            for i in 0..16u32 {
                let path = format!("0{}{}{}", task_id % 4, (task_id / 4) % 4, i % 4);
                let epoch = 2000 + task_id * 100 + i;
                let packed_date = 0xFC00 + i;
                let is_default = (i % 2) == 1;

                let pkt_bytes = format!("full-pkt-{task_id}-{i}").into_bytes();
                let tile_bytes = format!("full-tile-{task_id}-{i}-payload-data").into_bytes();

                cache
                    .put_packet(&path, epoch, pkt_bytes)
                    .await
                    .expect("put_packet");
                cache
                    .put_tile(&path, epoch, packed_date, is_default, tile_bytes)
                    .await
                    .expect("put_tile");

                // Concurrent reads while other tasks are writing.
                let _ = cache.get_packet(&path, epoch).await.expect("get_packet");
                let _ = cache
                    .get_tile(&path, epoch, packed_date, is_default)
                    .await
                    .expect("get_tile");
            }
        }));
    }

    for h in handles {
        h.await.expect("task join");
    }

    cache.flush().await.expect("flush");

    let stats = cache.stats().await.expect("stats");
    assert_eq!(stats.total_sqlite_lock_errors, 0);
    assert!(tmp.path().join("meta.sqlite").exists());
    assert!(tmp.path().join("tiles.sqlite").exists());
    assert_eq!(stats.l3_tiles.as_ref().expect("l3 stats").entries, 64 * 16);

    drop(cache);

    // Cold reopen: verify 100% of all 1,024 packets and 1,024 tiles read back byte-for-byte.
    let reopened = CacheManager::new(cfg).expect("reopen Full");
    for task_id in 0..64u32 {
        for i in 0..16u32 {
            let path = format!("0{}{}{}", task_id % 4, (task_id / 4) % 4, i % 4);
            let epoch = 2000 + task_id * 100 + i;
            let packed_date = 0xFC00 + i;
            let is_default = (i % 2) == 1;

            let expected_pkt = format!("full-pkt-{task_id}-{i}").into_bytes();
            let got_pkt = reopened
                .get_packet(&path, epoch)
                .await
                .expect("readback packet")
                .expect("packet persisted");
            assert_eq!(got_pkt.as_slice(), expected_pkt.as_slice());

            let expected_tile = format!("full-tile-{task_id}-{i}-payload-data").into_bytes();
            let got_tile = reopened
                .get_tile(&path, epoch, packed_date, is_default)
                .await
                .expect("readback tile")
                .expect("tile persisted");
            assert_eq!(got_tile.as_slice(), expected_tile.as_slice());
        }
    }

    // Verify prune reduces tile storage below target budget.
    let prune = reopened.prune(4_096).await.expect("prune");
    assert!(prune.deleted_rows > 0);
    assert!(prune.remaining_bytes <= 4_096);

    // Verify clear empties tiles cleanly.
    reopened.clear(CacheClearScope::Tiles).await.expect("clear");
    let after_clear = reopened.stats().await.expect("stats after clear");
    assert_eq!(after_clear.l3_tiles.as_ref().expect("l3").entries, 0);
    assert_eq!(after_clear.total_sqlite_lock_errors, 0);
}

#[tokio::test]
async fn cache_off_mode_creates_no_sqlite_files_and_single_flight_coalesces() {
    let tmp = TempDir::new().expect("tempdir");
    let cfg = CacheConfig {
        dir: tmp.path().to_path_buf(),
        mode: CacheMode::Off,
        ..CacheConfig::default()
    };
    let cache = Arc::new(CacheManager::new(cfg).expect("open Off cache"));

    let loads = Arc::new(AtomicUsize::new(0));
    let mut handles = Vec::with_capacity(32);
    for _ in 0..32 {
        let cache = Arc::clone(&cache);
        let loads = Arc::clone(&loads);
        handles.push(tokio::spawn(async move {
            cache
                .get_or_load_packet("0301", 77, || {
                    let loads = Arc::clone(&loads);
                    async move {
                        loads.fetch_add(1, Ordering::SeqCst);
                        tokio::time::sleep(Duration::from_millis(25)).await;
                        Ok(b"single-flight-packet".to_vec())
                    }
                })
                .await
                .expect("get_or_load_packet")
        }));
    }

    for h in handles {
        let data = h.await.expect("join");
        assert_eq!(data.as_slice(), b"single-flight-packet");
    }

    assert_eq!(
        loads.load(Ordering::SeqCst),
        1,
        "L1 Single-Flight must coalesce 32 concurrent loads into exactly 1 loader call"
    );
    assert!(!tmp.path().join("meta.sqlite").exists());
    assert!(!tmp.path().join("tiles.sqlite").exists());
}

// ---------------------------------------------------------------------------
// 4. Local Mock HTTP Server Tests: Multi-Egress Failover & Soft-Block Detection
// ---------------------------------------------------------------------------

async fn spawn_mock_http_server(
    raw_response: &'static [u8],
) -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local_addr");
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_clone = Arc::clone(&hits);

    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            hits_clone.fetch_add(1, Ordering::SeqCst);
            let resp = raw_response;
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf).await;
                let _ = stream.write_all(resp).await;
                let _ = stream.shutdown().await;
            });
        }
    });

    (format!("http://{addr}"), hits, handle)
}

#[test]
fn soft_block_detector_identifies_html_and_allows_jpeg() {
    assert!(is_html_soft_block(
        Some("text/html; charset=utf-8"),
        b"anything"
    ));
    assert!(is_html_soft_block(
        Some("application/octet-stream"),
        b"  \n<!DOCTYPE html><html>sorry</html>"
    ));
    assert!(is_html_soft_block(
        None,
        b"\xEF\xBB\xBF<html>blocked</html>"
    ));
    assert!(!is_html_soft_block(
        Some("image/jpeg"),
        &[0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, 0xFF, 0xD9]
    ));
}

#[tokio::test]
async fn egress_pool_enforces_allowlist_in_production_mode() {
    let pool = EgressPool::new(vec![EgressConfig::direct()], Duration::from_secs(5), 1)
        .expect("build pool");
    let err = pool
        .fetch_bytes("http://127.0.0.1:12345/evil", None, true)
        .await
        .expect_err("must block non-Google URL");
    assert_eq!(err.code, ErrorCode::InvalidInput);
}

#[tokio::test]
async fn egress_pool_failover_on_html_soft_block_and_429() {
    // Proxy 1 returns HTTP 200 HTML soft-block (CAPTCHA/sorry page).
    const HTML_SOFT_BLOCK: &[u8] = b"HTTP/1.1 200 OK\r\n\
Content-Type: text/html; charset=utf-8\r\n\
Content-Length: 56\r\n\
Connection: close\r\n\r\n\
<!DOCTYPE html><html><body>Unusual traffic</body></html>";

    // Proxy 2 returns valid binary JPEG payload.
    const VALID_JPEG: &[u8] = b"HTTP/1.1 200 OK\r\n\
Content-Type: image/jpeg\r\n\
Last-Modified: Wed, 01 Jan 2025 00:00:00 GMT\r\n\
Content-Length: 8\r\n\
Connection: close\r\n\r\n\
\xFF\xD8\xFF\xE0\x00\x10\xFF\xD9";

    let (bad_proxy_url, bad_hits, h1) = spawn_mock_http_server(HTML_SOFT_BLOCK).await;
    let (good_proxy_url, good_hits, h2) = spawn_mock_http_server(VALID_JPEG).await;

    // Give slot 0 ("soft-blocked") a larger initial window so the scheduler picks it FIRST.
    let slot0 = EgressConfig {
        name: "soft-blocked".to_string(),
        proxy_url: Some(bad_proxy_url),
        connections: 1,
        min_concurrency: 4,
        initial_concurrency: 32,
        max_concurrency: 64,
        max_rps: None,
    };
    let slot1 = EgressConfig {
        name: "healthy".to_string(),
        proxy_url: Some(good_proxy_url),
        connections: 1,
        min_concurrency: 4,
        initial_concurrency: 16,
        max_concurrency: 64,
        max_rps: None,
    };

    let pool = EgressPool::with_options(
        vec![slot0, slot1],
        Duration::from_secs(5),
        2,
        true,
        true,
        None,
    )
    .expect("build test pool");
    assert_eq!(pool.egress_count(), 2);

    // Use a plain http:// target URL so wreq forwards it to the local HTTP mock proxy directly.
    let outcome = pool
        .fetch_bytes("http://mock.keyhole.local/flatfile?f1-0-i.1", None, true)
        .await
        .expect("should fail over from soft-blocked slot 0 to healthy slot 1");

    match outcome {
        FetchOutcome::Bytes {
            data,
            last_modified,
            status,
        } => {
            assert_eq!(status, 200);
            assert_eq!(
                last_modified.as_deref(),
                Some("Wed, 01 Jan 2025 00:00:00 GMT")
            );
            assert_eq!(
                data.as_ref(),
                &[0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, 0xFF, 0xD9]
            );
        }
        other => panic!("expected FetchOutcome::Bytes, got {other:?}"),
    }

    assert_eq!(bad_hits.load(Ordering::SeqCst), 1);
    assert_eq!(good_hits.load(Ordering::SeqCst), 1);

    let metrics = pool.metrics();
    assert_eq!(metrics[0].name, "soft-blocked");
    assert_eq!(metrics[0].throttle_events, 1);
    assert!(metrics[0].in_cooldown);
    assert_eq!(
        metrics[0].window, 16,
        "window must halve from 32 -> 16 on soft-block"
    );

    assert_eq!(metrics[1].name, "healthy");
    assert_eq!(metrics[1].throttle_events, 0);
    assert_eq!(metrics[1].total_bytes, 8);

    h1.abort();
    h2.abort();
}

#[tokio::test]
async fn egress_pool_handles_404_and_304_without_throttling() {
    const RESP_404: &[u8] =
        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
    const RESP_304: &[u8] =
        b"HTTP/1.1 304 Not Modified\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";

    let (url_404, _, h1) = spawn_mock_http_server(RESP_404).await;
    let (url_304, _, h2) = spawn_mock_http_server(RESP_304).await;

    let pool_404 = EgressPool::with_options(
        vec![EgressConfig {
            name: "s404".into(),
            proxy_url: None,
            connections: 1,
            min_concurrency: 8,
            initial_concurrency: 24,
            max_concurrency: 64,
            max_rps: None,
        }],
        Duration::from_secs(5),
        1,
        true,
        true,
        None,
    )
    .expect("pool 404");

    let out_404 = pool_404
        .fetch_bytes(&format!("{url_404}/missing"), None, true)
        .await
        .expect("404 is valid outcome");
    assert!(matches!(out_404, FetchOutcome::NotFound));
    let m = pool_404.metrics();
    assert_eq!(m[0].not_found_events, 1);
    assert_eq!(m[0].throttle_events, 0);
    assert_eq!(m[0].window, 24);

    let pool_304 = EgressPool::with_options(
        vec![EgressConfig {
            name: "s304".into(),
            proxy_url: None,
            connections: 1,
            ..EgressConfig::default()
        }],
        Duration::from_secs(5),
        1,
        true,
        true,
        None,
    )
    .expect("pool 304");

    let out_304 = pool_304
        .fetch_bytes(
            &format!("{url_304}/dbroot"),
            Some("Wed, 01 Jan 2025 00:00:00 GMT"),
            true,
        )
        .await
        .expect("304 is valid outcome");
    assert!(matches!(out_304, FetchOutcome::NotModified));

    h1.abort();
    h2.abort();
}

#[tokio::test]
async fn egress_pool_disables_redirects_and_fails_over_on_429() {
    const RESP_302: &[u8] = b"HTTP/1.1 302 Found\r\n\
Location: https://www.google.com/sorry/index\r\n\
Content-Length: 0\r\n\
Connection: close\r\n\r\n";

    const RESP_429: &[u8] = b"HTTP/1.1 429 Too Many Requests\r\n\
Content-Length: 0\r\n\
Connection: close\r\n\r\n";

    const RESP_OK: &[u8] = b"HTTP/1.1 200 OK\r\n\
Content-Type: application/octet-stream\r\n\
Content-Length: 4\r\n\
Connection: close\r\n\r\n\
TEST";

    let (p_302, hits_302, h1) = spawn_mock_http_server(RESP_302).await;
    let (p_429, hits_429, h2) = spawn_mock_http_server(RESP_429).await;
    let (p_ok, hits_ok, h3) = spawn_mock_http_server(RESP_OK).await;

    let pool = EgressPool::with_options(
        vec![
            EgressConfig {
                name: "redirect-slot".into(),
                proxy_url: Some(p_302),
                connections: 1,
                min_concurrency: 4,
                initial_concurrency: 40,
                max_concurrency: 64,
                max_rps: None,
            },
            EgressConfig {
                name: "throttled-slot".into(),
                proxy_url: Some(p_429),
                connections: 1,
                min_concurrency: 4,
                initial_concurrency: 24,
                max_concurrency: 64,
                max_rps: None,
            },
            EgressConfig {
                name: "ok-slot".into(),
                proxy_url: Some(p_ok),
                connections: 1,
                min_concurrency: 4,
                initial_concurrency: 12,
                max_concurrency: 64,
                max_rps: None,
            },
        ],
        Duration::from_secs(5),
        3,
        true,
        true,
        None,
    )
    .expect("build 3-slot pool");

    let out = pool
        .fetch_bytes(
            "http://mock.keyhole.local/flatfile?db=tm&qp-0-q.1",
            None,
            true,
        )
        .await
        .expect("should fail over past 302 and 429 to ok-slot");

    match out {
        FetchOutcome::Bytes { data, status, .. } => {
            assert_eq!(status, 200);
            assert_eq!(data.as_ref(), b"TEST");
        }
        other => panic!("expected Bytes, got {other:?}"),
    }

    assert_eq!(hits_302.load(Ordering::SeqCst), 1);
    assert_eq!(hits_429.load(Ordering::SeqCst), 1);
    assert_eq!(hits_ok.load(Ordering::SeqCst), 1);

    let m = pool.metrics();
    assert_eq!(
        m[0].throttle_events, 1,
        "302 must be treated as soft-block without following redirect"
    );
    assert_eq!(m[1].throttle_events, 1, "429 must record throttle event");
    assert_eq!(m[2].throttle_events, 0);

    h1.abort();
    h2.abort();
    h3.abort();
}

#[tokio::test]
async fn egress_pool_releases_inflight_permit_on_select_cancellation() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    // Slow server that accepts and holds the socket open without replying.
    let server = tokio::spawn(async move {
        if let Ok((_stream, _)) = listener.accept().await {
            tokio::time::sleep(Duration::from_secs(10)).await;
        }
    });

    let pool = EgressPool::with_options(
        vec![EgressConfig {
            name: "slow".into(),
            proxy_url: None,
            connections: 1,
            min_concurrency: 4,
            initial_concurrency: 8,
            max_concurrency: 16,
            max_rps: None,
        }],
        Duration::from_secs(5),
        0,
        true,
        true,
        None,
    )
    .expect("pool");

    let url = format!("http://{addr}/slow");
    let cancelled = tokio::select! {
        _ = pool.fetch_bytes(&url, None, true) => false,
        _ = tokio::time::sleep(Duration::from_millis(60)) => true,
    };
    assert!(cancelled, "request should be cancelled by tokio::select!");

    let m = pool.metrics();
    assert_eq!(
        m[0].inflight, 0,
        "inflight permit must be released immediately on future drop"
    );

    server.abort();
}

#[test]
fn proxy_credentials_are_redacted_in_debug_and_errors() {
    assert_eq!(
        redact_proxy_url("http://alice:s3cr3tPass@proxy.example.com:8080"),
        "http://***@proxy.example.com:8080"
    );
    assert_eq!(
        redact_proxy_url("socks5h://user:p@ss:word@127.0.0.1:1080/path"),
        "socks5h://***@127.0.0.1:1080/path"
    );
    assert_eq!(
        redact_proxy_url("http://tokenonly@proxy.example.com:3128"),
        "http://***@proxy.example.com:3128"
    );
    assert_eq!(
        redact_proxy_url("http://proxy.example.com:8080"),
        "http://proxy.example.com:8080"
    );

    let cfg = EgressConfig::with_proxy("corp", "http://alice:s3cr3tPass@proxy.example.com:8080");
    let dbg = format!("{cfg:?}");
    assert!(
        !dbg.contains("alice") && !dbg.contains("s3cr3tPass"),
        "EgressConfig Debug output leaked proxy credentials: {dbg}"
    );
    assert!(
        dbg.contains("http://***@proxy.example.com:8080"),
        "EgressConfig Debug output should preserve redacted host: {dbg}"
    );

    // Invalid proxy URL with credentials must redact credentials from the returned error.
    let bad_cfg = EgressConfig::with_proxy("bad", "ht!tp://bob:TopSecret99@bad host:8080");
    let err = EgressPool::new(vec![bad_cfg], Duration::from_secs(5), 1)
        .err()
        .expect("invalid proxy URL must fail");
    let msg = err.to_string();
    assert!(
        !msg.contains("bob") && !msg.contains("TopSecret99"),
        "proxy error leaked credentials: {msg}"
    );
    assert!(
        msg.contains("***@bad host:8080"),
        "proxy error should retain redacted host for diagnostics: {msg}"
    );
}

#[tokio::test]
async fn egress_pool_fails_over_on_http_407_and_reports_total_max_concurrency() {
    const RESP_407: &[u8] = b"HTTP/1.1 407 Proxy Authentication Required\r\n\
Proxy-Authenticate: Basic realm=\"proxy\"\r\n\
Content-Length: 0\r\n\
Connection: close\r\n\r\n";

    const RESP_OK: &[u8] = b"HTTP/1.1 200 OK\r\n\
Content-Type: application/octet-stream\r\n\
Content-Length: 5\r\n\
Connection: close\r\n\r\n\
OK407";

    let (p_407, hits_407, h1) = spawn_mock_http_server(RESP_407).await;
    let (p_ok, hits_ok, h2) = spawn_mock_http_server(RESP_OK).await;

    // Multi-egress pool: slot 0 returns 407, slot 1 is healthy -> MUST fail over cleanly.
    let pool = EgressPool::with_options(
        vec![
            EgressConfig {
                name: "auth-broken-proxy".into(),
                proxy_url: Some(p_407.clone()),
                connections: 1,
                min_concurrency: 4,
                initial_concurrency: 32,
                max_concurrency: 256,
                max_rps: None,
            },
            EgressConfig {
                name: "healthy-proxy".into(),
                proxy_url: Some(p_ok),
                connections: 1,
                min_concurrency: 4,
                initial_concurrency: 16,
                max_concurrency: 512,
                max_rps: None,
            },
        ],
        Duration::from_secs(5),
        0,
        true,
        true,
        None,
    )
    .expect("build 2-slot pool");

    assert_eq!(pool.total_max_concurrency(), 256 + 512);

    let out = pool
        .fetch_bytes("http://mock.keyhole.local/flatfile?f1-0-i.1", None, true)
        .await
        .expect("407 on slot 0 must fail over to healthy slot 1");

    match out {
        FetchOutcome::Bytes { data, status, .. } => {
            assert_eq!(status, 200);
            assert_eq!(data.as_ref(), b"OK407");
        }
        other => panic!("expected Bytes, got {other:?}"),
    }
    assert_eq!(hits_407.load(Ordering::SeqCst), 1);
    assert_eq!(hits_ok.load(Ordering::SeqCst), 1);

    // Single-egress pool returning 407 aborts immediately without pointless retries.
    let single_pool = EgressPool::with_options(
        vec![EgressConfig {
            name: "solo-407".into(),
            proxy_url: Some(p_407),
            connections: 1,
            min_concurrency: 4,
            initial_concurrency: 8,
            max_concurrency: 16,
            max_rps: None,
        }],
        Duration::from_secs(5),
        3,
        true,
        true,
        None,
    )
    .expect("single 407 pool");

    let err = single_pool
        .fetch_bytes("http://mock.keyhole.local/flatfile?f1-0-i.2", None, true)
        .await
        .expect_err("single 407 egress must error");
    assert_eq!(err.code, ErrorCode::Network);
    assert_eq!(
        hits_407.load(Ordering::SeqCst),
        2,
        "solo 407 must not retry the same broken proxy 4 times"
    );

    h1.abort();
    h2.abort();
}

#[tokio::test]
async fn egress_pool_zero_lost_wakeup_under_high_contention() {
    const FAST_OK: &[u8] = b"HTTP/1.1 200 OK\r\n\
Content-Type: application/octet-stream\r\n\
Content-Length: 4\r\n\
Connection: close\r\n\r\n\
FAST";

    let (base_url, hits, server) = spawn_mock_http_server(FAST_OK).await;

    // Deliberately tight concurrency window (W = 2) hammered by 64 concurrent tasks.
    // With the old lost-wakeup bug, missed notifications fell into 50ms sleeps (64/2 * 50ms >= 1.6s+).
    // With pre-check `Notified::enable()` + `notify_one()`, wakeups are immediate.
    let pool = Arc::new(
        EgressPool::with_options(
            vec![EgressConfig {
                name: "tight-window".into(),
                proxy_url: None,
                connections: 2,
                min_concurrency: 2,
                initial_concurrency: 2,
                max_concurrency: 2,
                max_rps: None,
            }],
            Duration::from_secs(5),
            1,
            true,
            true,
            None,
        )
        .expect("build tight-window pool"),
    );

    let started = Instant::now();
    let mut handles = Vec::with_capacity(64);
    for i in 0..64usize {
        let pool = Arc::clone(&pool);
        let url = format!("{base_url}/tile/{i}");
        handles.push(tokio::spawn(async move {
            let out = pool
                .fetch_bytes(&url, None, true)
                .await
                .expect("fast mock fetch");
            match out {
                FetchOutcome::Bytes { data, status, .. } => {
                    assert_eq!(status, 200);
                    assert_eq!(data.as_ref(), b"FAST");
                }
                other => panic!("expected Bytes, got {other:?}"),
            }
        }));
    }

    for h in handles {
        h.await.expect("task join");
    }
    let elapsed = started.elapsed();

    assert_eq!(hits.load(Ordering::SeqCst), 64);
    assert!(
        elapsed < Duration::from_millis(1_500),
        "high-contention 64-task wave at W=2 took {elapsed:?}, indicating lost-wakeup stalls"
    );
    let m = pool.metrics();
    assert_eq!(m[0].inflight, 0);
    assert_eq!(m[0].total_requests, 64);

    server.abort();
}

async fn spawn_delayed_mock_http_server(
    raw_response: &'static [u8],
    delay: Duration,
) -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local_addr");
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_clone = Arc::clone(&hits);

    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            hits_clone.fetch_add(1, Ordering::SeqCst);
            let resp = raw_response;
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf).await;
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
                let _ = stream.write_all(resp).await;
                let _ = stream.shutdown().await;
            });
        }
    });

    (format!("http://{addr}"), hits, handle)
}

#[tokio::test]
async fn multi_egress_hedging_beats_slow_straggler() {
    const FAST_BODY: &[u8] = b"HTTP/1.1 200 OK\r\n\
Content-Type: application/octet-stream\r\n\
Content-Length: 4\r\n\
Connection: close\r\n\r\n\
FAST";

    const SLOW_BODY: &[u8] = b"HTTP/1.1 200 OK\r\n\
Content-Type: application/octet-stream\r\n\
Content-Length: 4\r\n\
Connection: close\r\n\r\n\
SLOW";

    let (fast_proxy, fast_hits, h_fast) =
        spawn_delayed_mock_http_server(FAST_BODY, Duration::from_millis(20)).await;
    let (slow_proxy, slow_hits, h_slow) =
        spawn_delayed_mock_http_server(SLOW_BODY, Duration::from_millis(900)).await;

    let pool = Arc::new(
        EgressPool::with_options(
            vec![
                EgressConfig {
                    name: "fast-slot".into(),
                    proxy_url: Some(fast_proxy),
                    connections: 2,
                    min_concurrency: 2,
                    initial_concurrency: 2,
                    max_concurrency: 2,
                    max_rps: None,
                },
                EgressConfig {
                    name: "slow-slot".into(),
                    proxy_url: Some(slow_proxy),
                    connections: 1,
                    min_concurrency: 1,
                    initial_concurrency: 1,
                    max_concurrency: 1,
                    max_rps: None,
                },
            ],
            Duration::from_secs(5),
            1,
            true,
            true,
            None,
        )
        .expect("build 2-slot hedging pool"),
    );

    // Warm up fast-slot RTT (~20ms). Because fast-slot has initial_concurrency=2 > slow-slot=1,
    // it is picked first on cold start.
    let warmup = pool
        .fetch_bytes("http://mock.keyhole.local/flatfile?f1-0-i.1", None, true)
        .await
        .expect("warmup fetch");
    assert!(matches!(warmup, FetchOutcome::Bytes { ref data, .. } if data.as_ref() == b"FAST"));
    assert_eq!(fast_hits.load(Ordering::SeqCst), 1);
    assert_eq!(slow_hits.load(Ordering::SeqCst), 0);
    assert!(pool.fastest_healthy_rtt_ms().is_some());

    // Launch 3 concurrent requests: 2 saturate fast-slot (W=2), forcing the 3rd onto slow-slot (900ms).
    // After ~20ms fast-slot frees up; at hedge_delay (~250ms), the 3rd request hedges onto fast-slot
    // and completes well under 900ms!
    let started = Instant::now();
    let mut handles = Vec::with_capacity(3);
    for i in 0..3usize {
        let pool = Arc::clone(&pool);
        let url = format!("http://mock.keyhole.local/flatfile?f1-0-i.{}", 10 + i);
        handles.push(tokio::spawn(async move {
            pool.fetch_bytes(&url, None, true)
                .await
                .expect("hedged fetch must succeed")
        }));
    }

    for h in handles {
        let out = h.await.expect("join");
        match out {
            FetchOutcome::Bytes { data, status, .. } => {
                assert_eq!(status, 200);
                assert_eq!(
                    data.as_ref(),
                    b"FAST",
                    "hedged fast-slot response must beat 900ms slow-slot straggler"
                );
            }
            other => panic!("expected Bytes, got {other:?}"),
        }
    }
    let elapsed = started.elapsed();

    assert!(
        elapsed < Duration::from_millis(650),
        "hedged wave took {elapsed:?}, expected well under 900ms slow-slot latency"
    );
    assert!(
        slow_hits.load(Ordering::SeqCst) >= 1,
        "at least one request must have initially hit slow-slot to prove hedging occurred"
    );
    assert_eq!(
        fast_hits.load(Ordering::SeqCst),
        4,
        "1 warmup + 2 primary + 1 winning hedge on fast-slot"
    );

    let m = pool.metrics();
    assert_eq!(
        m[1].inflight, 0,
        "cancelled slow-slot future must release inflight permit immediately"
    );
    assert_eq!(
        m[1].throttle_events, 0,
        "cancelled slow-slot future must not record a throttle"
    );
    assert_eq!(
        m[1].network_error_events, 0,
        "cancelled slow-slot future must not record a network error"
    );

    h_fast.abort();
    h_slow.abort();
}

#[tokio::test]
async fn multi_egress_prefer_fast_routes_tail_to_low_rtt_slot() {
    const FAST_BODY: &[u8] = b"HTTP/1.1 200 OK\r\n\
Content-Type: application/octet-stream\r\n\
Content-Length: 4\r\n\
Connection: close\r\n\r\n\
FAST";

    const SLOW_BODY: &[u8] = b"HTTP/1.1 200 OK\r\n\
Content-Type: application/octet-stream\r\n\
Content-Length: 4\r\n\
Connection: close\r\n\r\n\
SLOW";

    let (fast_proxy, fast_hits, h_fast) =
        spawn_delayed_mock_http_server(FAST_BODY, Duration::from_millis(15)).await;
    let (slow_proxy, slow_hits, h_slow) =
        spawn_delayed_mock_http_server(SLOW_BODY, Duration::from_millis(300)).await;

    let pool = Arc::new(
        EgressPool::with_options(
            vec![
                EgressConfig {
                    name: "fast-slot".into(),
                    proxy_url: Some(fast_proxy),
                    connections: 2,
                    min_concurrency: 2,
                    initial_concurrency: 2,
                    max_concurrency: 2,
                    max_rps: None,
                },
                EgressConfig {
                    name: "slow-slot".into(),
                    proxy_url: Some(slow_proxy),
                    connections: 2,
                    min_concurrency: 4,
                    initial_concurrency: 4,
                    max_concurrency: 4,
                    max_rps: None,
                },
            ],
            Duration::from_secs(5),
            1,
            true,
            true,
            None,
        )
        .expect("build 2-slot prefer_fast pool"),
    );

    // Warm up both slots so both have measured RTTs (fast ~15ms, slow ~300ms).
    // Launching 5 concurrent requests fills slow-slot (W=4) and spills onto fast-slot (W=2).
    let mut warmup_handles = Vec::with_capacity(5);
    for i in 0..5usize {
        let pool = Arc::clone(&pool);
        let url = format!("http://mock.keyhole.local/flatfile?f1-0-i.{}", 100 + i);
        warmup_handles.push(tokio::spawn(async move {
            pool.fetch_bytes(&url, None, true)
                .await
                .expect("warmup fetch")
        }));
    }
    for h in warmup_handles {
        let _ = h.await.expect("join warmup");
    }

    let m_after_warmup = pool.metrics();
    assert!(
        m_after_warmup[0].rtt_ewma_ms > 0.0,
        "fast-slot must have RTT sample after warmup"
    );

    let fast_before = fast_hits.load(Ordering::SeqCst);
    let slow_before = slow_hits.load(Ordering::SeqCst);

    // Send 6 concurrent tail requests via `fetch_bytes_prefer_fast`:
    // Even though fast-slot only has W=2 and slow-slot has W=4 idle permits,
    // all 6 tail requests must stay on fast-slot and avoid slow-slot completely.
    let mut tail_handles = Vec::with_capacity(6);
    for i in 0..6usize {
        let pool = Arc::clone(&pool);
        let url = format!("http://mock.keyhole.local/flatfile?f1-0-i.{}", 200 + i);
        tail_handles.push(tokio::spawn(async move {
            pool.fetch_bytes_prefer_fast(&url, None, true)
                .await
                .expect("prefer_fast fetch")
        }));
    }
    for h in tail_handles {
        let out = h.await.expect("join tail");
        assert!(matches!(out, FetchOutcome::Bytes { ref data, .. } if data.as_ref() == b"FAST"));
    }

    assert_eq!(
        slow_hits.load(Ordering::SeqCst),
        slow_before,
        "fetch_bytes_prefer_fast must not route tail requests to the slow slot while fast slot is healthy"
    );
    assert_eq!(
        fast_hits.load(Ordering::SeqCst),
        fast_before + 6,
        "all 6 tail requests must be served by the low-RTT fast slot"
    );

    h_fast.abort();
    h_slow.abort();
}

#[tokio::test]
async fn egress_pool_spawn_prewarm_warms_idle_clients_without_blocking() {
    const HEAD_OK: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
    let (base_url, hits, server) = spawn_mock_http_server(HEAD_OK).await;

    let pool = EgressPool::with_options(
        vec![EgressConfig {
            name: "prewarm-slot".into(),
            proxy_url: None,
            connections: 2,
            min_concurrency: 4,
            initial_concurrency: 8,
            max_concurrency: 16,
            max_rps: None,
        }],
        Duration::from_secs(5),
        1,
        true,
        true,
        None,
    )
    .expect("build prewarm pool");

    let started = Instant::now();
    pool.spawn_prewarm(vec![format!("{base_url}/warmup")]);
    assert!(
        started.elapsed() < Duration::from_millis(50),
        "spawn_prewarm must be non-blocking"
    );

    // Wait briefly for the 2 background HEAD warmups to hit the mock server.
    for _ in 0..40 {
        if hits.load(Ordering::SeqCst) >= 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    assert_eq!(
        hits.load(Ordering::SeqCst),
        2,
        "expected both idle clients in slot to send a background prewarm request"
    );
    let m = pool.metrics();
    assert_eq!(m[0].inflight, 0);
    assert_eq!(
        m[0].total_requests, 0,
        "prewarm must not perturb AIMD request counters"
    );

    server.abort();
}

// ---------------------------------------------------------------------------
// 5. BBR Cross-Session Warm-Start & Goodput-RTT-Error Joint Routing Tests
// ---------------------------------------------------------------------------

#[tokio::test]
async fn bbr_warm_start_persists_in_meta_sqlite_and_seeds_60pct_window() {
    const PAYLOAD_OK: &[u8] = b"HTTP/1.1 200 OK\r\n\
Content-Type: application/octet-stream\r\n\
Content-Length: 16\r\n\
Connection: close\r\n\r\n\
0123456789abcdef";

    let (proxy_base, _hits, server) = spawn_mock_http_server(PAYLOAD_OK).await;
    // Embed credentials in proxy URL to prove raw credentials are NEVER stored in meta.sqlite.
    let proxy_with_creds = proxy_base.replacen("http://", "http://alice_secret:p@ssW0rd99@", 1);
    let expected_key = egress_proxy_key(Some(&proxy_with_creds));
    assert_eq!(expected_key.len(), 64);

    // 1. Verify CacheMode::Off (memory-only) safely no-ops without creating any SQLite files.
    let off_tmp = TempDir::new().expect("off tempdir");
    let off_cache = CacheManager::new(CacheConfig {
        dir: off_tmp.path().to_path_buf(),
        mode: CacheMode::Off,
        ..CacheConfig::default()
    })
    .expect("open Off cache");
    assert!(off_cache.load_bbr_state(&expected_key, 3600).is_none());
    off_cache
        .save_bbr_state(&BbrWarmState {
            proxy_key: expected_key.clone(),
            steady_window: 120,
            min_rtt_ms: 15.0,
            updated_at: 1_700_000_000,
        })
        .expect("save_bbr_state in Off mode must return Ok(())");
    assert!(!off_tmp.path().join("meta.sqlite").exists());
    assert!(!off_tmp.path().join("tiles.sqlite").exists());

    // 2. MetaOnly (default) session: complete >= 16 requests and persist BBR warm-start state.
    let tmp = TempDir::new().expect("meta tempdir");
    let cache = CacheManager::new(CacheConfig {
        dir: tmp.path().to_path_buf(),
        ..CacheConfig::default()
    })
    .expect("open MetaOnly cache");

    let slot_cfg = EgressConfig {
        name: "cred-proxy".into(),
        proxy_url: Some(proxy_with_creds.clone()),
        connections: 2,
        min_concurrency: 16,
        initial_concurrency: 100,
        max_concurrency: 512,
        max_rps: None,
    };

    let pool = EgressPool::with_options(
        vec![slot_cfg.clone()],
        Duration::from_secs(5),
        1,
        true,
        true,
        None,
    )
    .expect("build session 1 pool");

    // Below 16 requests, persist_bbr_state must NOT save yet.
    for i in 0..5usize {
        let _ = pool
            .fetch_bytes(
                &format!("http://mock.keyhole.local/flatfile?f1-0-i.{i}"),
                None,
                true,
            )
            .await
            .expect("warmup req");
    }
    pool.persist_bbr_state(&cache);
    assert!(
        cache.load_bbr_state(&expected_key, 3600).is_none(),
        "slots with < 16 completed requests must not persist BBR state"
    );

    // Complete 15 more requests (total = 20 >= 16), then persist.
    for i in 5..20usize {
        let _ = pool
            .fetch_bytes(
                &format!("http://mock.keyhole.local/flatfile?f1-0-i.{i}"),
                None,
                true,
            )
            .await
            .expect("session 1 req");
    }
    let m1 = pool.metrics();
    assert_eq!(m1[0].total_requests, 20);
    assert!(m1[0].rtt_min_ms > 0.0);
    let steady_window = m1[0].window;

    pool.persist_bbr_state(&cache);

    // Verify tiles.sqlite is NOT created, and raw proxy URL/credentials are NOT in meta.sqlite.
    assert!(tmp.path().join("meta.sqlite").exists());
    assert!(
        !tmp.path().join("tiles.sqlite").exists(),
        "tiles.sqlite MUST NOT be created by BBR warm-start persistence"
    );
    let raw_meta_bytes = std::fs::read(tmp.path().join("meta.sqlite")).expect("read meta.sqlite");
    let raw_meta_lossy = String::from_utf8_lossy(&raw_meta_bytes);
    assert!(
        !raw_meta_lossy.contains("alice_secret") && !raw_meta_lossy.contains("p@ssW0rd99"),
        "raw proxy credentials MUST NOT appear anywhere in meta.sqlite"
    );

    let saved = cache
        .load_bbr_state(&expected_key, 3600)
        .expect("BBR warm-start state should be persisted in meta.sqlite");
    assert_eq!(saved.proxy_key, expected_key);
    assert_eq!(saved.steady_window, steady_window);
    assert!(saved.min_rtt_ms > 0.0);

    // 3. Fresh EgressPool warms up from meta.sqlite at 0.6 * steady_window.
    let fresh_pool = EgressPool::with_options(
        vec![EgressConfig {
            name: "cred-proxy".into(),
            proxy_url: Some(proxy_with_creds),
            connections: 2,
            min_concurrency: 16,
            initial_concurrency: 32,
            max_concurrency: 512,
            max_rps: None,
        }],
        Duration::from_secs(5),
        1,
        true,
        true,
        None,
    )
    .expect("build fresh session 2 pool");
    assert_eq!(fresh_pool.metrics()[0].window, 32);

    fresh_pool.warm_start_from_cache(&cache);
    let m2 = fresh_pool.metrics();
    let expected_seeded = ((steady_window as f64) * 0.6).round() as usize;
    assert_eq!(
        m2[0].window, expected_seeded,
        "fresh EgressPool must start at round(0.6 * steady_window)"
    );
    assert!(
        (m2[0].rtt_min_ms - saved.min_rtt_ms).abs() < 1e-6,
        "fresh EgressPool must seed min_rtt_ms from meta.sqlite"
    );

    // 4. Stale (> 1h old) entries must be ignored.
    let stale_proxy = "http://stale-proxy.example.local:8080";
    let stale_key = egress_proxy_key(Some(stale_proxy));
    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_secs() as i64;
    cache
        .save_bbr_state(&BbrWarmState {
            proxy_key: stale_key.clone(),
            steady_window: 256,
            min_rtt_ms: 12.0,
            updated_at: now_secs - 3601,
        })
        .expect("save stale BBR state");
    assert!(
        cache.load_bbr_state(&stale_key, 3600).is_none(),
        "stale BBR state (> 1h old) must be ignored by load_bbr_state"
    );

    let stale_pool = EgressPool::with_options(
        vec![EgressConfig {
            name: "stale-slot".into(),
            proxy_url: Some(stale_proxy.into()),
            connections: 1,
            min_concurrency: 16,
            initial_concurrency: 40,
            max_concurrency: 512,
            max_rps: None,
        }],
        Duration::from_secs(5),
        1,
        true,
        true,
        None,
    )
    .expect("build stale test pool");
    stale_pool.warm_start_from_cache(&cache);
    assert_eq!(
        stale_pool.metrics()[0].window,
        40,
        "stale (> 1h) BBR state must not overwrite initial window"
    );

    server.abort();
}

async fn spawn_payload_mock_http_server(
    raw_response: Vec<u8>,
    delay: Duration,
) -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local_addr");
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_clone = Arc::clone(&hits);
    let resp_arc = Arc::new(raw_response);

    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            hits_clone.fetch_add(1, Ordering::SeqCst);
            let resp = Arc::clone(&resp_arc);
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf).await;
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
                let _ = stream.write_all(&resp).await;
                let _ = stream.shutdown().await;
            });
        }
    });

    (format!("http://{addr}"), hits, handle)
}

#[tokio::test]
async fn goodput_rtt_joint_routing_shifts_traffic_away_from_throttled_low_goodput_slot() {
    // Build a 32 KiB fast payload vs a tiny 128-byte slow payload.
    let fast_body = vec![0xABu8; 32 * 1024];
    let mut fast_resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        fast_body.len()
    )
    .into_bytes();
    fast_resp.extend_from_slice(&fast_body);

    let slow_body = vec![0xCDu8; 128];
    let mut slow_resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        slow_body.len()
    )
    .into_bytes();
    slow_resp.extend_from_slice(&slow_body);

    let (fast_proxy, fast_hits, h_fast) =
        spawn_payload_mock_http_server(fast_resp, Duration::from_millis(5)).await;
    let (slow_proxy, slow_hits, h_slow) =
        spawn_payload_mock_http_server(slow_resp, Duration::from_millis(120)).await;

    let pool = EgressPool::with_options(
        vec![
            EgressConfig {
                name: "fast-high-goodput".into(),
                proxy_url: Some(fast_proxy),
                connections: 2,
                min_concurrency: 4,
                initial_concurrency: 16,
                max_concurrency: 64,
                max_rps: None,
            },
            EgressConfig {
                name: "slow-low-goodput".into(),
                proxy_url: Some(slow_proxy),
                connections: 2,
                min_concurrency: 4,
                initial_concurrency: 16,
                max_concurrency: 64,
                max_rps: None,
            },
        ],
        Duration::from_secs(5),
        1,
        true,
        true,
        None,
    )
    .expect("build 2-slot joint-routing pool");

    // Send 60 sequential requests: both slots get initial cold-start traffic, then joint
    // Goodput-RTT-Error scoring shifts the vast majority of traffic to fast-high-goodput
    // while 5% recovery probing (every 20th pick) still sends a few probes to slow-low-goodput.
    for i in 0..60usize {
        let out = pool
            .fetch_bytes(
                &format!("http://mock.keyhole.local/flatfile?f1-0-i.{i}"),
                None,
                true,
            )
            .await
            .expect("joint routing fetch must succeed");
        assert!(matches!(out, FetchOutcome::Bytes { status: 200, .. }));
    }

    let fast_n = fast_hits.load(Ordering::SeqCst);
    let slow_n = slow_hits.load(Ordering::SeqCst);
    assert_eq!(fast_n + slow_n, 60);
    assert!(
        fast_n >= 50,
        "expected fast high-goodput slot to carry >= 50/60 requests, got fast={fast_n}, slow={slow_n}"
    );
    assert!(
        (2..=10).contains(&slow_n),
        "expected slow slot to get initial sample + ~5% recovery probes (2..=10), got slow={slow_n}"
    );

    let m = pool.metrics();
    assert!(
        m[0].goodput_bps > m[1].goodput_bps * 10.0,
        "fast slot goodput ({:.1} B/s) must greatly exceed slow slot ({:.1} B/s)",
        m[0].goodput_bps,
        m[1].goodput_bps
    );

    // Also verify AimdController error_penalty bumps on throttle/network error and decays on success.
    let t0 = Instant::now();
    let mut ctrl = AimdController::new_at("penalty-test", AimdConfig::default(), t0);
    assert_eq!(ctrl.error_penalty(), 1.0);
    assert!(ctrl.try_acquire_at(t0));
    ctrl.on_throttle_at(t0);
    let after_throttle = ctrl.error_penalty();
    assert!(
        after_throttle >= 2.0,
        "throttle must bump error_penalty >= 2.0, got {after_throttle}"
    );
    let t1 = t0 + Duration::from_secs(5);
    assert!(ctrl.try_acquire_at(t1));
    ctrl.on_network_error_at(t1);
    let after_neterr = ctrl.error_penalty();
    assert!(
        after_neterr > after_throttle,
        "network error must further increase error_penalty"
    );
    let mut t = t1 + Duration::from_secs(5);
    for _ in 0..10 {
        assert!(ctrl.try_acquire_at(t));
        ctrl.on_success_at(t, 20.0, 16_384);
        t += Duration::from_millis(20);
    }
    assert!(
        ctrl.error_penalty() < after_neterr && ctrl.error_penalty() >= 1.0,
        "successes must smoothly decay error_penalty toward 1.0, got {}",
        ctrl.error_penalty()
    );

    h_fast.abort();
    h_slow.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bbr_state_concurrent_with_meta_writes_zero_sqlite_locks() {
    let tmp = TempDir::new().expect("tempdir");
    let cache = Arc::new(
        CacheManager::new(CacheConfig {
            dir: tmp.path().to_path_buf(),
            mode: CacheMode::MetaOnly,
            ..CacheConfig::default()
        })
        .expect("open meta cache"),
    );

    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_secs() as i64;

    let mut handles = Vec::new();
    for worker in 0..24usize {
        let c = Arc::clone(&cache);
        handles.push(tokio::spawn(async move {
            for i in 0..20usize {
                let path = format!("0301{worker:02}{i:02}");
                c.put_packet(&path, 100 + i as u32, vec![worker as u8; 256])
                    .await
                    .expect("put_packet");
                let state = BbrWarmState {
                    proxy_key: format!("proxy-key-{worker}"),
                    steady_window: 32 + i,
                    min_rtt_ms: 10.0 + (i as f64) * 0.5,
                    updated_at: now_secs,
                };
                if i % 5 == 0 {
                    c.save_bbr_state(&state).expect("save_bbr_state");
                } else {
                    c.enqueue_bbr_state(&state).expect("enqueue_bbr_state");
                }
                let _ = c.load_bbr_state(&state.proxy_key, 3600);
            }
        }));
    }

    for h in handles {
        h.await.expect("worker join");
    }
    cache.flush().await.expect("flush meta.sqlite");

    for worker in 0..24usize {
        let loaded = cache
            .load_bbr_state(&format!("proxy-key-{worker}"), 3600)
            .expect("BBR state persisted");
        assert_eq!(loaded.steady_window, 32 + 19);
    }

    let stats = cache.stats().await.expect("cache stats");
    assert_eq!(
        stats.total_sqlite_lock_errors, 0,
        "single-writer WAL actor must produce zero SQLite lock errors under concurrent packet + BBR writes"
    );
}

#[test]
fn aimd_single_idle_connection_reset_preserves_window_and_cooldown_until_consecutive() {
    let cfg = AimdConfig {
        min_concurrency: 16,
        initial_concurrency: 64,
        max_concurrency: 256,
        ..AimdConfig::default()
    };
    let mut ctrl = AimdController::new("idle-reset-test", cfg);
    let t0 = Instant::now();
    assert_eq!(ctrl.window(), 64);

    // 1. First isolated idle H2 reset (e.g. GOAWAY on recycled connection): must NOT slash window or cooldown.
    assert!(ctrl.try_acquire_at(t0));
    ctrl.on_idle_connection_reset_at(t0);
    assert_eq!(ctrl.window(), 64, "single idle reset must preserve window");
    assert!(
        !ctrl.is_in_cooldown_at(t0),
        "single idle reset must not trigger global cooldown"
    );
    assert_eq!(ctrl.error_penalty(), 1.0);

    // 2. Second consecutive reset: real persistent failure -> apply standard 0.75 backoff + cooldown.
    assert!(ctrl.try_acquire_at(t0));
    ctrl.on_idle_connection_reset_at(t0);
    assert_eq!(ctrl.window(), 48, "consecutive resets must back off window");
    assert!(
        ctrl.is_in_cooldown_at(t0),
        "consecutive resets must trigger cooldown"
    );

    // 3. After cooldown & a successful response, consecutive counter resets so a future isolated
    //    idle reset is tolerated without shrinking window again.
    let t1 = t0 + Duration::from_secs(2);
    assert!(ctrl.try_acquire_at(t1));
    ctrl.on_success_at(t1, 80.0, 20_000);
    let w_after_ok = ctrl.window();
    assert!(ctrl.try_acquire_at(t1));
    ctrl.on_idle_connection_reset_at(t1);
    assert_eq!(
        ctrl.window(),
        w_after_ok,
        "isolated idle reset after recovery must preserve window"
    );
    assert!(!ctrl.is_in_cooldown_at(t1));
}
