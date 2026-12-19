use crate::commands::args::{GlobalArgs, ServeArgs};
use crate::commands::helpers::build_engine_config;
use gehi_core::{CacheMode, GehiError, Result};
use gehi_server::{ServerConfig, bind_server, generate_auth_token};
use std::io::{Read, Write};
use std::net::IpAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::{Notify, oneshot};

/// Returns `true` when `host` resolves syntactically to a loopback address (`localhost`,
/// `127.0.0.0/8`, or `::1`).
fn is_loopback_host(host: &str) -> bool {
    let trimmed = host.trim().trim_start_matches('[').trim_end_matches(']');
    if trimmed.eq_ignore_ascii_case("localhost") {
        return true;
    }
    trimmed.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// Runs the long-lived `gehi serve` HTTP tile and control-plane server.
///
/// Emits a single-line JSON readiness handshake to `stdout`, then serves until Ctrl+C
/// or (when `--watch-stdin` is enabled) stdin EOF from the parent process.
pub async fn run_serve(
    global: &GlobalArgs,
    args: &ServeArgs,
    cancel: Arc<AtomicBool>,
    cancel_notify: Arc<Notify>,
) -> Result<()> {
    if !(40..=100).contains(&args.tile_quality) {
        return Err(GehiError::invalid_input(format!(
            "--tile-quality must be in 40..=100, got {}",
            args.tile_quality
        )));
    }
    if args.no_auth && !is_loopback_host(&args.host) && !args.allow_insecure_remote {
        return Err(GehiError::invalid_input(format!(
            "Refusing to start `gehi serve` with --no-auth on non-loopback host '{}'",
            args.host
        ))
        .with_hint(
            "Bind to a loopback host (127.0.0.1 / ::1), remove --no-auth to require token authentication, or pass --allow-insecure-remote to explicitly accept unauthenticated remote access.",
        ));
    }

    let mut warnings = Vec::new();
    let serve_cache_mode = global.effective_cache_mode(CacheMode::Full);
    // For interactive `gehi serve`, default to 2 persistent HTTP/2 connections (200+ streams,
    // minimal cold TLS handshakes and idle resets) and min_concurrency=8 (with initial_concurrency=48)
    // so cold launch stays fast while AIMD can still back off cleanly under 429/403 throttling.
    let mut serve_global = global.clone();
    if serve_global.connections.is_none() {
        serve_global.connections = Some(2);
    }
    if serve_global.min_concurrency.is_none() {
        let default_min = serve_global
            .max_concurrency
            .map_or(8, |max_c| 8usize.min(max_c));
        serve_global.min_concurrency = Some(default_min);
    }
    let mut engine_cfg =
        build_engine_config(&serve_global, &mut warnings, Some(serve_cache_mode), None)?;

    // For `gehi serve`, default disk tile cache cap to 2 GiB unless explicitly set via --max-cache-gb.
    let serve_max_gb = global.effective_max_cache_gb(2.0);
    if !serve_max_gb.is_finite() || serve_max_gb <= 0.0 {
        return Err(GehiError::invalid_input(format!(
            "--max-cache-gb must be a positive finite number, got {serve_max_gb}"
        )));
    }
    engine_cfg.cache.max_tile_cache_bytes =
        (serve_max_gb * 1024.0 * 1024.0 * 1024.0).round() as u64;
    engine_cfg.l1_decoded_tile_mb = args.l1_decoded_mb;

    for w in &warnings {
        eprintln!("warning: {w}");
    }

    let auth_token = if args.no_auth {
        None
    } else {
        Some(
            args.token
                .clone()
                .filter(|t| !t.trim().is_empty())
                .unwrap_or_else(generate_auth_token),
        )
    };

    let server_cfg = ServerConfig {
        host: args.host.clone(),
        port: args.port,
        auth_token,
        engine_config: engine_cfg,
        l1_rendered_mb: args.l1_rendered_mb,
        default_jpeg_quality: args.tile_quality,
        wayback_config_url: None,
        wayback_tilemap_base_url: None,
        prewarm: !args.no_prewarm,
    };

    let bound = bind_server(server_cfg).await?;

    // Emit single-line JSON readiness handshake on stdout and flush immediately for parent IPC.
    let line = serde_json::to_string(&bound.handshake)
        .map_err(|e| GehiError::io(format!("Failed to serialize serve handshake: {e}")))?;
    {
        let mut stdout = std::io::stdout().lock();
        writeln!(stdout, "{line}")
            .and_then(|()| stdout.flush())
            .map_err(|e| GehiError::io(format!("Failed to write serve handshake: {e}")))?;
    }

    let (stdin_tx, stdin_rx) = oneshot::channel::<()>();
    if args.watch_stdin {
        std::thread::Builder::new()
            .name("gehi-stdin-watch".to_owned())
            .spawn(move || {
                let mut stdin = std::io::stdin().lock();
                let mut buf = [0u8; 64];
                loop {
                    match stdin.read(&mut buf) {
                        Ok(0) | Err(_) => {
                            let _ = stdin_tx.send(());
                            break;
                        }
                        Ok(_) => {}
                    }
                }
            })
            .map_err(|e| GehiError::io(format!("Failed to spawn stdin watcher thread: {e}")))?;
    } else {
        // Keep sender alive inside a detached pending future? No: drop receiver wait branch instead.
        drop(stdin_tx);
    }

    let watch_stdin = args.watch_stdin;
    let shutdown = async move {
        let ctrl_c_wait = async move {
            let notified = cancel_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if cancel.load(Ordering::SeqCst) {
                return;
            }
            notified.await;
        };

        if watch_stdin {
            tokio::select! {
                _ = ctrl_c_wait => {}
                _ = stdin_rx => {}
            }
        } else {
            ctrl_c_wait.await;
        }
    };

    bound.serve_with_shutdown(shutdown).await
}
