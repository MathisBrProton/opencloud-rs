//! Fault injection against the real OpenCloud test server: the client talks to the server
//! through a TCP proxy that can cut, stall or refuse connections. Each scenario checks that a
//! failure loses nothing, leaves no half-written file, and that the next healthy pass converges.
//!
//! Run with `testenv/run-tests.ps1` (starts the server), or by hand:
//! `cargo test -p oc-core --test e2e_faults -- --ignored`
//!
//! Separate test binary: it shortens the network timeouts for the whole process.

mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::*;
use oc_core::db::SyncDb;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

#[derive(Debug, Clone, Copy, PartialEq)]
enum Fault {
    None,
    /// Connection closed once this many bytes went from the server to the client.
    CutDownAfter(u64),
    /// Connection closed once this many bytes went from the client to the server.
    CutUpAfter(u64),
    /// Server bytes stop flowing after this many (the connection stays open, silent).
    StallDownAfter(u64),
    /// New connections are closed at once (server unreachable).
    Refuse,
}

struct FaultProxy {
    port: u16,
    fault: Arc<Mutex<Fault>>,
    /// Bumped on every change: connections opened before it are dropped at their next use,
    /// so that the new fault applies to pooled (keep-alive) connections too.
    generation: Arc<std::sync::atomic::AtomicU64>,
}

impl FaultProxy {
    async fn start() -> FaultProxy {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let fault = Arc::new(Mutex::new(Fault::None));
        let target = url::Url::parse(&server_url()).unwrap();
        // The test server listens on IPv4 only: "localhost" may resolve to ::1 first.
        let host = match target.host_str().unwrap() {
            "localhost" => "127.0.0.1",
            h => h,
        };
        let target = format!("{host}:{}", target.port_or_known_default().unwrap());
        let f = fault.clone();
        let generation = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let g = generation.clone();
        tokio::spawn(async move {
            loop {
                let Ok((client, _)) = listener.accept().await else { return };
                let fault = *f.lock().unwrap();
                let born = g.load(std::sync::atomic::Ordering::SeqCst);
                if fault == Fault::Refuse {
                    continue; // Dropped: the client sees the connection closed.
                }
                let target = target.clone();
                let g = g.clone();
                tokio::spawn(async move {
                    let Ok(server) = TcpStream::connect(&target).await else { return };
                    let (cr, cw) = client.into_split();
                    let (sr, sw) = server.into_split();
                    let (up_cut, down_cut, down_stall) = match fault {
                        Fault::CutUpAfter(n) => (n, u64::MAX, u64::MAX),
                        Fault::CutDownAfter(n) => (u64::MAX, n, u64::MAX),
                        Fault::StallDownAfter(n) => (u64::MAX, u64::MAX, n),
                        _ => (u64::MAX, u64::MAX, u64::MAX),
                    };
                    // Whichever direction ends first closes the whole connection.
                    tokio::select! {
                        _ = pump(cr, sw, up_cut, u64::MAX, &g, born) => {}
                        _ = pump(sr, cw, down_cut, down_stall, &g, born) => {}
                    }
                });
            }
        });
        FaultProxy { port, fault, generation }
    }

    fn set(&self, f: Fault) {
        *self.fault.lock().unwrap() = f;
        self.generation.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }

    /// The space's WebDAV URL, reached through this proxy.
    fn dav_url(&self, remote: &Remote) -> String {
        let mut u = url::Url::parse(&remote.dav).unwrap();
        u.set_host(Some("localhost")).unwrap();
        u.set_port(Some(self.port)).unwrap();
        u.to_string().trim_end_matches('/').to_string()
    }
}

/// Copies bytes, closing after `cut` bytes or going silent after `stall` bytes.
async fn pump(
    mut from: tokio::net::tcp::OwnedReadHalf,
    mut to: tokio::net::tcp::OwnedWriteHalf,
    cut: u64,
    stall: u64,
    generation: &std::sync::atomic::AtomicU64,
    born: u64,
) {
    let mut buf = vec![0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = match from.read(&mut buf).await {
            Ok(0) | Err(_) => return,
            Ok(n) => n,
        };
        if generation.load(std::sync::atomic::Ordering::SeqCst) != born {
            return; // Opened under another fault setting: dropped, the client reconnects.
        }
        let limit = cut.min(stall);
        let take = (n as u64).min(limit.saturating_sub(total)) as usize;
        if to.write_all(&buf[..take]).await.is_err() {
            return;
        }
        total += take as u64;
        if total >= cut {
            return;
        }
        if total >= stall {
            std::future::pending::<()>().await;
        }
    }
}

fn faulty_client(remote: &Remote, proxy: &FaultProxy, dir: tempfile::TempDir, db: SyncDb) -> Client {
    let engine = make_engine_custom(
        remote,
        dir.path(),
        u64::MAX, // Plain PUT: TUS answers with absolute server URLs the proxy cannot carry.
        basic("admin", "admin"),
        &proxy.dav_url(remote),
        db,
    );
    Client { engine, dir }
}

/// No file of ours, finished or half-written, may be left under a temporary name.
fn assert_no_temp_files(c: &Client) {
    let leftovers: Vec<_> = local_tree(c.dir.path())
        .into_keys()
        .filter(|k| k.contains(".oc-rs-tmp"))
        .collect();
    assert!(leftovers.is_empty(), "temporary files left behind: {leftovers:?}");
}

fn set_short_timeouts() {
    oc_protocol::set_timeouts_for_tests(Duration::from_secs(8), Duration::from_secs(2));
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the OpenCloud test server: testenv/run-tests.ps1"]
async fn fault_download_cut_midway_leaves_no_partial_file() {
    set_short_timeouts();
    let remote = Remote::new_space("cut-down").await;
    let big = blob(1, 6 * 1024 * 1024);
    remote.put("gros.bin", &big).await;
    remote.put("petit.txt", b"petit").await;
    let proxy = FaultProxy::start().await;
    let c = faulty_client(&remote, &proxy, tempfile::tempdir().unwrap(), SyncDb::open_in_memory().unwrap());

    proxy.set(Fault::CutDownAfter(1024 * 1024));
    let _ = c.engine.sync_all_once(false).await;
    assert!(c.read("gros.bin").is_none_or(|d| d == big), "a cut download must never leave a truncated file");
    assert_no_temp_files(&c);

    proxy.set(Fault::None);
    c.assert_converged(&remote).await;
    assert_eq!(c.read("gros.bin").unwrap(), big);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the OpenCloud test server: testenv/run-tests.ps1"]
async fn fault_upload_cut_midway_never_stores_a_truncated_file() {
    set_short_timeouts();
    let remote = Remote::new_space("cut-up").await;
    let proxy = FaultProxy::start().await;
    let c = faulty_client(&remote, &proxy, tempfile::tempdir().unwrap(), SyncDb::open_in_memory().unwrap());
    let big = blob(2, 6 * 1024 * 1024);
    c.write("gros.bin", &big);
    c.write("petit.txt", b"petit");

    proxy.set(Fault::CutUpAfter(2 * 1024 * 1024));
    let _ = c.engine.sync_all_once(false).await;
    if let Some(on_server) = remote.get("gros.bin").await {
        assert_eq!(on_server, big, "the server must never hold a truncated upload");
    }

    proxy.set(Fault::None);
    c.assert_converged(&remote).await;
    assert_eq!(remote.get("gros.bin").await.unwrap(), big);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the OpenCloud test server: testenv/run-tests.ps1"]
async fn fault_stalled_server_is_given_up_and_retried() {
    set_short_timeouts();
    let remote = Remote::new_space("stall").await;
    let big = blob(3, 4 * 1024 * 1024);
    remote.put("gros.bin", &big).await;
    let proxy = FaultProxy::start().await;
    let state = tempfile::tempdir().unwrap();
    let db = state.path().join("journal.db");
    let c = faulty_client(&remote, &proxy, tempfile::tempdir().unwrap(), SyncDb::open(&db).unwrap());
    c.assert_converged(&remote).await;
    let new_big = blob(4, 4 * 1024 * 1024);
    remote.put("gros.bin", &new_big).await;

    // The server goes silent in the middle of the body: the pass must not hang. (Fresh client
    // so that the stall hits a live transfer, not a dropped pooled connection.)
    proxy.set(Fault::StallDownAfter(256 * 1024));
    let Client { engine, dir } = c;
    drop(engine);
    let c = faulty_client(&remote, &proxy, dir, SyncDb::open(&db).unwrap());
    let t0 = std::time::Instant::now();
    let stats = tokio::time::timeout(Duration::from_secs(60), c.engine.sync_all_once(false))
        .await
        .expect("a silent server must not hang the sync pass");
    eprintln!("stalled pass gave up after {:?}: {stats:?}", t0.elapsed());
    assert!(t0.elapsed() >= Duration::from_secs(2), "the stall must really have been hit");
    assert!(c.read("gros.bin").unwrap() == big || c.read("gros.bin").unwrap() == new_big);
    assert_no_temp_files(&c);

    proxy.set(Fault::None);
    c.assert_converged(&remote).await;
    assert_eq!(c.read("gros.bin").unwrap(), new_big);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the OpenCloud test server: testenv/run-tests.ps1"]
async fn fault_unreachable_server_deletes_nothing_and_keeps_both_sides_edits() {
    set_short_timeouts();
    let remote = Remote::new_space("offline").await;
    for i in 0..10 {
        remote.put(&format!("Docs/f{i}.txt"), format!("v1 {i}").as_bytes()).await;
    }
    let proxy = FaultProxy::start().await;
    let c = faulty_client(&remote, &proxy, tempfile::tempdir().unwrap(), SyncDb::open_in_memory().unwrap());
    c.assert_converged(&remote).await;

    proxy.set(Fault::Refuse);
    c.write("Docs/f1.txt", b"edit local");
    c.write("Docs/local.txt", b"nouveau local");
    remote.put("Docs/f2.txt", b"edit serveur").await;
    for _ in 0..3 {
        assert!(c.engine.sync_all_once(false).await.is_err(), "an unreachable server is an error, not 'in sync'");
    }
    assert_eq!(local_tree(c.dir.path()).len(), 12, "nothing deleted locally while offline");
    assert_eq!(remote.tree().await.len(), 11, "nothing deleted on the server");

    proxy.set(Fault::None);
    c.assert_converged(&remote).await;
    assert_eq!(remote.get("Docs/f1.txt").await.unwrap(), b"edit local");
    assert_eq!(remote.get("Docs/local.txt").await.unwrap(), b"nouveau local");
    assert_eq!(c.read("Docs/f2.txt").unwrap(), b"edit serveur");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the OpenCloud test server: testenv/run-tests.ps1"]
async fn fault_crash_in_the_middle_of_a_pass_recovers_without_loss() {
    set_short_timeouts();
    let remote = Remote::new_space("crash").await;
    for i in 0..30 {
        remote.put(&format!("Down/f{i:02}.bin"), &blob(100 + i, 300 * 1024)).await;
    }
    let proxy = FaultProxy::start().await;
    let state = tempfile::tempdir().unwrap();
    let db_path = state.path().join("journal.db");
    let dir = tempfile::tempdir().unwrap();
    let local = dir.path().to_path_buf();
    for i in 0..30 {
        let p = local.join(format!("Up/u{i:02}.bin"));
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, blob(200 + i, 300 * 1024)).unwrap();
    }

    // The process "dies" in the middle of the first pass (task aborted, nothing flushed).
    let c = Arc::new(faulty_client(&remote, &proxy, dir, SyncDb::open(&db_path).unwrap()));
    let c2 = c.clone();
    let pass = tokio::spawn(async move {
        let _ = c2.engine.sync_all_once(false).await;
    });
    let t0 = std::time::Instant::now();
    while local_tree(&local).keys().filter(|k| k.starts_with("Down/f")).count() < 5
        && t0.elapsed() < Duration::from_secs(20)
    {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    pass.abort();
    let _ = pass.await;
    let c = Arc::try_unwrap(c).ok().expect("engine still in use");
    let Client { engine, dir } = c;
    drop(engine);

    // Restart on the same journal and folder.
    let c = faulty_client(&remote, &proxy, dir, SyncDb::open(&db_path).unwrap());
    c.assert_converged(&remote).await;
    assert_no_temp_files(&c);
    let tree = local_tree(c.dir.path());
    assert!(!tree.keys().any(|k| k.contains("(conflict")), "a crash must not create conflicts");
    for i in 0..30 {
        assert_eq!(c.read(&format!("Down/f{i:02}.bin")).unwrap(), blob(100 + i, 300 * 1024));
        assert_eq!(remote.get(&format!("Up/u{i:02}.bin")).await.unwrap(), blob(200 + i, 300 * 1024));
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the OpenCloud test server: testenv/run-tests.ps1"]
async fn fault_local_write_failure_is_isolated_and_retried() {
    set_short_timeouts();
    let remote = Remote::new_space("local-write").await;
    remote.put("Bloque/a.txt", b"a").await;
    let c = Client::new(&remote);
    c.assert_converged(&remote).await;

    // The local folder cannot be written to (disk full, rights...): its new file fails, the
    // rest goes on, and nothing is deleted on either side.
    remote.put("Bloque/b.txt", b"b").await;
    remote.put("ok.txt", b"ok").await;
    let folder = c.path("Bloque");
    let me = std::env::var("USERNAME").unwrap();
    let deny = std::process::Command::new("icacls")
        .arg(&folder)
        .args(["/deny", &format!("{me}:(OI)(CI)(W,D,DC)")])
        .output()
        .unwrap();
    assert!(deny.status.success());
    assert!(std::fs::write(folder.join("probe.txt"), b"x").is_err(), "the test could not block writes");
    let stats = c.engine.sync_all_once(false).await.unwrap();
    let _ = std::process::Command::new("icacls").arg(&folder).args(["/remove:d", &me]).output();

    let reported = stats[0].failed + c.engine.subscribe_status().borrow().failed_items;
    assert!(reported >= 1, "the blocked folder must be reported to the user");
    assert_eq!(c.read("ok.txt").unwrap(), b"ok");
    assert!(remote.get("Bloque/b.txt").await.is_some(), "a local failure never deletes remotely");
    assert_no_temp_files(&c);
    c.assert_converged(&remote).await;
    assert_eq!(c.read("Bloque/b.txt").unwrap(), b"b");
}

