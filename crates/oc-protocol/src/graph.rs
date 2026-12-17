use crate::AuthExt;
use serde::{Deserialize, Serialize};

use crate::{normalize_server_url, ProtocolError, Result};

/// An OpenCloud Space (personal drive, project space, or share mountpoint) from LibreGraph.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpaceInfo {
    pub id: String,
    pub name: String,
    pub drive_type: String,
    pub webdav_url: String,
    pub root_etag: Option<String>,
}

#[derive(Debug, Deserialize)]
struct DrivesResponse {
    #[serde(default)]
    value: Vec<RawDrive>,
}

#[derive(Debug, Deserialize)]
struct RawDrive {
    id: String,
    #[serde(default)]
    name: String,
    #[serde(rename = "driveType", default)]
    drive_type: String,
    #[serde(default)]
    root: Option<RawDriveRoot>,
}

#[derive(Debug, Deserialize)]
struct RawDriveRoot {
    #[serde(rename = "webDavUrl", default)]
    web_dav_url: Option<String>,
    #[serde(rename = "eTag", default)]
    e_tag: Option<String>,
}

/// Parses JSON from `/graph/v1.0/me/drives`.
pub fn parse_drives_json(server_url: &str, json: &str) -> Result<Vec<SpaceInfo>> {
    let base = normalize_server_url(server_url)?;
    let parsed: DrivesResponse = serde_json::from_str(json)?;
    Ok(parsed
        .value
        .into_iter()
        .map(|d| {
            let webdav_url = d
                .root
                .as_ref()
                .and_then(|r| r.web_dav_url.clone())
                .unwrap_or_else(|| format!("{base}/dav/spaces/{}", d.id));
            let root_etag = d
                .root
                .as_ref()
                .and_then(|r| r.e_tag.as_deref())
                .map(crate::webdav::normalize_etag);
            SpaceInfo {
                id: d.id,
                name: d.name,
                drive_type: d.drive_type,
                webdav_url: webdav_url.trim_end_matches('/').to_string(),
                root_etag,
            }
        })
        .collect())
}

/// Lists all Spaces accessible to the authenticated user.
pub async fn list_spaces(
    http: &reqwest::Client,
    server_url: &str,
    bearer_token: &str,
) -> Result<Vec<SpaceInfo>> {
    let base = normalize_server_url(server_url)?;
    let url = format!("{base}/graph/v1.0/me/drives");
    let resp = http
        .get(url)
        .oc_auth(bearer_token)
        .timeout(crate::CONTROL_TIMEOUT)
        .send()
        .await?;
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
    parse_drives_json(&base, &text)
}

/// Display name of the signed-in user (`/graph/v1.0/me`).
pub async fn my_display_name(http: &reqwest::Client, server_url: &str, bearer_token: &str) -> Result<String> {
    #[derive(Deserialize)]
    struct Me {
        #[serde(rename = "displayName", default)]
        display_name: String,
        #[serde(rename = "onPremisesSamAccountName", default)]
        login: String,
    }
    let base = normalize_server_url(server_url)?;
    let resp = http
        .get(format!("{base}/graph/v1.0/me"))
        .oc_auth(bearer_token)
        .timeout(crate::CONTROL_TIMEOUT)
        .send()
        .await?;
    let status = resp.status().as_u16();
    if status == 401 {
        return Err(ProtocolError::Unauthorized);
    }
    let text = resp.text().await?;
    if !(200..300).contains(&status) {
        return Err(ProtocolError::HttpStatus { status, body: text });
    }
    let me: Me = serde_json::from_str(&text)?;
    Ok(if me.display_name.trim().is_empty() { me.login } else { me.display_name })
}

#[derive(Debug, Deserialize)]
struct OcsShareEnvelope {
    ocs: OcsShareWrapper,
}

#[derive(Debug, Deserialize)]
struct OcsShareWrapper {
    data: OcsShareData,
}

#[derive(Debug, Deserialize)]
struct OcsShareData {
    url: String,
}

/// What a public link allows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkAccess {
    /// View and download.
    #[default]
    Read,
    /// View, download, change, add and delete.
    Edit,
    /// Drop files into a folder without seeing its content.
    Upload,
}

impl LinkAccess {
    fn ocs_permissions(self) -> &'static str {
        match self {
            LinkAccess::Read => "1",
            LinkAccess::Edit => "15",
            LinkAccess::Upload => "4",
        }
    }
}

/// Options of a public link.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct LinkOptions {
    pub access: LinkAccess,
    pub password: Option<String>,
    /// Last day the link works (`YYYY-MM-DD`).
    pub expire_date: Option<String>,
}

/// Creates a public read-only share link for a path inside a space via OCS Sharing API.
pub async fn create_public_link(
    http: &reqwest::Client,
    server_url: &str,
    bearer_token: &str,
    space_id: &str,
    rel_path: &str,
) -> Result<String> {
    create_public_link_with(http, server_url, bearer_token, space_id, rel_path, &LinkOptions::default()).await
}

/// Creates a public share link with options (access, password, expiry date).
pub async fn create_public_link_with(
    http: &reqwest::Client,
    server_url: &str,
    bearer_token: &str,
    space_id: &str,
    rel_path: &str,
    options: &LinkOptions,
) -> Result<String> {
    let base = normalize_server_url(server_url)?;
    let url = format!("{base}/ocs/v2.php/apps/files_sharing/api/v1/shares?format=json");
    let clean_rel = rel_path.trim_start_matches('/');
    let full_path = format!("/{clean_rel}");

    let resp = http
        .post(url)
        .oc_auth(bearer_token)
        .header("OCS-APIRequest", "true")
        .form(&{
            let mut f = vec![
                ("path", full_path.as_str()),
                ("space_ref", space_id),
                ("shareType", "3"),
                ("permissions", options.access.ocs_permissions()),
            ];
            if let Some(p) = options.password.as_deref().filter(|p| !p.is_empty()) {
                f.push(("password", p));
            }
            if let Some(d) = options.expire_date.as_deref().filter(|d| !d.is_empty()) {
                f.push(("expireDate", d));
            }
            f
        })
        .timeout(crate::CONTROL_TIMEOUT)
        .send()
        .await?;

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
    let env: OcsShareEnvelope = serde_json::from_str(&text)?;
    Ok(env.ocs.data.url)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_drives_list() {
        let json = r#"{
            "value": [
                {
                    "id": "76fa24c2-0b0a-45dd-aa20-fe07f3a63771$cfa566b6-5fac-4544-9fff-05dd03ac7e9c",
                    "name": "Personnel",
                    "driveType": "personal",
                    "root": {
                        "webDavUrl": "https://cloud.example.org/dav/spaces/76fa24c2-0b0a-45dd-aa20-fe07f3a63771$cfa566b6-5fac-4544-9fff-05dd03ac7e9c",
                        "eTag": "\"abc123\""
                    }
                }
            ]
        }"#;
        let spaces = parse_drives_json("https://cloud.example.org", json).unwrap();
        assert_eq!(spaces.len(), 1);
        assert_eq!(spaces[0].name, "Personnel");
        assert_eq!(spaces[0].root_etag.as_deref(), Some("abc123"));
        assert!(spaces[0].webdav_url.contains("$cfa566b6"));
    }
}
