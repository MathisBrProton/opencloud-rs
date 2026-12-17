//! Update check and download against a simulated GitHub API.

use std::sync::{Arc, Mutex};

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use oc_protocol::update::{check_latest, download_verified, PACKAGE_ASSET, SUMS_ASSET};
use sha2::{Digest, Sha256};

#[derive(Clone)]
struct Gh {
    base: String,
    tag: String,
    package: Vec<u8>,
    sums: String,
    tokens_seen: Arc<Mutex<Vec<String>>>,
}

fn auth_of(h: &HeaderMap) -> String {
    h.get("authorization").and_then(|v| v.to_str().ok()).unwrap_or("").to_string()
}

async fn latest(State(g): State<Gh>, h: HeaderMap) -> Response {
    g.tokens_seen.lock().unwrap().push(auth_of(&h));
    if auth_of(&h) != "Bearer secret" {
        return StatusCode::NOT_FOUND.into_response(); // private repository
    }
    axum::Json(serde_json::json!({
        "tag_name": g.tag,
        "draft": false,
        "prerelease": false,
        "body": "Notes",
        "assets": [
            {"name": PACKAGE_ASSET, "url": format!("{}/assets/1", g.base)},
            {"name": SUMS_ASSET, "url": format!("{}/assets/2", g.base)},
        ]
    }))
    .into_response()
}

async fn asset(State(g): State<Gh>, Path(id): Path<u32>, h: HeaderMap) -> Response {
    if auth_of(&h) != "Bearer secret" || h.get("accept").and_then(|v| v.to_str().ok()) != Some("application/octet-stream") {
        return StatusCode::NOT_FOUND.into_response();
    }
    match id {
        1 => g.package.clone().into_response(),
        _ => g.sums.clone().into_response(),
    }
}

async fn start(tag: &str, package: Vec<u8>, sums_of: Vec<u8>) -> Gh {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let sums = format!("{}  {PACKAGE_ASSET}\n", hex::encode(Sha256::digest(&sums_of)));
    let g = Gh { base, tag: tag.into(), package, sums, tokens_seen: Default::default() };
    let app = Router::new()
        .route("/repos/o/r/releases/latest", get(latest))
        .route("/assets/{id}", get(asset))
        .with_state(g.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    g
}

#[tokio::test]
async fn newer_release_is_found_downloaded_and_checked() {
    let pkg = b"PK fake package".to_vec();
    let g = start("v9.1.0", pkg.clone(), pkg.clone()).await;

    // Private repository: nothing without the token.
    assert_eq!(check_latest(&g.base, "o/r", None, "0.2.0").await.unwrap(), None);
    // Same or older version: nothing to do.
    assert_eq!(check_latest(&g.base, "o/r", Some("secret"), "9.1.0").await.unwrap(), None);

    let rel = check_latest(&g.base, "o/r", Some("secret"), "0.2.0").await.unwrap().expect("newer release");
    assert_eq!(rel.version, "9.1.0");
    let dir = tempfile::tempdir().unwrap();
    let path = download_verified(&rel, Some("secret"), dir.path()).await.unwrap();
    assert_eq!(std::fs::read(path).unwrap(), pkg);
}

#[tokio::test]
async fn tampered_package_is_refused() {
    let g = start("v9.1.0", b"altered".to_vec(), b"original".to_vec()).await;
    let rel = check_latest(&g.base, "o/r", Some("secret"), "0.2.0").await.unwrap().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let err = download_verified(&rel, Some("secret"), dir.path()).await.unwrap_err();
    assert!(err.to_string().contains("checksum mismatch"), "{err}");
    assert!(!dir.path().join(PACKAGE_ASSET).exists(), "a package failing its check is never kept");
}
