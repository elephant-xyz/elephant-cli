// Keep both GitHub URLs fixed in the CLI, even when its environment is untrusted.
#[path = "../../tests/support/http.rs"]
mod http;

use super::update;
use serde_json::json;
use std::fs;

#[test]
fn check_only_reads_release_metadata_and_chooses_the_newest_stable_v2() {
    let server = http::serve(|_| {
        http::ok(
            json!([
                {"tag_name":"build-abc", "prerelease":true},
                {"tag_name":"v3.0.0"},
                {"tag_name":"v2.1003.0", "draft":true},
                {"tag_name":"v2.1002.0", "prerelease":true},
                {"tag_name":"v2.1001.0-beta.1"},
                {"tag_name":"v2.999.1"},
                {"tag_name":"v2.1000.0"},
                {"tag_name":"v1.99.0"}
            ])
            .to_string(),
        )
    });
    let dir = tempfile::tempdir().unwrap();
    let exe = dir.path().join("elephant-cli");
    fs::write(&exe, "original").unwrap();
    let done = update(true, &exe, &server.url, &server.url).unwrap();
    assert_eq!(
        done.json,
        json!({
            "command": "update", "input": exe,
            "current_version": env!("CARGO_PKG_VERSION"), "latest_version": "2.1000.0",
            "update_available": true, "updated": false
        })
    );
    assert!(done.text.contains("2.1000.0"));
    assert_eq!(fs::read(&exe).unwrap(), b"original");
    assert_eq!(server.requests().len(), 1);
}

#[test]
fn leaves_a_current_or_newer_installation_alone() {
    let current = env!("CARGO_PKG_VERSION_PRE").is_empty().then_some(concat!("v", env!("CARGO_PKG_VERSION")));
    for tag in ["v2.0.0"].into_iter().chain(current) {
        let server = http::serve(move |_| http::ok(json!([{"tag_name":tag}]).to_string()));
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("elephant-cli");
        fs::write(&exe, "original").unwrap();
        let done = update(false, &exe, &server.url, &server.url).unwrap();
        assert_eq!(done.json["update_available"], false);
        assert_eq!(done.json["updated"], false);
        assert!(done.text.contains("up to date"));
        assert_eq!(server.requests().len(), 1);
        assert_eq!(fs::read(&exe).unwrap(), b"original");
    }
}

#[cfg(unix)]
#[test]
fn reports_an_executable_path_with_non_utf8_bytes() {
    use std::os::unix::ffi::OsStrExt;
    let server = http::serve(|_| http::ok(r#"[{"tag_name":"v2.0.0"}]"#));
    let exe = std::path::Path::new(std::ffi::OsStr::from_bytes(b"/bin/cli-\xff"));
    let done = update(true, exe, &server.url, &server.url).unwrap();
    assert_eq!(done.json["input"], "/bin/cli-\u{fffd}");
}

const ASSET: &str = concat!("elephant-cli-", env!("ELEPHANT_TARGET"), ".tar.gz");

fn release(archive: Vec<u8>, sums: String) -> http::Server {
    http::serve(move |request| match request.path.as_str() {
        "/?per_page=100&page=1" => http::ok(r#"[{"tag_name":"v2.1000.0"}]"#),
        "/v2.1000.0/SHA256SUMS" => http::ok(sums.clone()),
        path if path == format!("/v2.1000.0/{ASSET}") => http::ok(archive.clone()),
        _ => http::status(404),
    })
}

#[test]
fn refuses_a_mismatched_archive_before_opening_it() {
    let server = release(b"corrupt".to_vec(), format!("{}  {ASSET}\n", "0".repeat(64)));
    let dir = tempfile::tempdir().unwrap();
    let exe = dir.path().join("elephant-cli");
    fs::write(&exe, "original").unwrap();
    let error = update(false, &exe, &server.url, &server.url).err().unwrap().to_string();
    assert!(error.contains("SHA-256 mismatch"), "{error}");
    assert_eq!(fs::read(&exe).unwrap(), b"original");
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
}

fn packaged(files: &[(&str, &[u8])]) -> http::Server {
    use flate2::{write::GzEncoder, Compression};
    use sha2::{Digest, Sha256};

    let mut tar = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
    for &(name, bytes) in files {
        let mut header = tar::Header::new_gnu();
        header.set_size(bytes.len() as u64);
        header.set_mode(0o755);
        tar.append_data(&mut header, name, bytes).unwrap();
    }
    let archive = tar.into_inner().unwrap().finish().unwrap();
    let sums = format!("{}  another.tar.gz\n{:x}  {ASSET}\n", "0".repeat(64), Sha256::digest(&archive));
    release(archive, sums)
}

#[cfg(unix)]
#[test]
fn replaces_the_executable_atomically_and_preserves_its_mode() {
    use std::os::unix::fs::PermissionsExt;
    let script = b"#!/bin/sh\n[ \"$1\" = --version ] && echo elephant-cli 2.1000.0\n";
    let server = packaged(&[("elephant-cli", script)]);
    let dir = tempfile::tempdir().unwrap();
    let exe = dir.path().join("custom-name");
    fs::write(&exe, "original").unwrap();
    fs::set_permissions(&exe, fs::Permissions::from_mode(0o750)).unwrap();
    let old = dir.path().join("old");
    fs::hard_link(&exe, &old).unwrap();
    let done = update(false, &exe, &server.url, &server.url).unwrap();
    assert_eq!(done.json["updated"], true);
    assert!(done.text.contains("to 2.1000.0"));
    assert_eq!(fs::read(&exe).unwrap(), script);
    assert_eq!(fs::metadata(&exe).unwrap().permissions().mode() & 0o777, 0o750);
    assert_eq!(fs::read(&old).unwrap(), b"original");
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
}

#[test]
fn rejects_unexpected_contents_even_when_the_checksum_matches() {
    for server in [packaged(&[("other", b"not the binary")]), packaged(&[("elephant-cli", b"first"), ("other", b"second")])] {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("elephant-cli");
        fs::write(&exe, "original").unwrap();
        let error = update(false, &exe, &server.url, &server.url).err().unwrap().to_string();
        assert!(error.contains("expected only elephant-cli"), "{error}");
        assert_eq!(fs::read(&exe).unwrap(), b"original");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}

#[cfg(unix)]
#[test]
fn keeps_the_original_when_the_new_binary_reports_the_wrong_version() {
    use std::os::unix::fs::PermissionsExt;
    let server = packaged(&[("elephant-cli", b"#!/bin/sh\necho elephant-cli 2.0.0\n")]);
    let dir = tempfile::tempdir().unwrap();
    let exe = dir.path().join("elephant-cli");
    fs::write(&exe, "original").unwrap();
    fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();
    let error = update(false, &exe, &server.url, &server.url).err().unwrap().to_string();
    assert!(error.contains("expected elephant-cli 2.1000.0"), "{error}");
    assert_eq!(fs::read(&exe).unwrap(), b"original");
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
}
