use crate::AuthExt;
use serde::{Deserialize, Serialize};

use crate::{normalize_server_url, ProtocolError, Result};

/// Subset of OpenCloud `/ocs/v1.php/cloud/capabilities?format=json` relevant to sync.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerCapabilities {
    pub product_name: String,
    pub product_version: String,
    pub support_sse: bool,
    pub poll_interval_secs: u64,
    pub webdav_root: String,
    pub preferred_checksum: Option<String>,
    pub tus_version: Option<String>,
    pub tus_max_chunk_size: u64,
    pub spaces_enabled: bool,
}

impl Default for ServerCapabilities {
    fn default() -> Self {
        Self {
            product_name: "OpenCloud".to_string(),
            product_version: String::new(),
            support_sse: true,
            poll_interval_secs: 60,
            webdav_root: "remote.php/webdav".to_string(),
            preferred_checksum: Some("sha1".to_string()),
            tus_version: Some("1.0.0".to_string()),
            tus_max_chunk_size: 10_000_000,
            spaces_enabled: true,
        }
    }
}

#[derive(Debug, Deserialize)]
struct CapabilitiesEnvelope {
    ocs: OcsWrapper,
}

#[derive(Debug, Deserialize)]
struct OcsWrapper {
    data: OcsData,
}

#[derive(Debug, Deserialize)]
struct OcsData {
    capabilities: RawCapabilities,
}

#[derive(Debug, Deserialize)]
struct RawCapabilities {
    #[serde(default)]
    core: RawCore,
    #[serde(default)]
    checksums: RawChecksums,
    #[serde(default)]
    files: RawFiles,
    #[serde(default)]
    spaces: RawSpaces,
}

#[derive(Debug, Default, Deserialize)]
struct RawCore {
    #[serde(default)]
    pollinterval: Option<u64>,
    #[serde(rename = "webdav-root", default)]
    webdav_root: Option<String>,
    #[serde(rename = "support-sse", default)]
    support_sse: Option<bool>,
    #[serde(default)]
    status: RawStatus,
}

#[derive(Debug, Default, Deserialize)]
struct RawStatus {
    #[serde(default)]
    productname: Option<String>,
    #[serde(default)]
    productversion: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct RawChecksums {
    #[serde(rename = "preferredUploadType", default)]
    preferred_upload_type: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct RawFiles {
    #[serde(default)]
    tus_support: Option<RawTusSupport>,
}

#[derive(Debug, Default, Deserialize)]
struct RawTusSupport {
    #[serde(default)]
    version: Option<String>,
    #[serde(default)]
    max_chunk_size: Option<u64>,
}

#[derive(Debug, Default, Deserialize)]
struct RawSpaces {
    #[serde(default)]
    enabled: Option<bool>,
}

/// Parses JSON bytes from `/ocs/v1.php/cloud/capabilities?format=json`.
pub fn parse_capabilities_json(json: &str) -> Result<ServerCapabilities> {
    let env: CapabilitiesEnvelope = serde_json::from_str(json)?;
    let raw = env.ocs.data.capabilities;
    Ok(ServerCapabilities {
        product_name: raw
            .core
            .status
            .productname
            .unwrap_or_else(|| "OpenCloud".to_string()),
        product_version: raw.core.status.productversion.unwrap_or_default(),
        support_sse: raw.core.support_sse.unwrap_or(false),
        poll_interval_secs: raw.core.pollinterval.unwrap_or(60),
        webdav_root: raw
            .core
            .webdav_root
            .unwrap_or_else(|| "remote.php/webdav".to_string()),
        preferred_checksum: raw.checksums.preferred_upload_type,
        tus_version: raw.files.tus_support.as_ref().and_then(|t| t.version.clone()),
        tus_max_chunk_size: raw
            .files
            .tus_support
            .and_then(|t| t.max_chunk_size)
            .unwrap_or(10_000_000),
        spaces_enabled: raw.spaces.enabled.unwrap_or(true),
    })
}

/// Fetches server capabilities from OpenCloud (works unauthenticated on most instances, or with optional Bearer token).
pub async fn fetch_capabilities(
    http: &reqwest::Client,
    server_url: &str,
    bearer_token: Option<&str>,
) -> Result<ServerCapabilities> {
    let base = normalize_server_url(server_url)?;
    let url = format!("{base}/ocs/v1.php/cloud/capabilities?format=json");
    let mut req = http.get(url);
    if let Some(tok) = bearer_token {
        req = req.oc_auth(tok);
    }
    let resp = req.timeout(crate::CONTROL_TIMEOUT).send().await?;
    let status = resp.status();
    if status.as_u16() == 401 {
        return Err(ProtocolError::Unauthorized);
    }
    let text = resp.text().await?;
    if !status.is_success() {
        return Err(ProtocolError::HttpStatus {
            status: status.as_u16(),
            body: text,
        });
    }
    parse_capabilities_json(&text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_live_capabilities_fixture() {
        let fixture = r#"{
            "ocs": {
                "meta": {"status": "ok", "statuscode": 100, "message": "OK"},
                "data": {
                    "capabilities": {
                        "core": {
                            "pollinterval": 60,
                            "webdav-root": "remote.php/webdav",
                            "status": {
                                "productname": "OpenCloud",
                                "productversion": "9.3.0+nixos"
                            },
                            "support-sse": true
                        },
                        "checksums": {"preferredUploadType": "sha1"},
                        "files": {
                            "tus_support": {
                                "version": "1.0.0",
                                "max_chunk_size": 10000000
                            }
                        },
                        "spaces": {"enabled": true}
                    }
                }
            }
        }"#;
        let caps = parse_capabilities_json(fixture).expect("valid capabilities");
        assert_eq!(caps.product_name, "OpenCloud");
        assert_eq!(caps.product_version, "9.3.0+nixos");
        assert!(caps.support_sse);
        assert_eq!(caps.poll_interval_secs, 60);
        assert_eq!(caps.tus_max_chunk_size, 10_000_000);
        assert_eq!(caps.preferred_checksum.as_deref(), Some("sha1"));
        assert!(caps.spaces_enabled);
    }
}
