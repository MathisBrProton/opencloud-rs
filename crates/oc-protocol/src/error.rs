use thiserror::Error;

/// Errors produced by OpenCloud protocol operations (OIDC, WebDAV, TUS, SSE, LibreGraph).
#[derive(Debug, Error)]
pub enum ProtocolError {
    #[error("unauthorized (401)")]
    Unauthorized,

    #[error("precondition failed (412), remote etag: {etag:?}")]
    PreconditionFailed { etag: Option<String> },

    #[error("resource locked (423)")]
    Locked,

    #[error("resource not found (404): {0}")]
    NotFound(String),

    #[error("rate limited (429), retry after {retry_after_secs:?}s")]
    RateLimited { retry_after_secs: Option<u64> },

    #[error("{}", http_status_message(*status, body))]
    HttpStatus { status: u16, body: String },

    #[error("network error: {0}")]
    Network(reqwest::Error),

    #[error("xml parse error: {0}")]
    Xml(#[from] roxmltree::Error),

    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("url parse error: {0}")]
    Url(#[from] url::ParseError),

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    #[error("oidc error: {0}")]
    Oidc(String),

    #[error("tus upload error: {0}")]
    Tus(String),

    #[error("keyring error: {0}")]
    Keyring(String),
}

pub type Result<T> = std::result::Result<T, ProtocolError>;

impl ProtocolError {
    /// Returns true if the error is transient and safe to retry with backoff.
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::Network(_) | Self::Locked | Self::RateLimited { .. } => true,
            // 507: server quota full, no use retrying every minute (growing delay instead,
            // like the official client).
            Self::HttpStatus { status, .. } => (*status >= 500 && *status != 507) || *status == 408,
            _ => false,
        }
    }
}

impl From<reqwest::Error> for ProtocolError {
    fn from(e: reqwest::Error) -> Self {
        // A connection that cannot be set up or stalls while HTTP/3 is in use (UDP blocked on
        // a new network...): every later request goes back to TCP, whoever made it (sync
        // pass, file opened from the Explorer, thumbnail).
        if (e.is_connect() || e.is_timeout()) && crate::disable_http3() {
            tracing::warn!("HTTP/3 transport failed ({e}): falling back to HTTP/2 over TCP");
        }
        ProtocolError::Network(e)
    }
}

fn http_status_message(status: u16, body: &str) -> String {
    match status {
        507 => "espace insuffisant sur le serveur (quota atteint)".into(),
        413 => "fichier trop volumineux pour le serveur".into(),
        _ => format!("unexpected HTTP status {status}: {body}"),
    }
}
