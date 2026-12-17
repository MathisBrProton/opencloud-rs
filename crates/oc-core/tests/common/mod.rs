//! Helpers shared by the end-to-end test binaries (real OpenCloud test server).
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use base64::Engine as _;
use oc_core::config::{AccountConfig, AppConfig, PerformanceConfig, SpaceSyncConfig, SyncMode};
use oc_core::db::SyncDb;
use oc_core::engine::SyncEngine;
use oc_protocol::auth::{TokenManager, TokenSet};
use sha1::{Digest, Sha1};

const IGNORE_MSG: &str = "needs the OpenCloud test server: testenv/run-tests.ps1";

pub fn server_url() -> String {
    std::env::var("OC_E2E_URL").unwrap_or_else(|_| "https://localhost:9200".into())
}

pub fn basic(user: &str, password: &str) -> String {
    format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(format!("{user}:{password}"))
    )
}

/// Test client: the test server uses a self-signed certificate.
pub fn insecure_client() -> reqwest::Client {
    reqwest::Client::builder()
        .danger_accept_invalid_certs(true)
        .timeout(Duration::from_secs(60))
        .build()
        .unwrap()
}

pub fn sha1_hex(data: &[u8]) -> String {
    hex::encode(Sha1::digest(data))
}

pub fn enc(path: &str) -> String {
    path.split('/')
        .map(|seg| percent_encoding::utf8_percent_encode(seg, percent_encoding::NON_ALPHANUMERIC).to_string())
        .collect::<Vec<_>>()
        .join("/")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub is_dir: bool,
    /// SHA-1 of the content (files only).
    pub sha1: Option<String>,
}

/// A project space on the test server, driven with raw WebDAV/Graph requests.
pub struct Remote {
    pub http: reqwest::Client,
    pub base: String,
    pub auth: String,
    pub space_id: String,
    pub dav: String,
}

impl Remote {
    /// Creates a fresh project space (as admin).
    pub async fn new_space(tag: &str) -> Remote {
        let http = insecure_client();
        let base = server_url();
        let auth = basic("admin", "admin");
        let name = format!("e2e-{tag}-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
        let resp = http
            .post(format!("{base}/graph/v1.0/drives"))
            .header("Authorization", &auth)
            .json(&serde_json::json!({ "name": name }))
            .send()
            .await
            .unwrap_or_else(|e| panic!("OpenCloud test server unreachable at {base} ({e}). {IGNORE_MSG}"));
        assert!(resp.status().is_success(), "create space: {}", resp.status());
        let v: serde_json::Value = resp.json().await.unwrap();
        Remote {
            http,
            base,
            auth,
            space_id: v["id"].as_str().unwrap().to_string(),
            dav: v["root"]["webDavUrl"].as_str().unwrap().trim_end_matches('/').to_string(),
        }
    }

    /// Gives a demo user (password `demo`) a role on this space: "Can view" or "Can edit".
    pub async fn share_with(&self, user: &str, role: &str) {
        let role_id = match role {
            "viewer" => "a8d5fe5e-96e3-418d-825b-534dbdf22b99",
            "editor" => "58c63c02-1d89-4572-916a-870abc5a1b7d",
            other => panic!("unknown role {other}"),
        };
        let me: serde_json::Value = self
            .http
            .get(format!("{}/graph/v1.0/me", self.base))
            .header("Authorization", basic(user, "demo"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let body = serde_json::json!({
            "recipients": [{ "objectId": me["id"], "@libre.graph.recipient.type": "user" }],
            "roles": [role_id],
        });
        let st = self
            .http
            .post(format!("{}/graph/v1beta1/drives/{}/root/invite", self.base, self.space_id))
            .header("Authorization", &self.auth)
            .json(&body)
            .send()
            .await
            .unwrap()
            .status();
        assert!(st.is_success(), "invite {user}: {st}");
    }

    pub fn url(&self, path: &str) -> String {
        if path.is_empty() {
            format!("{}/", self.dav)
        } else {
            format!("{}/{}", self.dav, enc(path))
        }
    }

    pub async fn send(&self, method: &str, path: &str) -> reqwest::RequestBuilder {
        self.http
            .request(reqwest::Method::from_bytes(method.as_bytes()).unwrap(), self.url(path))
            .header("Authorization", &self.auth)
    }

    pub async fn mkdir(&self, path: &str) {
        let mut acc = String::new();
        for seg in path.split('/') {
            if !acc.is_empty() {
                acc.push('/');
            }
            acc.push_str(seg);
            let st = self.send("MKCOL", &acc).await.send().await.unwrap().status();
            assert!(st.is_success() || st.as_u16() == 405, "MKCOL {acc}: {st}");
        }
    }

    pub async fn put(&self, path: &str, data: &[u8]) {
        if let Some((parent, _)) = path.rsplit_once('/') {
            self.mkdir(parent).await;
        }
        let st = self.send("PUT", path).await.body(data.to_vec()).send().await.unwrap().status();
        assert!(st.is_success(), "PUT {path}: {st}");
    }

    pub async fn get(&self, path: &str) -> Option<Vec<u8>> {
        // 425 Too Early: the server is still post-processing a fresh upload.
        for _ in 0..100 {
            let resp = self.send("GET", path).await.send().await.unwrap();
            match resp.status().as_u16() {
                404 => return None,
                425 => tokio::time::sleep(Duration::from_millis(100)).await,
                _ => {
                    assert!(resp.status().is_success(), "GET {path}: {}", resp.status());
                    return Some(resp.bytes().await.unwrap().to_vec());
                }
            }
        }
        panic!("GET {path}: still 425 Too Early after 10 s");
    }

    pub async fn delete(&self, path: &str) {
        let st = self.send("DELETE", path).await.send().await.unwrap().status();
        assert!(st.is_success(), "DELETE {path}: {st}");
    }

    pub async fn mv(&self, from: &str, to: &str) {
        let st = self
            .send("MOVE", from)
            .await
            .header("Destination", self.url(to))
            .header("Overwrite", "F")
            .send()
            .await
            .unwrap()
            .status();
        assert!(st.is_success(), "MOVE {from} -> {to}: {st}");
    }

    /// `(rel_path, is_dir, file_id)` of the direct children of `path`.
    pub async fn children(&self, path: &str) -> Vec<(String, bool, String)> {
        let body = r#"<?xml version="1.0"?><d:propfind xmlns:d="DAV:" xmlns:oc="http://owncloud.org/ns"><d:prop><d:resourcetype/><oc:fileid/></d:prop></d:propfind>"#;
        let resp = self
            .send("PROPFIND", path)
            .await
            .header("Depth", "1")
            .body(body)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 207, "PROPFIND {path}");
        let xml = resp.text().await.unwrap();
        let doc = roxmltree::Document::parse(&xml).unwrap();
        let dav_path = reqwest::Url::parse(&self.dav).unwrap().path().to_string();
        let dav_path = percent_encoding::percent_decode_str(&dav_path).decode_utf8_lossy().to_string();
        let mut out = Vec::new();
        for r in doc.descendants().filter(|n| n.tag_name().name() == "response") {
            let href = r.descendants().find(|n| n.tag_name().name() == "href").and_then(|n| n.text()).unwrap();
            let href = percent_encoding::percent_decode_str(href).decode_utf8_lossy().to_string();
            let rel = href
                .strip_prefix(&dav_path)
                .unwrap_or(&href)
                .trim_matches('/')
                .to_string();
            if rel == path.trim_matches('/') {
                continue;
            }
            let is_dir = r.descendants().any(|n| n.tag_name().name() == "collection");
            let id = r
                .descendants()
                .find(|n| n.tag_name().name() == "fileid")
                .and_then(|n| n.text())
                .unwrap_or_default()
                .to_string();
            out.push((rel, is_dir, id));
        }
        out
    }

    /// Whole tree with content hashes.
    pub async fn tree(&self) -> BTreeMap<String, Entry> {
        let mut out = BTreeMap::new();
        let mut stack = vec![String::new()];
        while let Some(dir) = stack.pop() {
            for (rel, is_dir, _) in self.children(&dir).await {
                if is_dir {
                    stack.push(rel.clone());
                    out.insert(rel, Entry { is_dir, sha1: None });
                } else {
                    let data = self.get(&rel).await.unwrap_or_default();
                    out.insert(rel, Entry { is_dir, sha1: Some(sha1_hex(&data)) });
                }
            }
        }
        out
    }

    pub async fn file_id(&self, path: &str) -> Option<String> {
        let (parent, _) = path.rsplit_once('/').unwrap_or(("", path));
        self.children(parent)
            .await
            .into_iter()
            .find(|(rel, _, _)| rel == path)
            .map(|(_, _, id)| id)
    }
}

/// Local tree with content hashes (engine temp files excluded).
pub fn local_tree(root: &Path) -> BTreeMap<String, Entry> {
    let mut out = BTreeMap::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for e in std::fs::read_dir(&dir).unwrap() {
            let e = e.unwrap();
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with(".oc-rs-tmp.") {
                continue;
            }
            let p = e.path();
            let rel = p.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/");
            if e.file_type().unwrap().is_dir() {
                stack.push(p);
                out.insert(rel, Entry { is_dir: true, sha1: None });
            } else {
                out.insert(rel, Entry { is_dir: false, sha1: Some(sha1_hex(&std::fs::read(&p).unwrap())) });
            }
        }
    }
    out
}

pub struct Client {
    pub engine: SyncEngine,
    pub dir: tempfile::TempDir,
}

impl Client {
    pub fn new(remote: &Remote) -> Client {
        Self::with(remote, 1024 * 1024, basic("admin", "admin"))
    }

    pub fn with(remote: &Remote, tus_threshold: u64, auth: String) -> Client {
        let dir = tempfile::tempdir().unwrap();
        let engine = make_engine(remote, dir.path(), tus_threshold, auth);
        Client { engine, dir }
    }

    pub fn path(&self, rel: &str) -> PathBuf {
        self.dir.path().join(rel.replace('/', std::path::MAIN_SEPARATOR_STR))
    }

    pub fn write(&self, rel: &str, data: &[u8]) {
        let p = self.path(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, data).unwrap();
    }

    pub fn read(&self, rel: &str) -> Option<Vec<u8>> {
        std::fs::read(self.path(rel)).ok()
    }

    pub async fn sync(&self) -> usize {
        let stats = self.engine.sync_all_once(false).await.expect("sync pass failed");
        stats.iter().map(|s| s.actions_executed).sum()
    }

    /// Syncs until a pass has nothing left to do.
    pub async fn settle(&self) {
        for _ in 0..6 {
            if self.sync().await == 0 {
                return;
            }
        }
        panic!("sync does not settle");
    }

    /// Syncs until a pass does nothing, then checks that both sides hold exactly the same tree
    /// and that two more passes stay idle.
    pub async fn assert_converged(&self, remote: &Remote) {
        let mut passes = 0;
        while self.sync().await > 0 {
            passes += 1;
            assert!(passes < 6, "sync does not converge");
        }
        for _ in 0..2 {
            assert_eq!(self.sync().await, 0, "idle pass did something");
        }
        let local = local_tree(self.dir.path());
        let remote_tree = remote.tree().await;
        if local != remote_tree {
            let only_local: Vec<_> = local.keys().filter(|k| !remote_tree.contains_key(*k)).collect();
            let only_remote: Vec<_> = remote_tree.keys().filter(|k| !local.contains_key(*k)).collect();
            let differ: Vec<_> = local
                .iter()
                .filter(|(k, v)| remote_tree.get(*k).is_some_and(|r| r != *v))
                .map(|(k, _)| k)
                .collect();
            panic!("not converged\n only local: {only_local:?}\n only remote: {only_remote:?}\n differ: {differ:?}");
        }
    }
}

pub fn make_engine(remote: &Remote, local: &Path, tus_threshold: u64, auth: String) -> SyncEngine {
    make_engine_custom(remote, local, tus_threshold, auth, &remote.dav, SyncDb::open_in_memory().unwrap())
}

/// Engine reaching the space through `dav_url` (e.g. a fault-injection proxy), on `db`.
pub fn make_engine_custom(
    remote: &Remote,
    local: &Path,
    tus_threshold: u64,
    auth: String,
    dav_url: &str,
    db: SyncDb,
) -> SyncEngine {
    let http = insecure_client();
    let tokens = TokenManager::new(
        http.clone(),
        &remote.base,
        TokenSet {
            access_token: auth,
            refresh_token: None,
            expires_at_unix: chrono::Utc::now().timestamp() + 24 * 3600,
            token_endpoint: format!("{}/konnect/v1/token", remote.base),
            client_id: "OpenCloudDesktop".into(),
        },
        false,
    );
    let cfg = AppConfig {
        account: Some(AccountConfig { server_url: remote.base.clone(), display_name: None }),
        spaces: vec![SpaceSyncConfig {
            space_id: remote.space_id.clone(),
            name: "E2E".into(),
            local_path: local.to_path_buf(),
            dav_url: dav_url.to_string(),
            mode: SyncMode::Local,
            paused: false,
        }],
        performance: PerformanceConfig {
            debounce_ms: 100,
            max_concurrent_transfers: 4,
            fallback_poll_secs: 300,
            tus_threshold_bytes: tus_threshold,
        },
        ipc_port: 0,
        update: Default::default(),
    };
    SyncEngine::new(http, cfg, db, tokens)
}

/// Deterministic pseudo-random bytes.
pub fn blob(seed: u64, len: usize) -> Vec<u8> {
    let mut x = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 24) as u8
        })
        .collect()
}

/// Fake business data: nested folders, accents, spaces, `%`/`_`/`&`/`#`, empty file and
/// folder, a binary file above the TUS threshold.
pub async fn seed_fake_data(remote: &Remote) {
    remote.put("Comptabilité/2025_01/facture n°1.pdf", &blob(1, 40_000)).await;
    remote.put("Comptabilité/2025_01/Relevé 50% & co.xlsx", &blob(2, 12_345)).await;
    remote.put("Comptabilité/2025a01/ne pas confondre.txt", b"wildcard sibling").await;
    remote.put("Projets/Été 2026/plan #3.md", "# Plan\nAccents : àéèùç €\n".as_bytes()).await;
    remote.put("Projets/Été 2026/médias/vidéo.bin", &blob(3, 3 * 1024 * 1024 + 17)).await;
    remote.put("Projets/vide.txt", b"").await;
    remote.mkdir("Archives/2019/vide").await;
    remote.put("LISEZ-MOI.txt", b"Donnees de test opencloud-rs\r\n").await;
}

pub fn is_windows_case_insensitive() -> bool {
    oc_core::planner::CASE_INSENSITIVE_FS
}

// ---------------------------------------------------------------------------------------
// Scenarios
// ---------------------------------------------------------------------------------------

/// Runs the daemon loop (SSE + watcher) in the background for the scenario.
pub struct Running {
    cancel: tokio_util::sync::CancellationToken,
    handle: tokio::task::JoinHandle<()>,
}

impl Running {
    pub async fn start(c: &std::sync::Arc<Client>) -> Running {
        let cancel = tokio_util::sync::CancellationToken::new();
        let (c2, k2) = (c.clone(), cancel.clone());
        let handle = tokio::spawn(async move {
            let _ = c2.engine.run_forever(k2).await;
        });
        wait_until(Duration::from_secs(20), || c.engine.subscribe_status().borrow().sse_connected).await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        Running { cancel, handle }
    }

    pub async fn stop(self) {
        self.cancel.cancel();
        let _ = self.handle.await;
    }
}

pub async fn wait_until(timeout: Duration, mut cond: impl FnMut() -> bool) {
    let t0 = std::time::Instant::now();
    while !cond() {
        assert!(t0.elapsed() < timeout, "condition not reached within {timeout:?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}
