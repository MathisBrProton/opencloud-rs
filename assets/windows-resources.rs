// Shared by the build scripts of oc-daemon and oc-ui (`include!`): embeds the app icon and the
// version information (shown by the Explorer, the Task Manager and "Installed apps").
#[allow(dead_code)]
fn embed_windows_resources(description: &str) {
    embed_windows_resources_with(description, "");
}

/// Same, with more resource lines (e.g. a manifest).
fn embed_windows_resources_with(description: &str, extra: &str) {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let manifest_dir = std::path::PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let icon = manifest_dir.join("../../assets/opencloud-rs.ico").canonicalize().expect("assets/opencloud-rs.ico");
    let icon = icon.to_string_lossy().trim_start_matches(r"\\?\").replace('\\', "/");
    let version = std::env::var("CARGO_PKG_VERSION").unwrap();
    let mut nums: Vec<u16> = version.split(['.', '-']).filter_map(|p| p.parse().ok()).take(3).collect();
    nums.resize(4, 0);
    let commas = nums.iter().map(u16::to_string).collect::<Vec<_>>().join(",");
    let rc = format!(
        r#"1 ICON "{icon}"
1 VERSIONINFO
FILEVERSION {commas}
PRODUCTVERSION {commas}
FILEOS 0x40004
FILETYPE 0x1
BEGIN
  BLOCK "StringFileInfo"
  BEGIN
    BLOCK "040c04b0"
    BEGIN
      VALUE "CompanyName", "OpenCloud RS"
      VALUE "FileDescription", "{description}"
      VALUE "FileVersion", "{version}"
      VALUE "ProductName", "OpenCloud RS"
      VALUE "ProductVersion", "{version}"
      VALUE "LegalCopyright", "Client non officiel pour OpenCloud"
    END
  END
  BLOCK "VarFileInfo"
  BEGIN
    VALUE "Translation", 0x040c, 1200
  END
END
{extra}"#
    );
    let out = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("app.rc");
    std::fs::write(&out, rc).unwrap();
    println!("cargo:rerun-if-changed={}", manifest_dir.join("../../assets/opencloud-rs.ico").display());
    match embed_resource::compile(&out, embed_resource::NONE) {
        embed_resource::CompilationResult::Ok | embed_resource::CompilationResult::NotWindows => {}
        other => panic!("icon/version resource not embedded ({other}): windres (MinGW) is needed"),
    }
}
