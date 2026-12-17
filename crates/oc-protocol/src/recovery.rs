//! Getting files back from the server: earlier versions of a file (`/dav/meta/<file id>/v`)
//! and the trash bin of a space (`/dav/spaces/trash-bin/<space id>`).

use tokio::io::AsyncWrite;

use crate::webdav::encode_dav_path;
use crate::{AuthExt, ProtocolError, Result};

/// One earlier version of a file.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct VersionInfo {
    /// Version key (last segment of its URL).
    pub key: String,
    pub size: u64,
    pub modified_unix: i64,
}

/// One deleted item of a space.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TrashItem {
    /// Trash key (last segment of its URL).
    pub key: String,
    /// Where it was, relative to the space root.
    pub original_location: String,
    pub deleted_unix: i64,
    pub size: u64,
    pub is_dir: bool,
}

/// Server root (`https://host`) of a space WebDAV URL (`https://host/dav/spaces/<id>`).
pub fn server_root(space_dav_url: &str) -> &str {
    space_dav_url.find("/dav/spaces/").map(|i| &space_dav_url[..i]).unwrap_or(space_dav_url)
}

const PROPFIND_ALL: &str = r#"<?xml version="1.0" encoding="utf-8"?><d:propfind xmlns:d="DAV:"><d:allprop/></d:propfind>"#;

async fn propfind_xml(http: &reqwest::Client, token: &str, url: &str) -> Result<String> {
    let resp = crate::apply_data_transport(
        http.request(reqwest::Method::from_bytes(b"PROPFIND").expect("method"), url)
            .oc_auth(token)
            .header("Depth", "1")
            .header("Content-Type", "application/xml; charset=utf-8")
            .body(PROPFIND_ALL)
            .timeout(crate::CONTROL_TIMEOUT),
        url,
    )
    .send()
    .await?;
    let status = resp.status().as_u16();
    let text = resp.text().await?;
    match status {
        207 | 200 => Ok(text),
        401 => Err(ProtocolError::Unauthorized),
        404 => Err(ProtocolError::NotFound(url.to_string())),
        _ => Err(ProtocolError::HttpStatus { status, body: text }),
    }
}

/// `(href last segment, child element local name -> text, is collection)` of each response
/// except the first (the listed collection itself).
type Response = (String, std::collections::HashMap<String, String>, bool);

fn responses(xml: &str) -> Result<Vec<Response>> {
    let doc = roxmltree::Document::parse(xml)?;
    let mut out = Vec::new();
    for resp in doc.descendants().filter(|n| n.tag_name().name() == "response").skip(1) {
        let href = resp
            .children()
            .find(|n| n.tag_name().name() == "href")
            .and_then(|n| n.text())
            .unwrap_or_default();
        let key = href.trim_end_matches('/').rsplit('/').next().unwrap_or_default();
        let key = percent_encoding::percent_decode_str(key).decode_utf8_lossy().into_owned();
        let mut props = std::collections::HashMap::new();
        let mut is_dir = false;
        for stat in resp.children().filter(|n| n.tag_name().name() == "propstat") {
            let ok = stat
                .children()
                .find(|n| n.tag_name().name() == "status")
                .and_then(|n| n.text())
                .is_some_and(|s| s.contains(" 200"));
            if !ok {
                continue;
            }
            for p in stat.descendants().filter(|n| n.is_element()) {
                if p.tag_name().name() == "collection" {
                    is_dir = true;
                }
                if let Some(t) = p.text() {
                    props.insert(p.tag_name().name().to_string(), t.to_string());
                }
            }
        }
        out.push((key, props, is_dir));
    }
    Ok(out)
}

fn http_date(s: Option<&String>) -> i64 {
    s.and_then(|d| chrono::DateTime::parse_from_rfc2822(d).ok()).map(|d| d.timestamp()).unwrap_or(0)
}

fn versions_url(space_dav_url: &str, file_id: &str) -> String {
    encode_dav_path(&format!("{}/dav/meta", server_root(space_dav_url)), &format!("{file_id}/v"))
}

/// Earlier versions of a file, newest first (the current version is not listed).
pub async fn list_versions(http: &reqwest::Client, token: &str, space_dav_url: &str, file_id: &str) -> Result<Vec<VersionInfo>> {
    let xml = propfind_xml(http, token, &versions_url(space_dav_url, file_id)).await?;
    let mut v: Vec<VersionInfo> = responses(&xml)?
        .into_iter()
        .filter(|(_, _, dir)| !dir)
        .map(|(key, p, _)| VersionInfo {
            size: p.get("getcontentlength").and_then(|s| s.parse().ok()).unwrap_or(0),
            modified_unix: http_date(p.get("getlastmodified")),
            key,
        })
        .collect();
    v.sort_by(|a, b| b.key.cmp(&a.key));
    Ok(v)
}

/// Writes an earlier version into `writer` (to open it without restoring it).
pub async fn download_version<W: AsyncWrite + Unpin>(
    http: &reqwest::Client,
    token: &str,
    space_dav_url: &str,
    file_id: &str,
    key: &str,
    writer: &mut W,
) -> Result<u64> {
    let base = versions_url(space_dav_url, file_id);
    Ok(crate::webdav::download_to_writer(http, token, &base, key, writer, None).await?.0)
}

/// Makes an earlier version the current one (the replaced version becomes a version itself).
pub async fn restore_version(
    http: &reqwest::Client,
    token: &str,
    space_dav_url: &str,
    file_id: &str,
    key: &str,
    rel_path: &str,
) -> Result<()> {
    let from = encode_dav_path(&versions_url(space_dav_url, file_id), key);
    let to = encode_dav_path(space_dav_url, rel_path);
    send_copy_or_move(http, token, "COPY", &from, &to, true).await
}

/// Deleted items of a space, most recently deleted first.
pub async fn list_trash(http: &reqwest::Client, token: &str, space_dav_url: &str, space_id: &str) -> Result<Vec<TrashItem>> {
    let url = encode_dav_path(&format!("{}/dav/spaces/trash-bin", server_root(space_dav_url)), space_id);
    let xml = propfind_xml(http, token, &url).await?;
    let mut items: Vec<TrashItem> = responses(&xml)?
        .into_iter()
        .map(|(key, p, is_dir)| TrashItem {
            original_location: p.get("trashbin-original-location").cloned().unwrap_or_default(),
            deleted_unix: p
                .get("trashbin-delete-timestamp")
                .and_then(|s| s.parse().ok())
                .unwrap_or_else(|| http_date(p.get("trashbin-delete-datetime"))),
            size: p.get("getcontentlength").or_else(|| p.get("size")).and_then(|s| s.parse().ok()).unwrap_or(0),
            is_dir,
            key,
        })
        .filter(|t| !t.original_location.is_empty())
        .collect();
    items.sort_by_key(|t| std::cmp::Reverse(t.deleted_unix));
    Ok(items)
}

/// Puts a deleted item back at `to_rel_path` (its original location, or another free name).
/// Fails with `PreconditionFailed` if something is already there.
pub async fn restore_trash_item(
    http: &reqwest::Client,
    token: &str,
    space_dav_url: &str,
    space_id: &str,
    key: &str,
    to_rel_path: &str,
) -> Result<()> {
    let trash = encode_dav_path(&format!("{}/dav/spaces/trash-bin", server_root(space_dav_url)), space_id);
    let from = encode_dav_path(&trash, key);
    let to = encode_dav_path(space_dav_url, to_rel_path);
    send_copy_or_move(http, token, "MOVE", &from, &to, false).await
}

async fn send_copy_or_move(http: &reqwest::Client, token: &str, method: &str, from: &str, to: &str, overwrite: bool) -> Result<()> {
    if !crate::same_origin(from, to) {
        return Err(ProtocolError::HttpStatus { status: 400, body: format!("destination on another server: {to}") });
    }
    let resp = crate::apply_data_transport(
        http.request(reqwest::Method::from_bytes(method.as_bytes()).expect("method"), from)
            .oc_auth(token)
            .header("Destination", to)
            .header("Overwrite", if overwrite { "T" } else { "F" })
            .timeout(crate::CONTROL_TIMEOUT),
        from,
    )
    .send()
    .await?;
    let status = resp.status().as_u16();
    match status {
        200..=299 => Ok(()),
        401 => Err(ProtocolError::Unauthorized),
        404 => Err(ProtocolError::NotFound(from.to_string())),
        412 => Err(ProtocolError::PreconditionFailed { etag: None }),
        423 => Err(ProtocolError::Locked),
        _ => Err(ProtocolError::HttpStatus { status, body: resp.text().await.unwrap_or_default() }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_trash_listing() {
        let xml = r#"<d:multistatus xmlns:d="DAV:" xmlns:oc="http://owncloud.org/ns"><d:response><d:href>/dav/spaces/trash-bin/s/</d:href><d:propstat><d:prop><d:resourcetype><d:collection/></d:resourcetype></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response><d:response><d:href>/dav/spaces/trash-bin/s/k1</d:href><d:propstat><d:prop><oc:trashbin-original-location>Docs/b.txt</oc:trashbin-original-location><oc:trashbin-delete-timestamp>1797525664</oc:trashbin-delete-timestamp><d:resourcetype></d:resourcetype><d:getcontentlength>8</d:getcontentlength></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response></d:multistatus>"#;
        let r = responses(xml).unwrap();
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].0, "k1");
        assert_eq!(r[0].1["trashbin-original-location"], "Docs/b.txt");
        assert!(!r[0].2);
    }

    #[test]
    fn server_root_of_a_space_url() {
        assert_eq!(server_root("https://h:9200/dav/spaces/a$b"), "https://h:9200");
    }
}
