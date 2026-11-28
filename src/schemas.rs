//! Lexicon schemas by CID and the manifest that names them: an on-disk cache
//! in front of the network.
//!
//! - `ELEPHANT_SCHEMA_MANIFEST_URL` replaces the manifest URL (a local file path works too).
//! - `ELEPHANT_MANIFEST_TTL_SECONDS` is how long a fetched manifest is reused (default 3600).
//! - `ELEPHANT_IPFS_GATEWAYS` replaces the gateway list (comma-separated origins).
//! - Offline, both come from the cache directory only.

use cid::Cid;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::hash::{BuildHasher, RandomState};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const MANIFEST: &str = "https://lexicon.elephant.xyz/api/manifest";
/// How long a fetched manifest is reused, unless `ELEPHANT_MANIFEST_TTL_SECONDS` says otherwise.
const TTL: u64 = 3600;
/// How long a run waits for another run's manifest fetch: longer than four 30-second attempts.
const WAIT: Duration = Duration::from_secs(150);
const GATEWAYS: [&str; 3] = ["https://ipfs.filebase.io", "https://gateway.pinata.cloud", "https://trustless-gateway.link"];

pub struct Schemas {
    dir: PathBuf,
    offline: bool,
    known: HashMap<String, Value>,
    manifest: Option<Value>,
}

fn http(url: &str, accept: &str, seconds: u64) -> Result<Vec<u8>, ureq::Error> {
    let agent: ureq::Agent = ureq::Agent::config_builder().timeout_global(Some(Duration::from_secs(seconds))).build().into();
    let mut response = agent.get(url).header("accept", accept).call()?;
    response.body_mut().with_config().limit(64 << 20).read_to_vec()
}

/// The manifest at an http(s) URL. A 5xx or a network error is tried three more times, with jittered backoff.
fn download(url: &str) -> Result<Vec<u8>, String> {
    for attempt in 0..4u32 {
        let error = match http(url, "application/json", 30) {
            Ok(bytes) => return serde_json::from_slice::<Value>(&bytes).map(|_| bytes).map_err(|error| error.to_string()),
            Err(error) => error,
        };
        if matches!(error, ureq::Error::StatusCode(code) if code < 500) || attempt == 3 {
            return Err(error.to_string());
        }
        // 300 ms, 600 ms, 1.2 s, each scaled by a random 0.5 to 1.5 so that concurrent runs spread out
        let jitter = 500 + RandomState::new().hash_one(attempt) % 1000;
        std::thread::sleep(Duration::from_millis((300 << attempt) * jitter / 1000));
    }
    unreachable!("the last attempt returns")
}

/// Write a cache file whole, so that a run reading it at the same time never sees part of it.
fn keep(file: &Path, bytes: &[u8]) {
    let part = file.with_extension(format!("{}.part", std::process::id()));
    if std::fs::write(&part, bytes).and_then(|_| std::fs::rename(&part, file)).is_err() {
        let _ = std::fs::remove_file(&part);
    }
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |since| since.as_secs())
}

/// The gateways to fetch blocks from, in order.
pub fn gateways() -> Vec<String> {
    let listed = std::env::var("ELEPHANT_IPFS_GATEWAYS").unwrap_or_default();
    let named: Vec<String> = listed
        .split(',')
        .map(|origin| origin.trim().trim_end_matches('/').to_string())
        .filter(|origin| !origin.is_empty())
        .collect();
    if named.is_empty() {
        return GATEWAYS.map(str::to_string).to_vec();
    }
    named
}

impl Schemas {
    /// `dir` defaults to `~/.elephant-cli/schema-cache`, the cache elephant-cli 1.x fills.
    pub fn new(dir: Option<PathBuf>, offline: bool) -> Schemas {
        let home = || PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".elephant-cli");
        let dir = dir.unwrap_or_else(|| home().join("schema-cache"));
        Schemas { dir, offline, known: HashMap::new(), manifest: None }
    }

    /// Whether `--offline` was given: nothing may use the network.
    pub fn offline(&self) -> bool {
        self.offline
    }

    /// The bytes of a block, from the first gateway that serves bytes hashing to its CID.
    pub fn fetch(&self, cid: &str) -> Result<Vec<u8>, String> {
        let parsed = Cid::try_from(cid).map_err(|error| format!("{cid} is not a CID: {error}"))?;
        if self.offline {
            return Err(format!("{cid} is not available: --offline is set"));
        }
        for gateway in gateways() {
            let fetched = http(&format!("{gateway}/ipfs/{cid}?format=raw"), "application/vnd.ipld.raw", 15);
            let Ok(bytes) = fetched else {
                continue;
            };
            if parsed.hash().code() == 0x12 && parsed.hash().digest() == Sha256::digest(&bytes).as_slice() {
                return Ok(bytes);
            }
        }
        Err(format!("Failed to fetch from any IPFS gateway: {cid}"))
    }

    /// The schema for a CID, from memory, then the cache directory, then a gateway.
    pub fn get(&mut self, cid: &str) -> Result<Value, String> {
        if let Some(known) = self.known.get(cid) {
            return Ok(known.clone());
        }
        Cid::try_from(cid).map_err(|error| format!("{cid} is not a CID: {error}"))?;
        let file = self.dir.join(format!("{cid}.json"));
        let cached = std::fs::read(&file).ok();
        let bytes = match (cached, self.offline) {
            (Some(bytes), _) => bytes,
            (None, true) => return Err(format!("schema {cid} is not in {} and --offline is set", self.dir.display())),
            (None, false) => self.fetch(cid)?,
        };
        let schema: Value = serde_json::from_slice(&bytes).map_err(|error| format!("schema {cid}: {error}"))?;
        if !schema.is_object() {
            return Err("Invalid JSON schema: not an object".to_string());
        }
        // a schema is named by its CID and never changes: once kept, it is kept for good
        if !file.exists() {
            let _ = std::fs::create_dir_all(&self.dir);
            keep(&file, schema.to_string().as_bytes());
        }
        self.known.insert(cid.to_string(), schema.clone());
        Ok(schema)
    }

    /// The lexicon manifest: `{"<name>": {"ipfsCid": "...", "type": "dataGroup" | "class" | "relationship"}}`.
    /// Loaded once per run (every thread shares it) and kept as `manifest.json` in the cache directory,
    /// which is what `--offline` reads. See `latest` for how an http(s) URL is fetched.
    fn manifest(&mut self) -> Result<&Value, String> {
        if self.manifest.is_none() {
            let kept = self.dir.join("manifest.json");
            let url = std::env::var("ELEPHANT_SCHEMA_MANIFEST_URL").unwrap_or_else(|_| MANIFEST.to_string());
            let web = url.starts_with("http://") || url.starts_with("https://");
            let bytes = match (self.offline, web) {
                (true, _) => std::fs::read(&kept).map_err(|_| format!("--offline is set; no copy in {}", kept.display())),
                (false, true) => self.latest(&url),
                (false, false) => std::fs::read(&url).map_err(|error| format!("{url}: {error}")),
            };
            let manifest: Value = bytes
                .and_then(|bytes| serde_json::from_slice(&bytes).map_err(|error| error.to_string()))
                .map_err(|reason| format!("Failed to load schema manifest from Elephant Network ({reason})"))?;
            // `latest` keeps what it fetches; a manifest read from a file is kept here, for `--offline`
            if !self.offline && !web {
                let _ = std::fs::create_dir_all(&self.dir);
                keep(&kept, manifest.to_string().as_bytes());
            }
            self.manifest = Some(manifest);
        }
        Ok(self.manifest.as_ref().expect("just loaded"))
    }

    /// The manifest at an http(s) URL, shared by every run that uses the same cache directory.
    ///
    /// - A copy fetched from the same URL less than `ELEPHANT_MANIFEST_TTL_SECONDS` ago is used as it is;
    ///   `manifest.fetched` records the URL and when.
    /// - Otherwise one run fetches it while holding `manifest.lock`, and runs that start meanwhile wait for its copy.
    /// - When the fetch fails (see `download`), the copy in the cache is used, with a warning. Without one, it fails.
    fn latest(&self, url: &str) -> Result<Vec<u8>, String> {
        let kept = self.dir.join("manifest.json");
        let stamp = self.dir.join("manifest.fetched");
        let ttl = std::env::var("ELEPHANT_MANIFEST_TTL_SECONDS").ok().and_then(|ttl| ttl.trim().parse().ok()).unwrap_or(TTL);
        let fresh = || -> Option<Vec<u8>> {
            let fetched: Value = serde_json::from_slice(&std::fs::read(&stamp).ok()?).ok()?;
            let at = fetched.get("fetched_at")?.as_u64()?;
            if fetched.get("url")?.as_str()? != url || now().saturating_sub(at) >= ttl {
                return None;
            }
            std::fs::read(&kept).ok()
        };
        let stale = |reason: &str| -> Option<Vec<u8>> {
            let bytes = std::fs::read(&kept).ok()?;
            eprintln!(
                "warning: Failed to load schema manifest from Elephant Network ({reason}); using the copy in {}",
                kept.display()
            );
            Some(bytes)
        };
        if let Some(bytes) = fresh() {
            return Ok(bytes);
        }
        let _ = std::fs::create_dir_all(&self.dir);
        let lock = self.dir.join("manifest.lock");
        let taken = std::fs::OpenOptions::new().write(true).create_new(true).open(&lock);
        let busy = matches!(&taken, Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists);
        if busy {
            // released (the file is gone), or so old that the run holding it is gone
            let over = || {
                let age = std::fs::metadata(&lock).and_then(|lock| lock.modified()).ok().and_then(|at| at.elapsed().ok());
                age.is_none_or(|age| age >= WAIT)
            };
            while !over() {
                std::thread::sleep(Duration::from_millis(100));
            }
            if let Some(bytes) = fresh() {
                return Ok(bytes);
            }
            // released without a fresh copy: the run that held the lock could not fetch it, and retrying
            // here too would only add to the load. A lock still there was abandoned: this run fetches.
            if std::fs::remove_file(&lock).is_err() {
                if let Some(bytes) = stale("another run could not fetch it") {
                    return Ok(bytes);
                }
            }
        }
        let fetched = download(url);
        if let Ok(bytes) = &fetched {
            keep(&kept, bytes);
            keep(&stamp, serde_json::json!({ "url": url, "fetched_at": now() }).to_string().as_bytes());
        }
        if taken.is_ok() {
            let _ = std::fs::remove_file(&lock);
        }
        fetched.or_else(|reason| stale(&reason).ok_or(reason))
    }

    /// The schema CID of the data group a root file's `label` names, if the manifest has one.
    pub fn group(&mut self, label: &str) -> Result<Option<String>, String> {
        let manifest = self.manifest()?;
        let spellings = [label.to_string(), label.replace(' ', "_"), label.replace('_', " ")];
        let Some(entry) = spellings.iter().find_map(|name| manifest.get(name)) else {
            return Ok(None);
        };
        if entry.get("type").and_then(Value::as_str) != Some("dataGroup") {
            return Ok(None);
        }
        Ok(entry.get("ipfsCid").and_then(Value::as_str).map(str::to_string))
    }
}
