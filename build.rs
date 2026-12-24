fn main() {
    println!("cargo:rerun-if-env-changed=AIRO_SKIP_RC");
    // Without these, cargo caches the resource step and a new
    // icon or manifest silently never reaches the exe.
    println!("cargo:rerun-if-changed=assets/airo.ico");
    println!("cargo:rerun-if-changed=app.manifest");
    let skip = std::env::var_os("AIRO_SKIP_RC").is_some();
    if !skip && std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default() == "windows" {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/airo.ico");
        res.set_manifest_file("app.manifest");
        res.set("FileDescription", "Airo - per-app internet priority");
        res.set("ProductName", "Airo");
        res.set("FileVersion", env!("CARGO_PKG_VERSION"));
        res.set("ProductVersion", env!("CARGO_PKG_VERSION"));
        res.set("LegalCopyright", "\u{a9} 2026 iK4w4");
        res.set("OriginalFilename", "Airo.exe");
        if let Err(e) = res.compile() {
            panic!("resource compile failed: {e}");
        }
    }
}
