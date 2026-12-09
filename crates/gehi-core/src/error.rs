use serde::{Deserialize, Serialize};
use std::fmt;

/// Machine-readable error classification for GEHi operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ErrorCode {
    InvalidInput,
    NoData,
    BudgetExceeded,
    RateLimited,
    Network,
    Protocol,
    Io,
    Cancelled,
}

impl ErrorCode {
    /// Stable uppercase string identifier suitable for CLI JSON envelopes and Python bindings.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InvalidInput => "GEHI_INVALID_INPUT",
            Self::NoData => "GEHI_NO_DATA",
            Self::BudgetExceeded => "GEHI_BUDGET_EXCEEDED",
            Self::RateLimited => "GEHI_RATE_LIMITED",
            Self::Network => "GEHI_NETWORK",
            Self::Protocol => "GEHI_PROTOCOL",
            Self::Io => "GEHI_IO",
            Self::Cancelled => "GEHI_CANCELLED",
        }
    }

    /// Deterministic process exit code for `gehi-cli`.
    pub const fn exit_code(self) -> i32 {
        match self {
            Self::InvalidInput => 2,
            Self::NoData => 3,
            Self::BudgetExceeded => 4,
            Self::RateLimited => 5,
            Self::Network => 5,
            Self::Protocol => 6,
            Self::Io => 7,
            Self::Cancelled => 130,
        }
    }
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Structured error returned by all `gehi-core` APIs.
#[derive(Debug, Clone, Serialize, Deserialize, thiserror::Error)]
#[error("{code}: {message}")]
pub struct GehiError {
    pub code: ErrorCode,
    pub message: String,
    pub retryable: bool,
    pub hint: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<serde_json::Value>,
}

impl GehiError {
    pub fn new(
        code: ErrorCode,
        message: impl Into<String>,
        retryable: bool,
        hint: impl Into<String>,
    ) -> Self {
        Self {
            code,
            message: message.into(),
            retryable,
            hint: hint.into(),
            details: None,
        }
    }

    pub fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = hint.into();
        self
    }

    pub fn with_details(mut self, details: serde_json::Value) -> Self {
        self.details = Some(details);
        self
    }

    pub fn invalid_input(message: impl Into<String>) -> Self {
        Self::new(
            ErrorCode::InvalidInput,
            message,
            false,
            "Check input coordinates, dates, zoom level, or AOI geometry.",
        )
    }

    pub fn no_data(message: impl Into<String>) -> Self {
        Self::new(
            ErrorCode::NoData,
            message,
            false,
            "Try a nearby imagery date, lower zoom level, or increase fallback_levels.",
        )
    }

    pub fn budget_exceeded(message: impl Into<String>) -> Self {
        Self::new(
            ErrorCode::BudgetExceeded,
            message,
            false,
            "Reduce AOI extent/zoom level or raise max_tiles / budget limits.",
        )
    }

    pub fn rate_limited(message: impl Into<String>) -> Self {
        Self::new(
            ErrorCode::RateLimited,
            message,
            true,
            "Retry after cooldown, lower concurrency, or add additional egress proxies.",
        )
    }

    pub fn network(message: impl Into<String>) -> Self {
        Self::new(
            ErrorCode::Network,
            message,
            true,
            "Verify network/proxy connectivity and retry.",
        )
    }

    pub fn protocol(message: impl Into<String>) -> Self {
        Self::new(
            ErrorCode::Protocol,
            message,
            false,
            "Upstream returned unexpected Keyhole protocol data; refresh dbRoot or inspect proxy.",
        )
    }

    pub fn io(message: impl Into<String>) -> Self {
        Self::new(
            ErrorCode::Io,
            message,
            false,
            "Check file paths, disk space, and filesystem permissions.",
        )
    }

    pub fn cancelled(message: impl Into<String>) -> Self {
        Self::new(
            ErrorCode::Cancelled,
            message,
            false,
            "Operation was cancelled by caller.",
        )
    }
}

impl From<std::io::Error> for GehiError {
    fn from(err: std::io::Error) -> Self {
        Self::io(err.to_string())
    }
}

pub type Result<T> = std::result::Result<T, GehiError>;
