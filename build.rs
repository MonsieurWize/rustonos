fn main() {
    let icon = std::env::current_dir()
        .expect("current dir")
        .join("assets")
        .join("rustonos.ico");
    println!("cargo:rerun-if-changed={}", icon.display());

    #[cfg(windows)]
    {
        let escaped = icon.to_string_lossy().replace('\\', "\\\\");
        let out_dir = std::path::PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR"));
        let rc = out_dir.join("rustonos.rc");
        std::fs::write(&rc, format!("1 ICON \"{}\"\n", escaped)).expect("write rustonos.rc");
        embed_resource::compile(&rc, embed_resource::NONE)
            .manifest_optional()
            .expect("failed to embed the Rustonos icon resource");
    }
}
