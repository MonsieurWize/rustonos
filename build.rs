fn main() {
    println!("cargo:rerun-if-changed=build.rs");

    let manifest_dir = std::path::PathBuf::from(
        std::env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"),
    );
    let icon = manifest_dir.join("assets").join("rustonos.ico");
    println!("cargo:rerun-if-changed={}", icon.display());

    // Build scripts are compiled for the host, so `#[cfg(windows)]` would skip
    // resource embedding when cross-compiling to Windows.
    if matches!(std::env::var("CARGO_CFG_TARGET_OS").as_deref(), Ok("windows")) {
        let escaped = icon.to_string_lossy().replace('\\', "\\\\");
        let out_dir = std::path::PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR"));
        let rc = out_dir.join("rustonos.rc");
        std::fs::write(&rc, format!("1 ICON \"{}\"\n", escaped)).expect("write rustonos.rc");
        embed_resource::compile(&rc, embed_resource::NONE)
            .manifest_optional()
            .expect("failed to embed the Rustonos icon resource");
    }
}
