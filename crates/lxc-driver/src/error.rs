use thiserror::Error;

/// Errors returned by the Incus/LXD Unix-socket client and sandbox driver.
#[derive(Debug, Error)]
pub enum LxcError {
    #[error("LXC API error ({status}): {message}")]
    Api {
        message: String,
        status: u16,
        error_code: Option<i64>,
    },

    #[error("LXC/Incus API request timed out: {0}")]
    Timeout(String),

    #[error("LXC configuration error: {0}")]
    Config(String),

    #[error("No Incus or LXD Unix socket found (checked: {checked}). Set CLOUDROOM_LXC_SOCKET to override.")]
    NoSocket { checked: String },

    #[error("Invalid input: {0}")]
    InvalidInput(String),

    #[error("No free sandbox ports available in {min}-{max}.")]
    NoFreePort { min: u16, max: u16 },

    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    #[error("HTTP error: {0}")]
    Http(#[from] http::Error),

    #[error("Hyper error: {0}")]
    Hyper(#[from] hyper::Error),

    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
}

impl LxcError {
    /// Returns `true` when this error represents an HTTP 404 or LXC `error_code` 404.
    #[must_use]
    pub fn is_not_found(&self) -> bool {
        matches!(
            self,
            Self::Api { status: 404, .. } | Self::Api { error_code: Some(404), .. }
        )
    }

    /// Returns `true` when this error represents a request or operation timeout.
    #[must_use]
    pub fn is_timeout(&self) -> bool {
        matches!(self, Self::Timeout(_))
    }
}
