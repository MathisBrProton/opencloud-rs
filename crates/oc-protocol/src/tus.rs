use std::path::Path;

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use tokio::io::{AsyncReadExt, AsyncSeekExt};

use crate::webdav::{encode_dav_path, normalize_etag};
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
    chunk_size: u64,
) -> Result<Option<String>> {
    let mut file = tokio::fs::File::open(local_path).await?;
    let total_len = file.metadata().await?.len();

    let (parent_rel, filename) = match rel_path.rsplit_once('/') {
        Some((p, f)) => (p, f),
        None => ("", rel_path),
    };
    let creation_url = encode_dav_path(space_dav_url, parent_rel);
    let metadata_hdr = build_tus_metadata(filename, mtime_unix, sha1_hex);

    let create_resp = crate::apply_data_transport(
        http.post(&creation_url)
            .bearer_auth(bearer_token)
            .header("Tus-Resumable", "1.0.0")
            .header("Upload-Length", total_len.to_string())
            .header("Upload-Metadata", metadata_hdr),
        &creation_url,
    )
    .send()
    .await?;

    let status = create_resp.status().as_u16();
    if status == 401 {
        return Err(ProtocolError::Unauthorized);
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

    let upload_url = if location.starts_with("http://") || location.starts_with("https://") {
        location.to_string()
    } else {
        let base = url::Url::parse(space_dav_url)?;
        base.join(location)?.to_string()
    };

    let chunk_cap = chunk_size.clamp(256 * 1024, 64 * 1024 * 1024) as usize;
    let mut offset: u64 = 0;
    let mut buf = vec![0u8; chunk_cap];
    let mut final_etag: Option<String> = None;

    while offset < total_len {
        file.seek(std::io::SeekFrom::Start(offset)).await?;
        let mut read_total = 0;
        while read_total < chunk_cap && (offset + read_total as u64) < total_len {
            let n = file.read(&mut buf[read_total..]).await?;
            if n == 0 {
                break;
            }
            read_total += n;
        }
        if read_total == 0 {
            break;
        }

        let mut retries = 0u32;
        loop {
            let patch_resp = crate::apply_data_transport(
                http.patch(&upload_url)
                    .bearer_auth(bearer_token)
                    .header("Tus-Resumable", "1.0.0")
                    .header("Content-Type", "application/offset+octet-stream")
                    .header("Upload-Offset", offset.to_string())
                    .body(buf[..read_total].to_vec()),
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
                        if let Some(etag) = resp
                            .headers()
                            .get("etag")
                            .or_else(|| resp.headers().get("oc-etag"))
                            .and_then(|v| v.to_str().ok())
                        {
                            final_etag = Some(normalize_etag(etag));
                        }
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
    }

    Ok(final_etag)
}

async fn head_offset(http: &reqwest::Client, bearer_token: &str, upload_url: &str) -> Result<u64> {
    let resp = crate::apply_data_transport(
        http.head(upload_url)
            .bearer_auth(bearer_token)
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
