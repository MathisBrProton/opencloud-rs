//! Windows virtual files (CFAPI) against the real OpenCloud test server: each test registers its
//! own temporary cloud folder, syncs it in VFS mode and opens files from another process, as the
//! Explorer would (the provider's own process may not hydrate implicitly).
//!
//! Run with `testenv/run-tests.ps1` (starts the server), or by hand:
//! `cargo test -p oc-vfs-win --test e2e_vfs -- --ignored`
#![cfg(windows)]

#[path = "../../oc-core/tests/common/mod.rs"]
mod common;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use common::*;
use oc_core::config::SyncMode;
use oc_core::db::SyncDb;
use oc_core::watcher::{CoalescedKind, SettledEvent};
use oc_protocol::auth::{TokenManager, TokenSet};
use oc_vfs_win::{CfapiSession, VfsSyncBackend};

/// A client syncing `remote` into a registered cloud folder, unregistered on drop.
struct VfsClient {
    c: Client,
    session: Option<CfapiSession>,
    root: PathBuf,
    space_id: String,
}

impl VfsClient {
    fn new(remote: &Remote) -> VfsClient {
        // Errors of the provider (hydration...) end up in the test output.
        let _ = tracing_subscriber::fmt().with_env_filter("warn").with_test_writer().try_init();
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let mut engine = make_engine_custom(
            remote,
            &root,
            1024 * 1024,
            basic("admin", "admin"),
            &remote.dav,
            SyncDb::open_in_memory().unwrap(),
        );
        engine.config.spaces[0].mode = SyncMode::Vfs;
        let backend = Arc::new(VfsSyncBackend::new(remote.space_id.clone(), engine.echo.clone()));
        engine.set_space_backend(&remote.space_id, backend);

        oc_vfs_win::register_sync_root(&root, &remote.space_id, "OpenCloud RS - test").unwrap();
        let http = insecure_client();
        let tokens = TokenManager::new(
            http.clone(),
            &remote.base,
            TokenSet {
                access_token: basic("admin", "admin"),
                refresh_token: None,
                expires_at_unix: chrono::Utc::now().timestamp() + 24 * 3600,
                token_endpoint: format!("{}/konnect/v1/token", remote.base),
                client_id: "OpenCloudDesktop".into(),
            },
            false,
        );
        let session = CfapiSession::connect(
            &root,
            &remote.space_id,
            tokio::runtime::Handle::current(),
            http,
            tokens,
            HashMap::from([(remote.space_id.clone(), remote.dav.clone())]),
        )
        .unwrap();
        VfsClient {
            c: Client { engine, dir },
            session: Some(session),
            root,
            space_id: remote.space_id.clone(),
        }
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.root.join(rel.replace('/', "\\"))
    }

    async fn sync(&self) -> usize {
        self.c.sync().await
    }

    /// Syncs until nothing is left to do.
    async fn settle(&self) {
        for _ in 0..5 {
            if self.sync().await == 0 {
                return;
            }
        }
        panic!("sync does not settle");
    }
}

impl Drop for VfsClient {
    fn drop(&mut self) {
        self.session.take(); // Disconnect before unregistering.
        oc_vfs_win::unregister_sync_root(&self.root, Some(&self.space_id)).unwrap();
    }
}

fn hydrated(p: &Path) -> bool {
    oc_vfs_win::is_file_hydrated_on_disk(p)
}

/// Reads a file from another process, like the Explorer or an application opening it.
async fn external_read(p: &Path, range: Option<(u64, usize)>) -> Vec<u8> {
    let script = match range {
        None => "[Convert]::ToBase64String([IO.File]::ReadAllBytes($env:P))".to_string(),
        Some((off, len)) => format!(
            "$f=[IO.File]::OpenRead($env:P); $null=$f.Seek({off},0); $b=New-Object byte[] {len}; $n=0; \
             while($n -lt {len}){{ $r=$f.Read($b,$n,{len}-$n); if($r -le 0){{break}}; $n+=$r }}; $f.Close(); \
             [Convert]::ToBase64String($b,0,$n)"
        ),
    };
    let p = p.to_path_buf();
    let target = p.clone();
    let out = tokio::task::spawn_blocking(move || {
        std::process::Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .env("P", &target)
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert!(out.status.success(), "opening {p:?} failed: {}", String::from_utf8_lossy(&out.stderr).lines().next().unwrap_or(""));
    base64::engine::general_purpose::STANDARD
        .decode(String::from_utf8_lossy(&out.stdout).trim())
        .unwrap()
}

async fn wait_for(what: &str, mut cond: impl FnMut() -> bool) {
    let t0 = std::time::Instant::now();
    while !cond() {
        assert!(t0.elapsed() < Duration::from_secs(20), "timed out waiting for: {what}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn upsert(rel: &str) -> SettledEvent {
    SettledEvent { rel_path: rel.into(), kind: CoalescedKind::Upsert }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs the OpenCloud test server: testenv/run-tests.ps1"]
async fn vfs_placeholders_are_hydrated_on_open_and_never_sent_back() {
    let remote = Remote::new_space("vfs-open").await;
    let big = blob(10, 3 * 1024 * 1024 + 123);
    remote.put("Docs/a.txt", b"contenu a").await;
    remote.put("gros.bin", &big).await;
    remote.put("autre.bin", &blob(11, 2 * 1024 * 1024 + 7)).await;
    let v = VfsClient::new(&remote);
    v.settle().await;

    // Placeholders only: right names and sizes, nothing downloaded.
    for (rel, size) in [("Docs/a.txt", 9u64), ("gros.bin", big.len() as u64)] {
        let m = std::fs::metadata(v.path(rel)).unwrap();
        assert_eq!(m.len(), size, "{rel}: placeholder size");
        assert!(!hydrated(&v.path(rel)), "{rel} must not be downloaded before it is opened");
    }

    // Opened from another process: downloaded on demand, exact content.
    assert_eq!(external_read(&v.path("gros.bin"), None).await, big);
    assert_eq!(external_read(&v.path("Docs/a.txt"), None).await, b"contenu a");
    assert!(hydrated(&v.path("gros.bin")));

    // A read in the middle and at the unaligned end of a file (range requests).
    let other = blob(11, 2 * 1024 * 1024 + 7);
    let tail_at = other.len() as u64 - 100;
    assert_eq!(external_read(&v.path("autre.bin"), Some((tail_at, 100))).await, &other[other.len() - 100..]);
    assert_eq!(
        external_read(&v.path("autre.bin"), Some((1_000_000, 5000))).await,
        &other[1_000_000..1_005_000]
    );

    // Hydration is not a local change: nothing is sent back.
    assert_eq!(v.sync().await, 0, "an opened file must not be uploaded again");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs the OpenCloud test server: testenv/run-tests.ps1"]
async fn vfs_local_changes_are_uploaded_and_remote_changes_applied() {
    let remote = Remote::new_space("vfs-changes").await;
    remote.put("Docs/a.txt", b"v1").await;
    remote.put("Docs/b.txt", b"b").await;
    remote.put("Docs/c.txt", b"c v1").await;
    remote.put("Docs/d.txt", b"d v1").await;
    let v = VfsClient::new(&remote);
    v.settle().await;

    // Local: edit an opened file, create one, delete a placeholder never opened.
    assert_eq!(external_read(&v.path("Docs/a.txt"), None).await, b"v1");
    std::fs::write(v.path("Docs/a.txt"), b"v2 locale").unwrap();
    std::fs::write(v.path("nouveau.txt"), b"nouveau local").unwrap();
    std::fs::remove_file(v.path("Docs/b.txt")).unwrap();
    v.settle().await;
    assert_eq!(remote.get("Docs/a.txt").await.unwrap(), b"v2 locale");
    assert_eq!(remote.get("nouveau.txt").await.unwrap(), b"nouveau local");
    assert!(remote.get("Docs/b.txt").await.is_none());

    // Remote: change a file never opened (stays online-only) and an opened one.
    assert_eq!(external_read(&v.path("Docs/d.txt"), None).await, b"d v1");
    remote.put("Docs/c.txt", b"c version 2, plus longue").await;
    remote.put("Docs/d.txt", b"d version 2").await;
    v.settle().await;
    assert_eq!(std::fs::metadata(v.path("Docs/c.txt")).unwrap().len(), 24);
    assert!(!hydrated(&v.path("Docs/c.txt")), "an online-only file stays online-only");
    assert_eq!(external_read(&v.path("Docs/c.txt"), None).await, b"c version 2, plus longue");
    assert_eq!(std::fs::read(v.path("Docs/d.txt")).unwrap(), b"d version 2");
    assert_eq!(v.sync().await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs the OpenCloud test server: testenv/run-tests.ps1"]
async fn vfs_renamed_placeholders_still_open() {
    let remote = Remote::new_space("vfs-rename").await;
    remote.put("Docs/local.txt", b"renomme en local").await;
    remote.put("Docs/serveur.txt", b"renomme sur le serveur").await;
    remote.put("Autre/deja la.txt", b"x").await;
    let v = VfsClient::new(&remote);
    v.settle().await;

    // Renamed here, opened before the server knows: found under its previous name.
    std::fs::rename(v.path("Docs/local.txt"), v.path("Docs/nouveau nom.txt")).unwrap();
    assert_eq!(external_read(&v.path("Docs/nouveau nom.txt"), None).await, b"renomme en local");

    // Moved on the server: after the pass, opened under its new path.
    remote.mv("Docs/serveur.txt", "Autre/deplace.txt").await;
    v.settle().await;
    assert!(remote.get("Docs/nouveau nom.txt").await.is_some(), "local rename sent as a move");
    assert!(!hydrated(&v.path("Autre/deplace.txt")), "a remote move must not download the file");
    assert_eq!(external_read(&v.path("Autre/deplace.txt"), None).await, b"renomme sur le serveur");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs the OpenCloud test server: testenv/run-tests.ps1"]
async fn vfs_always_keep_and_free_up_space() {
    let remote = Remote::new_space("vfs-pin").await;
    for i in 0..5 {
        remote.put(&format!("Garde/f{i}.bin"), &blob(20 + i, 300 * 1024)).await;
    }
    remote.put("libre.txt", b"a liberer").await;
    remote.put("modifie.txt", b"original").await;
    let v = VfsClient::new(&remote);
    v.settle().await;
    let space = v.c.engine.config.spaces[0].clone();

    // "Always keep on this device" on a folder: everything in it gets downloaded.
    oc_vfs_win::set_pin_state(&v.path("Garde"), Some(true)).unwrap();
    v.c.engine.handle_local_events(&space, vec![upsert("Garde")]).await.unwrap();
    wait_for("pinned folder downloaded", || (0..5).all(|i| hydrated(&v.path(&format!("Garde/f{i}.bin"))))).await;
    assert_eq!(std::fs::read(v.path("Garde/f3.bin")).unwrap(), blob(23, 300 * 1024));

    // A folder created inside the pinned one inherits the pin, and must still be uploaded.
    std::fs::create_dir(v.path("Garde/Nouveau")).unwrap();
    std::fs::write(v.path("Garde/Nouveau/n.txt"), b"cree dans un dossier epingle").unwrap();
    v.c.engine
        .handle_local_events(&space, vec![upsert("Garde/Nouveau"), upsert("Garde/Nouveau/n.txt")])
        .await
        .unwrap();
    assert_eq!(remote.get("Garde/Nouveau/n.txt").await.unwrap(), b"cree dans un dossier epingle");

    // "Free up space" on an unchanged file: back to online-only, nothing lost on the server.
    assert_eq!(external_read(&v.path("libre.txt"), None).await, b"a liberer");
    oc_vfs_win::set_pin_state(&v.path("libre.txt"), Some(false)).unwrap();
    v.c.engine.handle_local_events(&space, vec![upsert("libre.txt")]).await.unwrap();
    wait_for("file dehydrated", || !hydrated(&v.path("libre.txt"))).await;
    assert_eq!(external_read(&v.path("libre.txt"), None).await, b"a liberer");

    // "Free up space" on a file modified locally: it is uploaded, never dropped.
    assert_eq!(external_read(&v.path("modifie.txt"), None).await, b"original");
    std::fs::write(v.path("modifie.txt"), b"modification locale").unwrap();
    oc_vfs_win::set_pin_state(&v.path("modifie.txt"), Some(false)).unwrap();
    v.c.engine.handle_local_events(&space, vec![upsert("modifie.txt")]).await.unwrap();
    assert_eq!(remote.get("modifie.txt").await.unwrap(), b"modification locale");
    v.settle().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs the OpenCloud test server: testenv/run-tests.ps1"]
async fn vfs_registration_shows_the_app_name_and_logo_and_is_updated_in_place() {
    let remote = Remote::new_space("vfs-reg").await;
    remote.put("a.txt", b"toujours lisible").await;
    let v = VfsClient::new(&remote);
    v.settle().await;
    let icon = format!("{},0", std::env::current_exe().unwrap().display());
    assert_eq!(
        oc_vfs_win::registration_info(&remote.space_id),
        (Some("OpenCloud RS - test".into()), Some(icon.clone()))
    );

    // Registered again (new version, new name): updated in place, placeholders still open.
    oc_vfs_win::register_sync_root(&v.root, &remote.space_id, "OpenCloud RS - renomme").unwrap();
    assert_eq!(
        oc_vfs_win::registration_info(&remote.space_id),
        (Some("OpenCloud RS - renomme".into()), Some(icon))
    );
    assert_eq!(external_read(&v.path("a.txt"), None).await, b"toujours lisible");
    assert_eq!(v.sync().await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs the OpenCloud test server: testenv/run-tests.ps1"]
async fn vfs_conflict_settled_by_keeping_the_local_version() {
    use oc_core::conflict::{resolve_conflict, ConflictChoice};
    let remote = Remote::new_space("vfs-conflict").await;
    remote.put("doc.txt", b"v1").await;
    let v = VfsClient::new(&remote);
    v.settle().await;
    assert_eq!(external_read(&v.path("doc.txt"), None).await, b"v1");

    // Edited on both sides.
    std::fs::write(v.path("doc.txt"), b"version locale").unwrap();
    remote.put("doc.txt", b"version serveur").await;
    v.sync().await;
    v.sync().await;
    let rec = v.c.engine.db.list_unresolved_conflicts().unwrap().pop().expect("conflict recorded");
    assert_eq!(std::fs::read(v.path(&rec.conflict_path)).unwrap(), b"version locale");

    resolve_conflict(&v.c.engine.db, &v.root, &rec, ConflictChoice::KeepLocal, |p| std::fs::remove_file(p)).unwrap();
    v.settle().await;
    assert_eq!(remote.get("doc.txt").await.unwrap(), b"version locale");
    assert_eq!(external_read(&v.path("doc.txt"), None).await, b"version locale");
    assert_eq!(v.c.engine.db.unresolved_conflict_count().unwrap(), 0);
}
