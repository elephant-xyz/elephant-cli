//! The county scripts `--state --county --data-group --source` run, read from elephant-xyz/cli-configurations
//! when the CLI runs, so a script merged there reaches the next run with no new build.
//!
//! The repository keeps every script at `states/<STATE>/<County>/<Data_group>/<source host>/<step>/handler.js`:
//! `prepare` (list and fetch) and `transform`. Each step names its script with the four flags, one per folder,
//! so the CLI picks nothing itself. County and data group folders use `_` for spaces (`San_Diego`,
//! `Property_Improvement`); the flags match either spelling and any case.
//!
//! - Each run asks GitHub which commit `main` (or `ELEPHANT_CLI_CONFIGURATIONS_REF`, a branch, tag or commit)
//!   points to, and downloads that commit's archive once into `~/.elephant-cli/cli-configurations/<commit>/`.
//!   `GITHUB_TOKEN`, when set, is sent with both requests (GitHub allows 60 unauthenticated asks an hour).
//! - Offline, or when GitHub does not answer, the commit the ref named when last asked runs (else the newest
//!   downloaded), and the run says so.
//! - `ELEPHANT_CLI_CONFIGURATIONS`, set to a local checkout, runs that checkout's scripts instead, so a script
//!   can be tried before it is merged.
//! - `ELEPHANT_GITHUB_URL` replaces both GitHub hosts (api.github.com and codeload.github.com), for tests.

use crate::Fail;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
use std::time::Duration;

const REPOSITORY: &str = "elephant-xyz/cli-configurations";

static OFFLINE: AtomicBool = AtomicBool::new(false);

/// `--offline` (or `ELEPHANT_OFFLINE`): read the scripts from the download cache only.
pub fn offline(on: bool) {
    OFFLINE.store(on, Ordering::Relaxed);
}

/// The four flags that name a bundled script, one per folder of its path.
pub struct Name<'a> {
    pub state: &'a str,
    pub county: &'a str,
    pub group: &'a str,
    pub source: &'a str,
}

/// The script for one state, county, data group, source and step.
pub struct Found {
    /// The folders as the repository spells them: state, county, data group, source.
    folders: [String; 4],
    step: String,
    /// The repository and commit the scripts come from (a local checkout's path and `local`).
    origin: (String, String),
    path: String,
    sha256: String,
    /// The script's `handler.js`.
    bytes: Vec<u8>,
}

fn sha(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|byte| format!("{byte:02x}")).collect()
}

/// A flag and a folder name agree: any case, `_` or space.
fn same(flag: &str, folder: &str) -> bool {
    flag.trim().replace(' ', "_").eq_ignore_ascii_case(folder)
}

/// Scripts by their path in the repository (`states/.../handler.js`).
type Files = Vec<(String, Vec<u8>)>;

/// The scripts, and the repository and commit they come from.
type Scripts = (Files, (String, String));

/// Every non-empty `handler.js` under `dir`'s `states/`, by its path from `dir`.
fn local(root: &Path, dir: &Path) -> Result<Files, Fail> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).map_err(|error| format!("cannot read {}: {error}", dir.display()))? {
        let path = entry?.path();
        if path.is_dir() {
            found.extend(local(root, &path)?);
            continue;
        }
        let bytes = std::fs::read(&path)?;
        if path.file_name().is_some_and(|name| name == "handler.js") && !bytes.iter().all(u8::is_ascii_whitespace) {
            let relative = path.strip_prefix(root).unwrap_or(&path).to_string_lossy().replace('\\', "/");
            found.push((relative, bytes));
        }
    }
    Ok(found)
}

/// `--offline` or `ELEPHANT_OFFLINE` (as clap reads it: `1`, `true`, `yes`, `on`).
fn offline_now() -> bool {
    let named = std::env::var("ELEPHANT_OFFLINE").unwrap_or_default().to_ascii_lowercase();
    OFFLINE.load(Ordering::Relaxed) || ["1", "true", "yes", "on", "y"].contains(&named.as_str())
}

/// A GET to GitHub, with `GITHUB_TOKEN` when set; the body, at most 64 MiB.
fn get(url: &str, accept: &str) -> Result<Vec<u8>, String> {
    let agent: ureq::Agent = ureq::Agent::config_builder().timeout_global(Some(Duration::from_secs(60))).build().into();
    let request = agent.get(url).header("accept", accept).header("user-agent", "elephant-cli");
    let request = match std::env::var("GITHUB_TOKEN") {
        Ok(token) if !token.is_empty() => request.header("authorization", format!("Bearer {token}")),
        _ => request,
    };
    let mut response = request.call().map_err(|error| error.to_string())?;
    response.body_mut().with_config().limit(64 << 20).read_to_vec().map_err(|error| error.to_string())
}

/// GitHub's API and archive hosts, or `ELEPHANT_GITHUB_URL` for both.
fn hosts() -> (String, String) {
    match std::env::var("ELEPHANT_GITHUB_URL") {
        Ok(url) if !url.is_empty() => (url.trim_end_matches('/').to_string(), url.trim_end_matches('/').to_string()),
        _ => ("https://api.github.com".to_string(), "https://codeload.github.com".to_string()),
    }
}

fn commit_like(text: &str) -> bool {
    text.len() == 40 && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// The commit downloaded most recently into `cache`.
fn newest(cache: &Path) -> Option<String> {
    std::fs::read_dir(cache)
        .ok()?
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().to_string();
            let when = std::fs::metadata(entry.path().join(".complete")).and_then(|meta| meta.modified()).ok()?;
            commit_like(&name).then_some((when, name))
        })
        .max()
        .map(|(_, name)| name)
}

/// The commit to run: the one the ref names now; offline, or with GitHub not answering, the commit the ref
/// named when last asked, else the newest downloaded.
fn resolve(cache: &Path) -> Result<String, String> {
    let named = std::env::var("ELEPHANT_CLI_CONFIGURATIONS_REF").ok().filter(|name| !name.is_empty());
    let named = named.unwrap_or_else(|| "main".to_string());
    let cached = |commit: &str| cache.join(commit).join(".complete").exists();
    // what each ref named when last asked: refs/<ref>, with `/` as `%2F`
    let noted = cache.join("refs").join(named.replace('/', "%2F"));
    let last = || {
        let commit = std::fs::read_to_string(&noted).ok()?.trim().to_string();
        cached(&commit).then_some(commit)
    };
    if commit_like(&named) && (cached(&named) || !offline_now()) {
        return Ok(named.to_ascii_lowercase());
    }
    let none =
        || format!("no cli-configurations downloaded yet into {}: run once online to download {REPOSITORY}", cache.display());
    if offline_now() {
        return last().or_else(|| newest(cache)).ok_or_else(none);
    }
    let (api, _) = hosts();
    let asked = get(&format!("{api}/repos/{REPOSITORY}/commits/{named}"), "application/vnd.github.sha")
        .and_then(|bytes| String::from_utf8(bytes).map_err(|error| error.to_string()))
        .map(|text| text.trim().to_ascii_lowercase())
        .and_then(|text| match commit_like(&text) {
            true => Ok(text),
            false => Err(format!("GitHub named no commit for {named}")),
        });
    let error = match asked {
        Ok(commit) => {
            let _ = std::fs::create_dir_all(cache.join("refs")).and_then(|_| std::fs::write(&noted, &commit));
            return Ok(commit);
        }
        Err(error) => error,
    };
    let Some(commit) = last().or_else(|| newest(cache)) else {
        return Err(format!("cannot ask GitHub which commit {REPOSITORY} {named} is: {error}"));
    };
    eprintln!("note: GitHub did not answer ({error}); using cli-configurations {} downloaded earlier", &commit[..7]);
    Ok(commit)
}

/// Download `commit`'s archive and keep its `states/**/handler.js` in `cache/<commit>/`, marked complete
/// only once every script is written. Two runs downloading at once each write their own folder; the first
/// to finish is kept.
fn download(cache: &Path, commit: &str) -> Result<(), String> {
    let (_, archive) = hosts();
    let bytes = get(&format!("{archive}/{REPOSITORY}/tar.gz/{commit}"), "application/gzip")?;
    let work = cache.join(format!(".{commit}.{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&work);
    let failed = |error: std::io::Error| format!("cannot unpack {REPOSITORY} {commit}: {error}");
    let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(bytes.as_slice()));
    for entry in tar.entries().map_err(failed)? {
        let mut entry = entry.map_err(failed)?;
        let path = entry.path().map_err(failed)?.to_path_buf();
        // the archive's top folder is the repository and commit; below it, only normal folder names
        let parts: Vec<String> = path.components().skip(1).map(|part| part.as_os_str().to_string_lossy().to_string()).collect();
        let normal = path.components().all(|part| matches!(part, std::path::Component::Normal(_)));
        let wanted = parts.first().is_some_and(|top| top == "states") && parts.last().is_some_and(|name| name == "handler.js");
        if !normal || !wanted || !entry.header().entry_type().is_file() {
            continue;
        }
        let target = work.join(parts.join("/"));
        if let Some(dir) = target.parent() {
            std::fs::create_dir_all(dir).map_err(failed)?;
        }
        entry.unpack(&target).map_err(failed)?;
    }
    std::fs::create_dir_all(work.join("states")).map_err(failed)?;
    std::fs::write(work.join(".complete"), commit).map_err(failed)?;
    let done = cache.join(commit);
    if std::fs::rename(&work, &done).is_err() && done.join(".complete").exists() {
        let _ = std::fs::remove_dir_all(&work);
    }
    match done.join(".complete").exists() {
        true => Ok(()),
        false => Err(format!("cannot keep {REPOSITORY} {commit} in {}", done.display())),
    }
}

/// The scripts to choose from, and the repository and commit they come from: a local checkout named by
/// `ELEPHANT_CLI_CONFIGURATIONS`, or cli-configurations at the commit `resolve` picks, downloaded once.
fn load() -> Result<Scripts, String> {
    if let Ok(dir) = std::env::var("ELEPHANT_CLI_CONFIGURATIONS") {
        if !dir.is_empty() {
            let root = Path::new(&dir);
            let files = local(root, &root.join("states")).map_err(|error| error.to_string())?;
            return Ok((files, (dir.clone(), "local".to_string())));
        }
    }
    let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
    let cache = home.join(".elephant-cli").join("cli-configurations");
    std::fs::create_dir_all(&cache).map_err(|error| format!("cannot make {}: {error}", cache.display()))?;
    let commit = resolve(&cache)?;
    if !cache.join(&commit).join(".complete").exists() {
        download(&cache, &commit)?;
    }
    let root = cache.join(&commit);
    let files = local(&root, &root.join("states")).map_err(|error| error.to_string())?;
    Ok((files, (REPOSITORY.to_string(), commit)))
}

/// `load`, once per run: prepare names its script twice (to run it and in its report).
fn available() -> Result<Scripts, Fail> {
    static LOADED: OnceLock<Result<Scripts, String>> = OnceLock::new();
    LOADED.get_or_init(load).clone().map_err(Into::into)
}

/// The `step` (prepare or transform) script that `name` names. A level that names no folder is refused with
/// the folders there.
pub fn find(name: &Name, step: &str) -> Result<Found, Fail> {
    let (files, origin) = available()?;
    // every script's folders, as [state, county, data group, source, step]
    let scripts: Vec<Vec<&str>> = files
        .iter()
        .filter_map(|(path, _)| path.strip_prefix("states/")?.strip_suffix("/handler.js"))
        .map(|rest| rest.split('/').collect::<Vec<_>>())
        .filter(|parts| parts.len() == 5)
        .collect();
    let levels = [("state", name.state), ("county", name.county), ("data group", name.group), ("source", name.source)];
    let mut folders: Vec<String> = Vec::new();
    for (at, (label, flag)) in levels.iter().enumerate() {
        let under: Vec<&Vec<&str>> =
            scripts.iter().filter(|parts| folders.iter().zip(parts.iter()).all(|(chosen, part)| chosen == part)).collect();
        let mut known: Vec<&str> = under.iter().map(|parts| parts[at]).collect();
        known.sort_unstable();
        known.dedup();
        let Some(folder) = known.iter().find(|folder| same(flag, folder)) else {
            let place = match folders.is_empty() {
                true => String::new(),
                false => format!(" in {}", folders.join("/")),
            };
            let listed = match known.is_empty() {
                true => "none".to_string(),
                false => known.join(", "),
            };
            let at = match origin.1.as_str() {
                "local" => origin.0.clone(),
                commit => format!("{} {}", origin.0, &commit[..commit.len().min(7)]),
            };
            return Err(format!("{at} has no {label} \"{flag}\"{place}; it has: {listed}").into());
        };
        folders.push((*folder).to_string());
    }
    let base = format!("states/{}", folders.join("/"));
    let path = format!("{base}/{step}/handler.js");
    let Some((_, bytes)) = files.iter().find(|(file, _)| *file == path) else {
        let steps: Vec<&str> =
            scripts.iter().filter(|parts| parts[..4].join("/") == folders.join("/")).map(|parts| parts[4]).collect();
        return Err(format!("{base} has no {step} script; it has: {}", steps.join(", ")).into());
    };
    let [state, county, group, source] = [0, 1, 2, 3].map(|at| folders[at].clone());
    Ok(Found {
        folders: [state, county, group, source],
        step: step.to_string(),
        origin,
        sha256: sha(bytes),
        path,
        bytes: bytes.clone(),
    })
}

impl Found {
    /// The `script` member of a command's JSON result: what ran, so a run can be repeated.
    pub fn describe(&self) -> Value {
        let [state, county, group, source] = &self.folders;
        json!({
            "state": state,
            "county": county,
            "data_group": group,
            "source": source,
            "step": self.step,
            "repository": self.origin.0,
            "commit": self.origin.1,
            "path": self.path,
            "sha256": self.sha256,
        })
    }

    /// One line for a command's text report.
    pub fn line(&self) -> String {
        let commit = &self.origin.1;
        format!("  Script:         {} ({} {})\n", self.path, self.origin.0, &commit[..commit.len().min(7)])
    }

    /// The data group's label: its folder with spaces for `_` (`Property_Improvement` is `Property Improvement`).
    pub fn group(&self) -> String {
        self.folders[2].replace('_', " ")
    }

    /// Write the script as the one-file ZIP (`handler.js` at its root) that `--prepare-zip` or
    /// `--transform-zip` would name, in `dir`, and return its path.
    pub fn zip(&self, dir: &Path) -> Result<std::path::PathBuf, Fail> {
        use std::io::Write;
        let path = dir.join("script.zip");
        let mut writer = zip::ZipWriter::new(std::fs::File::create(&path)?);
        writer.start_file("handler.js", zip::write::SimpleFileOptions::default())?;
        writer.write_all(&self.bytes)?;
        writer.finish()?;
        Ok(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_a_folder_in_any_case_with_spaces_or_underscores() {
        assert!(same("Property Improvement", "Property_Improvement"));
        assert!(same("san diego", "San_Diego"));
        assert!(same("tx", "TX"));
        assert!(!same("Property", "Property_Improvement"));
    }

    #[test]
    fn a_commit_is_forty_hex_digits() {
        assert!(commit_like("559d88664e18238c455ea4325645d00b4259fc00"));
        assert!(!commit_like("main"));
        assert!(!commit_like("559d886"));
    }
}
