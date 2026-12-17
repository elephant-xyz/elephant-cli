//! For Apple silicon Macs, compile `src/mac-ocr.swift`, the Apple Vision and LiveText reader behind `ocr()`, so the binary
//! can embed it (src/ocr.rs). Rust on macOS already needs Xcode's command-line tools for its linker; they
//! include `swiftc`.

use std::path::PathBuf;
use std::process::Command;

fn main() {
    let target = std::env::var("TARGET").unwrap_or_default();
    println!("cargo:rustc-env=ELEPHANT_TARGET={target}");
    if target != "aarch64-apple-darwin" {
        return;
    }
    println!("cargo:rerun-if-changed=src/mac-ocr.swift");
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap_or_default()).join("mac-ocr");
    let built =
        Command::new("swiftc").args(["-O", "-target", "arm64-apple-macos11", "src/mac-ocr.swift", "-o"]).arg(&out).status();
    match built {
        Ok(status) if status.success() => {}
        Ok(status) => panic!("swiftc could not compile src/mac-ocr.swift ({status})"),
        Err(error) => {
            panic!("building for Apple silicon Macs needs swiftc, from Xcode's command-line tools (`xcode-select --install`): {error}")
        }
    }
}
