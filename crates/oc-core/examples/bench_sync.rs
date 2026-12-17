//! Sync benchmark against the OpenCloud test server (testenv/opencloud-test.ps1 start):
//! time, CPU and memory of the engine for an initial upload, an initial download into an empty
//! folder, an idle pass and a pass with 200 edited files.
//!
//! cargo +1.99.1-x86_64-pc-windows-gnu run --release -p oc-core --example bench_sync [small] [big]
//! (defaults: 3000 small files of 2-20 KB in 60 folders, 10 files of 20 MB)

#[path = "../tests/common/mod.rs"]
mod common;

use std::path::Path;
use std::time::Instant;

use common::*;

fn write_tree(root: &Path, small: usize, big: usize) -> u64 {
    let mut total = 0u64;
    for i in 0..small {
        let dir = root.join(format!("dossier {:02}", i % 60));
        std::fs::create_dir_all(&dir).unwrap();
        let data = blob(i as u64, 2_048 + (i * 7_919) % 18_432);
        total += data.len() as u64;
        std::fs::write(dir.join(format!("fichier {i:05}.txt")), data).unwrap();
    }
    std::fs::create_dir_all(root.join("gros")).unwrap();
    for i in 0..big {
        // Written 1 MB at a time, so the benchmark's own memory does not hide the engine's.
        use std::io::Write;
        let mut f = std::fs::File::create(root.join("gros").join(format!("video {i}.bin"))).unwrap();
        for k in 0..20u64 {
            f.write_all(&blob(1000 + i as u64 * 20 + k, 1024 * 1024)).unwrap();
        }
        total += 20 * 1024 * 1024;
    }
    total
}

#[cfg(windows)]
fn process_stats() -> (f64, f64, f64) {
    use windows::Win32::Foundation::FILETIME;
    use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
    let mut pmc = PROCESS_MEMORY_COUNTERS {
        cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        ..Default::default()
    };
    let (mut c, mut e, mut k, mut u) =
        (FILETIME::default(), FILETIME::default(), FILETIME::default(), FILETIME::default());
    // SAFETY: valid out-pointers for the current process.
    unsafe {
        let _ = GetProcessMemoryInfo(GetCurrentProcess(), &mut pmc, pmc.cb);
        let _ = GetProcessTimes(GetCurrentProcess(), &mut c, &mut e, &mut k, &mut u);
    }
    let ft = |f: FILETIME| ((f.dwHighDateTime as u64) << 32 | f.dwLowDateTime as u64) as f64 / 1e7;
    (
        pmc.WorkingSetSize as f64 / 1_048_576.0,
        pmc.PeakWorkingSetSize as f64 / 1_048_576.0,
        ft(k) + ft(u),
    )
}

#[cfg(not(windows))]
fn process_stats() -> (f64, f64, f64) {
    (0.0, 0.0, 0.0)
}

async fn phase<F: std::future::Future<Output = usize>>(name: &str, f: F) {
    let (_, _, cpu0) = process_stats();
    let t0 = Instant::now();
    let actions = f.await;
    let secs = t0.elapsed().as_secs_f64();
    let (ws, peak, cpu1) = process_stats();
    println!(
        "{name:<34} {secs:>7.2} s  {actions:>5} actions  CPU {:>6.2} s  RAM {ws:>6.1} Mo (pic {peak:.1} Mo)",
        cpu1 - cpu0
    );
}

async fn settle(c: &Client) -> usize {
    let mut n = 0;
    loop {
        let a = c.sync().await;
        n += a;
        if a == 0 {
            return n;
        }
    }
}

#[tokio::main]
async fn main() {
    let args: Vec<usize> = std::env::args().skip(1).filter_map(|a| a.parse().ok()).collect();
    let (small, big) = (args.first().copied().unwrap_or(3000), args.get(1).copied().unwrap_or(10));
    let (ws, _, _) = process_stats();
    println!("démarrage : RAM {ws:.1} Mo");

    let remote = Remote::new_space("bench").await;
    // BENCH_PAR: parallel transfers (default: the app's setting).
    let par: Option<usize> = std::env::var("BENCH_PAR").ok().and_then(|v| v.parse().ok());
    let client = || {
        let mut c = Client::new(&remote);
        if let Some(p) = par {
            c.engine.config.performance.max_concurrent_transfers = p;
        }
        c
    };
    let a = client();
    let bytes = write_tree(a.dir.path(), small, big);
    println!("jeu de données : {small} petits fichiers + {big} x 20 Mo = {:.0} Mo", bytes as f64 / 1_048_576.0);
    let (ws, peak, _) = process_stats();
    println!("après préparation : RAM {ws:.1} Mo (pic {peak:.1} Mo)");

    phase("1. envoi initial", settle(&a)).await;
    let b = client();
    phase("2. téléchargement initial (vide)", settle(&b)).await;
    phase("3. passage sans changement", b.sync()).await;
    for i in (0..small).step_by((small / 200).max(1)).take(200) {
        let p = a.dir.path().join(format!("dossier {:02}", i % 60)).join(format!("fichier {i:05}.txt"));
        std::fs::write(p, format!("modifié {i}")).unwrap();
    }
    phase("4. 200 fichiers modifiés (envoi)", settle(&a)).await;
    phase("5. 200 fichiers modifiés (réception)", settle(&b)).await;
    assert_eq!(local_tree(a.dir.path()), local_tree(b.dir.path()), "both copies must be identical");
    println!("les deux copies sont identiques");
}
