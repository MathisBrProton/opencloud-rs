use crate::AuthExt;
use futures_util::StreamExt;
use serde::Deserialize;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::auth::TokenManager;
use crate::{normalize_server_url, ProtocolError, Result};

/// Exact authenticated SSE route on OpenCloud (distinct from `/sse` SPA HTML).
pub const OPENCLOUD_SSE_PATH: &str = "/ocs/v2.php/apps/notifications/api/v1/notifications/sse";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseEvent {
    pub event: String,
    pub data: String,
    pub id: Option<String>,
}

/// Hint emitted to the sync engine whenever OpenCloud pushes a change event over SSE.
#[derive(Debug, Clone)]
pub struct RemoteHint {
    pub event_type: String,
    pub space_id: Option<String>,
    pub item_id: Option<String>,
    pub parent_item_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawClientLogPayload {
    #[serde(default, alias = "type")]
    event_type: Option<String>,
    #[serde(default, alias = "spaceid", alias = "spaceId")]
    space_id: Option<String>,
    #[serde(default, alias = "itemid", alias = "itemId", alias = "resourceId")]
    item_id: Option<String>,
    #[serde(default, alias = "parentitemid", alias = "parentItemId")]
    parent_item_id: Option<String>,
}

impl RemoteHint {
    pub fn from_sse_event(ev: &SseEvent) -> Self {
        if let Ok(parsed) = serde_json::from_str::<RawClientLogPayload>(&ev.data) {
            return Self {
                event_type: parsed.event_type.unwrap_or_else(|| ev.event.clone()),
                space_id: parsed.space_id,
                item_id: parsed.item_id,
                parent_item_id: parsed.parent_item_id,
            };
        }
        Self {
            event_type: ev.event.clone(),
            space_id: None,
            item_id: None,
            parent_item_id: None,
        }
    }
}

/// Incremental line-buffered SSE wire-format parser (`\n` and `\r\n`, comments, multiline `data:`).
#[derive(Default)]
pub struct SseParser {
    /// Raw bytes of the current incomplete line: decoded only once complete, so a UTF-8
    /// character split across two network chunks is not mangled.
    buf: Vec<u8>,
    event_type: Option<String>,
    data_lines: Vec<String>,
    last_id: Option<String>,
}

impl SseParser {
    pub fn feed(&mut self, bytes: &[u8]) -> Vec<SseEvent> {
        self.buf.extend_from_slice(bytes);

        let mut events = Vec::new();
        while let Some(pos) = self.buf.iter().position(|b| *b == b'\n') {
            let raw: Vec<u8> = self.buf.drain(..=pos).collect();
            let mut line = String::from_utf8_lossy(&raw[..pos]).into_owned();
            if line.ends_with('\r') {
                line.pop();
            }

            if line.is_empty() {
                if !self.data_lines.is_empty() || self.event_type.is_some() {
                    let ev = SseEvent {
                        event: self
                            .event_type
                            .take()
                            .unwrap_or_else(|| "message".to_string()),
                        data: self.data_lines.join("\n"),
                        id: self.last_id.clone(),
                    };
                    self.data_lines.clear();
                    events.push(ev);
                }
                continue;
            }

            if line.starts_with(':') {
                // Keepalive comment frame; ignore.
                continue;
            }

            let (field, value) = match line.split_once(':') {
                Some((f, v)) => (f, v.strip_prefix(' ').unwrap_or(v)),
                None => (line.as_str(), ""),
            };

            match field {
                "event" => self.event_type = Some(value.to_string()),
                "data" => {
                    if self.data_lines.len() < 4096
                        && self.data_lines.iter().map(String::len).sum::<usize>() < MAX_EVENT_BYTES
                    {
                        self.data_lines.push(value.to_string());
                    }
                }
                "id" if !value.contains('\0') => self.last_id = Some(value.to_string()),
                _ => {}
            }
        }
        // A server never ending its line must not grow the buffer forever.
        if self.buf.len() > MAX_EVENT_BYTES {
            self.buf.clear();
        }
        events
    }
}

/// A stream silent for that long is considered dead and reconnected.
const SSE_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);

/// Upper bound for one SSE line or event payload kept in memory.
const MAX_EVENT_BYTES: usize = 1024 * 1024;

/// Connects to OpenCloud's `/ocs/v2.php/apps/notifications/api/v1/notifications/sse` stream
/// and forwards parsed `RemoteHint`s with automatic token refresh and jittered exponential backoff.
pub async fn run_sse_loop(
    http: reqwest::Client,
    server_url: String,
    tokens: TokenManager,
    tx: mpsc::Sender<RemoteHint>,
    status_tx: tokio::sync::watch::Sender<bool>,
    cancel: CancellationToken,
) {
    let base = match normalize_server_url(&server_url) {
        Ok(b) => b,
        Err(err) => {
            tracing::error!("invalid server URL for SSE: {err}");
            return;
        }
    };
    let sse_url = format!("{base}{OPENCLOUD_SSE_PATH}");
    let mut backoff_ms: u64 = 500;

    loop {
        if cancel.is_cancelled() {
            let _ = status_tx.send(false);
            return;
        }

        let token = match tokens.access_token().await {
            Ok(t) => t,
            Err(err) => {
                tracing::warn!("SSE: no usable token ({err})");
                String::new()
            }
        };
        let started = std::time::Instant::now();
        let res = stream_once(&http, &sse_url, &token, &tx, &status_tx, &cancel).await;
        let _ = status_tx.send(false);

        match res {
            Ok(()) => {
                // Reset the backoff only after a stream that really lived: a server (or
                // captive portal) closing at once must not be hammered twice a second.
                if started.elapsed() > std::time::Duration::from_secs(30) {
                    backoff_ms = 500;
                }
            }
            Err(ProtocolError::Unauthorized) => {
                tracing::warn!("SSE unauthorized (401), refreshing OIDC token");
                if let Err(err) = tokens.refresh_rejected(&token).await {
                    tracing::error!("SSE token refresh failed: {err}");
                }
            }
            Err(err) => {
                tracing::warn!("SSE disconnected ({err}); reconnecting in {backoff_ms}ms");
            }
        }

        tokio::select! {
            _ = cancel.cancelled() => return,
            _ = tokio::time::sleep(tokio::time::Duration::from_millis(backoff_ms)) => {}
        }
        backoff_ms = (backoff_ms * 2).min(30_000);
    }
}

async fn stream_once(
    http: &reqwest::Client,
    sse_url: &str,
    token: &str,
    tx: &mpsc::Sender<RemoteHint>,
    status_tx: &tokio::sync::watch::Sender<bool>,
    cancel: &CancellationToken,
) -> Result<()> {
    let send = http
        .get(sse_url)
        .oc_auth(token)
        .header("Accept", "text/event-stream")
        .header("Cache-Control", "no-cache")
        .timeout(SSE_IDLE_TIMEOUT) // Bounds the connection setup; body reads below.
        .send();
    let resp = tokio::select! {
        _ = cancel.cancelled() => return Ok(()),
        r = tokio::time::timeout(crate::CONTROL_TIMEOUT, send) => match r {
            Ok(r) => r?,
            Err(_) => return Err(ProtocolError::HttpStatus { status: 408, body: "SSE connect timeout".into() }),
        },
    };

    let status = resp.status().as_u16();
    if status == 401 {
        return Err(ProtocolError::Unauthorized);
    }
    if !(200..300).contains(&status) {
        let body = resp.text().await.unwrap_or_default();
        return Err(ProtocolError::HttpStatus { status, body });
    }

    let is_sse = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.to_ascii_lowercase().starts_with("text/event-stream"));
    if !is_sse {
        return Err(ProtocolError::HttpStatus { status, body: "not an event stream".into() });
    }

    let _ = status_tx.send(true);
    tracing::info!("connected to OpenCloud real-time SSE stream");

    let mut stream = resp.bytes_stream();
    let mut parser = SseParser::default();

    loop {
        tokio::select! {
            _ = cancel.cancelled() => return Ok(()),
            next = tokio::time::timeout(SSE_IDLE_TIMEOUT, stream.next()) => {
                let Ok(next) = next else {
                    // Silent for too long: the connection is probably dead, reconnect.
                    return Err(ProtocolError::HttpStatus { status: 408, body: "SSE idle timeout".into() });
                };
                match next {
                    Some(Ok(bytes)) => {
                        for ev in parser.feed(&bytes) {
                            let hint = RemoteHint::from_sse_event(&ev);
                            if tx.send(hint).await.is_err() {
                                return Ok(());
                            }
                        }
                    }
                    Some(Err(err)) => return Err(ProtocolError::Network(err)),
                    None => return Ok(()),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_sse_keepalives_and_multiline_events() {
        let mut parser = SseParser::default();
        let part1 = b":keepalive\r\n\r\nevent: clientlog-notification\r\ndata: {\"type\":\"file-touched\",";
        let part2 = b"\"spaceid\":\"sp1\",\"itemid\":\"it2\"}\r\n\r\n";

        assert!(parser.feed(part1).is_empty());
        let events = parser.feed(part2);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event, "clientlog-notification");
        let hint = RemoteHint::from_sse_event(&events[0]);
        assert_eq!(hint.event_type, "file-touched");
        assert_eq!(hint.space_id.as_deref(), Some("sp1"));
        assert_eq!(hint.item_id.as_deref(), Some("it2"));
    }

    #[test]
    fn utf8_character_split_across_chunks_is_kept_and_buffer_is_bounded() {
        let mut parser = SseParser::default();
        let msg = "data: {\"name\":\"Été.txt\"}\n\n".as_bytes();
        let cut = msg.iter().position(|b| *b >= 0x80).unwrap() + 1; // inside 'É'
        assert!(parser.feed(&msg[..cut]).is_empty());
        let events = parser.feed(&msg[cut..]);
        assert_eq!(events[0].data, "{\"name\":\"Été.txt\"}");

        parser.feed(&vec![b'x'; 2 * MAX_EVENT_BYTES]);
        assert!(parser.buf.len() <= MAX_EVENT_BYTES);
    }
}
