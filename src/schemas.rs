//! Lexicon schemas by CID and the manifest that names them: an on-disk cache
//! in front of the network.
//!
//! - `ELEPHANT_SCHEMA_MANIFEST_URL` replaces the manifest URL (a local file path works too).
//! - `ELEPHANT_SCHEMA_REFRESH_MINUTES` sets the online manifest check interval.
//! - `ELEPHANT_IPFS_GATEWAYS` replaces the gateway list (comma-separated origins).
//! - Offline, both come from the cache directory only.

mod manifest;

use cid::Cid;
use serde_json::Value;
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

const MANIFEST: &str = "https://lexicon.elephant.xyz/api/manifest";
const GATEWAYS: [&str; 3] = ["https://ipfs.filebase.io", "https://gateway.pinata.cloud", "https://trustless-gateway.link"];

/// The source recorded in Parquet metadata, even when the CAR already names every schema by CID.
pub fn manifest_url() -> String {
    std::env::var("ELEPHANT_SCHEMA_MANIFEST_URL").ok().filter(|url| !url.is_empty()).unwrap_or_else(|| MANIFEST.to_string())
}

/// Publish complete files only. Other processes can read the cache without locking.
fn store(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let failed = |error| format!("cannot write {}: {error}", path.display());
    let mut temp = crate::temporary(path).map_err(failed)?;
    temp.write_all(bytes).map_err(failed)?;
    temp.persist(path).map_err(|error| failed(error.error))?;
    Ok(())
}

/// Explicit per-request schema configuration (avoids mutating process environment).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SchemaConfig {
    pub dir: PathBuf,
    pub offline: bool,
    pub manifest_url: String,
    pub gateways: Vec<String>,
    pub refresh_minutes: Option<String>,
}

impl SchemaConfig {
    pub fn from_env(dir: Option<PathBuf>, offline: bool) -> Self {
        Self::from_lookup(dir, offline, |key| std::env::var(key).ok())
    }

    pub fn from_lookup(dir: Option<PathBuf>, offline: bool, get: impl Fn(&str) -> Option<String>) -> Self {
        let dir = dir.unwrap_or_else(|| {
            get("HOME")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .unwrap_or_default()
                .join(".elephant-cli")
                .join("schema-cache")
        });
        let manifest_url = get("ELEPHANT_SCHEMA_MANIFEST_URL").filter(|v| !v.is_empty()).unwrap_or_else(|| MANIFEST.to_string());
        let gateways = parse_gateways(get("ELEPHANT_IPFS_GATEWAYS").as_deref());
        let refresh_minutes = get("ELEPHANT_SCHEMA_REFRESH_MINUTES");
        Self { dir, offline, manifest_url, gateways, refresh_minutes }
    }

    /// Cache key for sharing warm `Schemas` + compiled `Lexicon` validators in `serve`.
    pub fn cache_key(&self) -> (PathBuf, bool, String, Vec<String>) {
        (self.dir.clone(), self.offline, self.manifest_url.clone(), self.gateways.clone())
    }
}

pub struct Schemas {
    config: SchemaConfig,
    known: HashMap<String, Value>,
    manifest: Option<Result<Value, String>>,
}

fn http(url: &str, accept: &str, seconds: u64) -> Result<Vec<u8>, String> {
    let agent: ureq::Agent = ureq::Agent::config_builder().timeout_global(Some(Duration::from_secs(seconds))).build().into();
    let mut response = agent.get(url).header("accept", accept).call().map_err(|error| error.to_string())?;
    response.body_mut().with_config().limit(64 << 20).read_to_vec().map_err(|error| error.to_string())
}

fn parse_gateways(listed: Option<&str>) -> Vec<String> {
    let named: Vec<String> = listed
        .unwrap_or_default()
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
        Self::with_config(SchemaConfig::from_env(dir, offline))
    }

    /// Build `Schemas` from an explicit per-request `SchemaConfig`.
    pub fn with_config(config: SchemaConfig) -> Schemas {
        Schemas { config, known: HashMap::new(), manifest: None }
    }

    /// Prepare a warm `Schemas` instance for a new `serve` request:
    /// updates `refresh_minutes` and clears any cached online manifest (or prior error) so
    /// `ELEPHANT_SCHEMA_REFRESH_MINUTES` is respected while keeping compiled schemas warm.
    pub fn prepare_request(&mut self, refresh_minutes: Option<String>) {
        self.config.refresh_minutes = refresh_minutes;
        if !self.config.offline || matches!(self.manifest, Some(Err(_))) {
            self.manifest = None;
        }
    }

    /// Whether `--offline` was given: nothing may use the network.
    pub fn offline(&self) -> bool {
        self.config.offline
    }

    /// The bytes of a block, from the first gateway that serves bytes hashing to its CID.
    pub fn fetch(&self, cid: &str) -> Result<Vec<u8>, String> {
        let parsed = Cid::try_from(cid).map_err(|error| format!("{cid} is not a CID: {error}"))?;
        if self.config.offline {
            return Err(format!("{cid} is not available: --offline is set"));
        }
        for gateway in &self.config.gateways {
            let fetched = http(&format!("{gateway}/ipfs/{cid}?format=raw"), "application/vnd.ipld.raw", 15);
            let Ok(bytes) = fetched else {
                continue;
            };
            if crate::cids::intact(&parsed, &bytes) {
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
        let file = self.config.dir.join(format!("{cid}.json"));
        let cached = std::fs::read(&file).ok();
        let bytes = match (cached, self.config.offline) {
            (Some(bytes), _) => bytes,
            (None, true) => return Err(format!("schema {cid} is not in {} and --offline is set", self.config.dir.display())),
            (None, false) => self.fetch(cid)?,
        };
        let schema: Value = serde_json::from_slice(&bytes).map_err(|error| format!("schema {cid}: {error}"))?;
        if !schema.is_object() {
            return Err("Invalid JSON schema: not an object".to_string());
        }
        if !file.exists() {
            let _ = store(&file, &bytes);
        }
        self.known.insert(cid.to_string(), schema.clone());
        Ok(schema)
    }

    /// The schema CID of the data group a root file's `label` names, if the manifest has one.
    pub fn group(&mut self, label: &str) -> Result<Option<String>, String> {
        // Share a single outcome across the batch, even during a cold outage.
        let dir = &self.config.dir;
        let offline = self.config.offline;
        let url = &self.config.manifest_url;
        let refresh = self.config.refresh_minutes.as_deref();
        let manifest = self
            .manifest
            .get_or_insert_with(|| manifest::load(dir, offline, url, refresh))
            .as_ref()
            .map_err(|reason| format!("Failed to load schema manifest from Elephant Network ({reason})"))?;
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
