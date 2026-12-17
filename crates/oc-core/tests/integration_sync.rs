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

async fn dav_root_handler(
    State(state): State<MockState>,
    method: Method,
    headers: HeaderMap,
) -> Response {
    handle_dav(state, method, String::new(), headers, Bytes::new()).await
}

async fn dav_path_handler(
    State(state): State<MockState>,
    axum::extract::Path((_space_id, path)): axum::extract::Path<(String, String)>,
    method: Method,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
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
        let inner = state.inner.lock().unwrap();
        let Some(f) = inner.files.get(&rel_path) else {
            return StatusCode::NOT_FOUND.into_response();
        };
        let mut resp = (StatusCode::OK, f.data.clone()).into_response();
        resp.headers_mut().insert(
            "etag",
            HeaderValue::from_str(&format!("\"{}\"", f.etag)).unwrap(),
        );
        return resp;
    }

    if method == Method::PUT {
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

    // Second sync must skip unchanged in 1 PROPFIND!
    let stats2 = engine.sync_all_once(false).await.unwrap();
    assert!(stats2[0].skipped_unchanged);
    assert_eq!(stats2[0].propfind_requests, 1);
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
