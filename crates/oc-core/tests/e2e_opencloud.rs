//! End-to-end tests against a real OpenCloud server (Docker, see `testenv/`).
//!
//! Run with `testenv/run-tests.ps1` (starts the server), or by hand:
//! `cargo test -p oc-core --test e2e_opencloud -- --ignored`
//!
//! Each test gets its own fresh project space, so tests are isolated and can run in parallel.
//! The server is driven through an independent raw HTTP client (not the code under test), and
//! every scenario ends with `assert_converged`: same tree, same types and same content on both
//! sides, and no further action on extra passes.

mod common;

use common::*;
use std::time::Duration;

#[tokio::test]
#[ignore = "needs the OpenCloud test server: testenv/run-tests.ps1"]
async fn e2e_initial_download_of_fake_business_tree() {
    let remote = Remote::new_space("download").await;
    seed_fake_data(&remote).await;
    let c = Client::new(&remote);
    c.assert_converged(&remote).await;
    assert_eq!(c.read("Projets/vide.txt").unwrap(), b"");
    assert!(c.path("Archives/2019/vide").is_dir());
}

#[tokio::test]
#[ignore = "needs the OpenCloud test server: testenv/run-tests.ps1"]
async fn e2e_initial_upload_of_local_tree() {
    let remote = Remote::new_space("upload").await;
    let c = Client::new(&remote);
    c.write("Docs/rapport final (v2).docx", &blob(10, 70_000));
    c.write("Docs/sous dossier/2025_01/note.txt", b"note");
    c.write("gros/archive.zip", &blob(11, 2 * 1024 * 1024 + 3)); // TUS
    c.write("vide.txt", b"");
    std::fs::create_dir_all(c.path("dossier vide")).unwrap();
    c.assert_converged(&remote).await;
    assert_eq!(remote.get("gros/archive.zip").await.unwrap(), blob(11, 2 * 1024 * 1024 + 3));
}

#[tokio::test]
#[ignore = "needs the OpenCloud test server: testenv/run-tests.ps1"]
async fn e2e_bidirectional_edits_and_deletes() {
    let remote = Remote::new_space("edits").await;
    seed_fake_data(&remote).await;
    let c = Client::new(&remote);
    c.assert_converged(&remote).await;

    // Remote side: edit, add, delete a file and a folder.
    remote.put("LISEZ-MOI.txt", b"modifie sur le web").await;
    remote.put("Projets/nouveau.txt", b"nouveau").await;
    remote.delete("Comptabilité/2025a01/ne pas confondre.txt").await;
    remote.delete("Archives").await;
    // Local side: edit, add, delete.
    c.write("Projets/Été 2026/plan #3.md", b"# Plan v2");
    c.write("Local/ajout.txt", b"ajout local");
    std::fs::remove_file(c.path("Comptabilité/2025_01/Relevé 50% & co.xlsx")).unwrap();

    c.assert_converged(&remote).await;
    assert_eq!(c.read("LISEZ-MOI.txt").unwrap(), b"modifie sur le web");
    assert_eq!(remote.get("Projets/Été 2026/plan #3.md").await.unwrap(), b"# Plan v2");
    assert!(remote.get("Comptabilité/2025_01/Relevé 50% & co.xlsx").await.is_none());
    assert!(!c.path("Archives").exists());
    // `_` must not act as a wildcard: the sibling folder content is untouched.
    assert_eq!(c.read("Comptabilité/2025_01/facture n°1.pdf").unwrap(), blob(1, 40_000));
}

#[tokio::test]
#[ignore = "needs the OpenCloud test server: testenv/run-tests.ps1"]
async fn e2e_conflict_keeps_both_versions() {
    let remote = Remote::new_space("conflict").await;
    remote.put("budget.xlsx", b"v1").await;
    let c = Client::new(&remote);
    c.assert_converged(&remote).await;

    remote.put("budget.xlsx", b"version serveur").await;
    c.write("budget.xlsx", b"version locale differente");
    c.sync().await;

    assert_eq!(c.read("budget.xlsx").unwrap(), b"version serveur");
    let copies: Vec<_> = local_tree(c.dir.path())
        .into_keys()
        .filter(|k| k.starts_with("budget (conflict"))
        .collect();
    assert_eq!(copies.len(), 1, "exactly one conflict copy expected: {copies:?}");
    assert_eq!(c.read(&copies[0]).unwrap(), b"version locale differente");
    assert_eq!(remote.get("budget.xlsx").await.unwrap(), b"version serveur");
    // The conflict copy stays on this device (not spread to every other device).
    for _ in 0..2 {
        c.sync().await;
    }
    assert!(remote.get(&copies[0]).await.is_none(), "conflict copy must not be uploaded");
    assert_eq!(c.read(&copies[0]).unwrap(), b"version locale differente");
}

#[tokio::test]
#[ignore = "needs the OpenCloud test server: testenv/run-tests.ps1"]
async fn e2e_large_file_tus_both_directions() {
    let remote = Remote::new_space("tus").await;
    let c = Client::new(&remote); // TUS above 1 MiB
    let up = blob(20, 12 * 1024 * 1024 + 5); // several TUS chunks
    c.write("video/montage.mp4", &up);
    c.sync().await;
    assert_eq!(remote.get("video/montage.mp4").await.unwrap(), up);

    let down = blob(21, 6 * 1024 * 1024 + 1);
    remote.put("video/rush.mov", &down).await;
    c.assert_converged(&remote).await;
    assert_eq!(c.read("video/rush.mov").unwrap(), down);
}

#[tokio::test]
#[ignore = "needs the OpenCloud test server: testenv/run-tests.ps1"]
async fn e2e_remote_case_only_rename() {
    if !is_windows_case_insensitive() {
        return;
    }
    let remote = Remote::new_space("case-remote").await;
    remote.put("Report.pdf", b"report").await;
    remote.put("Docs/A.txt", b"aaa").await;
    let c = Client::new(&remote);
    c.assert_converged(&remote).await;

    remote.mv("Report.pdf", "report.pdf").await;
    remote.mv("Docs", "docs").await;
    remote.mv("docs/A.txt", "docs/a.txt").await;
    c.assert_converged(&remote).await;
    assert_eq!(remote.get("report.pdf").await.unwrap(), b"report");
    assert_eq!(c.read("docs/a.txt").unwrap(), b"aaa");
}

#[tokio::test]
#[ignore = "needs the OpenCloud test server: testenv/run-tests.ps1"]
async fn e2e_local_case_only_rename_offline_is_a_move() {
    if !is_windows_case_insensitive() {
        return;
    }
    let remote = Remote::new_space("case-local").await;
    remote.put("Report.pdf", b"report").await;
    let c = Client::new(&remote);
    c.assert_converged(&remote).await;
    let id = remote.file_id("Report.pdf").await.unwrap();

    std::fs::rename(c.path("Report.pdf"), c.path("report.pdf")).unwrap();
    c.assert_converged(&remote).await;
    assert_eq!(remote.file_id("report.pdf").await.as_ref(), Some(&id), "must be a MOVE");
}

#[tokio::test]
#[ignore = "needs the OpenCloud test server: testenv/run-tests.ps1"]
async fn e2e_remote_change_during_local_upload_is_not_hidden() {
    let remote = Remote::new_space("etag-race").await;
    let c = Client::new(&remote);
    c.assert_converged(&remote).await;

    remote.put("depuis le web.txt", b"web").await;
    c.write("local.txt", b"local");
    let space = c.engine.config.spaces[0].clone();
    c.engine
        .handle_local_events(
            &space,
            vec![oc_core::watcher::SettledEvent {
                rel_path: "local.txt".into(),
                kind: oc_core::watcher::CoalescedKind::Upsert,
            }],
        )
        .await
        .unwrap();
    c.assert_converged(&remote).await;
    assert_eq!(c.read("depuis le web.txt").unwrap(), b"web");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the OpenCloud test server: testenv/run-tests.ps1"]
async fn e2e_server_push_brings_remote_changes_quickly() {
    let remote = Remote::new_space("sse").await;
    let c = std::sync::Arc::new(Client::new(&remote));
    c.assert_converged(&remote).await;
    let run = Running::start(&c).await;

    let t0 = std::time::Instant::now();
    remote.put("pousse.txt", b"push").await;
    wait_until(Duration::from_secs(15), || c.read("pousse.txt").is_some()).await;
    eprintln!("remote change visible locally after {:?}", t0.elapsed());
    run.stop().await;
    c.assert_converged(&remote).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the OpenCloud test server: testenv/run-tests.ps1"]
async fn e2e_watcher_propagates_local_operations_live() {
    let remote = Remote::new_space("watcher").await;
    remote.put("a renommer.txt", b"contenu").await;
    remote.put("Dossier/enfant.txt", b"enfant").await;
    let c = std::sync::Arc::new(Client::new(&remote));
    c.assert_converged(&remote).await;
    let id = remote.file_id("a renommer.txt").await.unwrap();
    let run = Running::start(&c).await;

    c.write("cree.txt", b"cree en direct");
    std::fs::rename(c.path("a renommer.txt"), c.path("renomme.txt")).unwrap();
    std::fs::rename(c.path("Dossier"), c.path("Dossier deplace")).unwrap();
    let t0 = std::time::Instant::now();
    loop {
        let done = remote.get("cree.txt").await.is_some()
            && remote.get("renomme.txt").await.is_some()
            && remote.get("Dossier deplace/enfant.txt").await.is_some();
        if done {
            break;
        }
        assert!(t0.elapsed() < Duration::from_secs(20), "local operations not propagated");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert_eq!(remote.file_id("renomme.txt").await.as_ref(), Some(&id), "rename must be a MOVE");
    run.stop().await;
    c.assert_converged(&remote).await;
}

#[tokio::test]
#[ignore = "needs the OpenCloud test server: testenv/run-tests.ps1"]
async fn e2e_remote_rename_and_move_are_applied_locally_without_transfer() {
    let remote = Remote::new_space("remote-move").await;
    remote.put("Dossier/gros.bin", &blob(30, 3 * 1024 * 1024)).await;
    remote.put("seul.txt", b"seul").await;
    let c = Client::new(&remote);
    c.assert_converged(&remote).await;
    let before = c.engine.activity.recent(10_000).iter().map(|e| e.id).max().unwrap_or(0);

    remote.mkdir("Archive").await;
    remote.mv("Dossier", "Archive/Dossier renommé").await;
    remote.mv("seul.txt", "Archive/déplacé.txt").await;
    c.assert_converged(&remote).await;
    let transfers: Vec<_> = c
        .engine
        .activity
        .recent(10_000)
        .into_iter()
        .filter(|e| e.id > before)
        .filter(|e| matches!(e.kind, oc_core::activity::ActivityKind::Download | oc_core::activity::ActivityKind::Upload | oc_core::activity::ActivityKind::Delete))
        .map(|e| format!("{:?} {}", e.kind, e.rel_path))
        .collect();
    assert!(transfers.is_empty(), "renames must not transfer or delete: {transfers:?}");
}

#[tokio::test]
#[ignore = "needs the OpenCloud test server: testenv/run-tests.ps1"]
async fn e2e_offline_local_renames_become_server_moves() {
    let remote = Remote::new_space("offline-move").await;
    remote.put("Projet/a.txt", b"aaaa").await;
    remote.put("Projet/sous/b.txt", b"bbbb").await;
    remote.put("rapport.docx", &blob(31, 50_000)).await;
    let c = Client::new(&remote);
    c.assert_converged(&remote).await;
    let dir_id = remote.file_id("Projet").await.unwrap();
    let file_id = remote.file_id("rapport.docx").await.unwrap();

    // Engine not running: no watcher sees these.
    std::fs::create_dir_all(c.path("Clos")).unwrap();
    std::fs::rename(c.path("Projet"), c.path("Clos/Projet 2025")).unwrap();
    std::fs::rename(c.path("rapport.docx"), c.path("Clos/rapport final.docx")).unwrap();
    c.assert_converged(&remote).await;
    assert_eq!(remote.file_id("Clos/Projet 2025").await.as_ref(), Some(&dir_id), "folder must be MOVEd");
    assert_eq!(remote.file_id("Clos/rapport final.docx").await.as_ref(), Some(&file_id), "file must be MOVEd");
}

#[tokio::test]
#[ignore = "needs the OpenCloud test server: testenv/run-tests.ps1"]
async fn e2e_folder_deleted_on_one_side_keeps_new_content_from_the_other() {
    let remote = Remote::new_space("dir-protect").await;
    remote.put("Equipe/ancien.txt", b"ancien").await;
    remote.put("Perso/ancien.txt", b"ancien").await;
    let c = Client::new(&remote);
    c.assert_converged(&remote).await;

    // Folder deleted locally while a colleague adds a file in it on the server.
    std::fs::remove_dir_all(c.path("Equipe")).unwrap();
    remote.put("Equipe/nouveau du collegue.txt", b"important").await;
    // Folder deleted on the server while a new local file is written in it.
    remote.delete("Perso").await;
    c.write("Perso/brouillon.txt", b"travail local");

    c.assert_converged(&remote).await;
    assert_eq!(c.read("Equipe/nouveau du collegue.txt").unwrap(), b"important");
    assert!(remote.get("Equipe/ancien.txt").await.is_none(), "the local deletion still applies");
    assert_eq!(remote.get("Perso/brouillon.txt").await.unwrap(), b"travail local");
    assert!(c.read("Perso/ancien.txt").is_none(), "the remote deletion still applies");
}

#[tokio::test]
#[ignore = "needs the OpenCloud test server: testenv/run-tests.ps1"]
async fn e2e_live_folder_deletion_never_destroys_unseen_remote_files() {
    use oc_core::watcher::{CoalescedKind, SettledEvent};
    let remote = Remote::new_space("live-dir-delete").await;
    remote.put("Equipe/ancien.txt", b"ancien").await;
    remote.put("Equipe/Sous/vieux.txt", b"vieux").await;
    remote.put("Seul/a.txt", b"a").await;
    remote.put("garde.txt", b"garde").await; // The space is not emptied as a whole.
    let c = Client::new(&remote);
    c.assert_converged(&remote).await;

    // The user deletes two folders; a colleague had just added a file deep in one of them,
    // and the server notification has not been handled yet.
    remote.put("Equipe/Sous/nouveau du collegue.txt", b"important").await;
    std::fs::remove_dir_all(c.path("Equipe")).unwrap();
    std::fs::remove_dir_all(c.path("Seul")).unwrap();
    let space = c.engine.config.spaces[0].clone();
    let ev = |p: &str| SettledEvent { rel_path: p.into(), kind: CoalescedKind::Delete };
    c.engine.handle_local_events(&space, vec![ev("Equipe"), ev("Seul")]).await.unwrap();

    assert!(remote.get("Seul/a.txt").await.is_none(), "an unchanged folder is deleted");
    assert_eq!(
        remote.get("Equipe/Sous/nouveau du collegue.txt").await.unwrap(),
        b"important",
        "the colleague's file must survive"
    );
    c.assert_converged(&remote).await;
    assert_eq!(c.read("Equipe/Sous/nouveau du collegue.txt").unwrap(), b"important");
}

#[tokio::test]
#[ignore = "needs the OpenCloud test server: testenv/run-tests.ps1"]
async fn e2e_file_versus_folder_conflicts_lose_nothing() {
    let remote = Remote::new_space("type-conflict").await;
    let c = Client::new(&remote);
    c.assert_converged(&remote).await;

    // Same name created on both sides with different types.
    c.write("Rapport", b"un fichier local");
    remote.put("Rapport/annexe.txt", b"annexe serveur").await;
    remote.put("Rapport/Sous dossier/detail.txt", b"detail serveur").await;
    std::fs::create_dir_all(c.path("Notes")).unwrap();
    c.write("Notes/locale.txt", b"note locale");
    remote.put("Notes", b"un fichier serveur").await;
    // The conflict is resolved before anything under it is touched: no failing action.
    let stats = c.engine.sync_all_once(false).await.unwrap();
    assert_eq!(stats[0].failed, 0, "actions under a file/folder conflict must wait for it");
    for _ in 0..3 {
        c.sync().await; // Conflict copies stay local: no full convergence check here.
    }

    assert_eq!(c.read("Rapport/annexe.txt").unwrap(), b"annexe serveur");
    assert_eq!(c.read("Rapport/Sous dossier/detail.txt").unwrap(), b"detail serveur");
    assert_eq!(c.read("Notes").unwrap(), b"un fichier serveur");
    let all = local_tree(c.dir.path());
    let kept_file = all.keys().find(|k| k.starts_with("Rapport (conflict")).expect("local file kept aside");
    assert_eq!(c.read(kept_file).unwrap(), b"un fichier local");
    let kept_dir = all.keys().find(|k| k.starts_with("Notes (conflict") && !k.contains('/')).expect("local folder kept aside");
    assert_eq!(c.read(&format!("{kept_dir}/locale.txt")).unwrap(), b"note locale");
}

#[tokio::test]
#[ignore = "needs the OpenCloud test server: testenv/run-tests.ps1"]
async fn e2e_upload_keeps_file_identity_and_never_overwrites_unseen_versions() {
    let remote = Remote::new_space("identity").await;
    remote.put("doc.txt", b"v1").await;
    remote.put("gros.bin", &blob(40, 2 * 1024 * 1024)).await;
    let c = Client::new(&remote);
    c.assert_converged(&remote).await;

    // After a local edit is uploaded, a rename on the server must still be recognised by
    // file id (renamed locally, not downloaded again): the id must survive the PUT.
    c.write("doc.txt", b"v2 locale");
    c.sync().await;
    remote.mv("doc.txt", "doc renomme.txt").await;
    let before = c.engine.activity.recent(10_000).iter().map(|e| e.id).max().unwrap_or(0);
    c.assert_converged(&remote).await;
    let downloads: Vec<_> = c
        .engine
        .activity
        .recent(10_000)
        .into_iter()
        .filter(|e| e.id > before && matches!(e.kind, oc_core::activity::ActivityKind::Download))
        .map(|e| e.rel_path)
        .collect();
    assert!(downloads.is_empty(), "renamed file downloaded again: {downloads:?}");

    // A large (TUS) file changed on both sides: the server copy must survive.
    remote.put("gros.bin", &blob(41, 2 * 1024 * 1024)).await;
    c.write("gros.bin", &blob(42, 2 * 1024 * 1024 + 1));
    c.sync().await;
    assert_eq!(remote.get("gros.bin").await.unwrap(), blob(41, 2 * 1024 * 1024));
    assert_eq!(c.read("gros.bin").unwrap(), blob(41, 2 * 1024 * 1024));
}

/// Word/Excel save: write a temp file, rename the original to a backup, rename the temp to
/// the original name, delete the backup. The server must keep the same file (id, versions).
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the OpenCloud test server: testenv/run-tests.ps1"]
async fn e2e_office_safe_save_updates_the_same_server_file() {
    let remote = Remote::new_space("office").await;
    remote.put("Budget.xlsx", b"version 1").await;
    let c = std::sync::Arc::new(Client::new(&remote));
    c.assert_converged(&remote).await;
    let id = remote.file_id("Budget.xlsx").await.unwrap();
    let run = Running::start(&c).await;
    tokio::time::sleep(Duration::from_secs(4)).await; // past echo suppression of the download

    std::fs::write(c.path("A1B2C3D4.tmp"), b"version 2 depuis Excel").unwrap();
    std::fs::rename(c.path("Budget.xlsx"), c.path("~WRL0001.tmp")).unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;
    std::fs::rename(c.path("A1B2C3D4.tmp"), c.path("Budget.xlsx")).unwrap();
    std::fs::remove_file(c.path("~WRL0001.tmp")).unwrap();

    let t0 = std::time::Instant::now();
    while remote.get("Budget.xlsx").await.as_deref() != Some(&b"version 2 depuis Excel"[..]) {
        assert!(t0.elapsed() < Duration::from_secs(20), "safe-save not propagated");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    tokio::time::sleep(Duration::from_secs(2)).await;
    run.stop().await;
    assert_eq!(remote.file_id("Budget.xlsx").await.as_ref(), Some(&id), "must stay the same server file");
    c.assert_converged(&remote).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the OpenCloud test server: testenv/run-tests.ps1"]
async fn e2e_edit_then_rename_in_one_burst_keeps_the_edit() {
    let remote = Remote::new_space("edit-rename").await;
    remote.put("brouillon.txt", b"v1").await;
    let c = std::sync::Arc::new(Client::new(&remote));
    c.assert_converged(&remote).await;
    let id = remote.file_id("brouillon.txt").await.unwrap();
    let run = Running::start(&c).await;
    tokio::time::sleep(Duration::from_secs(4)).await;

    std::fs::write(c.path("brouillon.txt"), b"v2 modifiee avant renommage").unwrap();
    std::fs::rename(c.path("brouillon.txt"), c.path("final.txt")).unwrap();

    let t0 = std::time::Instant::now();
    while remote.get("final.txt").await.as_deref() != Some(&b"v2 modifiee avant renommage"[..]) {
        assert!(t0.elapsed() < Duration::from_secs(20), "edit lost by the rename");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    run.stop().await;
    assert_eq!(remote.file_id("final.txt").await.as_ref(), Some(&id));
    c.assert_converged(&remote).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the OpenCloud test server: testenv/run-tests.ps1"]
async fn e2e_mass_local_deletion_is_blocked_live_and_offline() {
    let remote = Remote::new_space("mass-delete").await;
    for i in 0..40 {
        remote.put(&format!("Archives/doc{i:02}.txt"), format!("doc {i}").as_bytes()).await;
    }
    remote.put("garde.txt", b"garde").await;
    let c = std::sync::Arc::new(Client::new(&remote));
    c.assert_converged(&remote).await;
    let run = Running::start(&c).await;
    tokio::time::sleep(Duration::from_secs(4)).await;

    std::fs::remove_dir_all(c.path("Archives")).unwrap();
    tokio::time::sleep(Duration::from_secs(5)).await;
    run.stop().await;
    assert!(remote.get("Archives/doc00.txt").await.is_some(), "live mass deletion must be blocked");

    let stats = c.engine.sync_all_once(false).await.unwrap();
    assert!(stats[0].blocked_deletes > 0, "full pass must block too");
    assert_eq!(remote.tree().await.len(), 42, "nothing deleted on the server");
    assert!(c.engine.subscribe_status().borrow().last_error.is_some(), "the user must be told");
}

#[tokio::test]
#[ignore = "needs the OpenCloud test server: testenv/run-tests.ps1"]
async fn e2e_read_only_member_never_loses_work_nor_damages_the_space() {
    let remote = Remote::new_space("readonly").await;
    remote.put("Procedure.docx", b"version officielle").await;
    remote.put("Modeles/lettre.txt", b"modele").await;
    remote.share_with("alan", "viewer").await;
    let c = Client::with(&remote, 1024 * 1024, basic("alan", "demo"));
    c.assert_converged(&remote).await;

    c.write("Procedure.docx", b"mes modifications locales");
    std::fs::remove_file(c.path("Modeles/lettre.txt")).unwrap();
    c.write("ajout perso.txt", b"perso");
    for _ in 0..3 {
        let _ = c.engine.sync_all_once(false).await;
    }

    // Server untouched.
    assert_eq!(remote.get("Procedure.docx").await.unwrap(), b"version officielle");
    assert_eq!(remote.get("Modeles/lettre.txt").await.unwrap(), b"modele");
    assert!(remote.get("ajout perso.txt").await.is_none());
    // Local: official version restored, local edits kept aside, deleted file back, new file kept.
    assert_eq!(c.read("Procedure.docx").unwrap(), b"version officielle");
    let all = local_tree(c.dir.path());
    let copy = all.keys().find(|k| k.starts_with("Procedure (conflict")).expect("local edits kept aside");
    assert_eq!(c.read(copy).unwrap(), b"mes modifications locales");
    assert_eq!(c.read("Modeles/lettre.txt").unwrap(), b"modele");
    assert_eq!(c.read("ajout perso.txt").unwrap(), b"perso");
    let snap = c.engine.subscribe_status().borrow().clone();
    assert!(snap.failed_items >= 1 && snap.last_error.is_some(), "the refused upload must be visible");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the OpenCloud test server: testenv/run-tests.ps1"]
async fn e2e_syncignore_edit_applies_without_restart() {
    let remote = Remote::new_space("syncignore").await;
    let c = std::sync::Arc::new(Client::new(&remote));
    c.assert_converged(&remote).await;
    let run = Running::start(&c).await;

    std::fs::write(c.path(".syncignore"), "*.secret\n").unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    c.write("mots de passe.secret", b"ne doit jamais partir");
    c.write("visible.txt", b"ok");

    let t0 = std::time::Instant::now();
    while remote.get("visible.txt").await.is_none() {
        assert!(t0.elapsed() < Duration::from_secs(20), "watcher stopped working");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    tokio::time::sleep(Duration::from_secs(2)).await;
    run.stop().await;
    for _ in 0..2 {
        c.sync().await;
    }
    assert!(remote.get("mots de passe.secret").await.is_none(), "ignored file uploaded");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs the OpenCloud test server: testenv/run-tests.ps1"]
async fn earlier_versions_and_deleted_files_come_back() {
    use oc_protocol::recovery::*;
    let remote = Remote::new_space("recovery").await;
    remote.put("Docs/a.txt", b"version 1").await;
    remote.put("Docs/a.txt", b"version 2").await;
    remote.put("Docs/a.txt", b"version 3 actuelle").await;
    remote.put("Docs/b.txt", b"sera supprime").await;
    let c = Client::new(&remote);
    c.settle().await;
    let (http, tok) = (&remote.http, remote.auth.as_str());
    let id = remote.file_id("Docs/a.txt").await.unwrap();

    // Versions: the two earlier ones, newest first, readable without restoring.
    let versions = list_versions(http, tok, &remote.dav, &id).await.unwrap();
    assert_eq!(versions.len(), 2, "{versions:?}");
    assert_eq!(versions[0].size, 9);
    let mut old = Vec::new();
    download_version(http, tok, &remote.dav, &id, &versions[1].key, &mut old).await.unwrap();
    assert_eq!(old, b"version 1");

    // Restoring one makes it current; the replaced content is kept as a version.
    restore_version(http, tok, &remote.dav, &id, &versions[1].key, "Docs/a.txt").await.unwrap();
    assert_eq!(remote.get("Docs/a.txt").await.unwrap(), b"version 1");
    let mut kept = Vec::new();
    for v in list_versions(http, tok, &remote.dav, &id).await.unwrap() {
        let mut b = Vec::new();
        download_version(http, tok, &remote.dav, &id, &v.key, &mut b).await.unwrap();
        kept.push(b);
    }
    assert!(kept.contains(&b"version 3 actuelle".to_vec()), "replaced content kept as a version");
    c.settle().await;
    assert_eq!(std::fs::read(c.dir.path().join("Docs/a.txt")).unwrap(), b"version 1");

    // Deleted here, found in the server trash bin, put back where it was.
    std::fs::remove_file(c.dir.path().join("Docs/b.txt")).unwrap();
    c.settle().await;
    assert!(remote.get("Docs/b.txt").await.is_none());
    let trash = list_trash(http, tok, &remote.dav, &remote.space_id).await.unwrap();
    let item = trash.iter().find(|t| t.original_location == "Docs/b.txt").expect("in the trash bin");
    assert!(!item.is_dir);
    assert!(item.deleted_unix > 0);
    restore_trash_item(http, tok, &remote.dav, &remote.space_id, &item.key, "Docs/b.txt").await.unwrap();
    c.settle().await;
    assert_eq!(std::fs::read(c.dir.path().join("Docs/b.txt")).unwrap(), b"sera supprime");

    // Restoring onto an existing file is refused, never overwrites.
    std::fs::remove_file(c.dir.path().join("Docs/b.txt")).unwrap();
    c.settle().await;
    remote.put("Docs/b.txt", b"nouveau").await;
    let trash = list_trash(http, tok, &remote.dav, &remote.space_id).await.unwrap();
    let item = trash.iter().find(|t| t.original_location == "Docs/b.txt").unwrap();
    assert!(restore_trash_item(http, tok, &remote.dav, &remote.space_id, &item.key, "Docs/b.txt").await.is_err());
    assert_eq!(remote.get("Docs/b.txt").await.unwrap(), b"nouveau");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs the OpenCloud test server: testenv/run-tests.ps1"]
async fn share_links_with_password_expiry_and_edit_rights() {
    use oc_protocol::graph::{create_public_link_with, LinkAccess, LinkOptions};
    let remote = Remote::new_space("links").await;
    remote.put("Docs/a.txt", b"partage").await;
    let base = server_url();
    let expire = (chrono::Utc::now() + chrono::Duration::days(7)).format("%Y-%m-%d").to_string();
    for (path, access) in [("Docs/a.txt", LinkAccess::Read), ("Docs", LinkAccess::Edit), ("Docs", LinkAccess::Upload)] {
        let opts = LinkOptions { access, password: Some("Motdepasse-Solide-42!".into()), expire_date: Some(expire.clone()) };
        let url = create_public_link_with(&remote.http, &base, &remote.auth, &remote.space_id, path, &opts)
            .await
            .unwrap_or_else(|e| panic!("{access:?} link on {path}: {e}"));
        assert!(url.starts_with("https://"), "{url}");
    }
    // Wrong expiry format: refused by the server, reported as an error.
    let bad = LinkOptions { expire_date: Some("demain".into()), ..Default::default() };
    assert!(create_public_link_with(&remote.http, &base, &remote.auth, &remote.space_id, "Docs/a.txt", &bad).await.is_err());
}
