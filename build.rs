fn main() {
    println!("cargo:rerun-if-changed=assets/index-translate.ico");
    println!("cargo:rerun-if-changed=assets/windows.rc");

    #[cfg(target_os = "windows")]
    {
        embed_resource::compile("assets/windows.rc", embed_resource::NONE)
            .manifest_optional()
            .expect("failed to embed Windows icon resource");
    }
}
