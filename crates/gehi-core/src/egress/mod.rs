pub mod aimd;
pub mod allowlist;
mod pool;
mod redact;

pub use aimd::{AimdConfig, AimdController, AimdPhase, EgressMetrics};
pub use allowlist::{validate_google_url, validate_wayback_url};
pub use pool::EgressPool;
pub use redact::{egress_proxy_key, is_html_soft_block, redact_proxy_url};

use bytes::Bytes;
use serde::{Deserialize, Serialize};

/// Configuration for a single egress (direct connection or proxy endpoint).
#[derive(Clone, Serialize, Deserialize)]
pub struct EgressConfig {
    pub name: String,
    pub proxy_url: Option<String>,
    pub connections: usize,
    pub min_concurrency: usize,
    pub initial_concurrency: usize,
    pub max_concurrency: usize,
    pub max_rps: Option<f64>,
}

impl std::fmt::Debug for EgressConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let redacted_proxy = self.proxy_url.as_deref().map(redact_proxy_url);
        f.debug_struct("EgressConfig")
            .field("name", &self.name)
            .field("proxy_url", &redacted_proxy)
            .field("connections", &self.connections)
            .field("min_concurrency", &self.min_concurrency)
            .field("initial_concurrency", &self.initial_concurrency)
            .field("max_concurrency", &self.max_concurrency)
            .field("max_rps", &self.max_rps)
            .finish()
    }
}

impl Default for EgressConfig {
    fn default() -> Self {
        Self {
            name: "direct".to_string(),
            proxy_url: None,
            connections: 8,
            min_concurrency: 16,
            initial_concurrency: 48,
            max_concurrency: 512,
            max_rps: None,
        }
    }
}

impl EgressConfig {
    pub fn direct() -> Self {
        Self::default()
    }

    pub fn with_proxy(name: impl Into<String>, proxy_url: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            proxy_url: Some(proxy_url.into()),
            ..Self::default()
        }
    }
}

/// Outcome of an HTTP GET request through `EgressPool`.
#[derive(Debug, Clone)]
pub enum FetchOutcome {
    Bytes {
        data: Bytes,
        last_modified: Option<String>,
        status: u16,
    },
    NotModified,
    NotFound,
}
