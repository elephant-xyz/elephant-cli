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
use sha2::{Digest, Sha256};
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
    let dir = path.parent().unwrap_or(Path::new("."));
    let mut temp = tempfile::NamedTempFile::new_in(dir).map_err(failed)?;
    temp.write_all(bytes).map_err(failed)?;
    temp.persist(path).map_err(|error| failed(error.error))?;
    Ok(())
}

pub struct Schemas {
    dir: PathBuf,
    offline: bool,
    known: HashMap<String, Value>,
    manifest: Option<Result<Value, String>>,
}

fn http(url: &str, accept: &str, seconds: u64) -> Result<Vec<u8>, String> {
    let agent: ureq::Agent = ureq::Agent::config_builder().timeout_global(Some(Duration::from_secs(seconds))).build().into();
    let mut response = agent.get(url).header("accept", accept).call().map_err(|error| error.to_string())?;
    response.body_mut().with_config().limit(64 << 20).read_to_vec().map_err(|error| error.to_string())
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
        if !file.exists() {
            let _ = std::fs::create_dir_all(&self.dir);
            let _ = store(&file, &bytes);
        }
        self.known.insert(cid.to_string(), schema.clone());
        Ok(schema)
    }

    /// The schema CID of the data group a root file's `label` names, if the manifest has one.
    pub fn group(&mut self, label: &str) -> Result<Option<String>, String> {
        // Share a single outcome across the batch, even during a cold outage.
        let manifest = self
            .manifest
            .get_or_insert_with(|| manifest::load(&self.dir, self.offline))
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
