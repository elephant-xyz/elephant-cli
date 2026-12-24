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

/// Why a schema, or a block the input links to, cannot be used.
#[derive(Debug, Clone)]
pub struct Trouble {
    pub reason: String,
    /// It could not be read at all, which says nothing about the input. A retry may succeed.
    pub unavailable: bool,
}

impl Trouble {
    fn unavailable(reason: String) -> Self {
        Self { reason, unavailable: true }
    }

    pub fn within(self, context: &str) -> Self {
        Self { reason: format!("{context}: {}", self.reason), ..self }
    }
}

impl From<String> for Trouble {
    fn from(reason: String) -> Self {
        Self { reason, unavailable: false }
    }
}

impl From<Trouble> for String {
    fn from(trouble: Trouble) -> Self {
        trouble.reason
    }
}

impl std::fmt::Display for Trouble {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.reason)
    }
}

impl std::error::Error for Trouble {}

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
        let dir = dir.or_else(|| {
            Some(PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".elephant-cli").join("schema-cache"))
        });
        Self::from_lookup(dir, offline, |key| std::env::var(key).ok())
    }

    pub fn from_lookup(dir: Option<PathBuf>, offline: bool, get: impl Fn(&str) -> Option<String>) -> Self {
        let dir =
            dir.unwrap_or_else(|| PathBuf::from(get("HOME").unwrap_or_default()).join(".elephant-cli").join("schema-cache"));
        let manifest_url = get("ELEPHANT_SCHEMA_MANIFEST_URL").filter(|v| !v.is_empty()).unwrap_or_else(|| MANIFEST.to_string());
        let gateways = parse_gateways(get("ELEPHANT_IPFS_GATEWAYS").as_deref());
        let refresh_minutes = get("ELEPHANT_SCHEMA_REFRESH_MINUTES");
        Self { dir, offline, manifest_url, gateways, refresh_minutes }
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

    /// Clear a cached online manifest (or prior error) at the start of a `serve` request so
    /// `ELEPHANT_SCHEMA_REFRESH_MINUTES` is respected while keeping compiled schemas warm.
    pub fn reset_manifest(&mut self) {
        if !self.config.offline || matches!(self.manifest, Some(Err(_))) {
            self.manifest = None;
        }
    }

    /// Whether `--offline` was given: nothing may use the network.
    pub fn offline(&self) -> bool {
        self.config.offline
    }

    /// The bytes of a block, from the first gateway that serves bytes hashing to its CID.
    pub fn fetch(&self, cid: &str) -> Result<Vec<u8>, Trouble> {
        let parsed = Cid::try_from(cid).map_err(|error| format!("{cid} is not a CID: {error}"))?;
        if self.config.offline {
            return Err(Trouble::unavailable(format!("{cid} is not available: --offline is set")));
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
        Err(Trouble::unavailable(format!("Failed to fetch from any IPFS gateway: {cid}")))
    }

    /// The schema for a CID, from memory, then the cache directory, then a gateway.
    pub fn get(&mut self, cid: &str) -> Result<Value, Trouble> {
        if let Some(known) = self.known.get(cid) {
            return Ok(known.clone());
        }
        Cid::try_from(cid).map_err(|error| format!("{cid} is not a CID: {error}"))?;
        let file = self.config.dir.join(format!("{cid}.json"));
        let cached = std::fs::read(&file).ok();
        let bytes = match (cached, self.config.offline) {
            (Some(bytes), _) => bytes,
            (None, true) => {
                let reason = format!("schema {cid} is not in {} and --offline is set", self.config.dir.display());
                return Err(Trouble::unavailable(reason));
            }
            (None, false) => self.fetch(cid)?,
        };
        let schema: Value = serde_json::from_slice(&bytes).map_err(|error| format!("schema {cid}: {error}"))?;
        if !schema.is_object() {
            return Err("Invalid JSON schema: not an object".to_string().into());
        }
        if !file.exists() {
            let _ = store(&file, &bytes);
        }
        self.known.insert(cid.to_string(), schema.clone());
        Ok(schema)
    }

    /// The schema CID of the data group a root file's `label` names, if the manifest has one.
    pub fn group(&mut self, label: &str) -> Result<Option<String>, Trouble> {
        // Share a single outcome across the batch, even during a cold outage.
        let manifest =
            self.manifest.get_or_insert_with(|| manifest::load(&self.config)).as_ref().map_err(|reason| {
                Trouble::unavailable(format!("Failed to load schema manifest from Elephant Network ({reason})"))
            })?;
        let spellings = [label.to_string(), label.replace(' ', "_"), label.replace('_', " ")];
        // A lexicon label can carry stray spaces ("HOA ", key "HOA_") that a county publication cannot name.
        let bare = |name: &str| name.replace('_', " ").trim().to_string();
        let found = spellings.iter().find_map(|name| manifest.get(name)).or_else(|| {
            manifest.as_object().and_then(|all| {
                all.iter()
                    .filter(|(_, entry)| entry.get("type").and_then(Value::as_str) == Some("dataGroup"))
                    .find(|(name, _)| bare(name) == bare(label))
                    .map(|(_, entry)| entry)
            })
        });
        let Some(entry) = found else {
            return Ok(None);
        };
        if entry.get("type").and_then(Value::as_str) != Some("dataGroup") {
            return Ok(None);
        }
        Ok(entry.get("ipfsCid").and_then(Value::as_str).map(str::to_string))
    }
}
