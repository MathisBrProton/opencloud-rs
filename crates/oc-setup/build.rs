//! Embeds the icon, version and manifest, and packs the files to install.
//!
//! The files come from the folder named by `OC_SETUP_PAYLOAD` (scripts/package-release.ps1
//! sets it to the release package). Without it the installer is built empty and says so when
//! run: an ordinary `cargo build` of the workspace keeps working.

use std::io::Write;
use std::path::{Path, PathBuf};

include!("../../assets/windows-resources.rs");

/// Packed files: "OCRS1", then for each file its name length (u32), name, size (u64) and
/// bytes, the whole compressed with deflate.
fn pack(dir: &Path, out: &Path) {
    let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("OC_SETUP_PAYLOAD {}: {e}", dir.display()))
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_file())
        .collect();
    entries.sort();
    assert!(!entries.is_empty(), "OC_SETUP_PAYLOAD {} is empty", dir.display());
    let file = std::fs::File::create(out).unwrap();
    let mut z = flate2::write::DeflateEncoder::new(std::io::BufWriter::new(file), flate2::Compression::best());
    z.write_all(b"OCRS1").unwrap();
    for p in &entries {
        println!("cargo:rerun-if-changed={}", p.display());
        let name = p.file_name().unwrap().to_string_lossy().into_owned();
        let data = std::fs::read(p).unwrap();
        z.write_all(&(name.len() as u32).to_le_bytes()).unwrap();
        z.write_all(name.as_bytes()).unwrap();
        z.write_all(&(data.len() as u64).to_le_bytes()).unwrap();
        z.write_all(&data).unwrap();
    }
    z.finish().unwrap().flush().unwrap();
}

fn main() {
    let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let manifest = manifest_dir.join("setup.manifest");
    println!("cargo:rerun-if-changed={}", manifest.display());
    let manifest = manifest.to_string_lossy().replace('\\', "/");
    embed_windows_resources_with("Installation d'OpenCloud RS", &format!("2 24 \"{manifest}\"\n"));

    println!("cargo:rerun-if-env-changed=OC_SETUP_PAYLOAD");
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("payload.bin");
    match std::env::var_os("OC_SETUP_PAYLOAD") {
        Some(dir) => pack(Path::new(&dir), &out),
        None => std::fs::write(&out, []).unwrap(),
    }
}
