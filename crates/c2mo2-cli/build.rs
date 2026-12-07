//! Embeds the icon and version resource into the Windows executable.

fn main() {
    println!("cargo:rerun-if-changed=../c2mo2-gui/assets/icon.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let version = env!("CARGO_PKG_VERSION");
    let mut res = winresource::WindowsResource::new();
    res.set_icon("../c2mo2-gui/assets/icon.ico")
        .set("CompanyName", "Zira3l137")
        .set("ProductName", "collections2mo2-rs")
        .set("FileDescription", "collections2mo2 command-line tool")
        .set("LegalCopyright", "Original project by spooknik. Rust rewrite by Zira3l137. GPL-3.0-or-later.")
        .set("OriginalFilename", "c2mo2.exe")
        .set("FileVersion", version)
        .set("ProductVersion", version);
    if let Err(e) = res.compile() {
        println!("cargo:warning=could not embed the Windows resource: {e}");
    }
}
