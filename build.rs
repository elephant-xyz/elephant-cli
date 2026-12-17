//! Fetch the county scripts from elephant-xyz/cli-configurations at the commit `cli-configurations.commit`
//! names, for the binary to embed (src/scripts.rs), and on macOS compile `src/mac-ocr.swift`, the Apple
//! Vision and LiveText reader behind `ocr()`, so the binary can embed it (src/ocr.rs). Rust on macOS
//! already needs Xcode's command-line tools for its linker; they include `swiftc`.
//!
//! The scripts are fetched with `git` while building, so a build needs the network, once per commit.
//! `ELEPHANT_CLI_CONFIGURATIONS` names a local checkout to build from instead.

use std::path::{Path, PathBuf};
use std::process::Command;

const REPOSITORY: &str = "elephant-xyz/cli-configurations";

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

fn git(dir: &Path, args: &[&str]) {
    let ran = Command::new("git").arg("-C").arg(dir).args(args).status();
    match ran {
        Ok(status) if status.success() => {}
        Ok(status) => panic!("git {} failed ({status}) fetching {REPOSITORY}; set ELEPHANT_CLI_CONFIGURATIONS to a local checkout to build offline", args.join(" ")),
        Err(error) => panic!("building needs git to fetch {REPOSITORY}: {error}"),
    }
}

/// `county_scripts.rs`: the repository, the commit and every non-empty `handler.js` under `states/`, `include_bytes!` by its path in the repository.
fn county_scripts(out: &Path) {
    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap_or_default());
    println!("cargo:rerun-if-changed=cli-configurations.commit");
    println!("cargo:rerun-if-env-changed=ELEPHANT_CLI_CONFIGURATIONS");
    let pin = std::fs::read_to_string(manifest.join("cli-configurations.commit"))
        .unwrap_or_else(|error| panic!("cannot read cli-configurations.commit: {error}"));
    let commit = pin.trim();
    let (root, commit) = match std::env::var("ELEPHANT_CLI_CONFIGURATIONS") {
        Ok(local) if !local.is_empty() => {
            println!("cargo:rerun-if-changed={local}/states");
            (PathBuf::from(local), "local".to_string())
        }
        _ => {
            let root = out.join("cli-configurations");
            let done = root.join(".fetched");
            if std::fs::read_to_string(&done).ok().as_deref() != Some(commit) {
                let _ = std::fs::remove_dir_all(&root);
                std::fs::create_dir_all(&root).unwrap_or_else(|error| panic!("cannot make {}: {error}", root.display()));
                git(&root, &["init", "-q"]);
                git(&root, &["fetch", "-q", "--depth", "1", &format!("https://github.com/{REPOSITORY}.git"), commit]);
                git(&root, &["checkout", "-q", "FETCH_HEAD"]);
                std::fs::write(&done, commit).unwrap_or_else(|error| panic!("cannot write {}: {error}", done.display()));
            }
            (root, commit.to_string())
        }
    };
    let states = root.join("states");
    let entries: Vec<String> = match states.is_dir() {
        true => files(&root, &states),
        false => Default::default(),
    }
    .into_iter()
    .filter(|name| name.ends_with("/handler.js"))
    .filter(|name| std::fs::read(root.join(name)).is_ok_and(|bytes| !bytes.iter().all(u8::is_ascii_whitespace)))
    .map(|name| format!("    ({name:?}, include_bytes!({:?})),\n", root.join(&name).to_string_lossy()))
    .collect();
    let source = format!(
        "pub static REPOSITORY: &str = {REPOSITORY:?};\npub static COMMIT: &str = {commit:?};\npub static FILES: &[(&str, &[u8])] = &[\n{}];\n",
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
