//! List the county scripts in `assets/county-scripts` for the binary to embed (src/scripts.rs), and on
//! macOS compile `src/mac-ocr.swift`, the Apple Vision and LiveText reader behind `ocr()`, so the
//! binary can embed it (src/ocr.rs). Rust on macOS already needs Xcode's command-line tools for its
//! linker; they include `swiftc`.

use std::path::{Path, PathBuf};
use std::process::Command;

/// Every file under `dir`, sorted, as paths relative to `root`.
fn files(root: &Path, dir: &Path) -> std::collections::BTreeSet<String> {
    std::fs::read_dir(dir)
        .unwrap_or_else(|error| panic!("cannot read {}: {error}", dir.display()))
        .flatten()
        .flat_map(|entry| match entry.path().is_dir() {
            true => files(root, &entry.path()),
            false => [entry.path().strip_prefix(root).unwrap_or(&entry.path()).to_string_lossy().replace('\\', "/")].into(),
        })
        .collect()
}

/// `county_scripts.rs`: the lock and each bundled file, `include_bytes!` by its path under the folder.
fn county_scripts(out: &Path) {
    println!("cargo:rerun-if-changed=assets/county-scripts");
    let root = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap_or_default()).join("assets/county-scripts");
    let entries: Vec<String> = files(&root, &root)
        .into_iter()
        .filter(|name| name != "lock.json")
        .map(|name| format!("    ({name:?}, include_bytes!({:?})),\n", root.join(&name).to_string_lossy()))
        .collect();
    let source = format!(
        "pub static LOCK: &str = include_str!({:?});\npub static FILES: &[(&str, &[u8])] = &[\n{}];\n",
        root.join("lock.json").to_string_lossy(),
        entries.concat()
    );
    std::fs::write(out.join("county_scripts.rs"), source)
        .unwrap_or_else(|error| panic!("cannot write county_scripts.rs: {error}"));
}

fn main() {
    let dir = PathBuf::from(std::env::var("OUT_DIR").unwrap_or_default());
    county_scripts(&dir);
    println!("cargo:rerun-if-changed=src/mac-ocr.swift");
    let target = std::env::var("TARGET").unwrap_or_default();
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
