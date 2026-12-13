//! Local high-performance HTTP tile and control-plane server for GEHi (`gehi serve`).
//!
//! Designed for zero-flicker, low-latency desktop GIS integration (QGIS 3.40–4.0+ native C++
//! XYZ layers, Tile Identify probes, Point Filmstrip patches, QA overlays, and SSE job streaming).

pub mod auth;
pub mod priority;
pub mod routes;
pub mod state;

pub use priority::{
    DEFAULT_PRIORITY_GATE_SLOTS, PriorityGate, PriorityPermit, ViewportHint, ViewportTracker,
    isotropic_deg_d2,
};
pub use state::{
    CachedTilePayload, JobManager, JobSnapshot, JobSseEvent, JobStatus, RenderedTileKey,
    RuntimeEngines, ServerMetrics, ServerMetricsSnapshot, ServerState, TileSource,
};

use gehi_core::{EngineConfig, GehiError, Result};
use rand::Rng;
use serde::{Deserialize, Serialize};
use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::net::{TcpListener, TcpStream};

/// Server HTTP/JSON protocol version exposed in handshake and `/api/health`.
pub const API_VERSION: u32 = 1;

/// Configuration for [`bind_server`].
#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub host: String,
    pub port: u16,
    pub auth_token: Option<String>,
    pub engine_config: EngineConfig,
    pub l1_rendered_mb: u64,
    pub default_jpeg_quality: u8,
    pub wayback_config_url: Option<String>,
    pub wayback_tilemap_base_url: Option<String>,
    pub prewarm: bool,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            host: "127.0.0.1".to_owned(),
            port: 0,
            auth_token: Some(generate_auth_token()),
            engine_config: EngineConfig::default(),
            l1_rendered_mb: 256,
            default_jpeg_quality: 88,
            wayback_config_url: None,
            wayback_tilemap_base_url: None,
            prewarm: true,
        }
    }
}

/// Single-line JSON readiness handshake emitted on `stdout` by `gehi serve`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReadyHandshake {
    pub status: String,
    pub url: String,
    pub host: String,
    pub port: u16,
    pub token: Option<String>,
    pub api_version: u32,
    pub gehi_version: String,
    pub pid: u32,
}

/// Bound TCP server ready to emit its handshake and begin serving requests.
pub struct BoundServer {
    listener: TcpListener,
    pub handshake: ReadyHandshake,
    pub state: Arc<ServerState>,
}

impl BoundServer {
    pub fn local_addr(&self) -> Result<SocketAddr> {
        self.listener
            .local_addr()
            .map_err(|e| GehiError::io(format!("Failed to read bound socket address: {e}")))
    }

    /// Runs the `axum` HTTP/1.1 + HTTP/2 server with `TCP_NODELAY` until `shutdown` resolves,
    /// then flushes persistent SQLite/BBR state before returning.
    pub async fn serve_with_shutdown<F>(self, shutdown: F) -> Result<()>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let app = routes::build_router(Arc::clone(&self.state));
        let listener = NoDelayListener(self.listener);
        let state_for_flush = Arc::clone(&self.state);

        axum::serve(listener, app)
            .with_graceful_shutdown(shutdown)
            .await
            .map_err(|e| GehiError::io(format!("GEHi HTTP server exited with error: {e}")))?;

        let _ = state_for_flush.flush().await;
        Ok(())
    }
}

/// Binds the TCP socket and initializes [`ServerState`] (including optional background pre-warm).
pub async fn bind_server(cfg: ServerConfig) -> Result<BoundServer> {
    let bind_addr = format!("{}:{}", cfg.host, cfg.port);
    let listener = TcpListener::bind(&bind_addr).await.map_err(|e| {
        GehiError::io(format!("Failed to bind GEHi server on '{bind_addr}': {e}"))
            .with_hint("Use --port 0 to let the OS choose an available ephemeral port.")
    })?;
    let local = listener
        .local_addr()
        .map_err(|e| GehiError::io(format!("Failed to inspect bound address: {e}")))?;

    let host_str = local.ip().to_string();
    let port = local.port();
    let url = if local.ip().is_ipv6() {
        format!("http://[{host_str}]:{port}")
    } else {
        format!("http://{host_str}:{port}")
    };

    let state = Arc::new(ServerState::new(
        url.clone(),
        cfg.engine_config,
        cfg.auth_token.clone(),
        cfg.default_jpeg_quality,
        cfg.l1_rendered_mb,
        cfg.wayback_config_url,
        cfg.wayback_tilemap_base_url,
        cfg.prewarm,
    )?);

    let handshake = ReadyHandshake {
        status: "ready".to_owned(),
        url,
        host: host_str,
        port,
        token: cfg.auth_token,
        api_version: API_VERSION,
        gehi_version: env!("CARGO_PKG_VERSION").to_owned(),
        pid: std::process::id(),
    };

    Ok(BoundServer {
        listener,
        handshake,
        state,
    })
}

/// Generates a cryptographically random 32-character lowercase hex authentication token.
pub fn generate_auth_token() -> String {
    let mut bytes = [0u8; 16];
    rand::rng().fill_bytes(&mut bytes);
    let mut out = String::with_capacity(32);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Wrapper around [`TcpListener`] that enables `TCP_NODELAY` on every accepted loopback socket,
/// eliminating Windows 40–200 ms Nagle / Delayed-ACK stalls during interactive tile bursts.
struct NoDelayListener(TcpListener);

impl axum::serve::Listener for NoDelayListener {
    type Io = TcpStream;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            match self.0.accept().await {
                Ok((stream, addr)) => {
                    let _ = stream.set_nodelay(true);
                    return (stream, addr);
                }
                Err(err) => {
                    tracing::warn!(error = %err, "TCP accept error on gehi-server");
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
            }
        }
    }

    fn local_addr(&self) -> std::io::Result<Self::Addr> {
        self.0.local_addr()
    }
}
