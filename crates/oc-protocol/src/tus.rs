use crate::AuthExt;
use std::path::Path;

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use tokio::io::{AsyncReadExt, AsyncSeekExt};

use crate::webdav::{encode_dav_path, Uploaded};
use crate::{ProtocolError, Result};

/// Builds the TUS `Upload-Metadata` header value (`key base64(val),...`).
pub fn build_tus_metadata(filename: &str, mtime_unix: i64, sha1_hex: Option<&str>) -> String {
    let mut parts = vec![
        format!("filename {}", STANDARD.encode(filename.as_bytes())),
        format!("mtime {}", STANDARD.encode(mtime_unix.to_string().as_bytes())),
    ];
    if let Some(sha1) = sha1_hex {
        let val = format!("sha1 {sha1}");
        parts.push(format!("checksum {}", STANDARD.encode(val.as_bytes())));
    }
    parts.join(",")
}

/// Uploads a file using TUS 1.0.0 resumable chunked uploads (`POST` creation + `PATCH` chunks).
#[allow(clippy::too_many_arguments)]
pub async fn upload_tus(
    http: &reqwest::Client,
    bearer_token: &str,
    space_dav_url: &str,
    rel_path: &str,
    local_path: &Path,
    mtime_unix: i64,
    sha1_hex: Option<&str>,
    if_match_etag: Option<&str>,
    chunk_size: u64,
) -> Result<Uploaded> {
    let file = tokio::fs::File::open(local_path).await?;
    let total_len = file.metadata().await?.len();

    let (parent_rel, filename) = match rel_path.rsplit_once('/') {
        Some((p, f)) => (p, f),
        None => ("", rel_path),
    };
    let creation_url = encode_dav_path(space_dav_url, parent_rel);
    let metadata_hdr = build_tus_metadata(filename, mtime_unix, sha1_hex);

    let mut create = http
        .post(&creation_url)
        .oc_auth(bearer_token)
        .header("Tus-Resumable", "1.0.0")
        .header("Upload-Length", total_len.to_string())
        .header("Upload-Metadata", metadata_hdr);
    if let Some(etag) = if_match_etag.filter(|e| !e.is_empty()) {
        // Honored by OpenCloud on creation: never overwrite a version we have not seen.
        create = create.header("If-Match", format!("\"{etag}\""));
    }
    let create_resp = crate::apply_data_transport(create, &creation_url).send().await?;

    let status = create_resp.status().as_u16();
    match status {
        401 => return Err(ProtocolError::Unauthorized),
        412 => return Err(ProtocolError::PreconditionFailed { etag: None }),
        423 => return Err(ProtocolError::Locked),
        403 | 507 => {
            let body = create_resp.text().await.unwrap_or_default();
            return Err(ProtocolError::HttpStatus { status, body });
        }
        _ => {}
    }
    if !(200..300).contains(&status) {
        let body = create_resp.text().await.unwrap_or_default();
        return Err(ProtocolError::Tus(format!(
            "TUS creation failed ({status}): {body}"
        )));
    }

    let location = create_resp
        .headers()
        .get("location")
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| ProtocolError::Tus("missing Location header in TUS response".into()))?;

    let upload_url = url::Url::parse(space_dav_url)?.join(location)?.to_string();
    // The token and the file go to this URL: only to the server we are talking to.
    if !crate::same_origin(&upload_url, space_dav_url) {
        return Err(ProtocolError::Tus(format!("TUS upload URL on another server refused: {upload_url}")));
    }

    // OpenCloud refuses chunks above its `max_chunk_size` (10 MB by default).
    let chunk_cap = chunk_size.clamp(256 * 1024, MAX_CHUNK) as usize;
    let mut offset: u64 = 0;
    let mut uploaded = Uploaded::default();
    let mut stalled = 0u32;

    while offset < total_len {
        let offset_before = offset;
        // Never past the announced length, even if the file grows meanwhile.
        let read_total = ((total_len - offset) as usize).min(chunk_cap);

        let mut retries = 0u32;
        loop {
            // The chunk is streamed from the file (64 KB at a time), never held in memory:
            // read again from disk if it has to be sent again.
            let mut chunk_file = tokio::fs::File::open(local_path).await?;
            chunk_file.seek(std::io::SeekFrom::Start(offset)).await?;
            let body = reqwest::Body::wrap_stream(tokio_util::io::ReaderStream::with_capacity(
                chunk_file.take(read_total as u64),
                64 * 1024,
            ));
            let patch_resp = crate::apply_data_transport(
                http.patch(&upload_url)
                    .oc_auth(bearer_token)
                    .header("Tus-Resumable", "1.0.0")
                    .header("Content-Type", "application/offset+octet-stream")
                    .header("Upload-Offset", offset.to_string())
                    .header("Content-Length", read_total.to_string())
                    .body(body),
                &upload_url,
            )
            .send()
            .await;

            match patch_resp {
                Ok(resp) => {
                    let st = resp.status().as_u16();
                    if st == 401 {
                        return Err(ProtocolError::Unauthorized);
                    }
                    if (200..300).contains(&st) {
                        let got = Uploaded::from_headers(resp.headers());
                        uploaded.etag = got.etag.or(uploaded.etag.take());
                        uploaded.file_id = got.file_id.or(uploaded.file_id.take());
                        if let Some(new_off) = resp
                            .headers()
                            .get("upload-offset")
                            .and_then(|v| v.to_str().ok())
                            .and_then(|s| s.parse::<u64>().ok())
                        {
                            offset = new_off;
                        } else {
                            offset += read_total as u64;
                        }
                        break;
                    }
                    if (st >= 500 || st == 409) && retries < 3 {
                        retries += 1;
                        if let Ok(server_off) = head_offset(http, bearer_token, &upload_url).await {
                            offset = server_off;
                            break;
                        }
                        tokio::time::sleep(tokio::time::Duration::from_millis(250 * u64::from(retries))).await;
                        continue;
                    }
                    let body = resp.text().await.unwrap_or_default();
                    return Err(ProtocolError::Tus(format!(
                        "TUS PATCH failed ({st}): {body}"
                    )));
                }
                Err(_err) if retries < 3 => {
                    retries += 1;
                    if let Ok(server_off) = head_offset(http, bearer_token, &upload_url).await {
                        offset = server_off;
                        break;
                    }
                    tokio::time::sleep(tokio::time::Duration::from_millis(250 * u64::from(retries))).await;
                }
                Err(err) => return Err(ProtocolError::Network(err)),
            }
        }

        // A server that keeps answering without taking data must not loop forever.
        if offset <= offset_before {
            stalled += 1;
            if stalled >= 5 {
                return Err(ProtocolError::Tus(format!(
                    "TUS upload makes no progress at offset {offset}/{total_len}"
                )));
            }
            tokio::time::sleep(tokio::time::Duration::from_millis(500 * u64::from(stalled))).await;
        } else {
            stalled = 0;
        }
    }

    if offset != total_len {
        return Err(ProtocolError::Tus(format!(
            "TUS upload incomplete: {offset}/{total_len} bytes (file changed while uploading?)"
        )));
    }
    Ok(uploaded)
}

/// Largest TUS chunk sent; below OpenCloud's default `max_chunk_size` of 10 000 000 bytes.
pub const MAX_CHUNK: u64 = 8 * 1024 * 1024;

async fn head_offset(http: &reqwest::Client, bearer_token: &str, upload_url: &str) -> Result<u64> {
    let resp = crate::apply_data_transport(
        http.head(upload_url)
            .oc_auth(bearer_token)
            .header("Tus-Resumable", "1.0.0"),
        upload_url,
    )
    .send()
    .await?;
    if !resp.status().is_success() {
        return Err(ProtocolError::Tus(format!(
            "HEAD offset failed ({})",
            resp.status()
        )));
    }
    resp.headers()
        .get("upload-offset")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok())
        .ok_or_else(|| ProtocolError::Tus("missing Upload-Offset header".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_tus_metadata_correctly() {
        let hdr = build_tus_metadata("test.txt", 1700000000, Some("deadbeef"));
        assert!(hdr.contains("filename dGVzdC50eHQ="));
        assert!(hdr.contains("mtime MTcwMDAwMDAwMA=="));
        assert!(hdr.contains("checksum c2ExIGRlYWRiZWVm") || hdr.contains("checksum c2hhMSBkZWFkYmVlZg=="));
        // "sha1 deadbeef" -> c2hhMSBkZWFkYmVlZg==
        assert!(hdr.contains("checksum c2hhMSBkZWFkYmVlZg=="));
    }
}
