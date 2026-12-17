//! On macOS, compile `src/mac-ocr.swift`, the Apple Vision and LiveText reader behind `ocr()`, so the binary
//! can embed it (src/ocr.rs). Rust on macOS already needs Xcode's command-line tools for its linker; they
//! include `swiftc`.

use std::path::PathBuf;
use std::process::Command;

fn main() {
    let dir = PathBuf::from(std::env::var("OUT_DIR").unwrap_or_default());
    println!("cargo:rerun-if-changed=src/mac-ocr.swift");
    let target = std::env::var("TARGET").unwrap_or_default();
    println!("cargo:rustc-env=ELEPHANT_TARGET={target}");
    if !target.ends_with("-apple-darwin") {
        return;
    }
    let arch = if target.starts_with("aarch64") { "arm64" } else { "x86_64" };
    let out = dir.join("mac-ocr");
    let built = Command::new("swiftc")
        .args(["-O", "-target", &format!("{arch}-apple-macos11"), "src/mac-ocr.swift", "-o"])
        .arg(&out)
        .status();
    match built {
        Ok(status) if status.success() => {}
        Ok(status) => panic!("swiftc could not compile src/mac-ocr.swift ({status})"),
        Err(error) => {
            panic!("building on macOS needs swiftc, from Xcode's command-line tools (`xcode-select --install`): {error}")
        }
    }
}
