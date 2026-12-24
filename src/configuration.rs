//! A county's configuration as lexicon data: the Configuration data group.
//!
//! ```text
//! county_reference { county_identifier: "<FIPS>" }
//!   -county_reference_has_county_configuration->
//! county_configuration { merkle_cid, configuration_identifier: "states/<ST>/<County>", configuration_date, description? }
//!   -county_configuration_has_script-> script { block_cid: {"/": <UnixFS CID of the file>}, path }   (one per file)
//! ```
//!
//! - `transform --export-configuration` writes the group for the files a county runs (every `manifest.yaml` and
//!   `handler.js` of `states/<ST>/<County>/`), with each script's `block_cid` pointing to its file.
//! - `hash` stores each file as UnixFS, links it, and packs the group. The packed group's CID is the configuration's
//!   CID: the value `--configuration` takes and `transform` writes into each work ledger.
//! - `--configuration <cid>` reads the group back from an IPFS gateway, checks every file against its CID and the
//!   `merkle_cid` against the scripts, and runs exactly those files.
//!
//! `merkle_cid` follows `scripts/upload-merkle-cid.mjs` in elephant-xyz/lexicon: the raw sha2-256 CID of the
//! canonical `{"class", "properties", "children"}`, with null properties left out and the scripts ordered by path.

use crate::canonical::{canonical, link, pretty};
use crate::cids::{self, RAW};
use crate::property::Property;
use crate::Fail;
use serde_json::{json, Map, Value};
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const LABEL: &str = "Configuration";
/// The extension a hashed ZIP stores a linked file under, after its CID.
pub const STORED: &str = "file";
const LIMIT: usize = crate::archive::MAX_ARCHIVE_BYTES;
const REFERENCE: &str = "county_reference_has_county_configuration";
const SCRIPTS: &str = "county_configuration_has_script";

/// A path inside the county folder the lexicon accepts: ASCII, no empty segment, none that starts with a dot.
pub fn valid_path(path: &str) -> bool {
    !path.is_empty()
        && path.split('/').all(|segment| {
            !segment.is_empty()
                && !segment.starts_with('.')
                && segment.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"_.-".contains(&byte))
        })
}

/// `states/<ST>/<County>`, as the lexicon spells a configuration identifier.
fn valid_identifier(identifier: &str) -> bool {
    let parts: Vec<&str> = identifier.split('/').collect();
    matches!(parts.as_slice(), ["states", state, county]
        if state.len() == 2 && state.bytes().all(|byte| byte.is_ascii_uppercase())
            && !county.is_empty() && county.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"_.-".contains(&byte)))
}

/// The file a `block_cid` points to: a path in the transform ZIP, or `<cid>.file` in a hashed one.
pub fn local<'a>(property: &'a Property, pointer: &str, folder: &str) -> Result<(String, Cow<'a, [u8]>), String> {
    let final_link = cids::parses(pointer);
    let name = match final_link {
        true => format!("{pointer}.{STORED}"),
        false => format!("{folder}{}", pointer.strip_prefix("./").unwrap_or(pointer)),
    };
    let bytes = property.read(&name).ok_or_else(|| format!("cannot read {name}"))?;
    if bytes.len() > LIMIT {
        return Err(format!("{name} exceeds the {LIMIT}-byte file limit"));
    }
    let key = crate::unixfs::cid(bytes.as_ref()).map_err(|error| format!("{name}: {error}"))?.to_string();
    if final_link && key != pointer {
        return Err(format!("{name}: file has CID {key}, expected {pointer}"));
    }
    Ok((key, bytes))
}

/// The `merkle_cid` of a county_configuration: its properties (without `merkle_cid` and nulls) and its scripts as
/// (file CID, path), which must be non-empty with unique paths.
pub fn merkle(properties: &Map<String, Value>, scripts: &[(String, String)]) -> Result<String, String> {
    let mut sorted: Vec<&(String, String)> = scripts.iter().collect();
    sorted.sort_by(|a, b| a.1.cmp(&b.1));
    if sorted.is_empty() {
        return Err(format!("{SCRIPTS} needs at least one script"));
    }
    if let Some(pair) = sorted.windows(2).find(|pair| pair[0].1 == pair[1].1) {
        return Err(format!("{SCRIPTS}: path \"{}\" is repeated", pair[0].1));
    }
    let kept: Map<String, Value> = properties
        .iter()
        .filter(|(name, value)| *name != "merkle_cid" && !value.is_null())
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let children: Vec<Value> = sorted.iter().map(|(cid, path)| json!({ "block_cid": cid, "path": path })).collect();
    let preimage = json!({ "class": "county_configuration", "properties": kept, "children": { SCRIPTS: children } });
    Ok(cids::of(RAW, canonical(&preimage).as_bytes()).to_string())
}

/// What `transform --export-configuration` writes.
pub struct Export<'a> {
    /// `states/<ST>/<County>` as the configurations repository spells it.
    pub identifier: &'a str,
    pub fips: &'a str,
    /// RFC 3339: when the county folder last changed.
    pub date: &'a str,
    pub description: Option<&'a str>,
    /// The Configuration data group's schema CID: the root file's name.
    pub schema: &'a str,
    /// Every file of the county folder, by path inside it.
    pub files: &'a BTreeMap<String, Vec<u8>>,
    pub output: &'a Path,
}

pub struct Exported {
    pub merkle: String,
    /// The ZIP entries written, under `data/`.
    pub files: Vec<String>,
    pub scripts: usize,
}

/// Write the Configuration data group of one county as a transform ZIP.
pub fn export(export: &Export) -> Result<Exported, Fail> {
    if !valid_identifier(export.identifier) {
        return Err(format!("{} is not a configuration identifier (states/<ST>/<County>)", export.identifier).into());
    }
    if export.fips.len() != 5 || !export.fips.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(format!("--fips must be the county's 5-digit FIPS code, got {}", export.fips).into());
    }
    if chrono::DateTime::parse_from_rfc3339(export.date).is_err() {
        return Err(format!("--configuration-date must be an RFC 3339 date-time, got {}", export.date).into());
    }
    if export.files.is_empty() {
        return Err(format!("{} has no manifest.yaml or handler.js to export", export.identifier).into());
    }
    let mut scripts = Vec::new();
    for (path, bytes) in export.files {
        if !valid_path(path) {
            return Err(
                format!("{}/{path}: a script path must be ASCII with no empty or dot-led segment", export.identifier).into()
            );
        }
        if bytes.len() > LIMIT {
            return Err(format!("{}/{path} exceeds the {LIMIT}-byte file limit", export.identifier).into());
        }
        scripts.push((crate::unixfs::cid(bytes.as_slice())?.to_string(), path.clone()));
    }
    let mut properties = Map::new();
    properties.insert("configuration_identifier".into(), json!(export.identifier));
    properties.insert("configuration_date".into(), json!(export.date));
    if let Some(description) = export.description {
        properties.insert("description".into(), json!(description));
    }
    let merkle = merkle(&properties, &scripts)?;
    properties.insert("merkle_cid".into(), json!(merkle));

    let pointer = |name: &str| json!({ "/": format!("./{name}") });
    let edge = |from: &str, to: &str| json!({ "from": pointer(&format!("{from}.json")), "to": pointer(&format!("{to}.json")) });
    let mut entries: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let mut save = |name: String, value: &Value| entries.insert(name, pretty(value).into_bytes());
    save("county_reference.json".into(), &json!({ "county_identifier": export.fips }));
    save("county_configuration.json".into(), &Value::Object(properties));
    save(format!("{REFERENCE}.json"), &edge("county_reference", "county_configuration"));
    let mut linked = Vec::new();
    for (at, path) in export.files.keys().enumerate() {
        let script = format!("script_{}", at + 1);
        save(format!("{script}.json"), &json!({ "block_cid": pointer(&format!("scripts/{path}")), "path": path }));
        let relation = format!("{SCRIPTS}_{}", at + 1);
        save(format!("{relation}.json"), &edge("county_configuration", &script));
        linked.push(pointer(&format!("{relation}.json")));
    }
    let root = json!({ "label": LABEL, "relationships": { REFERENCE: pointer(&format!("{REFERENCE}.json")), SCRIPTS: linked } });
    save(format!("{}.json", export.schema), &root);
    for (path, bytes) in export.files {
        entries.insert(format!("scripts/{path}"), bytes.clone());
    }

    let failed = |error: &dyn std::fmt::Display| format!("cannot write {}: {error}", export.output.display());
    if let Some(parent) = export.output.parent().filter(|parent| !parent.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent).map_err(|error| failed(&error))?;
    }
    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let epoch = zip::DateTime::from_date_and_time(1980, 1, 1, 0, 0, 0).map_err(|error| failed(&error))?;
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated)
        .last_modified_time(epoch)
        .unix_permissions(0o644);
    for (name, bytes) in &entries {
        writer.start_file(format!("data/{name}"), options).map_err(|error| failed(&error))?;
        writer.write_all(bytes).map_err(|error| failed(&error))?;
    }
    let bytes = writer.finish().map_err(|error| failed(&error))?.into_inner();
    std::fs::write(export.output, bytes).map_err(|error| failed(&error))?;
    Ok(Exported { merkle, files: entries.into_keys().map(|name| format!("data/{name}")).collect(), scripts: scripts.len() })
}

/// Where `--configuration` reads from, and keeps what it read.
#[derive(Debug, Clone)]
pub struct Source {
    pub gateway: String,
    pub cache: PathBuf,
    pub offline: bool,
}

fn get(url: &str, accept: &str) -> Result<Vec<u8>, String> {
    let agent: ureq::Agent = ureq::Agent::config_builder().timeout_global(Some(Duration::from_secs(60))).build().into();
    let request = agent.get(url).header("accept", accept).header("user-agent", "elephant-cli");
    let mut response = request.call().map_err(|error| format!("{url}: {error}"))?;
    response.body_mut().with_config().limit(LIMIT as u64).read_to_vec().map_err(|error| format!("{url}: {error}"))
}

/// Check a Configuration data group block and name its identifier and scripts (file CID, path).
pub fn parse(cid: &str, bytes: &[u8]) -> Result<(String, Vec<(String, String)>), String> {
    let parsed = cid::Cid::try_from(cid).map_err(|_| format!("--configuration {cid} is not a CID"))?;
    if !cids::intact(&parsed, bytes) {
        return Err(format!("configuration {cid}: the block does not hash to its CID"));
    }
    let root: Value = serde_json::from_slice(bytes).map_err(|error| format!("configuration {cid}: {error}"))?;
    if root["label"] != LABEL {
        return Err(format!("configuration {cid} is not a packed Configuration data group"));
    }
    let entities = root["entities"].as_object().ok_or_else(|| format!("configuration {cid} is not packed"))?;
    let entity = |key: &Value| {
        key.as_str().and_then(|key| entities.get(key)).ok_or_else(|| format!("configuration {cid}: missing entity {key}"))
    };
    let reference = &root["relationships"][REFERENCE];
    let configuration =
        entity(&reference["to"])?.as_object().ok_or_else(|| format!("configuration {cid}: bad county_configuration"))?;
    let identifier = configuration["configuration_identifier"].as_str().filter(|text| valid_identifier(text));
    let identifier = identifier.ok_or_else(|| format!("configuration {cid}: bad configuration_identifier"))?.to_string();
    let relations = root["relationships"][SCRIPTS].as_array().ok_or_else(|| format!("configuration {cid}: no scripts"))?;
    let mut scripts = Vec::new();
    for relation in relations {
        if relation["from"] != reference["to"] {
            return Err(format!("configuration {cid}: a script belongs to another county_configuration"));
        }
        let script = entity(&relation["to"])?;
        let file = link(&script["block_cid"]).filter(|text| cids::parses(text));
        let path = script["path"].as_str().filter(|path| valid_path(path));
        let (Some(file), Some(path)) = (file, path) else {
            return Err(format!("configuration {cid}: a script needs a block_cid link and a valid path"));
        };
        scripts.push((file.to_string(), path.to_string()));
    }
    let expected = merkle(configuration, &scripts).map_err(|error| format!("configuration {cid}: {error}"))?;
    if configuration.get("merkle_cid").and_then(Value::as_str) != Some(expected.as_str()) {
        return Err(format!("configuration {cid}: merkle_cid does not match its scripts (expected {expected})"));
    }
    Ok((identifier, scripts))
}

/// Make an uploaded configuration available in `<cache>/<cid>/`: `.identifier` (`states/<ST>/<County>`), the files
/// under that folder, and `.complete` once every file is checked. A configuration checked before is not read again.
pub fn load(cid: &str, source: &Source) -> Result<(), Fail> {
    let dir = source.cache.join(cid);
    let complete = dir.join(".complete");
    if complete.exists() {
        return Ok(());
    }
    if source.offline {
        return Err(format!("configuration {cid} is not cached and --offline is set").into());
    }
    let gateway = source.gateway.trim_end_matches('/');
    let block = get(&format!("{gateway}/ipfs/{cid}?format=raw"), "application/vnd.ipld.raw")?;
    let (identifier, scripts) = parse(cid, &block)?;
    let mut files = BTreeMap::new();
    for (file, path) in &scripts {
        let bytes = get(&format!("{gateway}/ipfs/{file}"), "application/octet-stream")?;
        let found = crate::unixfs::cid(bytes.as_slice())?.to_string();
        if found != *file {
            return Err(format!("configuration {cid}: {path} has CID {found}, expected {file}").into());
        }
        files.insert(path.clone(), bytes);
    }
    let staging = tempfile::Builder::new()
        .prefix(".loading-")
        .tempdir_in({
            std::fs::create_dir_all(&source.cache).map_err(|error| format!("cannot make {}: {error}", source.cache.display()))?;
            &source.cache
        })
        .map_err(|error| format!("cannot write in {}: {error}", source.cache.display()))?;
    let root = staging.path().join(&identifier);
    for (path, bytes) in &files {
        let target = root.join(path);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(target, bytes)?;
    }
    std::fs::write(staging.path().join(".identifier"), &identifier)?;
    std::fs::write(staging.path().join(".complete"), cid)?;
    let staged = staging.keep();
    if std::fs::rename(&staged, &dir).is_err() && !complete.exists() {
        return Err(format!("cannot keep configuration {cid} in {}", dir.display()).into());
    }
    let _ = std::fs::remove_dir_all(&staged);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn computes_the_lexicon_test_vector() {
        // tests/fixtures/upload-merkle-cid.json in elephant-xyz/lexicon: the record "configuration".
        let properties = json!({
            "configuration_identifier": "states/FL/Lee",
            "configuration_date": "2026-12-23T15:00:00Z",
            "description": "Lee County prepare and transform"
        });
        let scripts = [
            (
                "bafkreidjbwl7ktrnz5uvgdwmhpvacrps2dtuzbdiebrpmvthd6eainzsbm".to_string(),
                "transforms/county/handler.js".to_string(),
            ),
            (
                "bafkreieprgp6e5lv6osabvtrhds7azo7sx6wlcgbuw4xuyzp66a4ivnhvu".to_string(),
                "sources/lee/prepare/handler.js".to_string(),
            ),
        ];
        let properties = properties.as_object().unwrap();
        assert_eq!(merkle(properties, &scripts).unwrap(), "bafkreifdpr7weqvjsxuyntqxd6u27rdzrepdmljjc6x6hkts3hfitqefji");
        let mut null = properties.clone();
        null.insert("description".into(), Value::Null);
        let mut absent = properties.clone();
        absent.remove("description");
        assert_eq!(merkle(&null, &scripts), merkle(&absent, &scripts));
        assert!(merkle(properties, &[scripts[0].clone(), scripts[0].clone()]).is_err());
        assert!(merkle(properties, &[]).is_err());
    }

    #[test]
    fn accepts_only_lexicon_paths_and_identifiers() {
        for path in ["manifest.yaml", "transforms/county/handler.js", "a", "a-b_c.d/e"] {
            assert!(valid_path(path), "{path}");
        }
        for path in ["", "/a", "a/", "a//b", "../a", "a/../b", "./a", ".hidden", "a\\b", "é.js", "a b"] {
            assert!(!valid_path(path), "{path}");
        }
        assert!(valid_identifier("states/FL/Lee"));
        assert!(valid_identifier("states/CA/San_Diego"));
        assert!(!valid_identifier("states/fl/Lee"));
        assert!(!valid_identifier("Lee"));
    }
}
