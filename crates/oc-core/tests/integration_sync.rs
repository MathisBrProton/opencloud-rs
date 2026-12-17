use std::collections::{BTreeMap, HashMap};
use std::convert::Infallible;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get};
use axum::Router;
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use futures_util::Stream;
use oc_core::config::{AppConfig, PerformanceConfig, SpaceSyncConfig, SyncMode};
use oc_core::db::SyncDb;
use oc_core::engine::SyncEngine;
use oc_protocol::auth::{TokenManager, TokenSet};
use oc_protocol::build_http_client;
use sha1::{Digest, Sha1};
use tokio::net::TcpListener;
use tokio::sync::broadcast;
use tokio_stream::wrappers::BroadcastStream;
use tokio_stream::StreamExt;
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
struct MockFile {
    data: Vec<u8>,
    etag: String,
    is_dir: bool,
    id: String,
}

#[derive(Clone)]
struct TusSession {
    rel_path: String,
    total_len: usize,
    buf: Vec<u8>,
}

struct MockServerInner {
    files: BTreeMap<String, MockFile>,
    tus_sessions: HashMap<String, TusSession>,
    propfind_paths: Vec<String>,
    etag_seq: u64,
    mkcol_count: usize,
    move_count: usize,
    put_count: usize,
    inject_tus_patch_fail_once: bool,
    fail_get_once: std::collections::HashSet<String>,
    /// GET of these paths returns altered content once (transfer corruption).
    corrupt_get_once: std::collections::HashSet<String>,
    /// GET of this path answers only after this delay.
    slow_get: Option<(String, Duration)>,
    /// PUT requests are answered only after this delay.
    slow_put: Option<Duration>,
    /// When set, DAV requests must carry this bearer token (401 otherwise).
    required_token: Option<String>,
    token_refreshes: usize,
    sse_tx: broadcast::Sender<String>,
}

impl MockServerInner {
    fn next_etag(&mut self) -> String {
        self.etag_seq += 1;
        format!("etag-{}", self.etag_seq)
    }

    fn bump_ancestors(&mut self, rel_path: &str) {
        let mut cur = rel_path.to_string();
        while let Some((parent, _)) = cur.rsplit_once('/') {
            let new_e = self.next_etag();
            if let Some(dir) = self.files.get_mut(parent) {
                dir.etag = new_e;
            }
            cur = parent.to_string();
        }
        let root_e = self.next_etag();
        if let Some(root) = self.files.get_mut("") {
            root.etag = root_e;
        }
    }

    fn put_file(&mut self, rel_path: &str, data: Vec<u8>) -> String {
        let etag = self.next_etag();
        let id = format!("id-{}", self.etag_seq);
        self.files.insert(
            rel_path.to_string(),
            MockFile {
                data,
                etag: etag.clone(),
                is_dir: false,
                id,
            },
        );
        self.bump_ancestors(rel_path);
        etag
    }

    fn mkdir(&mut self, rel_path: &str) {
        if !self.files.contains_key(rel_path) {
            let etag = self.next_etag();
            let id = format!("dir-{}", self.etag_seq);
            self.files.insert(
                rel_path.to_string(),
                MockFile {
                    data: Vec::new(),
                    etag,
                    is_dir: true,
                    id,
                },
            );
            self.bump_ancestors(rel_path);
        }
    }
}

#[derive(Clone)]
struct MockState {
    inner: Arc<Mutex<MockServerInner>>,
}

impl MockState {
    fn new() -> Self {
        let (sse_tx, _) = broadcast::channel(64);
        let mut files = BTreeMap::new();
        files.insert(
            String::new(),
            MockFile {
                data: Vec::new(),
                etag: "etag-root-0".into(),
                is_dir: true,
                id: "root".into(),
            },
        );
        Self {
            inner: Arc::new(Mutex::new(MockServerInner {
                files,
                tus_sessions: HashMap::new(),
                propfind_paths: Vec::new(),
                etag_seq: 0,
                mkcol_count: 0,
                move_count: 0,
                put_count: 0,
                inject_tus_patch_fail_once: false,
                fail_get_once: Default::default(),
                corrupt_get_once: Default::default(),
                slow_get: None,
                slow_put: None,
                required_token: None,
                token_refreshes: 0,
                sse_tx,
            })),
        }
    }

    async fn start() -> (Self, String) {
        let state = Self::new();
        let app = Router::new()
            .route(
                "/ocs/v2.php/apps/notifications/api/v1/notifications/sse",
                get(sse_handler),
            )
            .route("/dav/spaces/{space_id}", any(dav_root_handler))
            .route("/dav/spaces/{space_id}/", any(dav_root_handler))
            .route("/dav/spaces/{space_id}/{*path}", any(dav_path_handler))
            .route("/tus/{id}", any(tus_upload_handler))
            .route("/konnect/v1/token", axum::routing::post(token_handler))
            .with_state(state.clone());

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (state, format!("http://127.0.0.1:{}", addr.port()))
    }
}

async fn sse_handler(
    State(state): State<MockState>,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let rx = state.inner.lock().unwrap().sse_tx.subscribe();
    let stream = BroadcastStream::new(rx).filter_map(|res| match res {
        Ok(payload) => Some(Ok(Event::default()
            .event("clientlog-notification")
            .data(payload))),
        Err(_) => None,
    });
    Sse::new(stream).keep_alive(KeepAlive::default())
}

async fn token_handler(State(state): State<MockState>) -> Response {
    let mut inner = state.inner.lock().unwrap();
    inner.token_refreshes += 1;
    let fresh = format!("fresh-{}", inner.token_refreshes);
    inner.required_token = Some(fresh.clone());
    axum::Json(serde_json::json!({
        "access_token": fresh,
        "refresh_token": "test-refresh-2",
        "expires_in": 3600,
        "token_type": "Bearer",
    }))
    .into_response()
}

fn unauthorized(state: &MockState, headers: &HeaderMap) -> bool {
    let inner = state.inner.lock().unwrap();
    let Some(required) = &inner.required_token else { return false };
    headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .is_none_or(|v| v != format!("Bearer {required}"))
}

async fn dav_root_handler(
    State(state): State<MockState>,
    method: Method,
    headers: HeaderMap,
) -> Response {
    if unauthorized(&state, &headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    handle_dav(state, method, String::new(), headers, Bytes::new()).await
}

async fn dav_path_handler(
    State(state): State<MockState>,
    axum::extract::Path((_space_id, path)): axum::extract::Path<(String, String)>,
    method: Method,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if unauthorized(&state, &headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let decoded = percent_encoding::percent_decode_str(&path)
        .decode_utf8_lossy()
        .trim_matches('/')
        .to_string();
    handle_dav(state, method, decoded, headers, body).await
}

async fn handle_dav(
    state: MockState,
    method: Method,
    rel_path: String,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if method.as_str() == "PROPFIND" {
        let depth = headers
            .get("depth")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("1");
        let mut inner = state.inner.lock().unwrap();
        inner.propfind_paths.push(rel_path.clone());

        let Some(target) = inner.files.get(&rel_path).cloned() else {
            return StatusCode::NOT_FOUND.into_response();
        };

        let mut entries = vec![(rel_path.clone(), target.clone())];
        if depth != "0" && target.is_dir {
            let prefix = if rel_path.is_empty() {
                String::new()
            } else {
                format!("{rel_path}/")
            };
            for (k, v) in &inner.files {
                if k == &rel_path {
                    continue;
                }
                if let Some(rest) = k.strip_prefix(&prefix) {
                    if !rest.contains('/') {
                        entries.push((k.clone(), v.clone()));
                    }
                }
            }
        }

        let mut xml = String::from(
            r#"<?xml version="1.0" encoding="utf-8"?><D:multistatus xmlns:D="DAV:" xmlns:oc="http://owncloud.org/ns">"#,
        );
        for (p, item) in entries {
            let href = if p.is_empty() {
                "/dav/spaces/space-1/".to_string()
            } else {
                format!("/dav/spaces/space-1/{p}")
            };
            let rt = if item.is_dir {
                "<D:collection/>"
            } else {
                ""
            };
            let sha1_hex = hex::encode(Sha1::digest(&item.data));
            xml.push_str(&format!(
                "<D:response><D:href>{href}</D:href><D:propstat><D:prop>\
                 <D:getetag>\"{}\"</D:getetag>\
                 <D:getcontentlength>{}</D:getcontentlength>\
                 <D:resourcetype>{rt}</D:resourcetype>\
                 <oc:id>{}</oc:id>\
                 <oc:checksums><oc:checksum>SHA1:{sha1_hex}</oc:checksum></oc:checksums>\
                 </D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>",
                item.etag,
                item.data.len(),
                item.id
            ));
        }
        xml.push_str("</D:multistatus>");
        return (StatusCode::MULTI_STATUS, xml).into_response();
    }

    if method == Method::GET {
        let delay = {
            let inner = state.inner.lock().unwrap();
            inner.slow_get.as_ref().filter(|(p, _)| *p == rel_path).map(|(_, d)| *d)
        };
        if let Some(d) = delay {
            tokio::time::sleep(d).await;
        }
        let mut inner = state.inner.lock().unwrap();
        let corrupt = inner.corrupt_get_once.remove(&rel_path);
        if inner.fail_get_once.remove(&rel_path) {
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
        let Some(f) = inner.files.get(&rel_path) else {
            return StatusCode::NOT_FOUND.into_response();
        };
        let mut data = f.data.clone();
        if corrupt {
            data[0] ^= 0xFF;
        }
        let mut resp = (StatusCode::OK, data).into_response();
        resp.headers_mut().insert(
            "etag",
            HeaderValue::from_str(&format!("\"{}\"", f.etag)).unwrap(),
        );
        return resp;
    }

    if method == Method::PUT {
        let delay = state.inner.lock().unwrap().slow_put;
        if let Some(d) = delay {
            tokio::time::sleep(d).await;
        }
        let mut inner = state.inner.lock().unwrap();
        inner.put_count += 1;
        if let Some(if_match) = headers.get("if-match").and_then(|v| v.to_str().ok()) {
            let expected = if_match.trim_matches('"');
            if let Some(existing) = inner.files.get(&rel_path) {
                if existing.etag != expected {
                    return StatusCode::PRECONDITION_FAILED.into_response();
                }
            }
        }
        let etag = inner.put_file(&rel_path, body.to_vec());
        let mut resp = StatusCode::CREATED.into_response();
        resp.headers_mut()
            .insert("etag", HeaderValue::from_str(&format!("\"{etag}\"")).unwrap());
        return resp;
    }

    if method.as_str() == "MOVE" {
        let Some(dest_raw) = headers.get("destination").and_then(|v| v.to_str().ok()) else {
            return StatusCode::BAD_REQUEST.into_response();
        };
        let dest_path = dest_raw
            .find("/dav/")
            .map(|i| &dest_raw[i..])
            .unwrap_or(dest_raw);
        let decoded_dest = percent_encoding::percent_decode_str(dest_path)
            .decode_utf8_lossy()
            .trim_matches('/')
            .to_string();
        let to_rel = decoded_dest
            .strip_prefix("dav/spaces/space-1/")
            .unwrap_or(&decoded_dest)
            .trim_matches('/')
            .to_string();

        let mut inner = state.inner.lock().unwrap();
        if !inner.files.contains_key(&rel_path) {
            return StatusCode::NOT_FOUND.into_response();
        }
        inner.move_count += 1;
        let from_prefix = format!("{rel_path}/");
        let keys: Vec<String> = inner
            .files
            .keys()
            .filter(|k| *k == &rel_path || k.starts_with(&from_prefix))
            .cloned()
            .collect();
        for k in keys {
            if let Some(mut item) = inner.files.remove(&k) {
                let new_k = if k == rel_path {
                    to_rel.clone()
                } else {
                    format!("{to_rel}{}", &k[rel_path.len()..])
                };
                item.etag = inner.next_etag();
                inner.files.insert(new_k, item);
            }
        }
        inner.bump_ancestors(&rel_path);
        inner.bump_ancestors(&to_rel);
        return StatusCode::CREATED.into_response();
    }

    if method.as_str() == "MKCOL" {
        let mut inner = state.inner.lock().unwrap();
        inner.mkcol_count += 1;
        inner.mkdir(&rel_path);
        return StatusCode::CREATED.into_response();
    }

    if method == Method::DELETE {
        let mut inner = state.inner.lock().unwrap();
        let prefix = format!("{rel_path}/");
        inner
            .files
            .retain(|k, _| k != &rel_path && !k.starts_with(&prefix));
        inner.bump_ancestors(&rel_path);
        return StatusCode::NO_CONTENT.into_response();
    }

    if method == Method::POST && headers.contains_key("tus-resumable") {
        let total_len = headers
            .get("upload-length")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(0);
        let meta = headers
            .get("upload-metadata")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        let mut filename = "upload.bin".to_string();
        for kv in meta.split(',') {
            let parts: Vec<&str> = kv.trim().splitn(2, ' ').collect();
            if parts.len() == 2 && parts[0] == "filename" {
                if let Ok(dec) = STANDARD.decode(parts[1]) {
                    filename = String::from_utf8_lossy(&dec).to_string();
                }
            }
        }
        let full_rel = if rel_path.is_empty() {
            filename
        } else {
            format!("{rel_path}/{filename}")
        };
        let mut inner = state.inner.lock().unwrap();
        let id = format!("tus-{}", inner.etag_seq + 1);
        inner.etag_seq += 1;
        inner.tus_sessions.insert(
            id.clone(),
            TusSession {
                rel_path: full_rel,
                total_len,
                buf: Vec::with_capacity(total_len),
            },
        );
        let mut resp = StatusCode::CREATED.into_response();
        resp.headers_mut().insert(
            "location",
            HeaderValue::from_str(&format!("/tus/{id}")).unwrap(),
        );
        return resp;
    }

    StatusCode::METHOD_NOT_ALLOWED.into_response()
}

async fn tus_upload_handler(
    State(state): State<MockState>,
    axum::extract::Path(id): axum::extract::Path<String>,
    method: Method,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let mut inner = state.inner.lock().unwrap();
    if method == Method::HEAD {
        let Some(sess) = inner.tus_sessions.get(&id) else {
            return StatusCode::NOT_FOUND.into_response();
        };
        let mut resp = StatusCode::OK.into_response();
        resp.headers_mut().insert(
            "upload-offset",
            HeaderValue::from_str(&sess.buf.len().to_string()).unwrap(),
        );
        return resp;
    }

    if method == Method::PATCH {
        if inner.inject_tus_patch_fail_once {
            inner.inject_tus_patch_fail_once = false;
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
        let offset = headers
            .get("upload-offset")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(0);
        let Some(sess) = inner.tus_sessions.get_mut(&id) else {
            return StatusCode::NOT_FOUND.into_response();
        };
        if offset != sess.buf.len() {
            return StatusCode::CONFLICT.into_response();
        }
        sess.buf.extend_from_slice(&body);
        let new_off = sess.buf.len();
        let done = new_off >= sess.total_len;
        let rel = sess.rel_path.clone();
        let final_buf = if done {
            Some(sess.buf.clone())
        } else {
            None
        };

        let mut resp = StatusCode::NO_CONTENT.into_response();
        resp.headers_mut().insert(
            "upload-offset",
            HeaderValue::from_str(&new_off.to_string()).unwrap(),
        );
        if let Some(data) = final_buf {
            let etag = inner.put_file(&rel, data);
            resp.headers_mut()
                .insert("etag", HeaderValue::from_str(&format!("\"{etag}\"")).unwrap());
        }
        return resp;
    }

    StatusCode::METHOD_NOT_ALLOWED.into_response()
}

fn make_engine(base_url: &str, local_dir: &std::path::Path, tus_threshold: u64) -> SyncEngine {
    let http = build_http_client().unwrap();
    let tokens = TokenManager::new(
        http.clone(),
        base_url,
        TokenSet {
            access_token: "test-token".into(),
            refresh_token: Some("test-refresh".into()),
            expires_at_unix: chrono::Utc::now().timestamp() + 3600,
            token_endpoint: format!("{base_url}/konnect/v1/token"),
            client_id: "OpenCloudDesktop".into(),
        },
        false,
    );
    let cfg = AppConfig {
        account: Some(oc_core::config::AccountConfig {
            server_url: base_url.to_string(),
            display_name: None,
        }),
        spaces: vec![SpaceSyncConfig {
            space_id: "space-1".into(),
            name: "Personnel".into(),
            local_path: local_dir.to_path_buf(),
            dav_url: format!("{base_url}/dav/spaces/space-1"),
            mode: SyncMode::Local,
            paused: false,
        }],
        performance: PerformanceConfig {
            debounce_ms: 80,
            max_concurrent_transfers: 4,
            fallback_poll_secs: 300,
            tus_threshold_bytes: tus_threshold,
        },
        ipc_port: 0,
        update: Default::default(),
    };
    let db = SyncDb::open_in_memory().unwrap();
    SyncEngine::new(http, cfg, db, tokens)
}

#[tokio::test]
async fn test_bidirectional_sync_integrity() {
    let (mock, url) = MockState::start().await;
    {
        let mut inner = mock.inner.lock().unwrap();
        inner.mkdir("Docs");
        inner.put_file("Docs/remote.txt", b"hello from server".to_vec());
    }

    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("local.txt"), b"hello from windows").unwrap();

    let engine = make_engine(&url, tmp.path(), 10_000_000);
    let stats = engine.sync_all_once(false).await.unwrap();
    assert!(!stats[0].skipped_unchanged);

    assert_eq!(
        std::fs::read(tmp.path().join("Docs/remote.txt")).unwrap(),
        b"hello from server"
    );
    assert_eq!(
        mock.inner.lock().unwrap().files.get("local.txt").unwrap().data,
        b"hello from windows"
    );

    // Second sync re-walks what our own upload changed (the root ETag is never re-read
    // after a pass, so changes made by others meanwhile cannot be hidden), with no work to do.
    let stats2 = engine.sync_all_once(false).await.unwrap();
    assert_eq!(stats2[0].actions_executed, 0);

    // Third sync must skip unchanged in 1 PROPFIND!
    let stats3 = engine.sync_all_once(false).await.unwrap();
    assert!(stats3[0].skipped_unchanged);
    assert_eq!(stats3[0].propfind_requests, 1);
}

#[tokio::test]
async fn test_remote_change_during_local_upload_is_not_hidden() {
    let (mock, url) = MockState::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let engine = make_engine(&url, tmp.path(), 10_000_000);
    engine.sync_all_once(false).await.unwrap();

    // Someone adds a file on the server, then we upload through the watcher fast path
    // before any remote pass ran.
    mock.inner.lock().unwrap().put_file("from-web.txt", b"web".to_vec());
    std::fs::write(tmp.path().join("mine.txt"), b"mine").unwrap();
    let space = engine.config.spaces[0].clone();
    engine
        .handle_local_events(
            &space,
            vec![oc_core::watcher::SettledEvent {
                rel_path: "mine.txt".into(),
                kind: oc_core::watcher::CoalescedKind::Upsert,
            }],
        )
        .await
        .unwrap();

    engine.sync_all_once(false).await.unwrap();
    assert_eq!(std::fs::read(tmp.path().join("from-web.txt")).unwrap(), b"web");
}

#[tokio::test]
async fn test_failing_file_does_not_block_others_and_is_retried() {
    let (mock, url) = MockState::start().await;
    {
        let mut inner = mock.inner.lock().unwrap();
        inner.mkdir("New");
        inner.put_file("New/a.txt", b"a".to_vec());
        inner.put_file("New/b.txt", b"b".to_vec());
    }
    mock.inner.lock().unwrap().fail_get_once.insert("New/b.txt".into());
    let tmp = tempfile::tempdir().unwrap();
    let engine = make_engine(&url, tmp.path(), 10_000_000);
    let stats = engine.sync_all_once(false).await.unwrap();
    assert_eq!(stats[0].failed, 1);
    // The failure did not stop the rest of the pass.
    assert_eq!(std::fs::read(tmp.path().join("New").join("a.txt")).unwrap(), b"a");
    assert!(engine.subscribe_status().borrow().last_error.is_some());

    // The server error is gone: the next pass must still fetch the missing file.
    let stats = engine.sync_all_once(false).await.unwrap();
    assert_eq!(stats[0].failed, 0);
    assert_eq!(std::fs::read(tmp.path().join("New").join("b.txt")).unwrap(), b"b");
    let snap = engine.subscribe_status().borrow().clone();
    assert_eq!(snap.failed_items, 0);
    assert!(snap.last_error.is_none());
}

#[tokio::test]
async fn test_corrupted_download_is_rejected_and_retried() {
    let (mock, url) = MockState::start().await;
    mock.inner.lock().unwrap().put_file("doc.txt", b"contenu exact".to_vec());
    mock.inner.lock().unwrap().corrupt_get_once.insert("doc.txt".into());
    let tmp = tempfile::tempdir().unwrap();
    let engine = make_engine(&url, tmp.path(), 10_000_000);

    // Checksum differs from the server's: nothing written, no temporary file left.
    let stats = engine.sync_all_once(false).await.unwrap();
    assert_eq!(stats[0].failed, 1);
    let names: Vec<_> = std::fs::read_dir(tmp.path()).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert!(names.is_empty(), "nothing may be written from a corrupted download: {names:?}");

    // Transient: retried on the next pass, and right this time.
    let stats = engine.sync_all_once(false).await.unwrap();
    assert_eq!(stats[0].failed, 0);
    assert_eq!(std::fs::read(tmp.path().join("doc.txt")).unwrap(), b"contenu exact");
}

#[tokio::test]
async fn test_local_edit_during_download_is_never_overwritten() {
    let (mock, url) = MockState::start().await;
    mock.inner.lock().unwrap().put_file("doc.txt", b"v1".to_vec());
    let tmp = tempfile::tempdir().unwrap();
    let engine = Arc::new(make_engine(&url, tmp.path(), 10_000_000));
    engine.sync_all_once(false).await.unwrap();
    let local = tmp.path().join("doc.txt");
    assert_eq!(std::fs::read(&local).unwrap(), b"v1");

    // A new server version, slow to download; the user edits the file meanwhile.
    {
        let mut inner = mock.inner.lock().unwrap();
        inner.put_file("doc.txt", b"v2 serveur".to_vec());
        inner.slow_get = Some(("doc.txt".into(), Duration::from_millis(800)));
    }
    let e = engine.clone();
    let pass = tokio::spawn(async move { e.sync_all_once(false).await.unwrap() });
    tokio::time::sleep(Duration::from_millis(300)).await;
    std::fs::write(&local, b"edition locale pendant le telechargement").unwrap();
    pass.await.unwrap();
    assert_eq!(std::fs::read(&local).unwrap(), b"edition locale pendant le telechargement");

    // Next passes: both versions are kept, nothing lost.
    mock.inner.lock().unwrap().slow_get = None;
    for _ in 0..3 {
        engine.sync_all_once(false).await.unwrap();
    }
    let mut contents: Vec<Vec<u8>> = std::fs::read_dir(tmp.path())
        .unwrap()
        .map(|e| std::fs::read(e.unwrap().path()).unwrap())
        .collect();
    contents.sort();
    assert!(contents.contains(&b"v2 serveur".to_vec()), "server version kept");
    assert!(contents.contains(&b"edition locale pendant le telechargement".to_vec()), "local edit kept");
}

#[tokio::test]
async fn test_file_edited_during_upload_is_sent_again() {
    let (mock, url) = MockState::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let engine = make_engine(&url, tmp.path(), 10_000_000);
    engine.sync_all_once(false).await.unwrap();

    // The upload is answered slowly: the file is edited while it is being sent.
    let local = tmp.path().join("doc.txt");
    std::fs::write(&local, vec![b'a'; 200_000]).unwrap();
    mock.inner.lock().unwrap().slow_put = Some(Duration::from_millis(800));
    let edit = {
        let local = local.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            std::fs::write(&local, b"version finale").unwrap();
        })
    };
    let stats = engine.sync_all_once(false).await.unwrap();
    edit.await.unwrap();
    assert_eq!(stats[0].failed, 1, "a file changed during its upload is not reported as synced");

    // Next pass: the final version is sent, without any conflict copy.
    mock.inner.lock().unwrap().slow_put = None;
    let stats = engine.sync_all_once(false).await.unwrap();
    assert_eq!(stats[0].failed, 0);
    assert_eq!(mock.inner.lock().unwrap().files["doc.txt"].data, b"version finale");
    assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 1, "no conflict copy");
}

#[tokio::test]
async fn test_read_only_local_file_is_updated_and_stays_read_only() {
    let (mock, url) = MockState::start().await;
    mock.inner.lock().unwrap().put_file("ro.txt", b"v1".to_vec());
    let tmp = tempfile::tempdir().unwrap();
    let engine = make_engine(&url, tmp.path(), 10_000_000);
    engine.sync_all_once(false).await.unwrap();
    let local = tmp.path().join("ro.txt");
    let mut perm = std::fs::metadata(&local).unwrap().permissions();
    perm.set_readonly(true);
    std::fs::set_permissions(&local, perm).unwrap();

    mock.inner.lock().unwrap().put_file("ro.txt", b"v2 serveur".to_vec());
    let stats = engine.sync_all_once(false).await.unwrap();
    assert_eq!(stats[0].failed, 0);
    assert_eq!(std::fs::read(&local).unwrap(), b"v2 serveur");
    assert!(std::fs::metadata(&local).unwrap().permissions().readonly(), "read-only flag kept");
    assert_eq!(engine.sync_all_once(false).await.unwrap()[0].failed, 0);

    // Deleted on the server: the read-only local copy goes too.
    {
        let mut inner = mock.inner.lock().unwrap();
        inner.files.remove("ro.txt");
        inner.bump_ancestors("ro.txt");
    }
    assert_eq!(engine.sync_all_once(false).await.unwrap()[0].failed, 0);
    assert!(!local.exists(), "read-only file deleted like any other");
}

#[tokio::test]
async fn test_upload_already_on_server_is_not_a_conflict() {
    // A previous run sent the new version and stopped before recording it: the server holds
    // exactly the local content under a new ETag, the baseline still has the old one.
    let (mock, url) = MockState::start().await;
    mock.inner.lock().unwrap().put_file("doc.txt", b"v1".to_vec());
    let tmp = tempfile::tempdir().unwrap();
    let engine = make_engine(&url, tmp.path(), 10_000_000);
    engine.sync_all_once(false).await.unwrap();

    let local = tmp.path().join("doc.txt");
    std::fs::write(&local, b"v2 deja envoyee").unwrap();
    mock.inner.lock().unwrap().put_file("doc.txt", b"v2 deja envoyee".to_vec());
    // Sent from the watcher (no remote scan before), the If-Match upload gets 412.
    let space = engine.config.spaces[0].clone();
    engine
        .handle_local_events(&space, vec![oc_core::watcher::SettledEvent {
            rel_path: "doc.txt".into(),
            kind: oc_core::watcher::CoalescedKind::Upsert,
        }])
        .await
        .unwrap();
    engine.sync_all_once(false).await.unwrap();

    let names: Vec<_> = std::fs::read_dir(tmp.path()).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert_eq!(names.len(), 1, "no conflict copy for identical content: {names:?}");
    assert_eq!(engine.subscribe_status().borrow().conflict_count, 0);
    assert_eq!(std::fs::read(&local).unwrap(), b"v2 deja envoyee");
    assert_eq!(engine.sync_all_once(false).await.unwrap()[0].actions_executed, 0);
}

async fn make_conflict(mock: &MockState, engine: &SyncEngine, root: &std::path::Path, name: &str) -> oc_core::db::ConflictRecord {
    mock.inner.lock().unwrap().put_file(name, b"v1".to_vec());
    engine.sync_all_once(false).await.unwrap();
    std::fs::write(root.join(name), b"version locale").unwrap();
    mock.inner.lock().unwrap().put_file(name, b"version serveur".to_vec());
    engine.sync_all_once(false).await.unwrap();
    let c = engine.db.list_unresolved_conflicts().unwrap();
    let rec = c.into_iter().find(|c| c.rel_path == name).expect("conflict recorded");
    assert_eq!(std::fs::read(root.join(&rec.conflict_path)).unwrap(), b"version locale");
    assert_eq!(std::fs::read(root.join(name)).unwrap(), b"version serveur");
    rec
}

#[tokio::test]
async fn test_conflict_resolution_choices() {
    use oc_core::conflict::{resolve_conflict, ConflictChoice};
    let (mock, url) = MockState::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let engine = make_engine(&url, root, 10_000_000);
    let discard = |p: &std::path::Path| std::fs::remove_file(p);

    // Keep mine: the local version replaces the server one, on both sides.
    let rec = make_conflict(&mock, &engine, root, "mine.txt").await;
    resolve_conflict(&engine.db, root, &rec, ConflictChoice::KeepLocal, discard).unwrap();
    engine.sync_all_once(false).await.unwrap();
    assert_eq!(mock.inner.lock().unwrap().files["mine.txt"].data, b"version locale");
    assert_eq!(std::fs::read(root.join("mine.txt")).unwrap(), b"version locale");
    assert!(!root.join(&rec.conflict_path).exists());

    // Keep the server's: the local copy is discarded, nothing sent.
    let rec = make_conflict(&mock, &engine, root, "theirs.txt").await;
    resolve_conflict(&engine.db, root, &rec, ConflictChoice::KeepServer, discard).unwrap();
    engine.sync_all_once(false).await.unwrap();
    assert_eq!(mock.inner.lock().unwrap().files["theirs.txt"].data, b"version serveur");
    assert!(!root.join(&rec.conflict_path).exists());

    // Keep both: the local copy becomes an ordinary file, sent to the server.
    let rec = make_conflict(&mock, &engine, root, "both.txt").await;
    resolve_conflict(&engine.db, root, &rec, ConflictChoice::KeepBoth, discard).unwrap();
    engine.sync_all_once(false).await.unwrap();
    let files = mock.inner.lock().unwrap().files.clone();
    assert_eq!(files["both.txt"].data, b"version serveur");
    let kept: Vec<_> = files.iter().filter(|(k, _)| k.starts_with("both (version locale ")).collect();
    assert_eq!(kept.len(), 1, "the local version is sent under a new name");
    assert_eq!(kept[0].1.data, b"version locale");

    // Everything settled, and a conflict copy deleted by hand is forgotten too.
    assert_eq!(engine.db.unresolved_conflict_count().unwrap(), 0);
    let rec = make_conflict(&mock, &engine, root, "by-hand.txt").await;
    std::fs::remove_file(root.join(&rec.conflict_path)).unwrap();
    engine.sync_all_once(false).await.unwrap();
    assert_eq!(engine.subscribe_status().borrow().conflict_count, 0);
    assert_eq!(engine.sync_all_once(false).await.unwrap()[0].actions_executed, 0);
}

#[tokio::test]
async fn test_sse_push_latency_under_500ms() {
    let (mock, url) = MockState::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let engine = Arc::new(make_engine(&url, tmp.path(), 10_000_000));

    let cancel = CancellationToken::new();
    let eng_run = engine.clone();
    let c2 = cancel.clone();
    let handle = tokio::spawn(async move {
        let _ = eng_run.run_forever(c2).await;
    });

    // Wait until SSE is connected.
    let mut rx = engine.subscribe_status();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !rx.borrow().sse_connected {
            rx.changed().await.unwrap();
        }
    })
    .await
    .expect("SSE failed to connect");

    // Push a remote file and fire SSE notification.
    let t0 = Instant::now();
    {
        let mut inner = mock.inner.lock().unwrap();
        inner.put_file("instant.txt", b"instant macOS feel!".to_vec());
        let _ = inner
            .sse_tx
            .send(r#"{"type":"file-touched","spaceid":"space-1"}"#.to_string());
    }

    let target = tmp.path().join("instant.txt");
    tokio::time::timeout(Duration::from_millis(500), async {
        loop {
            if target.exists() && std::fs::read(&target).ok().as_deref() == Some(b"instant macOS feel!") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("SSE sync took >= 500ms!");

    let elapsed = t0.elapsed();
    eprintln!("SSE push sync latency: {:?}", elapsed);
    cancel.cancel();
    let _ = handle.await;
}

#[tokio::test]
async fn test_rapid_burst_100_files_and_temp_drop() {
    let (mock, url) = MockState::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let engine = Arc::new(make_engine(&url, tmp.path(), 10_000_000));

    let cancel = CancellationToken::new();
    let eng_run = engine.clone();
    let c2 = cancel.clone();
    let handle = tokio::spawn(async move {
        let _ = eng_run.run_forever(c2).await;
    });

    tokio::time::sleep(Duration::from_millis(150)).await;

    // Burst: 80 real files modified multiple times + 20 temp files created & immediately deleted.
    for i in 0..80 {
        let p = tmp.path().join(format!("burst_{i:03}.txt"));
        std::fs::write(&p, format!("v1-{i}")).unwrap();
        std::fs::write(&p, format!("v2-{i}")).unwrap();
    }
    for i in 0..20 {
        let p = tmp.path().join(format!("ephemeral_{i:02}.dat"));
        std::fs::write(&p, b"temp").unwrap();
        std::fs::remove_file(&p).unwrap();
    }

    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let count = {
                let inner = mock.inner.lock().unwrap();
                (0..80)
                    .filter(|i| {
                        inner
                            .files
                            .get(&format!("burst_{i:03}.txt"))
                            .is_some_and(|f| f.data == format!("v2-{i}").as_bytes())
                    })
                    .count()
            };
            if count == 80 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
    })
    .await
    .expect("not all burst files synced cleanly");

    {
        let inner = mock.inner.lock().unwrap();
        for i in 0..20 {
            assert!(
                !inner.files.contains_key(&format!("ephemeral_{i:02}.dat")),
                "ephemeral file should never have been uploaded"
            );
        }
    }
    assert_eq!(engine.db.unresolved_conflict_count().unwrap(), 0);

    cancel.cancel();
    let _ = handle.await;
}

#[tokio::test]
async fn test_concurrent_conflict_preservation() {
    let (mock, url) = MockState::start().await;
    {
        let mut inner = mock.inner.lock().unwrap();
        inner.put_file("shared.txt", b"v1".to_vec());
    }

    let tmp = tempfile::tempdir().unwrap();
    let engine = make_engine(&url, tmp.path(), 10_000_000);
    engine.sync_all_once(false).await.unwrap();

    // Modify both sides with different content & bump mtime.
    {
        let mut inner = mock.inner.lock().unwrap();
        inner.put_file("shared.txt", b"remote-v2".to_vec());
    }
    let local_file = tmp.path().join("shared.txt");
    std::fs::write(&local_file, b"local-v2-longer").unwrap();

    engine.sync_all_once(false).await.unwrap();

    assert_eq!(std::fs::read(&local_file).unwrap(), b"remote-v2");
    assert_eq!(engine.db.unresolved_conflict_count().unwrap(), 1);
    let conflict_exists = std::fs::read_dir(tmp.path())
        .unwrap()
        .filter_map(|e| e.ok())
        .any(|e| {
            let name = e.file_name().to_string_lossy().to_string();
            name.starts_with("shared (conflict ")
                && std::fs::read(e.path()).ok().as_deref() == Some(b"local-v2-longer")
        });
    assert!(conflict_exists, "local conflict copy must preserve local edits");
}

#[tokio::test]
async fn test_tus_resumable_chunked_upload_with_injected_error() {
    let (mock, url) = MockState::start().await;
    mock.inner.lock().unwrap().inject_tus_patch_fail_once = true;

    let tmp = tempfile::tempdir().unwrap();
    // 1.2 MB file with 300 KB TUS threshold -> 4 chunks + injected transient 500 on chunk 1!
    let payload: Vec<u8> = (0..1_200_000).map(|i| (i % 251) as u8).collect();
    std::fs::write(tmp.path().join("big.bin"), &payload).unwrap();

    let engine = make_engine(&url, tmp.path(), 300_000);
    engine.sync_all_once(false).await.unwrap();

    let remote = mock.inner.lock().unwrap().files.get("big.bin").unwrap().data.clone();
    assert_eq!(remote.len(), payload.len());
    assert_eq!(Sha1::digest(&remote), Sha1::digest(&payload));
}

#[tokio::test]
async fn test_targeted_etag_tree_walk_efficiency() {
    let (mock, url) = MockState::start().await;
    {
        let mut inner = mock.inner.lock().unwrap();
        for i in 0..10 {
            let dir = format!("dir-{i:02}");
            inner.mkdir(&dir);
            inner.put_file(&format!("{dir}/file.txt"), format!("data-{i}").into_bytes());
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let engine = make_engine(&url, tmp.path(), 10_000_000);
    engine.sync_all_once(false).await.unwrap();

    // Clear recorded PROPFIND paths, then modify ONLY dir-03/file.txt on server.
    {
        let mut inner = mock.inner.lock().unwrap();
        inner.propfind_paths.clear();
        inner.put_file("dir-03/file.txt", b"updated-03".to_vec());
    }

    let stats = engine.sync_all_once(false).await.unwrap();
    let recorded = mock.inner.lock().unwrap().propfind_paths.clone();

    assert_eq!(
        std::fs::read(tmp.path().join("dir-03/file.txt")).unwrap(),
        b"updated-03"
    );
    // Must only inspect root ("") and "dir-03", never the other 9 unchanged directories!
    assert!(!recorded.iter().any(|p| p == "dir-00" || p == "dir-09"), "scanned unchanged dirs: {recorded:?}");
    assert!(recorded.iter().any(|p| p == "dir-03"), "did not scan dir-03: {recorded:?}");
    assert!(stats[0].propfind_requests <= 4, "too many propfinds: {}", stats[0].propfind_requests);
}

#[tokio::test]
async fn test_local_rename_and_folder_move_uses_webdav_move() {
    let (mock, url) = MockState::start().await;
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("doc.txt"), b"important payload").unwrap();
    std::fs::create_dir_all(tmp.path().join("FolderA")).unwrap();
    std::fs::write(tmp.path().join("FolderA/sub.txt"), b"nested payload").unwrap();

    let engine = Arc::new(make_engine(&url, tmp.path(), 10_000_000));
    // Converge before the daemon loop starts, so the renames below are seen by the watcher
    // and not by a full pass still running (a full pass has no rename detection).
    engine.sync_all_once(false).await.unwrap();
    engine.sync_all_once(false).await.unwrap();
    let cancel = CancellationToken::new();
    let eng_run = engine.clone();
    let c2 = cancel.clone();
    let handle = tokio::spawn(async move {
        let _ = eng_run.run_forever(c2).await;
    });

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let ready = {
                let inner = mock.inner.lock().unwrap();
                inner.files.contains_key("doc.txt") && inner.files.contains_key("FolderA/sub.txt")
            };
            if ready {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("initial upload timed out");

    // Wait until the daemon loop is up (initial pass done, SSE and watchers started) and its
    // immediate first poll tick is over, so the renames go through the watcher.
    tokio::time::timeout(Duration::from_secs(5), async {
        while !engine.subscribe_status().borrow().sse_connected {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("daemon loop did not start");
    tokio::time::sleep(Duration::from_millis(200)).await;

    {
        let mut inner = mock.inner.lock().unwrap();
        inner.put_count = 0;
        inner.move_count = 0;
    }

    std::fs::rename(tmp.path().join("doc.txt"), tmp.path().join("doc_renamed.txt")).unwrap();
    std::fs::rename(tmp.path().join("FolderA"), tmp.path().join("FolderB")).unwrap();

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let done = {
                let inner = mock.inner.lock().unwrap();
                inner.files.contains_key("doc_renamed.txt")
                    && inner.files.contains_key("FolderB/sub.txt")
                    && !inner.files.contains_key("doc.txt")
                    && !inner.files.contains_key("FolderA")
                    && !inner.files.contains_key("FolderA/sub.txt")
            };
            if done {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("WebDAV MOVE sync timed out");

    let (moves, puts) = {
        let inner = mock.inner.lock().unwrap();
        (inner.move_count, inner.put_count)
    };
    assert!(moves >= 2, "expected >= 2 WebDAV MOVE calls, got {moves}");
    assert_eq!(puts, 0, "expected 0 PUT re-uploads during rename/move, got {puts}");

    cancel.cancel();
    let _ = handle.await;
}

#[tokio::test]
async fn test_bench_nested_small_files_upload() {
    let (mock, url) = MockState::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let payload = vec![b'x'; 2048];
    for m in 0..10 {
        let dir = tmp.path().join(format!("project/src/mod_{m:02}"));
        std::fs::create_dir_all(&dir).unwrap();
        for f in 0..50 {
            std::fs::write(dir.join(format!("file_{f:02}.txt")), &payload).unwrap();
        }
    }

    let engine = make_engine(&url, tmp.path(), 10_000_000);
    let t0 = Instant::now();
    let stats = engine.sync_all_once(false).await.unwrap();
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;

    let (mkcols, puts, propfinds, file_count) = {
        let inner = mock.inner.lock().unwrap();
        let files_only = inner.files.iter().filter(|(k, v)| !k.is_empty() && !v.is_dir).count();
        (inner.mkcol_count, inner.put_count, inner.propfind_paths.len(), files_only)
    };
    let files_per_sec = 500.0 / (elapsed_ms / 1000.0).max(0.0001);
    let total_http = mkcols + puts + propfinds;
    eprintln!(
        "BENCH 500 nested files (2KB): elapsed={elapsed_ms:.1}ms ({files_per_sec:.1} files/s) mkcol={mkcols} put={puts} propfind={propfinds} total_http={total_http} actions={}",
        stats[0].actions_executed
    );
    assert_eq!(file_count, 500);
    assert!(mkcols <= 15, "expected <= 15 MKCOLs after deduplication, got {mkcols}");
}

impl MockServerInner {
    /// Server-side rename of `from` (and its subtree) to `to`, keeping ids and file etags.
    fn rename_tree(&mut self, from: &str, to: &str) {
        let prefix = format!("{from}/");
        let keys: Vec<String> = self
            .files
            .keys()
            .filter(|k| k.as_str() == from || k.starts_with(&prefix))
            .cloned()
            .collect();
        for k in keys {
            let f = self.files.remove(&k).unwrap();
            let new_key = format!("{to}{}", &k[from.len()..]);
            self.files.insert(new_key, f);
        }
        self.bump_ancestors(to);
    }
}

fn local_names(dir: &std::path::Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| !n.starts_with(".oc-rs"))
        .collect();
    names.sort();
    names
}

#[tokio::test]
async fn test_remote_case_only_rename_keeps_files_everywhere() {
    if !oc_core::planner::CASE_INSENSITIVE_FS {
        return;
    }
    let (mock, url) = MockState::start().await;
    {
        let mut inner = mock.inner.lock().unwrap();
        inner.put_file("Report.pdf", b"report".to_vec());
        inner.mkdir("Docs");
        inner.put_file("Docs/A.txt", b"aaa".to_vec());
    }
    let tmp = tempfile::tempdir().unwrap();
    let engine = make_engine(&url, tmp.path(), 10_000_000);
    engine.sync_all_once(false).await.unwrap();
    assert_eq!(local_names(tmp.path()), ["Docs", "Report.pdf"]);

    {
        let mut inner = mock.inner.lock().unwrap();
        inner.rename_tree("Report.pdf", "report.pdf");
        inner.rename_tree("Docs", "docs");
        inner.rename_tree("docs/A.txt", "docs/a.txt");
    }
    // Several passes: the first renames locally, later ones must stay stable.
    for _ in 0..3 {
        engine.sync_all_once(false).await.unwrap();
    }

    assert_eq!(local_names(tmp.path()), ["docs", "report.pdf"]);
    assert_eq!(local_names(&tmp.path().join("docs")), ["a.txt"]);
    assert_eq!(std::fs::read(tmp.path().join("report.pdf")).unwrap(), b"report");
    assert_eq!(std::fs::read(tmp.path().join("docs").join("a.txt")).unwrap(), b"aaa");
    let inner = mock.inner.lock().unwrap();
    assert_eq!(inner.files.get("report.pdf").unwrap().data, b"report");
    assert_eq!(inner.files.get("docs/a.txt").unwrap().data, b"aaa");
    assert!(!inner.files.contains_key("Report.pdf"));
}

#[tokio::test]
async fn test_local_case_only_rename_offline_moves_on_server() {
    if !oc_core::planner::CASE_INSENSITIVE_FS {
        return;
    }
    let (mock, url) = MockState::start().await;
    {
        let mut inner = mock.inner.lock().unwrap();
        inner.put_file("Report.pdf", b"report".to_vec());
    }
    let tmp = tempfile::tempdir().unwrap();
    let engine = make_engine(&url, tmp.path(), 10_000_000);
    engine.sync_all_once(false).await.unwrap();
    let id_before = mock.inner.lock().unwrap().files.get("Report.pdf").unwrap().id.clone();

    // Renamed while the client is not running (no watcher event).
    std::fs::rename(tmp.path().join("Report.pdf"), tmp.path().join("report.pdf")).unwrap();
    for _ in 0..3 {
        engine.sync_all_once(false).await.unwrap();
    }

    let inner = mock.inner.lock().unwrap();
    assert!(!inner.files.contains_key("Report.pdf"));
    let moved = inner.files.get("report.pdf").expect("renamed file missing on server");
    assert_eq!(moved.data, b"report");
    assert_eq!(moved.id, id_before, "must be a MOVE (same file id), not delete + upload");
    drop(inner);
    assert_eq!(local_names(tmp.path()), ["report.pdf"]);
}

#[tokio::test]
async fn test_names_invalid_on_windows_are_reported_not_blocking() {
    if !cfg!(windows) {
        return;
    }
    let (mock, url) = MockState::start().await;
    {
        let mut inner = mock.inner.lock().unwrap();
        inner.put_file("ok.txt", b"ok".to_vec());
        inner.put_file("bad:name.txt", b"x".to_vec());
        inner.mkdir("dir?");
        inner.put_file("dir?/inside.txt", b"y".to_vec());
        inner.put_file("CON.txt", b"z".to_vec());
        inner.put_file("trailing.", b"w".to_vec());
    }
    let tmp = tempfile::tempdir().unwrap();
    let engine = make_engine(&url, tmp.path(), 10_000_000);
    for _ in 0..3 {
        let stats = engine.sync_all_once(false).await.unwrap();
        assert_eq!(stats[0].failed, 0, "invalid names must not be retried as failures");
    }
    assert_eq!(std::fs::read(tmp.path().join("ok.txt")).unwrap(), b"ok");
    let snap = engine.subscribe_status().borrow().clone();
    assert_eq!(snap.failed_items, 4, "each unusable name reported once (dir? covers its child)");

    // Renamed to a valid name on the server: synced, and the issue disappears.
    {
        let mut inner = mock.inner.lock().unwrap();
        let f = inner.files.remove("bad:name.txt").unwrap();
        inner.files.insert("good name.txt".into(), f);
        inner.bump_ancestors("good name.txt");
    }
    engine.sync_all_once(false).await.unwrap();
    assert_eq!(std::fs::read(tmp.path().join("good name.txt")).unwrap(), b"x");
    assert_eq!(engine.subscribe_status().borrow().failed_items, 3);
}

/// A local folder that cannot be read must not be taken for deleted (no remote deletion).
#[cfg(windows)]
#[tokio::test]
async fn test_unreadable_local_folder_is_never_deleted_remotely() {
    let (mock, url) = MockState::start().await;
    {
        let mut inner = mock.inner.lock().unwrap();
        inner.mkdir("Prive");
        inner.put_file("Prive/secret.txt", b"s".to_vec());
        inner.put_file("libre.txt", b"l".to_vec());
    }
    let tmp = tempfile::tempdir().unwrap();
    let engine = make_engine(&url, tmp.path(), 10_000_000);
    engine.sync_all_once(false).await.unwrap();

    let dir = tmp.path().join("Prive");
    let icacls = |args: &[&str]| {
        let st = std::process::Command::new("icacls").arg(&dir).args(args).output().unwrap();
        assert!(st.status.success(), "{}", String::from_utf8_lossy(&st.stdout));
    };
    icacls(&["/deny", "*S-1-1-0:(RD)"]); // Everyone: no listing
    let res = engine.sync_all_once(true).await;
    icacls(&["/remove:d", "*S-1-1-0"]);
    res.unwrap();

    let inner = mock.inner.lock().unwrap();
    assert!(inner.files.contains_key("Prive/secret.txt"), "remote copy must survive");
    drop(inner);
    assert!(engine.subscribe_status().borrow().failed_items >= 1, "the problem must be visible");
}

/// A token revoked by the server (401) although not expired is refreshed and the pass retried.
#[tokio::test]
async fn test_revoked_token_is_refreshed_and_pass_retried() {
    let (mock, url) = MockState::start().await;
    mock.inner.lock().unwrap().put_file("a.txt", b"a".to_vec());
    let tmp = tempfile::tempdir().unwrap();
    let engine = make_engine(&url, tmp.path(), 10_000_000);
    engine.sync_all_once(false).await.unwrap();

    {
        let mut inner = mock.inner.lock().unwrap();
        inner.required_token = Some("only-a-refreshed-token-works".into());
        inner.put_file("b.txt", b"b".to_vec());
    }
    let stats = engine.sync_all_once(false).await.unwrap();
    assert_eq!(stats[0].failed, 0);
    assert_eq!(std::fs::read(tmp.path().join("b.txt")).unwrap(), b"b");
    assert_eq!(mock.inner.lock().unwrap().token_refreshes, 1);
}

/// A failed upload whose file is then deleted must not leave a retry pending forever.
#[tokio::test]
async fn test_obsolete_failure_does_not_keep_retrying() {
    let (_mock, url) = MockState::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let engine = make_engine(&url, tmp.path(), 10_000_000);
    engine.sync_all_once(false).await.unwrap();

    // Make the upload fail: an unreadable file (opened exclusively) on Windows.
    let p = tmp.path().join("verrouille.txt");
    std::fs::write(&p, b"x").unwrap();
    #[cfg(windows)]
    let lock = {
        use std::os::windows::fs::OpenOptionsExt;
        std::fs::OpenOptions::new().read(true).share_mode(0).open(&p).unwrap()
    };
    #[cfg(not(windows))]
    return;
    let stats = engine.sync_all_once(false).await.unwrap();
    assert_eq!(stats[0].failed, 1);
    drop(lock);
    std::fs::remove_file(&p).unwrap();

    engine.sync_all_once(false).await.unwrap();
    assert_eq!(engine.subscribe_status().borrow().failed_items, 0);
}
