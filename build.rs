fn main() {
    println!("cargo:rerun-if-changed=assets/rustonos.rc");
    println!("cargo:rerun-if-changed=assets/rustonos.ico");
    #[cfg(windows)]
    embed_resource::compile("assets/rustonos.rc", embed_resource::NONE)
        .manifest_optional()
        .expect("failed to embed the Rustonos icon resource");
}
