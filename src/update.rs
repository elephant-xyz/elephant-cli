//! Only an explicit update may contact GitHub or replace the running executable.

use crate::{Done, Fail};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::io::{self, Read};
use std::path::Path;
use std::time::Duration;

#[cfg(test)]
mod tests;

pub fn run(check: bool) -> Result<Done, Fail> {
    update(
        check,
        &std::env::current_exe()?.canonicalize()?,
        "https://api.github.com/repos/elephant-xyz/elephant-cli/releases",
        "https://github.com/elephant-xyz/elephant-cli/releases/download",
    )
}

fn get(agent: &ureq::Agent, url: &str, limit: u64) -> Result<Vec<u8>, Fail> {
    agent
        .get(url)
        .call()
        .and_then(|mut response| response.body_mut().with_config().limit(limit).read_to_vec())
        .map_err(|error| format!("cannot fetch {url}: {error}").into())
}

// A stable release tag is exactly v2.<minor>.<patch>. Compare the numbers, not the tag strings.
fn version(release: &Value) -> Option<(u64, u64)> {
    if release["draft"] == true || release["prerelease"] == true {
        return None;
    }
    let tag = release["tag_name"].as_str()?;
    let (minor, patch) = tag.strip_prefix("v2.")?.split_once('.')?;
    let pair = (minor.parse().ok()?, patch.parse().ok()?);
    (tag == format!("v2.{}.{}", pair.0, pair.1)).then_some(pair)
}

fn update(check: bool, exe: &Path, releases: &str, downloads: &str) -> Result<Done, Fail> {
    let agent = ureq::Agent::config_builder()
        .https_only(releases.starts_with("https://"))
        .timeout_global(Some(Duration::from_secs(120)))
        .build()
        .new_agent();

    // GitHub's "latest" can also be a release of another major version.
    let mut latest = None;
    for page in 1.. {
        let url = format!("{releases}?per_page=100&page={page}");
        let entries: Vec<Value> = serde_json::from_slice(&get(&agent, &url, 16 << 20)?)?;
        latest = latest.max(entries.iter().filter_map(version).max());
        if entries.len() < 100 {
            break;
        }
    }
    let pair = latest.ok_or("no stable v2 release found on GitHub")?;
    let latest = format!("2.{}.{}", pair.0, pair.1);
    let current = env!("CARGO_PKG_VERSION");
    let installed = (env!("CARGO_PKG_VERSION_MINOR").parse()?, env!("CARGO_PKG_VERSION_PATCH").parse()?);
    let available = pair > installed || (pair == installed && !env!("CARGO_PKG_VERSION_PRE").is_empty());
    let updated = available && !check;
    if updated {
        let url = format!("{downloads}/v{latest}");
        let archive = download(&agent, &url)?;
        install(exe, &archive, &latest).map_err(|error| format!("cannot replace {}: {error}", exe.display()))?;
    }
    let text = if updated {
        format!("Updated elephant-cli from {current} to {latest}.\n")
    } else if available {
        format!("elephant-cli {current} installed. Version {latest} is available. Run elephant-cli update to install it.\n")
    } else {
        format!("elephant-cli {current} is up to date (latest stable v2: {latest}).\n")
    };
    Ok(Done {
        json: json!({
            "command": "update", "input": exe.to_string_lossy(), "current_version": current, "latest_version": latest,
            "update_available": available, "updated": updated,
        }),
        text,
        passed: true,
    })
}

fn download(agent: &ureq::Agent, url: &str) -> Result<Vec<u8>, Fail> {
    let asset = concat!("elephant-cli-", env!("ELEPHANT_TARGET"), ".tar.gz");
    let sums = String::from_utf8(get(agent, &format!("{url}/SHA256SUMS"), 64 << 10)?)?;
    let expected = sums
        .lines()
        .find_map(|line| {
            let (digest, file) = line.split_once("  ")?;
            (file == asset).then_some(digest)
        })
        .ok_or_else(|| format!("{url}/SHA256SUMS has no entry for {asset}"))?;
    let archive = get(agent, &format!("{url}/{asset}"), 128 << 20)?;
    if format!("{:x}", Sha256::digest(&archive)) != expected {
        return Err(format!("SHA-256 mismatch for {asset}").into());
    }
    Ok(archive)
}

fn install(exe: &Path, archive: &[u8], latest: &str) -> Result<(), Fail> {
    // Only copy bytes to our own temporary file. No paths or permissions come from the tar.
    let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(archive).take(256 << 20));
    let mut entries = tar.entries()?;
    let invalid = "expected only elephant-cli in the release archive";
    let mut entry = entries.next().transpose()?.ok_or(invalid)?;
    if entry.path_bytes().as_ref() != b"elephant-cli" || !entry.header().entry_type().is_file() || entry.size() == 0 {
        return Err(invalid.into());
    }
    let mut file = tempfile::NamedTempFile::new_in(exe.parent().ok_or("missing installation directory")?)?;
    if io::copy(&mut entry, &mut file)? != entry.size() || entries.next().transpose()?.is_some() {
        return Err(invalid.into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = exe.metadata()?.permissions().mode() & 0o777;
        file.as_file().set_permissions(std::fs::Permissions::from_mode(mode))?;
    }
    file.as_file().sync_all()?;
    // Close the writable handle before executing the staged file on Linux.
    let staged = file.into_temp_path();
    let output = std::process::Command::new(&staged).arg("--version").output()?;
    if !output.status.success() || String::from_utf8_lossy(&output.stdout).trim() != format!("elephant-cli {latest}") {
        return Err(format!("downloaded binary failed --version (expected elephant-cli {latest})").into());
    }
    staged.persist(exe)?;
    Ok(())
}
