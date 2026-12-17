//! Automatic updates from the GitHub releases of the project: newest release, download of its
//! Windows package, SHA-256 check against the `SHA256SUMS.txt` of the same release.
//!
//! The repository may be private: a read-only GitHub token, kept in the Windows Credential
//! Manager, is then sent to the GitHub API (and only there).

use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::{ProtocolError, Result};

pub const GITHUB_API: &str = "https://api.github.com";
/// Name of the Windows package attached to each release.
pub const PACKAGE_ASSET: &str = "opencloud-rs-windows-x64.zip";
pub const SUMS_ASSET: &str = "SHA256SUMS.txt";
const KEYRING_SERVICE: &str = "opencloud-rs";
const KEYRING_TOKEN: &str = "github-update-token";

/// A release newer than the running version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseInfo {
    pub version: String,
    pub package_url: String,
    pub sums_url: String,
    pub notes: String,
}

#[derive(serde::Deserialize)]
struct GhRelease {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    body: Option<String>,
    assets: Vec<GhAsset>,
}

#[derive(serde::Deserialize)]
struct GhAsset {
    name: String,
    /// API URL of the asset (works for private repositories, with the token).
    url: String,
}

/// `[major, minor, patch]` of `v1.2.3` / `1.2.3` (pre-release suffixes ignored).
fn parse_version(v: &str) -> Option<[u64; 3]> {
    let core = v.trim().trim_start_matches('v').split(['-', '+']).next()?;
    let mut parts = core.split('.').map(|p| p.parse::<u64>().ok());
    Some([parts.next()??, parts.next().flatten().unwrap_or(0), parts.next().flatten().unwrap_or(0)])
}

/// Whether `candidate` is a newer version than `current`.
pub fn is_newer(candidate: &str, current: &str) -> bool {
    match (parse_version(candidate), parse_version(current)) {
        (Some(a), Some(b)) => a > b,
        _ => false,
    }
}

fn client() -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .user_agent(concat!("opencloud-rs-updater/", env!("CARGO_PKG_VERSION")))
        .timeout(std::time::Duration::from_secs(120))
        .build()?)
}

fn get(http: &reqwest::Client, url: &str, token: Option<&str>, accept: &str) -> reqwest::RequestBuilder {
    let mut req = http.get(url).header("Accept", accept).header("X-GitHub-Api-Version", "2022-11-28");
    if let Some(t) = token.filter(|t| !t.is_empty()) {
        req = req.bearer_auth(t);
    }
    req
}

/// The newest published release of `repo` (`owner/name`) if it is newer than `current`.
pub async fn check_latest(api_base: &str, repo: &str, token: Option<&str>, current: &str) -> Result<Option<ReleaseInfo>> {
    let http = client()?;
    let url = format!("{api_base}/repos/{repo}/releases/latest");
    let resp = get(&http, &url, token, "application/vnd.github+json").send().await?;
    let status = resp.status().as_u16();
    match status {
        200 => {}
        // No release yet, or a private repository without (valid) token.
        404 => return Ok(None),
        401 | 403 => return Err(ProtocolError::Unauthorized),
        _ => return Err(ProtocolError::HttpStatus { status, body: resp.text().await.unwrap_or_default() }),
    }
    let rel: GhRelease = resp.json().await?;
    if rel.draft || rel.prerelease || !is_newer(&rel.tag_name, current) {
        return Ok(None);
    }
    let asset = |name: &str| rel.assets.iter().find(|a| a.name == name).map(|a| a.url.clone());
    let (Some(package_url), Some(sums_url)) = (asset(PACKAGE_ASSET), asset(SUMS_ASSET)) else {
        return Ok(None); // Release still being built.
    };
    Ok(Some(ReleaseInfo {
        version: rel.tag_name.trim_start_matches('v').to_string(),
        package_url,
        sums_url,
        notes: rel.body.unwrap_or_default(),
    }))
}

/// Expected SHA-256 of `file_name` in a `sha256sum`-style list.
pub fn expected_sha256(sums: &str, file_name: &str) -> Option<String> {
    sums.lines().find_map(|l| {
        let mut it = l.split_whitespace();
        let (hash, name) = (it.next()?, it.next()?);
        (name.trim_start_matches('*') == file_name && hash.len() == 64).then(|| hash.to_ascii_lowercase())
    })
}

/// Downloads the package of `release` into `dir` and checks it. Returns the package path;
/// a package that does not match its checksum is deleted, never returned.
pub async fn download_verified(release: &ReleaseInfo, token: Option<&str>, dir: &Path) -> Result<PathBuf> {
    let http = client()?;
    let fetch = |url: String| {
        let req = get(&http, &url, token, "application/octet-stream");
        async move {
            let resp = req.send().await?;
            let status = resp.status().as_u16();
            if !(200..300).contains(&status) {
                return Err(ProtocolError::HttpStatus { status, body: format!("download of {url}") });
            }
            Ok::<_, ProtocolError>(resp.bytes().await?)
        }
    };
    let sums = fetch(release.sums_url.clone()).await?;
    let expected = expected_sha256(&String::from_utf8_lossy(&sums), PACKAGE_ASSET)
        .ok_or_else(|| ProtocolError::HttpStatus { status: 422, body: "checksum of the package missing".into() })?;
    let package = fetch(release.package_url.clone()).await?;
    let actual = hex::encode(Sha256::digest(&package));
    if actual != expected {
        return Err(ProtocolError::HttpStatus {
            status: 422,
            body: format!("package checksum mismatch (expected {expected}, got {actual})"),
        });
    }
    tokio::fs::create_dir_all(dir).await?;
    let path = dir.join(PACKAGE_ASSET);
    tokio::fs::write(&path, &package).await?;
    Ok(path)
}

fn token_entry() -> Result<keyring::Entry> {
    keyring::Entry::new(KEYRING_SERVICE, KEYRING_TOKEN).map_err(|e| ProtocolError::Keyring(e.to_string()))
}

/// The GitHub token used for updates, if one was saved.
pub fn load_token() -> Option<String> {
    token_entry().ok()?.get_password().ok().filter(|t| !t.is_empty())
}

/// Saves (or, if empty, removes) the GitHub token used for updates.
pub fn save_token(token: &str) -> Result<()> {
    let e = token_entry()?;
    let res = if token.trim().is_empty() { e.delete_credential() } else { e.set_password(token.trim()) };
    match res {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(err) => Err(ProtocolError::Keyring(err.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_compare_numerically() {
        assert!(is_newer("v0.10.0", "0.9.9"));
        assert!(is_newer("v1.0.0", "0.99.0"));
        assert!(!is_newer("v0.2.0", "0.2.0"));
        assert!(!is_newer("v0.1.9", "0.2.0"));
        assert!(!is_newer("nightly", "0.2.0"));
        assert!(is_newer("v0.3", "0.2.9"));
    }

    #[test]
    fn checksum_list_is_read() {
        let sums = format!("{}  {PACKAGE_ASSET}\n{} *other.zip\n", "a".repeat(64), "b".repeat(64));
        assert_eq!(expected_sha256(&sums, PACKAGE_ASSET), Some("a".repeat(64)));
        assert_eq!(expected_sha256(&sums, "other.zip"), Some("b".repeat(64)));
        assert_eq!(expected_sha256(&sums, "absent.zip"), None);
    }
}
