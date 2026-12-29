fn main() {
    #[cfg(windows)]
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        println!("cargo:rerun-if-changed=assets/n2k.ico");
        winresource::WindowsResource::new()
            .set_icon("assets/n2k.ico")
            .set("ProductName", "N2K")
            .set("FileDescription", "N2K · File Sync")
            .set("OriginalFilename", "n2k.exe")
            .compile()
            .expect("compile N2K icon and Windows version information");
    }
}
