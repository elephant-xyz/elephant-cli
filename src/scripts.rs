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
//! - With `ELEPHANT_CLI_CONFIGURATIONS_REF` set to a branch or tag, offline and unreachable-GitHub
//!   runs fall back only to the commit that exact ref last named, never to another cached commit.
//! - `ELEPHANT_CLI_CONFIGURATIONS` runs from a local checkout and never claims a commit SHA. It
//!   cannot be combined with `ELEPHANT_CLI_CONFIGURATIONS_REF`.
//! - `--configuration <cid>` runs an uploaded Configuration data group instead. The binary fetches and checks it
//!   first (`configuration.rs`) and names the checked copy with `configuration`; it cannot be combined with
//!   `ELEPHANT_CLI_CONFIGURATIONS` or `ELEPHANT_CLI_CONFIGURATIONS_REF`.
//! - `ELEPHANT_GITHUB_URL` replaces both GitHub hosts (`api.github.com` and `codeload.github.com`)
//!   for tests.

use crate::manifest::{Browser, Manifest, SourceMode};
use crate::Fail;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, RwLock};
use std::time::Duration;

const REPOSITORY: &str = "elephant-xyz/cli-configurations";
const CACHE_VERSION: &str = "2";
const MAX_ARCHIVE_BYTES: u64 = 64 << 20;
const STORE_CACHE_LIMIT: usize = 256;

static OFFLINE: AtomicBool = AtomicBool::new(false);
static CONFIGURATION: OnceLock<(String, PathBuf)> = OnceLock::new();

/// `--configuration`: run the scripts of this uploaded configuration (its CID), checked and kept in `dir`.
pub fn configuration(cid: &str, dir: PathBuf) {
    let _ = CONFIGURATION.set((cid.to_string(), dir));
}

/// `--offline` (or `ELEPHANT_OFFLINE`): read configurations from the download cache only.
pub fn offline(on: bool) {
    OFFLINE.store(on, Ordering::Relaxed);
}

/// Where a loaded cli-configurations snapshot came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Origin {
    Local {
        root: PathBuf,
    },
    Remote {
        repository: String,
        commit: String,
    },
    /// An uploaded Configuration data group, by CID.
    Uploaded {
        cid: String,
    },
}

impl Origin {
    /// Full 40-hex commit SHA for remote configurations; `None` for local checkouts.
    pub fn commit(&self) -> Option<&str> {
        match self {
            Self::Local { .. } | Self::Uploaded { .. } => None,
            Self::Remote { commit, .. } => Some(commit.as_str()),
        }
    }

    /// The CID of an uploaded configuration; `None` for cli-configurations.
    pub fn configuration(&self) -> Option<&str> {
        match self {
            Self::Uploaded { cid } => Some(cid.as_str()),
            _ => None,
        }
    }

    pub fn repository(&self) -> String {
        match self {
            Self::Local { root } => root.display().to_string(),
            Self::Remote { repository, .. } => repository.clone(),
            Self::Uploaded { cid } => format!("ipfs://{cid}"),
        }
    }

    fn label(&self) -> String {
        match self {
            Self::Local { root } => root.display().to_string(),
            Self::Remote { repository, commit } => format!("{repository} {}", &commit[..commit.len().min(7)]),
            Self::Uploaded { cid } => format!("configuration {cid}"),
        }
    }
}

/// Per-request configuration resolution context (never mutates process environment).
#[derive(Debug, Clone)]
pub struct ConfigContext {
    pub local_dir: Option<PathBuf>,
    pub remote: Remote,
    /// `--configuration`: the CID of an uploaded configuration and the directory holding its checked files.
    pub configuration: Option<(String, PathBuf)>,
}

impl ConfigContext {
    /// Build context from the current process environment (preserving non-UTF-8 `HOME`).
    pub fn from_env() -> Self {
        let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
        let mut ctx = Self::from_lookup(|key| std::env::var(key).ok().filter(|v| !v.is_empty()), offline_now());
        ctx.remote.cache = home.join(".elephant-cli").join("cli-configurations");
        ctx
    }

    /// Build context from an explicit env lookup closure and resolved `offline` flag.
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>, offline: bool) -> Self {
        let home = get("HOME").map(PathBuf::from).unwrap_or_default();
        let url = get("ELEPHANT_GITHUB_URL");
        Self {
            local_dir: get("ELEPHANT_CLI_CONFIGURATIONS").map(PathBuf::from),
            remote: Remote {
                cache: home.join(".elephant-cli").join("cli-configurations"),
                reference: get("ELEPHANT_CLI_CONFIGURATIONS_REF"),
                offline,
                api_url: url.clone().unwrap_or_else(|| "https://api.github.com".to_string()),
                archive_url: url.unwrap_or_else(|| "https://codeload.github.com".to_string()),
                token: get("GITHUB_TOKEN"),
            },
            configuration: CONFIGURATION.get().cloned(),
        }
    }
}

type StoreKey = (PathBuf, String, bool, String, String);

/// Thread-safe bounded cache of `Store` snapshots keyed by `(cache_dir, commit_sha, offline, state, county)`.
/// Only exact 40-hex pinned commits are cached; local checkouts and unpinned refs always load fresh.
#[derive(Default)]
pub struct StoreCache {
    entries: RwLock<HashMap<StoreKey, Arc<Store>>>,
}

impl StoreCache {
    pub fn get_or_load(&self, ctx: &ConfigContext, county: County) -> Result<Arc<Store>, Fail> {
        let key = ctx.remote.reference.as_deref().filter(|r| ctx.local_dir.is_none() && commit_like(r)).map(|commit| {
            (
                ctx.remote.cache.clone(),
                commit.to_ascii_lowercase(),
                ctx.remote.offline,
                county.0.to_string(),
                county.1.to_string(),
            )
        });
        if let Some(ref key) = key {
            if let Some(found) = self.entries.read().unwrap_or_else(|e| e.into_inner()).get(key) {
                return Ok(Arc::clone(found));
            }
        }
        let store = Arc::new(Store::load_with(ctx, county)?);
        if let Some(key) = key.filter(|_| store.manifests_available) {
            let mut map = self.entries.write().unwrap_or_else(|e| e.into_inner());
            if map.len() >= STORE_CACHE_LIMIT && !map.contains_key(&key) {
                map.clear();
            }
            map.insert(key, Arc::clone(&store));
        }
        Ok(store)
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
    Source { id: String, mode: SourceMode, host: String, browser: Option<Browser> },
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
    /// The `script` member of a command's JSON result: exact handler identity and commit provenance.
    /// Local checkouts report `commit: null` rather than a fake SHA.
    pub fn describe(&self) -> Value {
        let mut doc = match &self.kind {
            HandlerKind::Source { id, mode, host, browser } => {
                let mut source = json!({ "source": id, "mode": mode, "host": host, "step": "prepare" });
                if let Some(browser) = browser {
                    source["browser"] = json!(browser);
                }
                source
            }
            HandlerKind::Transform { id, dataset, publication } => {
                json!({ "transform": id, "dataset": dataset, "data_group": publication, "step": "transform" })
            }
            HandlerKind::Assembler { id } => json!({ "assembler": id, "step": "assemble" }),
        };
        doc["state"] = json!(self.state);
        doc["county"] = json!(self.county);
        doc["repository"] = json!(self.origin.repository());
        doc["commit"] = json!(self.origin.commit());
        if let Some(cid) = self.origin.configuration() {
            doc["configuration"] = json!(cid);
        }
        doc["path"] = json!(self.path);
        doc["sha256"] = json!(self.sha256);
        doc
    }

    /// One line for a command's text report.
    pub fn line(&self) -> String {
        let local = if self.origin.commit().is_none() { " local" } else { "" };
        format!("  Script:         {} ({}{local})\n", self.path, self.origin.label())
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

pub type Files = BTreeMap<String, Vec<u8>>;

/// One immutable snapshot of `cli-configurations` (either one local checkout or one exact commit).
#[derive(Debug, Clone)]
pub struct Store {
    root: PathBuf,
    origin: Origin,
    files: Files,
    manifests_available: bool,
}

fn sha(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|byte| format!("{byte:02x}")).collect()
}

/// A flag and a folder name agree: any case, `_` or space.
fn same(flag: &str, folder: &str) -> bool {
    flag.trim().replace(' ', "_").eq_ignore_ascii_case(folder)
}

fn ref_ok(value: &str) -> bool {
    !value.is_empty()
        && value == value.trim()
        && !value.contains("..")
        && !value.starts_with('/')
        && !value.ends_with('/')
        && value.bytes().all(|byte| {
            !byte.is_ascii_control()
                && !byte.is_ascii_whitespace()
                && !matches!(byte, b'\\' | b'?' | b'#' | b'~' | b'^' | b':' | b'%')
        })
}

/// Collect every non-empty `handler.js` and every `manifest.yaml` under `dir`, rejecting a symlinked root and skipping nested symlinks.
fn walk_tree(root: &Path, dir: &Path) -> Result<Files, Fail> {
    if dir.is_symlink() {
        return Err(format!("refusing to follow symlink {}", dir.display()).into());
    }
    let mut files = Files::new();
    for entry in std::fs::read_dir(dir).map_err(|error| format!("cannot read {}: {error}", dir.display()))? {
        let entry = entry?;
        let path = entry.path();
        let kind = entry.file_type()?;
        if kind.is_dir() {
            files.extend(walk_tree(root, &path)?);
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
        let bytes = std::fs::read(&path)?;
        if name == "handler.js" && bytes.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let relative = path.strip_prefix(root).unwrap_or(&path).to_string_lossy().replace('\\', "/");
        files.insert(relative, bytes);
    }
    Ok(files)
}

/// The `--state` and `--county` of a command.
pub type County<'a> = (&'a str, &'a str);

/// The files of one county, or of all of them. Opening the thousands of files of every county takes macOS
/// half a second of CPU. A county that is not there gets them all, so that the error can name the others.
fn read_files(root: &Path, county: Option<County>) -> Result<Files, Fail> {
    let states = root.join("states");
    let mut files = Files::new();
    if let Some((state, county)) = county.filter(|_| !states.is_symlink()) {
        for state in folders(&states, state) {
            for county in folders(&state, county) {
                files.extend(walk_tree(root, &county)?);
            }
        }
    }
    if files.is_empty() {
        files = walk_tree(root, &states)?;
    }
    Ok(files)
}

/// The real folders in `dir` that `flag` names.
fn folders(dir: &Path, flag: &str) -> Vec<PathBuf> {
    let entries = std::fs::read_dir(dir).into_iter().flatten().flatten();
    entries
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()) && same(flag, &entry.file_name().to_string_lossy()))
        .map(|entry| entry.path())
        .collect()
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
/// Exact 40-hex commit pins never fall back to another cached commit; explicit branch/tag refs
/// fall back only to the commit that exact ref last named, both offline and when GitHub fails.
fn resolve(remote: &Remote) -> Result<String, String> {
    let cache = &remote.cache;
    let pinned = remote.reference.as_deref();
    if let Some(named) = pinned {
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
    }

    let named = pinned.unwrap_or("main");
    let noted = cache.join("refs").join(named.replace('/', "%2F"));
    let last = || {
        let commit = std::fs::read_to_string(&noted).ok()?.trim().to_ascii_lowercase();
        (commit_like(&commit) && has_legacy_cache(cache, &commit)).then_some(commit)
    };
    let earlier = || last().or_else(|| pinned.is_none().then(|| newest(cache))?);
    if remote.offline {
        return earlier().ok_or_else(|| match pinned {
            Some(ref_name) => format!(
                "pinned cli-configurations ref \"{ref_name}\" is not cached in {}; refusing to fall back to another commit",
                cache.display()
            ),
            None => {
                format!("no cli-configurations downloaded yet into {}: run once online to download {REPOSITORY}", cache.display())
            }
        });
    }
    match ask_github_commit(remote, named) {
        Ok(commit) => {
            let _ = std::fs::create_dir_all(cache.join("refs")).and_then(|_| std::fs::write(&noted, &commit));
            Ok(commit)
        }
        Err(error) => {
            let Some(commit) = earlier() else {
                return Err(format!("cannot ask GitHub which commit {REPOSITORY} {named} is: {error}"));
            };
            crate::diag::writeln(&format!(
                "note: GitHub did not answer ({error}); using cli-configurations {} downloaded earlier",
                &commit[..7]
            ));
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

/// Download `commit`'s archive and keep its `states/**/handler.js` and `states/<ST>/<County>/manifest.yaml`
/// in `cache/<commit>/`, marked complete with `.complete` and `.cache-version` only once every file is written.
/// Existing old-format caches are replaced atomically under an exclusive lock.
fn download(remote: &Remote, commit: &str) -> Result<(), String> {
    let cache = &remote.cache;
    let archive = remote.archive_url.trim_end_matches('/');
    let bytes = get(&format!("{archive}/{REPOSITORY}/tar.gz/{commit}"), "application/gzip", remote.token.as_deref())?;
    let work = tempfile::Builder::new()
        .prefix(&format!(".{commit}."))
        .tempdir_in(cache)
        .map_err(|error| format!("cannot make temp dir in {}: {error}", cache.display()))?;
    unpack_archive(&bytes, work.path(), commit)?;

    let lock_path = cache.join(".lock");
    let lock_file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|error| format!("cannot open cache lock {}: {error}", lock_path.display()))?;
    fs4::FileExt::lock(&lock_file).map_err(|error| format!("cannot lock {}: {error}", lock_path.display()))?;

    if has_current_cache(cache, commit) {
        return Ok(());
    }
    let done = cache.join(commit);
    let stale = tempfile::tempdir_in(cache).map_err(|error| format!("cannot make temp dir in {}: {error}", cache.display()))?;
    let stale_slot = stale.path().join("old");
    let _ = std::fs::rename(&done, &stale_slot);
    if std::fs::rename(work.path(), &done).is_err() {
        let _ = std::fs::rename(&stale_slot, &done);
    }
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
        let last = parts.last().map(String::as_str);
        let wanted = parts.first().map(String::as_str) == Some("states")
            && (last == Some("handler.js") || (parts.len() == 4 && last == Some("manifest.yaml")));
        if !normal || !clean || !wanted || !entry.header().entry_type().is_file() {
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
        return Ok(false);
    }
    let Err(error) = download(remote, commit) else {
        return Ok(true);
    };
    if has_legacy_cache(cache, commit) {
        crate::diag::writeln(&format!(
            "note: could not refresh cli-configurations {} ({error}); using legacy cache",
            &commit[..7]
        ));
        return Ok(false);
    }
    Err(error.into())
}

impl Store {
    /// Load configurations from a local checkout directory.
    pub fn from_local(root: impl AsRef<Path>, county: Option<County>) -> Result<Self, Fail> {
        let root = root.as_ref().to_path_buf();
        let files = read_files(&root, county)?;
        Ok(Self { root: root.clone(), origin: Origin::Local { root }, files, manifests_available: true })
    }

    /// Load configurations from GitHub / the local download cache according to `remote`.
    pub fn from_remote(remote: &Remote, county: Option<County>) -> Result<Self, Fail> {
        let cache = &remote.cache;
        std::fs::create_dir_all(cache).map_err(|error| format!("cannot make {}: {error}", cache.display()))?;
        let commit = resolve(remote)?;
        let manifests_available = ensure_cached(remote, &commit)?;
        let root = cache.join(&commit);
        let files = read_files(&root, county)?;
        Ok(Self { root, origin: Origin::Remote { repository: REPOSITORY.to_string(), commit }, files, manifests_available })
    }

    /// Load one configuration snapshot using an explicit per-request `ConfigContext`.
    pub fn load_with(ctx: &ConfigContext, county: County) -> Result<Self, Fail> {
        if ctx.local_dir.is_some() && ctx.remote.reference.is_some() {
            return Err("cannot set both ELEPHANT_CLI_CONFIGURATIONS and ELEPHANT_CLI_CONFIGURATIONS_REF".into());
        }
        if let Some((cid, dir)) = &ctx.configuration {
            if ctx.local_dir.is_some() || ctx.remote.reference.is_some() {
                return Err(
                    "--configuration cannot be combined with ELEPHANT_CLI_CONFIGURATIONS or ELEPHANT_CLI_CONFIGURATIONS_REF"
                        .into(),
                );
            }
            return Self::from_uploaded(cid, dir, county);
        }
        if let Some(dir) = &ctx.local_dir {
            return Self::from_local(dir, Some(county));
        }
        Self::from_remote(&ctx.remote, Some(county))
    }

    /// Load the checked files of an uploaded configuration. It holds one county, which must be the one asked for.
    pub fn from_uploaded(cid: &str, dir: &Path, (state, county): County) -> Result<Self, Fail> {
        let identifier = std::fs::read_to_string(dir.join(".identifier"))
            .map_err(|error| format!("configuration {cid} is not loaded in {}: {error}", dir.display()))?;
        let identifier = identifier.trim();
        let matches = match identifier.split('/').collect::<Vec<_>>().as_slice() {
            ["states", st, co] => same(state, st) && same(county, co),
            _ => false,
        };
        if !matches {
            return Err(format!("configuration {cid} is for {identifier}, not {state}/{county}").into());
        }
        let files = walk_tree(dir, &dir.join(identifier))?;
        Ok(Self { root: dir.to_path_buf(), origin: Origin::Uploaded { cid: cid.to_string() }, files, manifests_available: true })
    }

    pub fn origin(&self) -> &Origin {
        &self.origin
    }

    /// The folder of one county as the store spells it (`states/<ST>/<County>`) and every file in it, by path inside
    /// the folder: what `transform --export-configuration` turns into a Configuration data group.
    pub fn county_files(&self, state: &str, county: &str) -> Result<(String, Files), Fail> {
        let mut folder = None;
        let mut found = Files::new();
        for (path, bytes) in &self.files {
            let parts: Vec<&str> = path.splitn(4, '/').collect();
            let ["states", st, co, rest] = parts.as_slice() else { continue };
            if !(same(state, st) && same(county, co)) {
                continue;
            }
            let named = format!("states/{st}/{co}");
            if folder.as_ref().is_some_and(|folder| *folder != named) {
                return Err(format!("{state}/{county} names two folders: {} and {named}", folder.unwrap_or_default()).into());
            }
            folder = Some(named);
            found.insert(rest.to_string(), bytes.clone());
        }
        let folder = folder.ok_or_else(|| format!("no states/{state}/{county} folder in {}", self.origin.label()))?;
        Ok((folder, found))
    }

    fn require_handler(&self, path: &str) -> Result<&[u8], Fail> {
        self.files
            .get(path)
            .map(Vec::as_slice)
            .ok_or_else(|| format!("missing or empty handler {path} in {}", self.origin.label()).into())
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

    /// Read and validate `states/<ST>/<County>/manifest.yaml` and verify all referenced handlers exist and are non-empty.
    pub fn manifest(&self, state: &str, county: &str) -> Result<CountyManifest, Fail> {
        if !self.manifests_available {
            return Err(format!("cached {} predates county manifest caching; run online to refresh", self.origin.label()).into());
        }
        let matches: Vec<(&str, &str, &str, &[u8])> = self
            .files
            .iter()
            .filter_map(|(path, bytes)| {
                let parts: Vec<&str> = path.split('/').collect();
                match parts.as_slice() {
                    ["states", st, co, "manifest.yaml"] if same(state, st) && same(county, co) => {
                        Some((*st, *co, path.as_str(), bytes.as_slice()))
                    }
                    _ => None,
                }
            })
            .collect();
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

    /// Look up one v1 manifest source's `prepare/handler.js`.
    pub fn source(&self, state: &str, county: &str, id: &str) -> Result<Handler, Fail> {
        let loaded = self.manifest(state, county)?;
        let Some(source) = loaded.manifest.sources.get(id) else {
            let known: Vec<&str> = loaded.manifest.sources.keys().map(String::as_str).collect();
            return Err(format!("{} has no source \"{id}\"; it has: {}", loaded.path, known.join(", ")).into());
        };
        let path = format!("states/{}/{}/sources/{id}/prepare/handler.js", loaded.state, loaded.county);
        let kind = HandlerKind::Source {
            id: id.to_string(),
            mode: source.mode,
            host: source.host.clone(),
            browser: source.browser.clone(),
        };
        self.build_handler(loaded, kind, path)
    }

    /// Look up the offline assembler declared for `dataset_id`, or `Ok(None)` for a single-source passthrough dataset.
    pub fn dataset_assembler(&self, state: &str, county: &str, dataset_id: &str) -> Result<Option<Handler>, Fail> {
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
        // The error lists the scripts there are, in every county.
        self.find_in(name, step).or_else(|_| {
            let files = walk_tree(&self.root, &self.root.join("states"))?;
            Self { files, ..self.clone() }.find_in(name, step)
        })
    }

    fn find_in(&self, name: &Name, step: &str) -> Result<Found, Fail> {
        // every legacy script's folders, as [state, county, data group, source, step];
        // exclude v1 manifest directories (`sources`, `transforms`, `assemblers`) so they never appear as data groups
        let scripts: Vec<Vec<&str>> = self
            .files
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
        let Some(bytes) = self.files.get(&path) else {
            let steps: Vec<&str> =
                scripts.iter().filter(|parts| parts[..4].join("/") == folders.join("/")).map(|parts| parts[4]).collect();
            return Err(format!("{base} has no {step} script; it has: {}", steps.join(", ")).into());
        };
        let [state, county, group, source] = [0, 1, 2, 3].map(|at| folders[at].clone());
        Ok(Found {
            folders: [state, county, group, source],
            step: step.to_string(),
            origin: (self.origin.repository(), self.origin.commit().unwrap_or("local").to_string()),
            sha256: sha(bytes),
            path,
            bytes: bytes.clone(),
        })
    }
}

/// When a county folder last changed: the date of the last commit that touched it, from GitHub for a downloaded
/// commit and from git for a local checkout. The same scripts then always give the same configuration.
pub fn last_change(ctx: &ConfigContext, store: &Store, folder: &str) -> Result<String, Fail> {
    let hint = "pass --configuration-date";
    match store.origin() {
        Origin::Remote { repository, commit } => {
            if ctx.remote.offline {
                return Err(format!("cannot ask GitHub when {folder} last changed while offline; {hint}").into());
            }
            let url = format!("{}/repos/{repository}/commits?path={folder}&sha={commit}&per_page=1", ctx.remote.api_url);
            let body = get(&url, "application/vnd.github+json", ctx.remote.token.as_deref())
                .map_err(|error| format!("cannot ask GitHub when {folder} last changed ({error}); {hint}"))?;
            let listed: Value = serde_json::from_slice(&body).map_err(|error| format!("{url}: {error}"))?;
            let date = listed[0]["commit"]["committer"]["date"].as_str();
            Ok(date.ok_or_else(|| format!("GitHub names no commit for {folder} at {commit}; {hint}"))?.to_string())
        }
        Origin::Local { root } => {
            let output = std::process::Command::new("git")
                .arg("-C")
                .arg(root)
                .args(["log", "-1", "--format=%cI", "--", folder])
                .output()
                .map_err(|error| format!("cannot run git in {} ({error}); {hint}", root.display()))?;
            let date = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if !output.status.success() || date.is_empty() {
                return Err(format!("git names no commit for {folder} in {}; {hint}", root.display()).into());
            }
            Ok(date)
        }
        Origin::Uploaded { cid } => Err(format!("configuration {cid} is already uploaded; {hint}").into()),
    }
}

/// Load once per CLI invocation so every lookup within one command reads the exact same configuration revision.
/// A command names one county, and only that one is read.
pub fn available(state: &str, county: &str) -> Result<&'static Store, Fail> {
    static LOADED: OnceLock<Result<Store, String>> = OnceLock::new();
    match LOADED.get_or_init(|| Store::load_with(&ConfigContext::from_env(), (state, county)).map_err(|error| error.to_string()))
    {
        Ok(store) => Ok(store),
        Err(error) => Err(error.clone().into()),
    }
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

    /// Raw `handler.js` bytes of this legacy script.
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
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
