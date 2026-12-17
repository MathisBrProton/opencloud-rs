pub mod auth;
pub mod capabilities;
pub mod error;
pub mod graph;
pub mod recovery;
pub mod sse;
pub mod tus;
pub mod update;
pub mod webdav;

use std::sync::{OnceLock, RwLock};
use std::time::Duration;

pub use error::{ProtocolError, Result};

/// HTTP/3 client and the origin it serves, while HTTP/3 is in use.
static HTTP3: OnceLock<RwLock<Option<(String, reqwest::Client)>>> = OnceLock::new();

fn http3_lock() -> &'static RwLock<Option<(String, reqwest::Client)>> {
    HTTP3.get_or_init(|| RwLock::new(None))
}

fn extract_https_origin(raw_url: &str) -> Option<String> {
    let parsed = url::Url::parse(raw_url).ok()?;
    if parsed.scheme() != "https" {
        return None;
    }
    let host = parsed.host_str()?;
    match parsed.port() {
        Some(port) => Some(format!("https://{host}:{port}")),
        None => Some(format!("https://{host}")),
    }
}

/// True while data requests go over HTTP/3.
pub fn http3_active() -> bool {
    http3_lock().read().map(|g| g.is_some()).unwrap_or(false)
}

/// Stops using HTTP/3 (e.g. UDP blocked after a network change): every following data request
/// goes over the regular TCP client. Returns whether HTTP/3 was in use.
pub fn disable_http3() -> bool {
    http3_lock().write().map(|mut g| g.take().is_some()).unwrap_or(false)
}

pub trait AuthExt {
    fn oc_auth(self, token: &str) -> Self;
}

impl AuthExt for reqwest::RequestBuilder {
    fn oc_auth(self, token: &str) -> Self {
        if token.starts_with("Basic ") {
            self.header(reqwest::header::AUTHORIZATION, token)
        } else {
            self.bearer_auth(token)
        }
    }
}

/// Longest a bounded request (metadata, upload of one file or chunk) may take.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(300);

/// Test hook: overridden request/stall timeouts in milliseconds (0 = the constants above).
static TEST_REQUEST_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static TEST_STALL_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Shortens the request and stall timeouts, so that fault-injection tests run in seconds.
#[doc(hidden)]
pub fn set_timeouts_for_tests(request: Duration, stall: Duration) {
    use std::sync::atomic::Ordering::Relaxed;
    TEST_REQUEST_MS.store(request.as_millis() as u64, Relaxed);
    TEST_STALL_MS.store(stall.as_millis() as u64, Relaxed);
}

pub fn request_timeout() -> Duration {
    match TEST_REQUEST_MS.load(std::sync::atomic::Ordering::Relaxed) {
        0 => REQUEST_TIMEOUT,
        ms => Duration::from_millis(ms),
    }
}

pub fn stall_timeout() -> Duration {
    match TEST_STALL_MS.load(std::sync::atomic::Ordering::Relaxed) {
        0 => STALL_TIMEOUT,
        ms => Duration::from_millis(ms),
    }
}
/// Longest a download may stay without receiving any byte.
/// Bound for small control requests (OIDC, Graph, capabilities): an identity provider that
/// never answers must not hold the token refresh lock forever.
pub const CONTROL_TIMEOUT: Duration = Duration::from_secs(30);

/// True for a server-provided relative path that stays inside its space: no `.`/`..` or
/// empty segment, no backslash, drive prefix (`C:`) or NUL. Such a path from a hostile server
/// could otherwise be joined outside the synced folder. (Other names invalid on Windows are
/// reported to the user by the sync engine.)
pub fn is_safe_rel_path(rel: &str) -> bool {
    !rel.contains(['\\', '\0'])
        && rel.as_bytes().get(1) != Some(&b':')
        && rel.split('/').all(|seg| !seg.is_empty() && seg != "." && seg != "..")
}

/// True when `url` is https, or http on the loopback (local test servers).
pub fn is_secure_url(url: &str) -> bool {
    match url::Url::parse(url) {
        Ok(u) => {
            u.scheme() == "https"
                || (u.scheme() == "http"
                    && matches!(u.host_str(), Some("localhost" | "127.0.0.1" | "[::1]")))
        }
        Err(_) => false,
    }
}

/// True when both URLs have the same scheme, host and port.
pub fn same_origin(a: &str, b: &str) -> bool {
    match (url::Url::parse(a), url::Url::parse(b)) {
        (Ok(a), Ok(b)) => a.origin() == b.origin(),
        _ => false,
    }
}

pub const STALL_TIMEOUT: Duration = Duration::from_secs(60);

/// Bounded request: `apply_streaming_transport` plus a total timeout, so that a dead server
/// or connection never blocks a sync pass forever.
pub fn apply_data_transport(req: reqwest::RequestBuilder, url: &str) -> reqwest::RequestBuilder {
    apply_streaming_transport(req.timeout(request_timeout()), url)
}

/// Sends `req` over HTTP/3 when it targets the server HTTP/3 is active for, otherwise
/// unchanged over the regular (TCP, HTTP/2) client it was built from. No total timeout:
/// the caller bounds inactivity itself (large downloads).
pub fn apply_streaming_transport(req: reqwest::RequestBuilder, url: &str) -> reqwest::RequestBuilder {
    let h3 = http3_lock().read().ok().and_then(|g| {
        g.as_ref()
            .filter(|(origin, _)| extract_https_origin(url).as_deref() == Some(origin.as_str()))
            .map(|(_, client)| client.clone())
    });
    let Some(h3) = h3 else { return req };
    let (tcp, built) = req.build_split();
    match built {
        Ok(mut request) => {
            *request.version_mut() = reqwest::Version::HTTP_3;
            reqwest::RequestBuilder::from_parts(h3, request)
        }
        // Keep the build error: an empty URL fails at `send()` without touching the network.
        Err(_) => tcp.get(""),
    }
}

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
        .http3_congestion_bbr()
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
    let req = client.head(&url).version(reqwest::Version::HTTP_3);
    matches!(
        tokio::time::timeout(Duration::from_secs(2), req.send()).await,
        Ok(Ok(resp)) if resp.version() == reqwest::Version::HTTP_3
    )
}

/// Returns `(data_client, http3_active)`: uses HTTP/3 QUIC if reachable over UDP 443,
/// falling back transparently to HTTP/2 otherwise.
pub async fn build_best_data_client(server_url: &str) -> Result<(reqwest::Client, bool)> {
    disable_http3();
    if server_url.starts_with("https://") {
        if let Ok(h3) = build_http3_client() {
            if probe_http3_with_client(&h3, server_url).await {
                if let (Some(origin), Ok(mut g)) = (extract_https_origin(server_url), http3_lock().write()) {
                    *g = Some((origin, h3));
                }
            }
        }
    }
    Ok((build_http_client()?, http3_active()))
}

pub fn normalize_server_url(raw: &str) -> Result<String> {
    let mut parsed = url::Url::parse(raw.trim())?;
    parsed.set_query(None);
    parsed.set_fragment(None);
    let s = parsed.as_str().trim_end_matches('/').to_string();
    Ok(s)
}
