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
    buf: String,
    event_type: Option<String>,
    data_lines: Vec<String>,
    last_id: Option<String>,
}

impl SseParser {
    pub fn feed(&mut self, bytes: &[u8]) -> Vec<SseEvent> {
        let chunk = String::from_utf8_lossy(bytes);
        self.buf.push_str(&chunk);

        let mut events = Vec::new();
        while let Some(pos) = self.buf.find('\n') {
            let mut line = self.buf[..pos].to_string();
            self.buf.drain(..=pos);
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
                "data" => self.data_lines.push(value.to_string()),
                "id" if !value.contains('\0') => self.last_id = Some(value.to_string()),
                _ => {}
            }
        }
        events
    }
}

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

        let res = stream_once(&http, &sse_url, &tokens, &tx, &status_tx, &cancel).await;
        let _ = status_tx.send(false);

        match res {
            Ok(()) => {
                // Clean stream end or cancellation; reset backoff.
                backoff_ms = 500;
            }
            Err(ProtocolError::Unauthorized) => {
                tracing::warn!("SSE unauthorized (401), refreshing OIDC token");
                if let Err(err) = tokens.force_refresh().await {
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
    tokens: &TokenManager,
    tx: &mpsc::Sender<RemoteHint>,
    status_tx: &tokio::sync::watch::Sender<bool>,
    cancel: &CancellationToken,
) -> Result<()> {
    let token = tokens.access_token().await?;
    let resp = http
        .get(sse_url)
        .bearer_auth(&token)
        .header("Accept", "text/event-stream")
        .header("Cache-Control", "no-cache")
        .send()
        .await?;

    let status = resp.status().as_u16();
    if status == 401 {
        return Err(ProtocolError::Unauthorized);
    }
    if !(200..300).contains(&status) {
        let body = resp.text().await.unwrap_or_default();
        return Err(ProtocolError::HttpStatus { status, body });
    }

    let _ = status_tx.send(true);
    tracing::info!("connected to OpenCloud real-time SSE stream");

    let mut stream = resp.bytes_stream();
    let mut parser = SseParser::default();

    loop {
        tokio::select! {
            _ = cancel.cancelled() => return Ok(()),
            next = stream.next() => {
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
}
