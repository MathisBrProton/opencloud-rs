use crate::AuthExt;
use std::path::Path;

use futures_util::StreamExt;
use percent_encoding::{utf8_percent_encode, AsciiSet, CONTROLS};
use sha1::{Digest, Sha1};
use tokio::io::{AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio_util::io::ReaderStream;

use crate::{ProtocolError, Result};

/// Characters to percent-encode in individual WebDAV path segments.
const SEGMENT_ENCODE_SET: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b'#')
    .add(b'%')
    .add(b'<')
    .add(b'>')
    .add(b'?')
    .add(b'`')
    .add(b'{')
    .add(b'}')
    .add(b'[')
    .add(b']')
    .add(b'&')
    .add(b'+')
    .add(b'=');

const PROPFIND_BODY: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<d:propfind xmlns:d="DAV:" xmlns:oc="http://owncloud.org/ns">
  <d:prop>
    <d:getetag/>
    <d:getlastmodified/>
    <d:getcontentlength/>
    <d:resourcetype/>
    <oc:id/>
    <oc:fileid/>
    <oc:permissions/>
    <oc:size/>
    <oc:checksums/>
  </d:prop>
</d:propfind>"#;

/// Metadata for a single file or directory returned by WebDAV `PROPFIND`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DavItem {
    /// Path relative to the space root (empty string `""` for the space root itself).
    pub rel_path: String,
    pub is_dir: bool,
    pub etag: String,
    pub size: u64,
    pub mtime_unix: i64,
    pub remote_id: String,
    pub sha1: Option<String>,
    pub permissions: String,
}

/// Normalizes HTTP/WebDAV ETags by trimming whitespace, weak `W/` prefix, and surrounding quotes.
pub fn normalize_etag(raw: &str) -> String {
    let trimmed = raw.trim();
    let no_weak = trimmed.strip_prefix("W/").unwrap_or(trimmed).trim();
    no_weak.trim_matches('"').to_string()
}

/// Encodes a relative path onto a Space WebDAV base URL, keeping `$` in the space ID intact.
pub fn encode_dav_path(space_dav_url: &str, rel_path: &str) -> String {
    let base = space_dav_url.trim_end_matches('/');
    let clean = rel_path.trim_matches('/');
    if clean.is_empty() {
        return format!("{base}/");
    }
    let encoded_segments: Vec<String> = clean
        .split('/')
        .filter(|s| !s.is_empty())
        .map(|seg| utf8_percent_encode(seg, SEGMENT_ENCODE_SET).to_string())
        .collect();
    format!("{base}/{}", encoded_segments.join("/"))
}

/// Computes SHA-1 hex digest of a local file using streaming I/O (zero full-file RAM buffer).
pub async fn sha1_file(path: &Path) -> Result<String> {
    let mut file = tokio::fs::File::open(path).await?;
    let mut hasher = Sha1::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// Parses an OpenCloud/WebDAV `multistatus` XML response into `DavItem` entries.
pub fn parse_propfind_xml(base_dav_url: &str, xml_text: &str) -> Result<Vec<DavItem>> {
    let base_path = url::Url::parse(base_dav_url)
        .map(|u| {
            percent_encoding::percent_decode_str(u.path())
                .decode_utf8_lossy()
                .trim_matches('/')
                .to_string()
        })
        .unwrap_or_default();

    let doc = roxmltree::Document::parse(xml_text)?;
    let mut items = Vec::new();

    for response in doc
        .descendants()
        .filter(|n| n.is_element() && n.tag_name().name().eq_ignore_ascii_case("response"))
    {
        let href_raw = response
            .children()
            .find(|n| n.is_element() && n.tag_name().name().eq_ignore_ascii_case("href"))
            .and_then(|n| n.text())
            .unwrap_or("");

        let href_path = if href_raw.starts_with("http://") || href_raw.starts_with("https://") {
            url::Url::parse(href_raw)
                .map(|u| u.path().to_string())
                .unwrap_or_else(|_| href_raw.to_string())
        } else {
            href_raw.to_string()
        };

        let decoded_path = percent_encoding::percent_decode_str(&href_path)
            .decode_utf8_lossy()
            .trim_matches('/')
            .to_string();

        let rel_path = if decoded_path == base_path {
            String::new()
        } else if let Some(rest) = decoded_path.strip_prefix(&(base_path.clone() + "/")) {
            rest.trim_matches('/').to_string()
        } else {
            continue; // Not under the requested folder: ignored.
        };
        if !rel_path.is_empty() && !crate::is_safe_rel_path(&rel_path) {
            tracing::warn!("unsafe path from server ignored: {rel_path:?}");
            continue;
        }

        // Pick the 200 OK propstat if multiple exist, otherwise the first propstat.
        let propstat = response
            .children()
            .filter(|n| n.is_element() && n.tag_name().name().eq_ignore_ascii_case("propstat"))
            .find(|ps| {
                ps.children()
                    .find(|n| n.is_element() && n.tag_name().name().eq_ignore_ascii_case("status"))
                    .and_then(|n| n.text())
                    .is_some_and(|s| s.contains("200"))
            });

        let Some(propstat) = propstat else {
            continue;
        };
        let Some(prop) = propstat
            .children()
            .find(|n| n.is_element() && n.tag_name().name().eq_ignore_ascii_case("prop"))
        else {
            continue;
        };

        let is_dir = prop
            .children()
            .find(|n| n.is_element() && n.tag_name().name().eq_ignore_ascii_case("resourcetype"))
            .is_some_and(|rt| {
                rt.children()
                    .any(|c| c.is_element() && c.tag_name().name().eq_ignore_ascii_case("collection"))
            });

        let etag = find_child_text(&prop, "getetag")
            .map(normalize_etag)
            .unwrap_or_default();

        let size = find_child_text(&prop, "size")
            .or_else(|| find_child_text(&prop, "getcontentlength"))
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(0);

        let mtime_unix = find_child_text(&prop, "getlastmodified")
            .and_then(|s| chrono::DateTime::parse_from_rfc2822(s.trim()).ok())
            .map(|dt| dt.timestamp())
            .unwrap_or(0);

        let remote_id = find_child_text(&prop, "id")
            .or_else(|| find_child_text(&prop, "fileid"))
            .map(|s| s.trim().to_string())
            .unwrap_or_default();

        let permissions = find_child_text(&prop, "permissions")
            .map(|s| s.trim().to_string())
            .unwrap_or_default();

        let sha1 = prop
            .descendants()
            .filter(|n| n.is_element() && n.tag_name().name().eq_ignore_ascii_case("checksum"))
            .filter_map(|n| n.text())
            .find_map(extract_sha1_from_checksums);

        items.push(DavItem {
            rel_path,
            is_dir,
            etag,
            size,
            mtime_unix,
            remote_id,
            sha1,
            permissions,
        });
    }

    Ok(items)
}

fn find_child_text<'a>(parent: &roxmltree::Node<'a, 'a>, local_name: &str) -> Option<&'a str> {
    parent
        .children()
        .find(|n| n.is_element() && n.tag_name().name().eq_ignore_ascii_case(local_name))
        .and_then(|n| n.text())
}

fn extract_sha1_from_checksums(raw: &str) -> Option<String> {
    for part in raw.split_whitespace() {
        if let Some(hex_val) = part.strip_prefix("SHA1:") {
            return Some(hex_val.to_ascii_lowercase());
        }
    }
    None
}

/// Performs a WebDAV `PROPFIND` with `Depth: 0` or `Depth: 1`.
pub async fn propfind(
    http: &reqwest::Client,
    bearer_token: &str,
    space_dav_url: &str,
    rel_path: &str,
    depth: u8,
) -> Result<Vec<DavItem>> {
    let url = encode_dav_path(space_dav_url, rel_path);
    let method = reqwest::Method::from_bytes(b"PROPFIND").expect("valid PROPFIND method");
    let req = crate::apply_data_transport(
        http.request(method, &url)
            .oc_auth(bearer_token)
            .header("Depth", depth.to_string())
            .header("Content-Type", "application/xml; charset=utf-8")
            .body(PROPFIND_BODY),
        &url,
    );
    let resp = req.send().await?;

    let status = resp.status();
    if status.as_u16() == 401 {
        return Err(ProtocolError::Unauthorized);
    }
    if status.as_u16() == 404 {
        return Err(ProtocolError::NotFound(url));
    }
    let text = resp.text().await?;
    if !status.is_success() && status.as_u16() != 207 {
        return Err(ProtocolError::HttpStatus {
            status: status.as_u16(),
            body: text,
        });
    }

    parse_propfind_xml(space_dav_url, &text)
}

/// Streams a WebDAV `GET` (or byte-range `GET`) directly into `writer` without buffering the whole file in RAM.
fn stalled(url: &str) -> ProtocolError {
    ProtocolError::HttpStatus {
        status: 408,
        body: format!("no data received for {}s: {url}", crate::stall_timeout().as_secs()),
    }
}

pub async fn download_to_writer<W: AsyncWrite + Unpin>(
    http: &reqwest::Client,
    bearer_token: &str,
    space_dav_url: &str,
    rel_path: &str,
    writer: &mut W,
    range: Option<(u64, u64)>,
) -> Result<(u64, Option<String>)> {
    let url = encode_dav_path(space_dav_url, rel_path);
    let mut req = http.get(&url).oc_auth(bearer_token);
    if let Some((start, end_inclusive)) = range {
        req = req.header("Range", format!("bytes={start}-{end_inclusive}"));
    }

    let resp = tokio::time::timeout(crate::request_timeout(), crate::apply_streaming_transport(req, &url).send())
        .await
        .map_err(|_| stalled(&url))??;
    let status = resp.status();
    if status.as_u16() == 401 {
        return Err(ProtocolError::Unauthorized);
    }
    if status.as_u16() == 404 {
        return Err(ProtocolError::NotFound(url));
    }
    if !status.is_success() && status.as_u16() != 206 {
        let body = resp.text().await.unwrap_or_default();
        return Err(ProtocolError::HttpStatus {
            status: status.as_u16(),
            body,
        });
    }

    // A server/proxy that ignores `Range` answers 200 with the whole file: writing it at a
    // non-zero offset would corrupt the data.
    if let Some((start, _)) = range {
        if start > 0 && status.as_u16() != 206 {
            return Err(ProtocolError::HttpStatus {
                status: status.as_u16(),
                body: "Range request not honored (expected 206 Partial Content)".into(),
            });
        }
    }

    let etag = resp
        .headers()
        .get("etag")
        .and_then(|v| v.to_str().ok())
        .map(normalize_etag);

    // Never more than the requested range (a 200 from offset 0 carries the whole file).
    let limit = range.map(|(s, e)| e.saturating_sub(s) + 1).unwrap_or(u64::MAX);
    let mut stream = resp.bytes_stream();
    let mut written: u64 = 0;
    while written < limit {
        let Some(chunk) = tokio::time::timeout(crate::stall_timeout(), stream.next())
            .await
            .map_err(|_| stalled(&url))?
        else {
            break;
        };
        let bytes = chunk?;
        let take = (bytes.len() as u64).min(limit - written) as usize;
        writer.write_all(&bytes[..take]).await?;
        written += take as u64;
    }
    writer.flush().await?;
    Ok((written, etag))
}

/// Writer computing the SHA-1 of what goes through it: a downloaded file is hashed while it
/// is written, never read again for that.
pub struct Sha1Writer<W> {
    inner: W,
    hasher: Sha1,
}

impl<W> Sha1Writer<W> {
    pub fn new(inner: W) -> Self {
        Self { inner, hasher: Sha1::new() }
    }

    /// Hex SHA-1 of everything written, and the inner writer.
    pub fn finish(self) -> (String, W) {
        (hex::encode(self.hasher.finalize()), self.inner)
    }
}

impl<W: AsyncWrite + Unpin> AsyncWrite for Sha1Writer<W> {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        let this = &mut *self;
        let res = std::pin::Pin::new(&mut this.inner).poll_write(cx, buf);
        if let std::task::Poll::Ready(Ok(n)) = res {
            this.hasher.update(&buf[..n]);
        }
        res
    }

    fn poll_flush(mut self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// What the server tells about a stored file after an upload.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Uploaded {
    pub etag: Option<String>,
    pub file_id: Option<String>,
}

impl Uploaded {
    pub fn from_headers(headers: &reqwest::header::HeaderMap) -> Self {
        let get = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
        Uploaded {
            etag: get("oc-etag").or_else(|| get("etag")).map(normalize_etag).filter(|e| !e.is_empty()),
            file_id: get("oc-fileid").map(|s| s.trim().to_string()).filter(|s| !s.is_empty()),
        }
    }
}

/// Uploads a local file via streaming WebDAV `PUT`; `if_match_etag` makes it fail with 412
/// when the server holds another version.
#[allow(clippy::too_many_arguments)]
pub async fn upload_put(
    http: &reqwest::Client,
    bearer_token: &str,
    space_dav_url: &str,
    rel_path: &str,
    local_path: &Path,
    mtime_unix: i64,
    sha1_hex: Option<&str>,
    if_match_etag: Option<&str>,
) -> Result<Uploaded> {
    let url = encode_dav_path(space_dav_url, rel_path);
    let file = tokio::fs::File::open(local_path).await?;
    let len = file.metadata().await?.len();
    let stream = ReaderStream::with_capacity(file, 64 * 1024);
    let body = reqwest::Body::wrap_stream(stream);

    let mut req = http
        .put(&url)
        .oc_auth(bearer_token)
        .header("Content-Length", len.to_string())
        .header("X-OC-Mtime", mtime_unix.to_string());

    if let Some(sha1) = sha1_hex {
        req = req.header("OC-Checksum", format!("SHA1:{sha1}"));
    }
    if let Some(etag) = if_match_etag {
        if !etag.is_empty() {
            req = req.header("If-Match", format!("\"{etag}\""));
        }
    }

    let resp = crate::apply_data_transport(req.body(body), &url).send().await?;
    let status = resp.status();
    let uploaded = Uploaded::from_headers(resp.headers());

    match status.as_u16() {
        401 => Err(ProtocolError::Unauthorized),
        412 => Err(ProtocolError::PreconditionFailed { etag: uploaded.etag }),
        423 => Err(ProtocolError::Locked),
        429 => {
            let retry = resp
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.parse::<u64>().ok());
            Err(ProtocolError::RateLimited {
                retry_after_secs: retry,
            })
        }
        code if (200..300).contains(&code) => Ok(uploaded),
        code => {
            let body = resp.text().await.unwrap_or_default();
            Err(ProtocolError::HttpStatus { status: code, body })
        }
    }
}

/// Creates a directory via WebDAV `MKCOL` (idempotent on 405 Method Not Allowed when already present).
pub async fn mkcol(
    http: &reqwest::Client,
    bearer_token: &str,
    space_dav_url: &str,
    rel_path: &str,
) -> Result<()> {
    let url = encode_dav_path(space_dav_url, rel_path);
    let method = reqwest::Method::from_bytes(b"MKCOL").expect("valid MKCOL method");
    let resp = crate::apply_data_transport(
        http.request(method, &url).oc_auth(bearer_token),
        &url,
    )
    .send()
    .await?;
    let status = resp.status().as_u16();
    match status {
        200..=299 | 405 => Ok(()),
        401 => Err(ProtocolError::Unauthorized),
        423 => Err(ProtocolError::Locked),
        _ => {
            let body = resp.text().await.unwrap_or_default();
            Err(ProtocolError::HttpStatus { status, body })
        }
    }
}

/// Deletes a remote file or directory via WebDAV `DELETE` (idempotent on 404).
pub async fn delete(
    http: &reqwest::Client,
    bearer_token: &str,
    space_dav_url: &str,
    rel_path: &str,
) -> Result<()> {
    let url = encode_dav_path(space_dav_url, rel_path);
    let resp = crate::apply_data_transport(http.delete(&url).oc_auth(bearer_token), &url)
        .send()
        .await?;
    let status = resp.status().as_u16();
    match status {
        // 207 Multi-Status: part of a folder could not be deleted.
        200..=206 | 208..=299 | 404 => Ok(()),
        401 => Err(ProtocolError::Unauthorized),
        412 => Err(ProtocolError::PreconditionFailed { etag: None }),
        423 => Err(ProtocolError::Locked),
        _ => {
            let body = resp.text().await.unwrap_or_default();
            Err(ProtocolError::HttpStatus { status, body })
        }
    }
}

/// Moves or renames a remote item via WebDAV `MOVE`.
pub async fn move_item(
    http: &reqwest::Client,
    bearer_token: &str,
    space_dav_url: &str,
    from_rel_path: &str,
    to_rel_path: &str,
    overwrite: bool,
) -> Result<()> {
    let from_url = encode_dav_path(space_dav_url, from_rel_path);
    let to_url = encode_dav_path(space_dav_url, to_rel_path);
    let method = reqwest::Method::from_bytes(b"MOVE").expect("valid MOVE method");
    let resp = crate::apply_data_transport(
        http.request(method, &from_url)
            .oc_auth(bearer_token)
            .header("Destination", to_url)
            .header("Overwrite", if overwrite { "T" } else { "F" }),
        &from_url,
    )
    .send()
    .await?;
    let status = resp.status().as_u16();
    match status {
        // 207 Multi-Status: part of a folder could not be moved.
        200..=206 | 208..=299 => Ok(()),
        401 => Err(ProtocolError::Unauthorized),
        404 => Err(ProtocolError::NotFound(from_url)),
        412 => Err(ProtocolError::PreconditionFailed { etag: None }),
        423 => Err(ProtocolError::Locked),
        _ => {
            let body = resp.text().await.unwrap_or_default();
            Err(ProtocolError::HttpStatus { status, body })
        }
    }
}

/// Returns `true` if the file extension is commonly supported by OpenCloud's thumbnail generator.
pub fn is_thumbnail_supported_ext(rel_path: &str) -> bool {
    let Some(ext) = Path::new(rel_path).extension().and_then(|e| e.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "jpg"
            | "jpeg"
            | "png"
            | "gif"
            | "webp"
            | "bmp"
            | "tif"
            | "tiff"
            | "heic"
            | "heif"
            | "avif"
            | "svg"
            | "pdf"
            | "mp4"
            | "mov"
            | "mkv"
            | "webm"
            | "docx"
            | "xlsx"
            | "pptx"
            | "odt"
            | "ods"
            | "odp"
            | "txt"
            | "md"
    )
}

/// Fetches a scaled thumbnail image (PNG/JPEG/WebP) from OpenCloud without hydrating the file.
pub async fn fetch_thumbnail(
    http: &reqwest::Client,
    bearer_token: &str,
    server_url: &str,
    space_dav_url: &str,
    remote_id: Option<&str>,
    rel_path: &str,
    size_px: u32,
) -> Result<Vec<u8>> {
    let px = size_px.clamp(32, 512);
    let base = server_url.trim_end_matches('/');
    let mut candidates = Vec::with_capacity(2);
    if let Some(id) = remote_id.filter(|s| !s.is_empty()) {
        candidates.push(format!(
            "{base}/dav/spaces/{id}?scalingup=0&preview=1&processor=thumbnail&x={px}&y={px}"
        ));
    }
    let dav_url = encode_dav_path(space_dav_url, rel_path);
    candidates.push(format!(
        "{dav_url}?scalingup=0&preview=1&x={px}&y={px}&a=1"
    ));

    let mut last_err = ProtocolError::NotFound(dav_url);
    for url in candidates {
        let resp = match crate::apply_data_transport(http.get(&url).oc_auth(bearer_token), &url)
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => {
                last_err = e.into();
                continue;
            }
        };
        let status = resp.status().as_u16();
        if status == 401 {
            return Err(ProtocolError::Unauthorized);
        }
        if status == 200 {
            let is_image_ct = resp
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|ct| ct.to_ascii_lowercase().starts_with("image/"));
            // Bounded read: a wrong or hostile answer must not fill the memory.
            const MAX_THUMB: usize = 4_000_000;
            let mut bytes = Vec::new();
            let mut too_big = resp.content_length().is_some_and(|n| n > MAX_THUMB as u64);
            let mut stream = resp.bytes_stream();
            while !too_big {
                match stream.next().await {
                    Some(chunk) => {
                        bytes.extend_from_slice(&chunk?);
                        too_big = bytes.len() > MAX_THUMB;
                    }
                    None => break,
                }
            }
            if !too_big && !bytes.is_empty() && (is_image_ct || looks_like_image(&bytes)) {
                return Ok(bytes);
            }
            last_err = ProtocolError::HttpStatus {
                status: 415,
                body: "non-image thumbnail payload".into(),
            };
        } else {
            last_err = ProtocolError::HttpStatus {
                status,
                body: String::new(),
            };
        }
    }
    Err(last_err)
}

fn looks_like_image(b: &[u8]) -> bool {
    b.starts_with(b"\x89PNG\r\n\x1a\n")
        || b.starts_with(&[0xFF, 0xD8, 0xFF])
        || b.starts_with(b"GIF8")
        || (b.len() >= 12 && &b[0..4] == b"RIFF" && &b[8..12] == b"WEBP")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn sha1_writer_hashes_what_it_writes() {
        use tokio::io::AsyncWriteExt;
        let mut w = Sha1Writer::new(Vec::new());
        w.write_all(b"hello ").await.unwrap();
        w.write_all(b"world").await.unwrap();
        let (sha1, inner) = w.finish();
        assert_eq!(inner, b"hello world");
        assert_eq!(sha1, "2aae6c35c94fcfb415dbe95f408b9ce91ee846ed");
    }

    #[test]
    fn normalizes_etags() {
        assert_eq!(normalize_etag("\"abc123\""), "abc123");
        assert_eq!(normalize_etag("W/\"def456\""), "def456");
        assert_eq!(normalize_etag("  xyz  "), "xyz");
    }

    #[test]
    fn encodes_dav_paths_preserving_space_dollar() {
        let base = "https://oc.example/dav/spaces/76fa$cfa5";
        assert_eq!(
            encode_dav_path(base, "Mon Dossier/résumé #1.pdf"),
            "https://oc.example/dav/spaces/76fa$cfa5/Mon%20Dossier/r%C3%A9sum%C3%A9%20%231.pdf"
        );
        assert_eq!(
            encode_dav_path(base, ""),
            "https://oc.example/dav/spaces/76fa$cfa5/"
        );
    }

    #[test]
    fn parses_propfind_multistatus() {
        let base = "https://oc.example/dav/spaces/abc$123";
        let xml = r#"<?xml version="1.0" encoding="utf-8"?>
        <D:multistatus xmlns:D="DAV:" xmlns:oc="http://owncloud.org/ns">
          <D:response>
            <D:href>/dav/spaces/abc$123/</D:href>
            <D:propstat>
              <D:prop>
                <D:getetag>"root-etag"</D:getetag>
                <D:resourcetype><D:collection/></D:resourcetype>
                <oc:id>abc$123!root</oc:id>
              </D:prop>
              <D:status>HTTP/1.1 200 OK</D:status>
            </D:propstat>
          </D:response>
          <D:response>
            <D:href>/dav/spaces/abc$123/Notes/hello%20world.txt</D:href>
            <D:propstat>
              <D:prop>
                <D:getetag>"file-etag"</D:getetag>
                <D:getcontentlength>12</D:getcontentlength>
                <D:getlastmodified>Wed, 16 Dec 2026 12:00:00 GMT</D:getlastmodified>
                <D:resourcetype/>
                <oc:id>abc$123!file1</oc:id>
                <oc:checksums><oc:checksum>SHA1:2aae6c35c94fcfb415dbe95f408b9ce91ee846ed</oc:checksum></oc:checksums>
              </D:prop>
              <D:status>HTTP/1.1 200 OK</D:status>
            </D:propstat>
          </D:response>
        </D:multistatus>"#;

        let items = parse_propfind_xml(base, xml).unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].rel_path, "");
        assert!(items[0].is_dir);
        assert_eq!(items[0].etag, "root-etag");

        assert_eq!(items[1].rel_path, "Notes/hello world.txt");
        assert!(!items[1].is_dir);
        assert_eq!(items[1].etag, "file-etag");
        assert_eq!(items[1].size, 12);
        assert_eq!(
            items[1].sha1.as_deref(),
            Some("2aae6c35c94fcfb415dbe95f408b9ce91ee846ed")
        );
    }

    #[test]
    fn propfind_paths_escaping_the_space_are_ignored() {
        let base = "https://oc.example/dav/spaces/abc$123";
        let resp = |href: &str| {
            format!(
                r#"<D:response><D:href>{href}</D:href><D:propstat><D:prop><D:getetag>"e"</D:getetag>
                <D:resourcetype/></D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>"#
            )
        };
        let xml = format!(
            r#"<D:multistatus xmlns:D="DAV:">{}{}{}{}{}"#,
            resp("/dav/spaces/abc$123/ok.txt"),
            resp("/dav/spaces/abc$123/../../Windows/evil.dll"),
            resp("/dav/spaces/abc$123/a/%2E%2E/b.txt"),
            resp("/dav/spaces/other/stolen.txt"),
            resp("/dav/spaces/abc$123/dir%5C..%5Cx.txt"),
        ) + &resp("/dav/spaces/abc$123/C:/Windows/x.txt");
        let xml = xml + "</D:multistatus>";
        let items = parse_propfind_xml(base, &xml).unwrap();
        let paths: Vec<_> = items.iter().map(|i| i.rel_path.as_str()).collect();
        assert_eq!(paths, vec!["ok.txt"]);
    }

    #[test]
    fn thumbnail_ext_filter_works() {
        assert!(is_thumbnail_supported_ext("photos/vacances.JPG"));
        assert!(is_thumbnail_supported_ext("docs/rapport.pdf"));
        assert!(!is_thumbnail_supported_ext("archive.tar.gz"));
        assert!(!is_thumbnail_supported_ext("noext"));
    }
}
