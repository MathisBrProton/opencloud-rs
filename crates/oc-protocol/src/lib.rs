pub mod auth;
pub mod capabilities;
pub mod error;
pub mod graph;
pub mod sse;
pub mod tus;
pub mod webdav;

use std::time::Duration;

pub use error::{ProtocolError, Result};

/// Builds a shared HTTP/2-capable reqwest client using pure-Rust TLS and native OS roots.
pub fn build_http_client() -> Result<reqwest::Client> {
    let client = reqwest::Client::builder()
        .user_agent(concat!("opencloud-rs/", env!("CARGO_PKG_VERSION")))
        .pool_max_idle_per_host(16)
        .pool_idle_timeout(Duration::from_secs(90))
        .http2_keep_alive_interval(Duration::from_secs(20))
        .http2_keep_alive_timeout(Duration::from_secs(10))
        .http2_keep_alive_while_idle(true)
        .connect_timeout(Duration::from_secs(15))
        .build()?;
    Ok(client)
}

/// Normalizes an OpenCloud server base URL by stripping trailing slashes.
pub fn normalize_server_url(raw: &str) -> Result<String> {
    let mut parsed = url::Url::parse(raw.trim())?;
    parsed.set_query(None);
    parsed.set_fragment(None);
    let s = parsed.as_str().trim_end_matches('/').to_string();
    Ok(s)
}
