use std::collections::HashMap;
use std::sync::Arc;

use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use base64::Engine;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::sync::{Mutex, RwLock};
use url::Url;

use crate::{normalize_server_url, ProtocolError, Result};

const KEYRING_SERVICE: &str = "opencloud-rs";
const DEFAULT_CLIENT_ID: &str = "OpenCloudDesktop";
const DEFAULT_SCOPES: &[&str] = &["openid", "profile", "email", "offline_access"];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebFingerInfo {
    pub client_id: String,
    pub scopes: Vec<String>,
    pub issuer: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OidcEndpoints {
    pub issuer: String,
    pub authorization_endpoint: String,
    pub token_endpoint: String,
    pub userinfo_endpoint: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TokenSet {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub expires_at_unix: i64,
    pub token_endpoint: String,
    pub client_id: String,
}

impl TokenSet {
    /// Returns true when the token is expired or within 60 seconds of expiry.
    pub fn needs_refresh(&self) -> bool {
        let now = chrono::Utc::now().timestamp();
        self.expires_at_unix <= now + 60
    }
}

#[derive(Debug, Deserialize)]
struct RawWebFinger {
    #[serde(default)]
    properties: HashMap<String, serde_json::Value>,
    #[serde(default)]
    links: Vec<RawWebFingerLink>,
}

#[derive(Debug, Deserialize)]
struct RawWebFingerLink {
    rel: String,
    href: String,
}

#[derive(Debug, Deserialize)]
struct RawOidcConfig {
    issuer: String,
    authorization_endpoint: String,
    token_endpoint: String,
    #[serde(default)]
    userinfo_endpoint: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawTokenResponse {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default = "default_expires_in")]
    expires_in: i64,
}

fn default_expires_in() -> i64 {
    3600
}

pub fn parse_webfinger_json(server_url: &str, json: &str) -> Result<WebFingerInfo> {
    let raw: RawWebFinger = serde_json::from_str(json)?;
    let client_id = raw
        .properties
        .get("http://opencloud.eu/ns/oidc/client_id")
        .and_then(|v| v.as_str())
        .map(ToString::to_string)
        .unwrap_or_else(|| DEFAULT_CLIENT_ID.to_string());

    let scopes = raw
        .properties
        .get("http://opencloud.eu/ns/oidc/scopes")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_str().map(ToString::to_string))
                .collect::<Vec<_>>()
        })
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| DEFAULT_SCOPES.iter().map(|s| s.to_string()).collect());

    let issuer = raw
        .links
        .into_iter()
        .find(|l| l.rel == "http://openid.net/specs/connect/1.0/issuer")
        .map(|l| l.href.trim_end_matches('/').to_string())
        .unwrap_or_else(|| server_url.trim_end_matches('/').to_string());

    Ok(WebFingerInfo {
        client_id,
        scopes,
        issuer,
    })
}

pub async fn discover_webfinger(http: &reqwest::Client, server_url: &str) -> Result<WebFingerInfo> {
    let base = normalize_server_url(server_url)?;
    let mut url = Url::parse(&format!("{base}/.well-known/webfinger"))?;
    url.query_pairs_mut()
        .append_pair("resource", &base)
        .append_pair("platform", "desktop");

    let resp = http.get(url).send().await?;
    let status = resp.status();
    let text = resp.text().await?;
    if !status.is_success() {
        return Err(ProtocolError::HttpStatus {
            status: status.as_u16(),
            body: text,
        });
    }
    parse_webfinger_json(&base, &text)
}

pub async fn discover_oidc(http: &reqwest::Client, issuer_url: &str) -> Result<OidcEndpoints> {
    let base = normalize_server_url(issuer_url)?;
    let url = format!("{base}/.well-known/openid-configuration");
    let resp = http.get(url).send().await?;
    let status = resp.status();
    let text = resp.text().await?;
    if !status.is_success() {
        return Err(ProtocolError::HttpStatus {
            status: status.as_u16(),
            body: text,
        });
    }
    let raw: RawOidcConfig = serde_json::from_str(&text)?;
    Ok(OidcEndpoints {
        issuer: raw.issuer,
        authorization_endpoint: raw.authorization_endpoint,
        token_endpoint: raw.token_endpoint,
        userinfo_endpoint: raw.userinfo_endpoint,
    })
}

/// PKCE S256 verifier + challenge pair.
pub struct PkcePair {
    pub verifier: String,
    pub challenge: String,
}

pub fn generate_pkce() -> PkcePair {
    let mut bytes = [0u8; 48];
    rand::rng().fill_bytes(&mut bytes);
    let verifier = URL_SAFE_NO_PAD.encode(bytes);
    let digest = Sha256::digest(verifier.as_bytes());
    let challenge = URL_SAFE_NO_PAD.encode(digest);
    PkcePair {
        verifier,
        challenge,
    }
}

fn generate_state() -> String {
    let mut bytes = [0u8; 24];
    rand::rng().fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

/// Runs an interactive OIDC Authorization Code + PKCE login via the system browser and loopback listener.
pub async fn login_interactive(http: &reqwest::Client, server_url: &str) -> Result<TokenSet> {
    let base = normalize_server_url(server_url)?;
    let wf = discover_webfinger(http, &base).await?;
    let oidc = discover_oidc(http, &wf.issuer).await?;

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let redirect_uri = format!("http://127.0.0.1:{port}");

    let pkce = generate_pkce();
    let state = generate_state();
    let scope_str = wf.scopes.join(" ");

    let mut auth_url = Url::parse(&oidc.authorization_endpoint)?;
    auth_url
        .query_pairs_mut()
        .append_pair("response_type", "code")
        .append_pair("client_id", &wf.client_id)
        .append_pair("redirect_uri", &redirect_uri)
        .append_pair("scope", &scope_str)
        .append_pair("state", &state)
        .append_pair("code_challenge", &pkce.challenge)
        .append_pair("code_challenge_method", "S256");

    tracing::info!("opening browser for OIDC login at {}", oidc.issuer);
    if let Err(err) = open::that(auth_url.as_str()) {
        tracing::warn!("could not open browser automatically ({err}); open URL manually: {auth_url}");
    }

    let code = await_loopback_code(listener, &state).await?;

    let resp = http
        .post(&oidc.token_endpoint)
        .form(&[
            ("grant_type", "authorization_code"),
            ("code", code.as_str()),
            ("redirect_uri", redirect_uri.as_str()),
            ("client_id", wf.client_id.as_str()),
            ("code_verifier", pkce.verifier.as_str()),
        ])
        .send()
        .await?;

    let status = resp.status();
    let text = resp.text().await?;
    if !status.is_success() {
        return Err(ProtocolError::Oidc(format!(
            "token exchange failed ({status}): {text}"
        )));
    }

    let tok: RawTokenResponse = serde_json::from_str(&text)?;
    let expires_at_unix = chrono::Utc::now().timestamp() + tok.expires_in;
    Ok(TokenSet {
        access_token: tok.access_token,
        refresh_token: tok.refresh_token,
        expires_at_unix,
        token_endpoint: oidc.token_endpoint,
        client_id: wf.client_id,
    })
}

async fn await_loopback_code(listener: TcpListener, expected_state: &str) -> Result<String> {
    let timeout = tokio::time::Duration::from_secs(180);
    let accept_fut = async {
        loop {
            let (mut stream, _) = listener.accept().await?;
            let (reader, mut writer) = stream.split();
            let mut buf_reader = BufReader::new(reader);
            let mut request_line = String::new();
            buf_reader.read_line(&mut request_line).await?;

            let target = request_line
                .split_whitespace()
                .nth(1)
                .unwrap_or("/")
                .to_string();

            if target.starts_with("/favicon") {
                let _ = writer
                    .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n")
                    .await;
                continue;
            }

            let url = Url::parse(&format!("http://127.0.0.1{target}"))?;
            let params: HashMap<String, String> = url.query_pairs().into_owned().collect();

            if let Some(err) = params.get("error") {
                let desc = params.get("error_description").cloned().unwrap_or_default();
                let body = "<html><body><h2>Login failed</h2><p>You can close this tab.</p></body></html>";
                let resp = format!(
                    "HTTP/1.1 400 Bad Request\r\nContent-Type: text/html\r\nContent-Length: {}\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = writer.write_all(resp.as_bytes()).await;
                return Err(ProtocolError::Oidc(format!("{err}: {desc}")));
            }

            let got_state = params.get("state").map(String::as_str).unwrap_or("");
            if got_state != expected_state {
                return Err(ProtocolError::Oidc("OIDC state mismatch".to_string()));
            }

            let code = params
                .get("code")
                .cloned()
                .ok_or_else(|| ProtocolError::Oidc("missing authorization code".to_string()))?;

            let body = "<html><body><h2>opencloud-rs connected</h2><p>Authentication succeeded. You can close this window.</p></body></html>";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = writer.write_all(resp.as_bytes()).await;
            return Ok(code);
        }
    };

    tokio::time::timeout(timeout, accept_fut)
        .await
        .map_err(|_| ProtocolError::Oidc("login timed out after 180s".to_string()))?
}

const KEYRING_CHUNK_CHARS: usize = 900;

fn encode_token_chunks(tokens: &TokenSet) -> Result<Vec<String>> {
    let json = serde_json::to_string(tokens)?;
    let b64 = STANDARD.encode(json.as_bytes());
    let chunks = b64
        .as_bytes()
        .chunks(KEYRING_CHUNK_CHARS)
        .map(|c| String::from_utf8(c.to_vec()).expect("base64 is valid ASCII"))
        .collect();
    Ok(chunks)
}

fn decode_token_chunks(chunks: &[String]) -> Result<TokenSet> {
    let joined: String = chunks.concat();
    let json_bytes = STANDARD
        .decode(joined.as_bytes())
        .map_err(|e| ProtocolError::Keyring(format!("invalid base64 token chunks: {e}")))?;
    let tokens: TokenSet = serde_json::from_slice(&json_bytes)?;
    Ok(tokens)
}

/// Persists token sets securely in the OS keyring, chunked to stay well under
/// Windows Credential Manager's 2560-byte (`CRED_MAX_CREDENTIAL_BLOB_SIZE`) limit.
pub fn save_tokens_to_keyring(server_url: &str, tokens: &TokenSet) -> Result<()> {
    let key = normalize_server_url(server_url)?;
    let chunks = encode_token_chunks(tokens)?;

    for (idx, chunk) in chunks.iter().enumerate() {
        let part_key = format!("{key}#part{idx}");
        let entry = keyring::Entry::new(KEYRING_SERVICE, &part_key)
            .map_err(|e| ProtocolError::Keyring(e.to_string()))?;
        entry
            .set_password(chunk)
            .map_err(|e| ProtocolError::Keyring(e.to_string()))?;
    }

    let manifest = format!("v2:{}", chunks.len());
    let manifest_entry =
        keyring::Entry::new(KEYRING_SERVICE, &key).map_err(|e| ProtocolError::Keyring(e.to_string()))?;
    manifest_entry
        .set_password(&manifest)
        .map_err(|e| ProtocolError::Keyring(e.to_string()))?;

    // Best-effort cleanup of any stale trailing chunks from a previous longer token.
    for idx in chunks.len()..(chunks.len() + 4) {
        let part_key = format!("{key}#part{idx}");
        if let Ok(entry) = keyring::Entry::new(KEYRING_SERVICE, &part_key) {
            let _ = entry.delete_credential();
        }
    }
    Ok(())
}

pub fn load_tokens_from_keyring(server_url: &str) -> Result<TokenSet> {
    let key = normalize_server_url(server_url)?;
    let entry =
        keyring::Entry::new(KEYRING_SERVICE, &key).map_err(|e| ProtocolError::Keyring(e.to_string()))?;
    let raw = entry
        .get_password()
        .map_err(|e| ProtocolError::Keyring(e.to_string()))?;

    if let Some(count_str) = raw.strip_prefix("v2:") {
        let count: usize = count_str
            .trim()
            .parse()
            .map_err(|_| ProtocolError::Keyring("corrupt v2 token manifest".into()))?;
        let mut chunks = Vec::with_capacity(count);
        for idx in 0..count {
            let part_key = format!("{key}#part{idx}");
            let part_entry = keyring::Entry::new(KEYRING_SERVICE, &part_key)
                .map_err(|e| ProtocolError::Keyring(e.to_string()))?;
            let part = part_entry
                .get_password()
                .map_err(|e| ProtocolError::Keyring(e.to_string()))?;
            chunks.push(part);
        }
        return decode_token_chunks(&chunks);
    }

    let tokens: TokenSet = serde_json::from_str(&raw)?;
    Ok(tokens)
}

/// Thread-safe, refresh-coalescing token manager for long-running daemons.
#[derive(Clone)]
pub struct TokenManager {
    http: reqwest::Client,
    server_url: String,
    persist_keyring: bool,
    tokens: Arc<RwLock<TokenSet>>,
    refresh_gate: Arc<Mutex<()>>,
}

impl TokenManager {
    pub fn new(http: reqwest::Client, server_url: impl Into<String>, tokens: TokenSet, persist_keyring: bool) -> Self {
        Self {
            http,
            server_url: server_url.into(),
            persist_keyring,
            tokens: Arc::new(RwLock::new(tokens)),
            refresh_gate: Arc::new(Mutex::new(())),
        }
    }

    pub fn from_keyring(http: reqwest::Client, server_url: &str) -> Result<Self> {
        let base = normalize_server_url(server_url)?;
        let tokens = load_tokens_from_keyring(&base)?;
        Ok(Self::new(http, base, tokens, true))
    }

    /// Returns a valid access token, refreshing proactively if near expiry.
    pub async fn access_token(&self) -> Result<String> {
        {
            let guard = self.tokens.read().await;
            if !guard.needs_refresh() {
                return Ok(guard.access_token.clone());
            }
        }
        self.force_refresh().await
    }

    /// Forces a token refresh (serialized across tasks to prevent refresh-token rotation races).
    pub async fn force_refresh(&self) -> Result<String> {
        let _gate = self.refresh_gate.lock().await;
        // Double-check after acquiring lock in case another task just refreshed.
        {
            let guard = self.tokens.read().await;
            if !guard.needs_refresh() {
                return Ok(guard.access_token.clone());
            }
        }

        let current = self.tokens.read().await.clone();
        let refresh_tok = current
            .refresh_token
            .as_deref()
            .ok_or(ProtocolError::Unauthorized)?;

        let resp = self
            .http
            .post(&current.token_endpoint)
            .form(&[
                ("grant_type", "refresh_token"),
                ("refresh_token", refresh_tok),
                ("client_id", current.client_id.as_str()),
            ])
            .send()
            .await?;

        let status = resp.status();
        let text = resp.text().await?;
        if status.as_u16() == 400 || status.as_u16() == 401 {
            return Err(ProtocolError::Unauthorized);
        }
        if !status.is_success() {
            return Err(ProtocolError::Oidc(format!(
                "refresh failed ({status}): {text}"
            )));
        }

        let raw: RawTokenResponse = serde_json::from_str(&text)?;
        let updated = TokenSet {
            access_token: raw.access_token.clone(),
            refresh_token: raw.refresh_token.or(current.refresh_token),
            expires_at_unix: chrono::Utc::now().timestamp() + raw.expires_in,
            token_endpoint: current.token_endpoint,
            client_id: current.client_id,
        };

        if self.persist_keyring {
            if let Err(err) = save_tokens_to_keyring(&self.server_url, &updated) {
                tracing::warn!("failed to persist refreshed token to keyring: {err}");
            }
        }

        *self.tokens.write().await = updated;
        Ok(raw.access_token)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_live_webfinger_fixture() {
        let json = r#"{
            "subject": "https://cloud.example.org",
            "properties": {
                "http://opencloud.eu/ns/oidc/client_id": "OpenCloudDesktop",
                "http://opencloud.eu/ns/oidc/scopes": ["openid", "profile", "email", "offline_access"]
            },
            "links": [
                {"rel": "http://openid.net/specs/connect/1.0/issuer", "href": "https://cloud.example.org"}
            ]
        }"#;
        let wf = parse_webfinger_json("https://cloud.example.org", json).unwrap();
        assert_eq!(wf.client_id, "OpenCloudDesktop");
        assert_eq!(wf.scopes.len(), 4);
        assert_eq!(wf.issuer, "https://cloud.example.org");
    }

    #[test]
    fn pkce_s256_is_valid() {
        let pkce = generate_pkce();
        assert!(!pkce.verifier.is_empty());
        assert!(!pkce.challenge.contains('='));
        assert_ne!(pkce.verifier, pkce.challenge);
    }

    #[test]
    fn chunks_and_reassembles_large_jwt_tokens_under_windows_limit() {
        let large = TokenSet {
            access_token: "a".repeat(3000),
            refresh_token: Some("r".repeat(3000)),
            expires_at_unix: 1_800_000_000,
            token_endpoint: "https://cloud.example.org/konnect/v1/token".into(),
            client_id: "OpenCloudDesktop".into(),
        };
        let chunks = encode_token_chunks(&large).unwrap();
        assert!(chunks.len() > 4);
        for c in &chunks {
            assert!(c.len() <= KEYRING_CHUNK_CHARS);
            // Each ASCII char is 2 UTF-16 bytes; 900 * 2 = 1800 <= 2560
            assert!(c.len() * 2 <= 2560);
        }
        let decoded = decode_token_chunks(&chunks).unwrap();
        assert_eq!(decoded.access_token, large.access_token);
        assert_eq!(decoded.refresh_token, large.refresh_token);
        assert_eq!(decoded.expires_at_unix, large.expires_at_unix);
    }
}
