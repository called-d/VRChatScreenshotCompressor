use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=app.manifest");
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        let manifest =
            PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap()).join("app.manifest");
        println!("cargo:rustc-link-arg-bin=VRChatScreenshotCompressor=/MANIFEST:EMBED");
        println!(
            "cargo:rustc-link-arg-bin=VRChatScreenshotCompressor=/MANIFESTINPUT:{}",
            manifest.display()
        );
    }
}
