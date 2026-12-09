use gehi_core::{ErrorCode, GehiError as CoreGehiError};
use pyo3::create_exception;
use pyo3::exceptions::PyException;
use pyo3::prelude::*;

use crate::types::json_value_to_py;

create_exception!(
    _gehi,
    GehiError,
    PyException,
    "Base exception for all GEHi errors. Exposes .code, .retryable, .hint, .message, and .details."
);
create_exception!(
    _gehi,
    InvalidInputError,
    GehiError,
    "Raised when coordinates, dates, AOI geometry, zoom levels, or options are invalid."
);
create_exception!(
    _gehi,
    NoDataError,
    GehiError,
    "Raised when no imagery or quadtree metadata exists for the requested location/date."
);
create_exception!(
    _gehi,
    BudgetExceededError,
    GehiError,
    "Raised when a request exceeds max_tiles or raster allocation limits."
);
create_exception!(
    _gehi,
    RateLimitedError,
    GehiError,
    "Raised when upstream endpoints throttle requests (HTTP 429/503)."
);
create_exception!(
    _gehi,
    NetworkError,
    GehiError,
    "Raised on HTTP transport, TLS, DNS, or proxy connectivity failures."
);
create_exception!(
    _gehi,
    ProtocolError,
    GehiError,
    "Raised when upstream returns malformed Keyhole protobuf, encryption, or JPEG data."
);
create_exception!(
    _gehi,
    IoError,
    GehiError,
    "Raised on local filesystem, GeoTIFF, or SQLite cache I/O failures."
);
create_exception!(
    _gehi,
    CancelledError,
    GehiError,
    "Raised when an operation is cancelled by the caller or signal."
);

/// Registers the full GEHi exception hierarchy on the `_gehi` module.
pub fn register_exceptions(py: Python<'_>, m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add("GehiError", py.get_type::<GehiError>())?;
    m.add("InvalidInputError", py.get_type::<InvalidInputError>())?;
    m.add("NoDataError", py.get_type::<NoDataError>())?;
    m.add("BudgetExceededError", py.get_type::<BudgetExceededError>())?;
    m.add("RateLimitedError", py.get_type::<RateLimitedError>())?;
    m.add("NetworkError", py.get_type::<NetworkError>())?;
    m.add("ProtocolError", py.get_type::<ProtocolError>())?;
    m.add("IoError", py.get_type::<IoError>())?;
    m.add("CancelledError", py.get_type::<CancelledError>())?;
    Ok(())
}

/// Converts a `gehi_core::GehiError` into the matching Python exception subclass
/// with `.code`, `.retryable`, `.hint`, `.message`, and `.details` attributes populated.
pub fn to_py_err(py: Python<'_>, err: CoreGehiError) -> PyErr {
    let display_msg = if err.hint.is_empty() {
        format!("{}: {}", err.code.as_str(), err.message)
    } else {
        format!(
            "{}: {} (hint: {})",
            err.code.as_str(),
            err.message,
            err.hint
        )
    };

    let py_err = match err.code {
        ErrorCode::InvalidInput => PyErr::new::<InvalidInputError, _>(display_msg),
        ErrorCode::NoData => PyErr::new::<NoDataError, _>(display_msg),
        ErrorCode::BudgetExceeded => PyErr::new::<BudgetExceededError, _>(display_msg),
        ErrorCode::RateLimited => PyErr::new::<RateLimitedError, _>(display_msg),
        ErrorCode::Network => PyErr::new::<NetworkError, _>(display_msg),
        ErrorCode::Protocol => PyErr::new::<ProtocolError, _>(display_msg),
        ErrorCode::Io => PyErr::new::<IoError, _>(display_msg),
        ErrorCode::Cancelled => PyErr::new::<CancelledError, _>(display_msg),
    };

    let exc = py_err.value(py);
    let _ = exc.setattr("code", err.code.as_str());
    let _ = exc.setattr("retryable", err.retryable);
    let _ = exc.setattr("hint", err.hint.as_str());
    let _ = exc.setattr("message", err.message.as_str());
    match &err.details {
        Some(details) => {
            if let Ok(py_details) = json_value_to_py(py, details) {
                let _ = exc.setattr("details", py_details);
            }
        }
        None => {
            let _ = exc.setattr("details", py.None());
        }
    }

    py_err
}
