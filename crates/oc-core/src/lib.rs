pub mod activity;
pub mod backend;
pub mod config;
pub mod conflict;
pub mod db;
pub mod engine;
pub mod ignore;
pub mod ipc_types;
pub mod alerts;
pub mod planner;
pub mod watcher;
pub mod win_integration;

use thiserror::Error;

#[derive(Debug, Error)]
pub enum CoreError {
    #[error("protocol error: {0}")]
    Protocol(#[from] oc_protocol::ProtocolError),

    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    #[error("toml serialize error: {0}")]
    TomlSer(#[from] toml::ser::Error),

    #[error("toml deserialize error: {0}")]
    TomlDe(#[from] toml::de::Error),

    #[error("watcher error: {0}")]
    Notify(#[from] notify::Error),

    #[error("vfs error: {0}")]
    Vfs(String),

    /// A local condition that should clear soon (file in use, changed meanwhile, disk full):
    /// retried after a short delay, never left waiting for hours.
    #[error("{0}")]
    Retry(String),
}

pub type Result<T> = std::result::Result<T, CoreError>;

impl CoreError {
    /// Errors that make the rest of the pass pointless: authentication refused, server
    /// unreachable, local journal broken. Anything else only concerns one item.
    pub fn is_fatal(&self) -> bool {
        match self {
            Self::Protocol(oc_protocol::ProtocolError::Unauthorized) => true,
            Self::Protocol(oc_protocol::ProtocolError::Network(e)) => e.is_connect(),
            Self::Sqlite(_) => true,
            _ => false,
        }
    }

    /// Server-side conditions that clear by themselves (busy, locked, still processing).
    pub fn is_transient(&self) -> bool {
        match self {
            Self::Protocol(p) => {
                p.is_retryable()
                    || matches!(p, oc_protocol::ProtocolError::HttpStatus { status: 425, .. })
            }
            Self::Retry(_) => true,
            // File opened by another program (Office...): retried every minute at most, so the
            // change goes out soon after the program releases it.
            Self::Io(e) => matches!(e.raw_os_error(), Some(32 | 33)),
            _ => false,
        }
    }
}
