//! County configurations read from `elephant-xyz/cli-configurations` (or a local checkout via
//! `ELEPHANT_CLI_CONFIGURATIONS`), supporting both legacy 4-flag scripts and v1 county manifests.
//!
//! Legacy scripts live at `states/<STATE>/<County>/<Data_group>/<source host>/<step>/handler.js`.
//! County manifests v1 live at `states/<STATE>/<County>/manifest.yaml`, with handlers at
//! `sources/<id>/prepare/handler.js`, `transforms/<id>/handler.js`, and optional
//! `assemblers/<id>/handler.js`.
//!
//! - Without `ELEPHANT_CLI_CONFIGURATIONS_REF`, each run asks GitHub which commit `main` points to,
//!   downloads its archive once into `~/.elephant-cli/cli-configurations/<commit>/`, and falls back
//!   to the last cached `main` commit (or newest download) offline or when GitHub does not answer.
//! - With `ELEPHANT_CLI_CONFIGURATIONS_REF` set to a 40-hex commit SHA (exact pin), only that exact
//!   commit may be loaded: no fallback to any other cached commit is ever allowed.
//! - `ELEPHANT_CLI_CONFIGURATIONS` runs from a local checkout and never claims a commit SHA.
//! - `ELEPHANT_GITHUB_URL` replaces both GitHub hosts (`api.github.com` and `codeload.github.com`)
//!   for tests.

use crate::manifest::{valid_id, Manifest, SourceMode};
use crate::Fail;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::Duration;

const REPOSITORY: &str = "elephant-xyz/cli-configurations";
const CACHE_VERSION: &str = "2";
const MAX_ARCHIVE_BYTES: u64 = 64 << 20;

static OFFLINE: AtomicBool = AtomicBool::new(false);
static WORK_SEQ: AtomicU64 = AtomicU64::new(0);

/// `--offline` (or `ELEPHANT_OFFLINE`): read configurations from the download cache only.
pub fn offline(on: bool) {
    OFFLINE.store(on, Ordering::Relaxed);
}

/// Where a loaded cli-configurations snapshot came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Origin {
    Local { root: PathBuf },
    Remote { repository: String, commit: String },
}

impl Origin {
    /// Full 40-hex commit SHA for remote configurations; `None` for local checkouts.
    pub fn commit(&self) -> Option<&str> {
        match self {
            Self::Local { .. } => None,
            Self::Remote { commit, .. } => Some(commit.as_str()),
        }
    }

    pub fn repository(&self) -> String {
        match self {
            Self::Local { root } => root.display().to_string(),
            Self::Remote { repository, .. } => repository.clone(),
        }
    }

    fn legacy_commit(&self) -> String {
        match self {
            Self::Local { .. } => "local".to_string(),
            Self::Remote { commit, .. } => commit.clone(),
        }
    }

    fn label(&self) -> String {
        match self {
            Self::Local { root } => root.display().to_string(),
            Self::Remote { repository, commit } => format!("{repository} {}", &commit[..commit.len().min(7)]),
        }
    }
}

/// Settings for loading a remote `cli-configurations` snapshot into a local cache directory.
#[derive(Debug, Clone)]
pub struct Remote {
    pub cache: PathBuf,
    pub reference: Option<String>,
    pub offline: bool,
    pub api_url: String,
    pub archive_url: String,
    pub token: Option<String>,
}

impl Remote {
    /// Build remote settings from the process environment (`HOME`, `ELEPHANT_CLI_CONFIGURATIONS_REF`,
    /// `ELEPHANT_OFFLINE`, `ELEPHANT_GITHUB_URL`, `GITHUB_TOKEN`).
    pub fn from_env() -> Self {
        let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
        let (api_url, archive_url) = hosts();
        let reference = std::env::var("ELEPHANT_CLI_CONFIGURATIONS_REF").ok().filter(|name| !name.is_empty());
        let token = std::env::var("GITHUB_TOKEN").ok().filter(|value| !value.is_empty());
        Self {
            cache: home.join(".elephant-cli").join("cli-configurations"),
            reference,
            offline: offline_now(),
            api_url,
            archive_url,
            token,
        }
    }
}

/// The four flags that name a legacy bundled script, one per folder of its path.
pub struct Name<'a> {
    pub state: &'a str,
    pub county: &'a str,
    pub group: &'a str,
    pub source: &'a str,
}

/// The legacy script for one state, county, data group, source and step.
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HandlerKind {
    Source { id: String, mode: SourceMode, host: String },
    Assembler { id: String },
    Transform { id: String, dataset: String, publication: String },
}

/// A validated v1 county manifest handler (`prepare`, `assemble`, or `transform`).
#[derive(Debug, Clone)]
pub struct Handler {
    pub state: String,
    pub county: String,
    pub kind: HandlerKind,
    pub origin: Origin,
    pub path: String,
    pub sha256: String,
    pub bytes: Vec<u8>,
}

impl Handler {
    pub fn config_commit(&self) -> Option<&str> {
        self.origin.commit()
    }

    pub fn publication(&self) -> Option<&str> {
        match &self.kind {
            HandlerKind::Transform { publication, .. } => Some(publication.as_str()),
            HandlerKind::Source { .. } | HandlerKind::Assembler { .. } => None,
        }
    }

    /// Structured JSON descriptor for command reports. Local checkouts emit `null` for `commit`.
    pub fn describe(&self) -> Value {
        let mut object = json!({
            "state": self.state,
            "county": self.county,
            "repository": self.origin.repository(),
            "commit": self.origin.commit(),
            "path": self.path,
            "sha256": self.sha256,
        });
        match &self.kind {
            HandlerKind::Source { id, mode, host } => {
                object["step"] = json!("prepare");
                object["source"] = json!(id);
                object["mode"] = json!(mode);
                object["host"] = json!(host);
            }
            HandlerKind::Assembler { id } => {
                object["step"] = json!("assemble");
                object["assembler"] = json!(id);
            }
            HandlerKind::Transform { id, dataset, publication } => {
                object["step"] = json!("transform");
                object["transform"] = json!(id);
                object["dataset"] = json!(dataset);
                object["data_group"] = json!(publication);
            }
        }
        object
    }

    /// One line for a command's text report.
    pub fn line(&self) -> String {
        format!("  Script:         {} ({})\n", self.path, self.origin.label())
    }

    /// Write the handler as a one-file ZIP (`handler.js` at its root) in `dir`.
    pub fn zip(&self, dir: &Path) -> Result<PathBuf, Fail> {
        write_handler_zip(&self.bytes, dir)
    }
}

/// A validated v1 county manifest loaded from one pinned configuration snapshot.
#[derive(Debug, Clone)]
pub struct CountyManifest {
    pub state: String,
    pub county: String,
    pub path: String,
    pub sha256: String,
    pub origin: Origin,
    pub manifest: Manifest,
}

impl CountyManifest {
    pub fn config_commit(&self) -> Option<&str> {
        self.origin.commit()
    }

    pub fn county_label(&self) -> String {
        self.county.replace('_', " ")
    }
}

type Files = BTreeMap<String, Vec<u8>>;

/// One immutable snapshot of `cli-configurations` (either one local checkout or one exact commit).
#[derive(Debug, Clone)]
pub struct Store {
    origin: Origin,
    handlers: Files,
    manifests: Files,
    manifests_available: bool,
}

fn sha(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|byte| format!("{byte:02x}")).collect()
}

/// A flag and a folder name agree: any case, `_` or space.
fn same(flag: &str, folder: &str) -> bool {
    flag.trim().replace(' ', "_").eq_ignore_ascii_case(folder)
}

fn segment_ok(value: &str) -> bool {
    let trimmed = value.trim();
    !trimmed.is_empty()
        && trimmed != "."
        && trimmed != ".."
        && trimmed.chars().all(|ch| !ch.is_control() && ch != '/' && ch != '\\')
}

fn ref_ok(value: &str) -> bool {
    !value.is_empty()
        && value == value.trim()
        && !value.contains("..")
        && !value.starts_with('/')
        && !value.ends_with('/')
        && value.bytes().all(|byte| {
            !byte.is_ascii_control() && !byte.is_ascii_whitespace() && !matches!(byte, b'\\' | b'?' | b'#' | b'~' | b'^' | b':')
        })
}

/// Every non-empty `handler.js` and every county `manifest.yaml` under `dir`, by relative path from `root`.
/// Symlinks inside `states/` are refused to prevent path traversal out of the configuration root.
fn read_tree(root: &Path, dir: &Path) -> Result<(Files, Files), Fail> {
    let mut handlers = Files::new();
    let mut manifests = Files::new();
    walk_tree(root, dir, &mut handlers, &mut manifests)?;
    Ok((handlers, manifests))
}

fn walk_tree(root: &Path, dir: &Path, handlers: &mut Files, manifests: &mut Files) -> Result<(), Fail> {
    for entry in std::fs::read_dir(dir).map_err(|error| format!("cannot read {}: {error}", dir.display()))? {
        let entry = entry?;
        let path = entry.path();
        let kind = entry.file_type()?;
        if kind.is_symlink() {
            return Err(format!("refusing symlink inside cli-configurations: {}", path.display()).into());
        }
        if kind.is_dir() {
            walk_tree(root, &path, handlers, manifests)?;
            continue;
        }
        if !kind.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|value| value.to_str()) else {
            continue;
        };
        if name != "handler.js" && name != "manifest.yaml" {
            continue;
        }
        let relative = path.strip_prefix(root).unwrap_or(&path).to_string_lossy().replace('\\', "/");
        let bytes = std::fs::read(&path)?;
        if name == "handler.js" {
            if !bytes.iter().all(u8::is_ascii_whitespace) {
                handlers.insert(relative, bytes);
            }
            continue;
        }
        let parts: Vec<&str> = relative.split('/').collect();
        if parts.len() == 4 && parts[0] == "states" && parts[3] == "manifest.yaml" {
            manifests.insert(relative, bytes);
        }
    }
    Ok(())
}

/// `--offline` or `ELEPHANT_OFFLINE` (as clap reads it: `1`, `true`, `yes`, `on`).
fn offline_now() -> bool {
    let named = std::env::var("ELEPHANT_OFFLINE").unwrap_or_default().to_ascii_lowercase();
    OFFLINE.load(Ordering::Relaxed) || ["1", "true", "yes", "on", "y"].contains(&named.as_str())
}

/// A GET to GitHub, with `token` when set; the body, at most 64 MiB.
fn get(url: &str, accept: &str, token: Option<&str>) -> Result<Vec<u8>, String> {
    let agent: ureq::Agent = ureq::Agent::config_builder().timeout_global(Some(Duration::from_secs(60))).build().into();
    let request = agent.get(url).header("accept", accept).header("user-agent", "elephant-cli");
    let request = match token {
        Some(value) if !value.is_empty() => request.header("authorization", format!("Bearer {value}")),
        _ => request,
    };
    let mut response = request.call().map_err(|error| error.to_string())?;
    response.body_mut().with_config().limit(MAX_ARCHIVE_BYTES).read_to_vec().map_err(|error| error.to_string())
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

fn has_legacy_cache(cache: &Path, commit: &str) -> bool {
    cache.join(commit).join(".complete").exists()
}

fn has_current_cache(cache: &Path, commit: &str) -> bool {
    let dir = cache.join(commit);
    dir.join(".complete").exists()
        && std::fs::read_to_string(dir.join(".cache-version")).ok().as_deref().map(str::trim) == Some(CACHE_VERSION)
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

/// Resolve the commit to load for `remote`.
///
/// Exact 40-hex commit pins and explicit non-default refs never fall back to another cached commit.
fn resolve(remote: &Remote) -> Result<String, String> {
    let cache = &remote.cache;
    let noted = |name: &str| cache.join("refs").join(name.replace('/', "%2F"));
    let last = |name: &str| {
        let commit = std::fs::read_to_string(noted(name)).ok()?.trim().to_ascii_lowercase();
        (commit_like(&commit) && has_legacy_cache(cache, &commit)).then_some(commit)
    };

    if let Some(named) = remote.reference.as_deref() {
        if !ref_ok(named) {
            return Err(format!("invalid ELEPHANT_CLI_CONFIGURATIONS_REF \"{named}\""));
        }
        if commit_like(named) {
            let commit = named.to_ascii_lowercase();
            if remote.offline && !has_legacy_cache(cache, &commit) {
                return Err(format!(
                    "pinned cli-configurations commit {commit} is not cached in {}; refusing to fall back to another commit",
                    cache.display()
                ));
            }
            return Ok(commit);
        }
        if remote.offline {
            return last(named).ok_or_else(|| {
                format!(
                    "pinned cli-configurations ref \"{named}\" is not cached in {}; refusing to fall back to another commit",
                    cache.display()
                )
            });
        }
        let commit = ask_github_commit(remote, named)?;
        let _ = std::fs::create_dir_all(cache.join("refs")).and_then(|_| std::fs::write(noted(named), &commit));
        return Ok(commit);
    }

    let none =
        || format!("no cli-configurations downloaded yet into {}: run once online to download {REPOSITORY}", cache.display());
    if remote.offline {
        return last("main").or_else(|| newest(cache)).ok_or_else(none);
    }
    match ask_github_commit(remote, "main") {
        Ok(commit) => {
            let _ = std::fs::create_dir_all(cache.join("refs")).and_then(|_| std::fs::write(noted("main"), &commit));
            Ok(commit)
        }
        Err(error) => {
            let Some(commit) = last("main").or_else(|| newest(cache)) else {
                return Err(format!("cannot ask GitHub which commit {REPOSITORY} main is: {error}"));
            };
            eprintln!("note: GitHub did not answer ({error}); using cli-configurations {} downloaded earlier", &commit[..7]);
            Ok(commit)
        }
    }
}

fn ask_github_commit(remote: &Remote, named: &str) -> Result<String, String> {
    let api = remote.api_url.trim_end_matches('/');
    let bytes = get(&format!("{api}/repos/{REPOSITORY}/commits/{named}"), "application/vnd.github.sha", remote.token.as_deref())?;
    let text = String::from_utf8(bytes).map_err(|error| error.to_string())?.trim().to_ascii_lowercase();
    if !commit_like(&text) {
        return Err(format!("GitHub named no commit for {named}"));
    }
    Ok(text)
}

fn wanted_archive_entry(parts: &[String]) -> bool {
    if parts.first().map(String::as_str) != Some("states") {
        return false;
    }
    if parts.len() == 4 && parts[3] == "manifest.yaml" {
        return true;
    }
    parts.len() >= 5 && parts.last().map(String::as_str) == Some("handler.js")
}

/// Download `commit`'s archive and keep its `states/**/handler.js` and `states/<ST>/<County>/manifest.yaml`
/// in `cache/<commit>/`, marked complete with `.complete` and `.cache-version` only once every file is written.
/// Existing old-format caches are replaced atomically under an exclusive lock.
fn download(remote: &Remote, commit: &str) -> Result<(), String> {
    let cache = &remote.cache;
    let archive = remote.archive_url.trim_end_matches('/');
    let bytes = get(&format!("{archive}/{REPOSITORY}/tar.gz/{commit}"), "application/gzip", remote.token.as_deref())?;
    let seq = WORK_SEQ.fetch_add(1, Ordering::Relaxed);
    let work = cache.join(format!(".{commit}.{}.{seq}", std::process::id()));
    let _ = std::fs::remove_dir_all(&work);
    let result = unpack_archive(&bytes, &work, commit);
    if let Err(error) = result {
        let _ = std::fs::remove_dir_all(&work);
        return Err(error);
    }

    let lock_path = cache.join(format!(".{commit}.lock"));
    let lock_file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|error| format!("cannot open cache lock {}: {error}", lock_path.display()))?;
    fs4::FileExt::lock(&lock_file).map_err(|error| format!("cannot lock {}: {error}", lock_path.display()))?;

    if has_current_cache(cache, commit) {
        let _ = std::fs::remove_dir_all(&work);
        return Ok(());
    }
    let done = cache.join(commit);
    if !done.exists() {
        if let Err(error) = std::fs::rename(&work, &done) {
            let _ = std::fs::remove_dir_all(&work);
            return Err(format!("cannot keep {REPOSITORY} {commit} in {}: {error}", done.display()));
        }
        return match has_current_cache(cache, commit) {
            true => Ok(()),
            false => Err(format!("cannot keep {REPOSITORY} {commit} in {}", done.display())),
        };
    }
    let stale = cache.join(format!(".{commit}.stale.{}.{seq}", std::process::id()));
    let _ = std::fs::remove_dir_all(&stale);
    std::fs::rename(&done, &stale).map_err(|error| format!("cannot replace old cache {}: {error}", done.display()))?;
    if let Err(error) = std::fs::rename(&work, &done) {
        let _ = std::fs::rename(&stale, &done);
        let _ = std::fs::remove_dir_all(&work);
        return Err(format!("cannot keep {REPOSITORY} {commit} in {}: {error}", done.display()));
    }
    let _ = std::fs::remove_dir_all(&stale);
    match has_current_cache(cache, commit) {
        true => Ok(()),
        false => Err(format!("cannot keep {REPOSITORY} {commit} in {}", done.display())),
    }
}

fn unpack_archive(bytes: &[u8], work: &Path, commit: &str) -> Result<(), String> {
    let failed = |error: std::io::Error| format!("cannot unpack {REPOSITORY} {commit}: {error}");
    let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(bytes));
    let mut remaining = MAX_ARCHIVE_BYTES;
    for entry in tar.entries().map_err(failed)? {
        let entry = entry.map_err(failed)?;
        let path = entry.path().map_err(failed)?.to_path_buf();
        let normal = path.components().all(|part| matches!(part, std::path::Component::Normal(_)));
        let parts: Vec<String> = path.components().skip(1).map(|part| part.as_os_str().to_string_lossy().to_string()).collect();
        let clean = parts.iter().all(|part| !part.contains('\\'));
        if !normal || !clean || !wanted_archive_entry(&parts) || !entry.header().entry_type().is_file() {
            continue;
        }
        let target = work.join(parts.join("/"));
        if let Some(dir) = target.parent() {
            std::fs::create_dir_all(dir).map_err(failed)?;
        }
        let mut out = std::fs::File::create_new(&target).map_err(failed)?;
        let written = std::io::copy(&mut entry.take(remaining + 1), &mut out).map_err(failed)?;
        remaining = remaining.checked_sub(written).ok_or_else(|| format!("archive {REPOSITORY} {commit} exceeds 64 MiB"))?;
    }
    std::fs::create_dir_all(work.join("states")).map_err(failed)?;
    std::fs::write(work.join(".complete"), commit).map_err(failed)?;
    std::fs::write(work.join(".cache-version"), CACHE_VERSION).map_err(failed)?;
    Ok(())
}

fn ensure_cached(remote: &Remote, commit: &str) -> Result<bool, Fail> {
    let cache = &remote.cache;
    if has_current_cache(cache, commit) {
        return Ok(true);
    }
    if remote.offline {
        if !has_legacy_cache(cache, commit) {
            return Err(format!("cli-configurations {commit} is not cached in {}", cache.display()).into());
        }
        return Ok(false);
    }
    let Err(error) = download(remote, commit) else {
        return Ok(true);
    };
    if remote.reference.is_none() && has_legacy_cache(cache, commit) {
        eprintln!("note: could not refresh cli-configurations {} ({error}); using legacy cache", &commit[..7]);
        return Ok(false);
    }
    Err(error.into())
}

impl Store {
    /// Load configurations from a local checkout directory.
    pub fn from_local(root: impl AsRef<Path>) -> Result<Self, Fail> {
        let root = root.as_ref().to_path_buf();
        let (handlers, manifests) = read_tree(&root, &root.join("states"))?;
        Ok(Self { origin: Origin::Local { root }, handlers, manifests, manifests_available: true })
    }

    /// Load configurations from GitHub / the local download cache according to `remote`.
    pub fn from_remote(remote: &Remote) -> Result<Self, Fail> {
        let cache = &remote.cache;
        std::fs::create_dir_all(cache).map_err(|error| format!("cannot make {}: {error}", cache.display()))?;
        let commit = resolve(remote)?;
        let manifests_available = ensure_cached(remote, &commit)?;
        let root = cache.join(&commit);
        let (handlers, manifests) = read_tree(&root, &root.join("states"))?;
        Ok(Self {
            origin: Origin::Remote { repository: REPOSITORY.to_string(), commit },
            handlers,
            manifests,
            manifests_available,
        })
    }

    /// Load one configuration snapshot from the environment (`ELEPHANT_CLI_CONFIGURATIONS` or remote cache).
    pub fn load() -> Result<Self, Fail> {
        let local_dir = std::env::var("ELEPHANT_CLI_CONFIGURATIONS").ok().filter(|dir| !dir.is_empty());
        let remote_ref = std::env::var("ELEPHANT_CLI_CONFIGURATIONS_REF").ok().filter(|name| !name.is_empty());
        if local_dir.is_some() && remote_ref.is_some() {
            return Err("cannot set both ELEPHANT_CLI_CONFIGURATIONS and ELEPHANT_CLI_CONFIGURATIONS_REF".into());
        }
        if let Some(dir) = local_dir {
            return Self::from_local(dir);
        }
        Self::from_remote(&Remote::from_env())
    }

    pub fn origin(&self) -> &Origin {
        &self.origin
    }

    fn require_handler(&self, path: &str) -> Result<&[u8], Fail> {
        self.handlers
            .get(path)
            .map(Vec::as_slice)
            .ok_or_else(|| format!("missing or empty handler {path} in {}", self.origin.label()).into())
    }

    /// Read and validate `states/<ST>/<County>/manifest.yaml` and verify all referenced handlers exist and are non-empty.
    pub fn manifest(&self, state: &str, county: &str) -> Result<CountyManifest, Fail> {
        if !segment_ok(state) {
            return Err(format!("invalid state \"{state}\"").into());
        }
        if !segment_ok(county) {
            return Err(format!("invalid county \"{county}\"").into());
        }
        if !self.manifests_available {
            return Err(format!("cached {} predates county manifest caching; run online to refresh", self.origin.label()).into());
        }
        let mut matches: Vec<(&str, &str, &str, &[u8])> = Vec::new();
        for (path, bytes) in &self.manifests {
            let parts: Vec<&str> = path.split('/').collect();
            if parts.len() == 4
                && parts[0] == "states"
                && parts[3] == "manifest.yaml"
                && same(state, parts[1])
                && same(county, parts[2])
            {
                matches.push((parts[1], parts[2], path.as_str(), bytes.as_slice()));
            }
        }
        if matches.is_empty() {
            return Err(format!("{} has no manifest.yaml for {state}/{county}", self.origin.label()).into());
        }
        if matches.len() > 1 {
            let paths: Vec<&str> = matches.iter().map(|(_, _, path, _)| *path).collect();
            return Err(format!("ambiguous manifest match for {state}/{county}: {}", paths.join(", ")).into());
        }
        let (st, co, path, bytes) = matches[0];
        let text = std::str::from_utf8(bytes).map_err(|error| format!("{path} is not valid UTF-8: {error}"))?;
        let manifest = Manifest::parse(text).map_err(|error| format!("{path}: {error}"))?;
        let base = format!("states/{st}/{co}");
        for source_id in manifest.sources.keys() {
            self.require_handler(&format!("{base}/sources/{source_id}/prepare/handler.js"))?;
        }
        for transform_id in manifest.transforms.keys() {
            self.require_handler(&format!("{base}/transforms/{transform_id}/handler.js"))?;
        }
        for dataset in manifest.datasets.values() {
            if let Some(assembler_id) = &dataset.assemble {
                self.require_handler(&format!("{base}/assemblers/{assembler_id}/handler.js"))?;
            }
        }
        Ok(CountyManifest {
            state: st.to_string(),
            county: co.to_string(),
            path: path.to_string(),
            sha256: sha(bytes),
            origin: self.origin.clone(),
            manifest,
        })
    }

    fn build_handler(&self, loaded: CountyManifest, kind: HandlerKind, path: String) -> Result<Handler, Fail> {
        let bytes = self.require_handler(&path)?;
        Ok(Handler {
            state: loaded.state,
            county: loaded.county,
            kind,
            origin: loaded.origin,
            sha256: sha(bytes),
            path,
            bytes: bytes.to_vec(),
        })
    }

    /// Look up one v1 manifest source's `prepare/handler.js`.
    pub fn source(&self, state: &str, county: &str, id: &str) -> Result<Handler, Fail> {
        if !valid_id(id) {
            return Err(format!("invalid source id \"{id}\"").into());
        }
        let loaded = self.manifest(state, county)?;
        let Some(source) = loaded.manifest.sources.get(id) else {
            let known: Vec<&str> = loaded.manifest.sources.keys().map(String::as_str).collect();
            return Err(format!("{} has no source \"{id}\"; it has: {}", loaded.path, known.join(", ")).into());
        };
        let path = format!("states/{}/{}/sources/{id}/prepare/handler.js", loaded.state, loaded.county);
        let kind = HandlerKind::Source { id: id.to_string(), mode: source.mode, host: source.host.clone() };
        self.build_handler(loaded, kind, path)
    }

    /// Look up one v1 manifest offline assembler's `assemblers/<id>/handler.js`.
    pub fn assembler(&self, state: &str, county: &str, id: &str) -> Result<Handler, Fail> {
        if !valid_id(id) {
            return Err(format!("invalid assembler id \"{id}\"").into());
        }
        let loaded = self.manifest(state, county)?;
        let mut known: Vec<&str> = loaded.manifest.datasets.values().filter_map(|dataset| dataset.assemble.as_deref()).collect();
        known.sort_unstable();
        known.dedup();
        if !known.contains(&id) {
            let listed = match known.is_empty() {
                true => "none".to_string(),
                false => known.join(", "),
            };
            return Err(format!("{} has no assembler \"{id}\"; it has: {listed}", loaded.path).into());
        }
        let path = format!("states/{}/{}/assemblers/{id}/handler.js", loaded.state, loaded.county);
        self.build_handler(loaded, HandlerKind::Assembler { id: id.to_string() }, path)
    }

    /// Look up the offline assembler declared for `dataset_id`, or `Ok(None)` for a single-source passthrough dataset.
    pub fn dataset_assembler(&self, state: &str, county: &str, dataset_id: &str) -> Result<Option<Handler>, Fail> {
        if !valid_id(dataset_id) {
            return Err(format!("invalid dataset id \"{dataset_id}\"").into());
        }
        let loaded = self.manifest(state, county)?;
        let Some(dataset) = loaded.manifest.datasets.get(dataset_id) else {
            let known: Vec<&str> = loaded.manifest.datasets.keys().map(String::as_str).collect();
            return Err(format!("{} has no dataset \"{dataset_id}\"; it has: {}", loaded.path, known.join(", ")).into());
        };
        let Some(assembler_id) = dataset.assemble.clone() else {
            return Ok(None);
        };
        let path = format!("states/{}/{}/assemblers/{assembler_id}/handler.js", loaded.state, loaded.county);
        self.build_handler(loaded, HandlerKind::Assembler { id: assembler_id }, path).map(Some)
    }

    /// Look up one v1 manifest transform's `transforms/<id>/handler.js` and its unambiguous publication group.
    pub fn transform(&self, state: &str, county: &str, id: &str) -> Result<Handler, Fail> {
        if !valid_id(id) {
            return Err(format!("invalid transform id \"{id}\"").into());
        }
        let loaded = self.manifest(state, county)?;
        let Some(transform) = loaded.manifest.transforms.get(id) else {
            let known: Vec<&str> = loaded.manifest.transforms.keys().map(String::as_str).collect();
            return Err(format!("{} has no transform \"{id}\"; it has: {}", loaded.path, known.join(", ")).into());
        };
        let publication = loaded
            .manifest
            .publication_for_transform(id)
            .ok_or_else(|| format!("{} transform \"{id}\" has no publication", loaded.path))?
            .to_string();
        let path = format!("states/{}/{}/transforms/{id}/handler.js", loaded.state, loaded.county);
        let kind = HandlerKind::Transform { id: id.to_string(), dataset: transform.dataset.clone(), publication };
        self.build_handler(loaded, kind, path)
    }

    /// Look up a legacy 4-flag script (`states/<ST>/<County>/<Data_group>/<source>/<step>/handler.js`).
    pub fn find(&self, name: &Name, step: &str) -> Result<Found, Fail> {
        // every legacy script's folders, as [state, county, data group, source, step];
        // exclude v1 manifest directories (`sources`, `transforms`, `assemblers`) so they never appear as data groups
        let scripts: Vec<Vec<&str>> = self
            .handlers
            .keys()
            .filter_map(|path| path.strip_prefix("states/")?.strip_suffix("/handler.js"))
            .map(|rest| rest.split('/').collect::<Vec<_>>())
            .filter(|parts| parts.len() == 5 && !matches!(parts[2], "sources" | "transforms" | "assemblers"))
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
                return Err(format!("{} has no {label} \"{flag}\"{place}; it has: {listed}", self.origin.label()).into());
            };
            folders.push((*folder).to_string());
        }
        let base = format!("states/{}", folders.join("/"));
        let path = format!("{base}/{step}/handler.js");
        let Some(bytes) = self.handlers.get(&path) else {
            let steps: Vec<&str> =
                scripts.iter().filter(|parts| parts[..4].join("/") == folders.join("/")).map(|parts| parts[4]).collect();
            return Err(format!("{base} has no {step} script; it has: {}", steps.join(", ")).into());
        };
        let [state, county, group, source] = [0, 1, 2, 3].map(|at| folders[at].clone());
        Ok(Found {
            folders: [state, county, group, source],
            step: step.to_string(),
            origin: (self.origin.repository(), self.origin.legacy_commit()),
            sha256: sha(bytes),
            path,
            bytes: bytes.clone(),
        })
    }
}

/// Load once per CLI invocation so every lookup within one command reads the exact same configuration revision.
fn available() -> Result<&'static Store, Fail> {
    static LOADED: OnceLock<Result<Store, String>> = OnceLock::new();
    match LOADED.get_or_init(|| Store::load().map_err(|error| error.to_string())) {
        Ok(store) => Ok(store),
        Err(error) => Err(error.clone().into()),
    }
}

/// The legacy `step` (prepare or transform) script that `name` names.
pub fn find(name: &Name, step: &str) -> Result<Found, Fail> {
    available()?.find(name, step)
}

/// The validated v1 county manifest for `(state, county)` from this command's pinned snapshot.
pub fn manifest(state: &str, county: &str) -> Result<CountyManifest, Fail> {
    available()?.manifest(state, county)
}

/// The v1 manifest source `prepare/handler.js` for `(state, county, id)`.
pub fn source(state: &str, county: &str, id: &str) -> Result<Handler, Fail> {
    available()?.source(state, county, id)
}

/// The v1 manifest assembler `assemblers/<id>/handler.js` for `(state, county, id)`.
pub fn assembler(state: &str, county: &str, id: &str) -> Result<Handler, Fail> {
    available()?.assembler(state, county, id)
}

/// The v1 manifest assembler declared for `dataset_id`, or `Ok(None)` for passthrough.
pub fn dataset_assembler(state: &str, county: &str, dataset_id: &str) -> Result<Option<Handler>, Fail> {
    available()?.dataset_assembler(state, county, dataset_id)
}

/// The v1 manifest transform `transforms/<id>/handler.js` for `(state, county, id)`.
pub fn transform(state: &str, county: &str, id: &str) -> Result<Handler, Fail> {
    available()?.transform(state, county, id)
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
        write_handler_zip(&self.bytes, dir)
    }
}

fn write_handler_zip(bytes: &[u8], dir: &Path) -> Result<PathBuf, Fail> {
    use std::io::Write;
    let path = dir.join("script.zip");
    let mut writer = zip::ZipWriter::new(std::fs::File::create(&path)?);
    writer.start_file("handler.js", zip::write::SimpleFileOptions::default())?;
    writer.write_all(bytes)?;
    writer.finish()?;
    Ok(path)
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
