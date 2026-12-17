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
        .pool_max_idle_per_host(2)
        .pool_idle_timeout(Duration::from_secs(30))
        .http2_keep_alive_interval(Duration::from_secs(20))
        .http2_keep_alive_timeout(Duration::from_secs(10))
        .http2_keep_alive_while_idle(true)
        .connect_timeout(Duration::from_secs(15))
        .build()?;
    Ok(client)
}

/// Builds an HTTP/3 (QUIC) client for high-speed WebDAV/TUS data transfers.
pub fn build_http3_client() -> Result<reqwest::Client> {
    let client = reqwest::Client::builder()
        .user_agent(concat!("opencloud-rs/", env!("CARGO_PKG_VERSION")))
        .http3_prior_knowledge()
        .http3_max_idle_timeout(Duration::from_secs(30))
        .tls_early_data(true)
        .connect_timeout(Duration::from_secs(5))
        .build()?;
    Ok(client)
}

/// Probes whether `server_url` is reachable over HTTP/3 (QUIC / UDP 443).
pub async fn probe_http3(server_url: &str) -> bool {
    if !server_url.starts_with("https://") {
        return false;
    }
    let Ok(client) = build_http3_client() else {
        return false;
    };
    probe_http3_with_client(&client, server_url).await
}

async fn probe_http3_with_client(client: &reqwest::Client, server_url: &str) -> bool {
    let base = server_url.trim_end_matches('/');
    let url = format!("{base}/status.php");
    matches!(
        tokio::time::timeout(Duration::from_secs(2), client.head(&url).send()).await,
        Ok(Ok(resp)) if resp.version() == reqwest::Version::HTTP_3
    )
}

/// Returns `(data_client, http3_active)`: uses HTTP/3 QUIC if reachable over UDP 443,
/// falling back transparently to HTTP/2 otherwise.
pub async fn build_best_data_client(server_url: &str) -> Result<(reqwest::Client, bool)> {
    if server_url.starts_with("https://") {
        if let Ok(h3) = build_http3_client() {
            if probe_http3_with_client(&h3, server_url).await {
                return Ok((h3, true));
            }
        }
    }
    Ok((build_http_client()?, false))
}

/// Normalizes an OpenCloud server base URL by stripping trailing slashes.
pub fn normalize_server_url(raw: &str) -> Result<String> {
    let mut parsed = url::Url::parse(raw.trim())?;
    parsed.set_query(None);
    parsed.set_fragment(None);
    let s = parsed.as_str().trim_end_matches('/').to_string();
    Ok(s)
}
