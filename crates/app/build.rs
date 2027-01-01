fn main() {
    if cfg!(target_os = "macos") && std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("ios") {
        ios();
    }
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

// Compile the UIKit adapter with the same SDK and deployment target as the
// Rust executable. Both rlib users and the cdylib need these native symbols.
fn ios() {
    use std::{env, path::PathBuf, process::Command};
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let sdk = Command::new("xcrun")
        .args(["--sdk", "iphoneos", "--show-sdk-path"])
        .output()
        .expect("Xcode iPhoneOS SDK");
    assert!(sdk.status.success(), "iPhoneOS SDK unavailable");
    let sdk = String::from_utf8(sdk.stdout).unwrap();
    let mut archive = Command::new("xcrun");
    archive.args(["ar", "rcs"]).arg(out.join("libn2k_ios.a"));
    for unit in ["N2KBridge", "N2KPhotos"] {
        let source = format!("../../ios/{unit}.m");
        println!("cargo:rerun-if-changed={source}");
        let object = out.join(format!("{unit}.o"));
        let status = Command::new("xcrun")
            .args([
                "--sdk",
                "iphoneos",
                "clang",
                "-target",
                "arm64-apple-ios16.0",
                "-isysroot",
                sdk.trim(),
                "-fobjc-arc",
                "-fblocks",
                "-O2",
                "-c",
                &source,
                "-o",
            ])
            .arg(&object)
            .status()
            .expect("compile iOS bridge");
        assert!(status.success(), "failed to compile {source}");
        archive.arg(object);
    }
    assert!(archive.status().unwrap().success(), "archive iOS bridge");
    println!("cargo:rustc-link-search=native={}", out.display());
    println!("cargo:rustc-link-lib=static=n2k_ios");
    for framework in [
        "Foundation",
        "UIKit",
        "CoreGraphics",
        "QuartzCore",
        "AVFoundation",
        "Photos",
        "BackgroundTasks",
        "UserNotifications",
        "UniformTypeIdentifiers",
    ] {
        println!("cargo:rustc-link-lib=framework={framework}");
    }
}
