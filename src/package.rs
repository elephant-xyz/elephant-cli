//! `package`: single-process strict-sandbox transform -> validate -> packed hash -> CAR self-check.
//! A data group too big for one packed block stays linked, one block per file, as `hash` writes it.
//!
//! Produces exactly three deterministic artifacts inside `--output-dir` ONLY when
//! every stage succeeds: `property.car`, `hashed.zip`, and `hash-results.csv`.

use crate::canonical::{canonical, stringify};
use crate::capture::{self, SOURCE_LINK};
use crate::cids;
use crate::county;
use crate::hash;
use crate::js::{self, Deadline, StrictSandbox};
use crate::ledger;
use crate::lexicon::Group;
use crate::property::{self, Property, Work};
use crate::report::{Report, Row};
use crate::schemas::Schemas;
use crate::transform::{self, stem};
use crate::validate::{self, Shared};
use crate::{Done, Fail};
use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, LazyLock, Mutex};
use std::time::{Duration, Instant};

pub const DEFAULT_TIMEOUT_MS: u64 = 15_000;
const OUTPUT_BUFFER_CAP: usize = 64 * 1024;
const MAX_CALL_ARG_BYTES: usize = 4 * 1024 * 1024;
/// Default ceiling on the files a handler may write (`--max-output-files`). It bounds per-file work;
/// the 16 MiB output cap bounds the bytes. A real parcel of 60,036 files (Fulton 14 007800070969, 8,892
/// sales and 11,116 deeds) gives a 27.4 MB `hashed.zip`.
pub const DEFAULT_MAX_OUTPUT_FILES: usize = 100_000;
/// Highest value `--max-output-files` accepts; the 16 MiB output size cap binds before it.
pub const MAX_OUTPUT_FILES_CEILING: usize = 1_000_000;
const MAX_OUTPUT_TOTAL_BYTES: usize = 16 * 1024 * 1024;
/// The largest block `package` emits. Kubo's `dag/import`, which `upload` calls, refuses a block over
/// 2 MiB, and bitswap peers need not accept one. A linked data-group root that would pass it (about
/// 30,000 relationships) is split by `hash` (see `split`); one entity can still pass it.
pub const MAX_BLOCK_BYTES: usize = 2 * 1024 * 1024;
const MAX_OUTPUT_NAME_LEN: usize = 128;
const MAX_FINDINGS: usize = 50;
const MAX_HANDLER_BYTES: u64 = 16 * 1024 * 1024;
const WATCHDOG_GRACE: Duration = Duration::from_millis(250);
const RESERVED_OUTPUTS: [&str; 3] = ["address", "parcel", "address_has_parcel"];
const ARTIFACTS: [&str; 3] = ["property.car", "hashed.zip", "hash-results.csv"];

static TEMP_PATH_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"/(?:private/)?(?:tmp|var/folders)/[^\s'`,:)\x22]+").expect("valid temp path regex"));

pub enum Input<'a> {
    Zip(&'a Path),
    Dir(&'a Path),
}

pub struct Options<'a> {
    pub input: Input<'a>,
    pub handler: &'a Path,
    pub data_group: &'a str,
    pub output_dir: &'a Path,
    pub timeout_ms: u64,
    pub max_output_files: usize,
    /// Largest block allowed in the outputs; `MAX_BLOCK_BYTES` outside tests.
    pub max_block_bytes: usize,
    pub json_output: bool,
    /// `--property-seed`: an input with no address.json gets the Seed without an address (property_has_parcel
    /// from its property.json). Off by default: then address.json is required, as before.
    pub property_seed: bool,
    pub seed_evidence: Option<&'a Path>,
    /// `--embed-captures`: host-stage every capture from captures.json as a `source_document` entity
    /// (identity when `<= 4 KiB`, deterministic gzip+base64 otherwise) and auto-link unlinked captures
    /// via `source_http_request_has_source_document`.
    pub embed_captures: bool,
    /// `--record-work`: what the handler's `map` calls read goes into the work ledger of its capture's
    /// `source_document` (see `ledgers`). Needs `embed_captures`. Off: `map` only reads.
    pub record_work: bool,
}

#[derive(Clone, Copy)]
pub enum ErrorKind {
    InvalidInput,
    Timeout,
    Script,
    Validation,
    Hash,
    EmptyGroup,
    BlockTooLarge,
}

impl ErrorKind {
    fn as_str(self) -> &'static str {
        match self {
            ErrorKind::InvalidInput => "invalid_input",
            ErrorKind::Timeout => "timeout",
            ErrorKind::Script => "script",
            ErrorKind::Validation => "validation",
            ErrorKind::Hash => "hash",
            ErrorKind::EmptyGroup => "empty_group",
            ErrorKind::BlockTooLarge => "block_too_large",
        }
    }
}

/// The identity portion of a Seed. Its root links `relation` ({from: `entity`, to: `parcel`}), where the entity
/// is the address (`address_has_parcel`) or, for a property with no address, the property (`property_has_parcel`).
fn seed_root(entity: &Value, parcel: &Value, relation: &str) -> Value {
    let relation_cid = cid_of_value(&json!({ "from": { "/": cid_of_value(entity) }, "to": { "/": cid_of_value(parcel) } }));
    json!({ "label": "Seed", "relationships": { relation: { "/": relation_cid } } })
}

#[cfg(test)]
fn seed_property_cid(entity: &Value, parcel: &Value, relation: &str) -> String {
    cid_of_value(&seed_root(entity, parcel, relation))
}

/// Only producer inputs can supply the Seed. The handler can change the target group independently.
fn seed_evidence(
    path: Option<&Path>,
    identity: &str,
    request: Option<&Value>,
    captures: &Value,
    first: Option<&[u8]>,
) -> Result<(Value, bool), String> {
    if let Some(path) = path {
        match std::fs::symlink_metadata(path) {
            Ok(metadata) => {
                if !metadata.is_file() || metadata.len() > (2 * MAX_BLOCK_BYTES + 1024) as u64 {
                    return Err("Invalid Seed evidence file type or size".to_string());
                }
                let bytes = std::fs::read(path).map_err(|error| format!("Cannot read Seed evidence: {error}"))?;
                let saved: Value = serde_json::from_slice(&bytes).map_err(|error| format!("Invalid Seed evidence: {error}"))?;
                if saved["identity_cid"] != identity || !saved["request"].is_object() || !saved["document"].is_object() {
                    return Err("Seed evidence must contain a request and document for this property".to_string());
                }
                return Ok((saved, false));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("Cannot access Seed evidence: {error}")),
        }
    }
    let request = match request {
        Some(request) => request.clone(),
        None => capture::source_request_from_url(
            captures["sourceUrl"].as_str().ok_or("Seed needs source_http_request.json or captures.json sourceUrl")?,
        )?,
    };
    let bytes = first.ok_or("Cannot read first capture: it was not staged")?;
    let document: Value = serde_json::from_slice(bytes).map_err(|error| format!("Invalid staged capture: {error}"))?;
    Ok((json!({"identity_cid":identity, "request":request, "document":document}), path.is_some()))
}

fn link(name: &str) -> Value {
    json!({ "/": format!("./{name}") })
}

fn save_compact(files: &mut BTreeMap<String, Vec<u8>>, name: String, value: &Value) {
    files.insert(name, stringify(value).into_bytes());
}

/// What a handler has written: the data group's files, held in memory, and what names them.
struct Outputs<'a> {
    reserved: &'a HashSet<String>,
    max_files: usize,
    files: BTreeMap<String, Vec<u8>>,
    written: HashSet<String>,
    entities: HashSet<String>,
    relations: Vec<(String, Vec<String>)>,
    /// Bytes written, against `MAX_OUTPUT_TOTAL_BYTES`.
    bytes: usize,
}

impl Outputs<'_> {
    fn claim(&self, candidate: &str) -> Result<(), String> {
        if candidate.len() > MAX_OUTPUT_NAME_LEN {
            return Err(format!("Output name exceeds maximum length ({MAX_OUTPUT_NAME_LEN} bytes)"));
        }
        if self.reserved.contains(candidate) {
            return Err(format!("Reserved output name: {candidate}"));
        }
        if !stem(candidate) {
            return Err(format!("Invalid output name \"{candidate}\". Output names must be snake_case stems."));
        }
        if self.written.contains(candidate) {
            return Err(format!("Duplicate output name: {candidate}"));
        }
        Ok(())
    }

    fn counted(&self) -> Result<(), String> {
        match self.written.len() >= self.max_files {
            true => Err(format!("Output file count limit exceeded ({})", self.max_files)),
            false => Ok(()),
        }
    }

    fn put(&mut self, name: &str, serialized: String) -> Result<(), String> {
        if self.bytes.saturating_add(serialized.len()) > MAX_OUTPUT_TOTAL_BYTES {
            return Err(format!("Output size limit exceeded ({MAX_OUTPUT_TOTAL_BYTES} bytes)"));
        }
        self.bytes += serialized.len();
        self.files.insert(format!("{name}.json"), serialized.into_bytes());
        self.written.insert(name.to_string());
        Ok(())
    }

    /// `writeJson(name, value)`.
    fn entity(&mut self, name: String, value: Value) -> Result<(), String> {
        self.counted()?;
        self.claim(&name)?;
        if !value.is_object() {
            return Err("writeJson value must be a JSON object".to_string());
        }
        self.put(&name, stringify(&value))?;
        self.entities.insert(name);
        Ok(())
    }

    /// `writeRelationship({ type, name, from, to })`.
    fn relationship(&mut self, name: String, kind: String, from: &str, to: &str) -> Result<(), String> {
        self.counted()?;
        self.claim(&name)?;
        if kind.len() > MAX_OUTPUT_NAME_LEN {
            return Err(format!("Relationship type exceeds maximum length ({MAX_OUTPUT_NAME_LEN} bytes)"));
        }
        if !self.entities.contains(from) {
            return Err(format!("Unknown relationship source: {from}"));
        }
        if !self.entities.contains(to) {
            return Err(format!("Unknown relationship target: {to}"));
        }
        let body = json!({ "from": link(&format!("{from}.json")), "to": link(&format!("{to}.json")) });
        self.put(&name, stringify(&body))?;
        let file = format!("{name}.json");
        match self.relations.iter_mut().find(|(known, _)| *known == kind) {
            Some((_, files)) => files.push(file),
            None => self.relations.push((kind, vec![file])),
        }
        Ok(())
    }
}

/// The strip records Transform's handler wrapper writes: `strip_work_<stage>_<n>`, `{ stage, source_units }`.
static STRIP: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^strip_work_(extracted|retained)_[0-9]+$").expect("valid strip regex"));

/// One work ledger per source document with work: what `map` read from it (`mapped`, `[capture, path, field, entity,
/// class]`) and the strip records the handler wrote for it, linked by `work_has_source_document`. The strip records
/// are the handler's intermediates: they always leave the outputs, `--record-work` or not. Each ledger links to its
/// document by `work_has_source_document`, and every entity mapped to it by `<class>_has_work`. A ledger names an
/// entity by the CID of its file as written, which hashing keeps: `validate` takes an `ipfs_url` only as `ipfs://` or
/// a `./` file a package cannot hold.
fn ledgers(outputs: &mut Outputs<'_>, documents: &BTreeMap<String, String>, mapped: &[[String; 5]]) -> Result<(), String> {
    let read = |files: &BTreeMap<String, Vec<u8>>, name: &str| -> Option<Value> {
        serde_json::from_slice(files.get(&format!("{name}.json"))?).ok()
    };
    let stem = |value: &Value| -> Option<String> {
        Some(crate::canonical::link(value)?.strip_prefix("./")?.strip_suffix(".json")?.to_string())
    };
    // By document: what its ledger holds, and the entity each (class, CID) in it stands for.
    type Owners = BTreeMap<(String, String), String>;
    let mut works: BTreeMap<String, (ledger::Decoded, Owners)> = BTreeMap::new();
    let mut dropped: Vec<(String, String)> = Vec::new();
    let kind = "work_has_source_document";
    for file in outputs.relations.iter().filter(|(known, _)| known == kind).flat_map(|(_, files)| files) {
        let relation = outputs.files.get(file).and_then(|bytes| serde_json::from_slice::<Value>(bytes).ok());
        let (Some(work), Some(document)) =
            relation.map_or((None, None), |relation| (stem(&relation["from"]), stem(&relation["to"])))
        else {
            continue;
        };
        let Some(stage) = STRIP.captures(&work).and_then(|found| found.get(1)).map(|stage| stage.as_str().to_string()) else {
            continue;
        };
        let record = read(&outputs.files, &work).unwrap_or_default();
        let paths = serde_json::from_value::<Vec<String>>(record["source_units"].clone())
            .ok()
            .filter(|_| record.as_object().is_some_and(|fields| fields.len() == 2) && record["stage"] == stage.as_str())
            .ok_or(format!("{work} is not {{ stage: '{stage}', source_units: [<path>, ...] }}"))?;
        let (held, _) = works.entry(document).or_default();
        match stage.as_str() {
            "extracted" => held.extracted.extend(paths),
            _ => held.retained.extend(paths),
        }
        dropped.push((file.clone(), work));
    }
    for (file, work) in &dropped {
        for name in [file.clone(), format!("{work}.json")] {
            if let Some(bytes) = outputs.files.remove(&name) {
                outputs.bytes = outputs.bytes.saturating_sub(bytes.len());
            }
            outputs.written.remove(name.trim_end_matches(".json"));
        }
        outputs.entities.remove(work);
    }
    let files = &outputs.files;
    outputs.relations.retain_mut(|(_, known)| {
        known.retain(|file| files.contains_key(file));
        !known.is_empty()
    });
    if let Some(left) = outputs.entities.iter().filter(|name| STRIP.is_match(name)).min() {
        return Err(format!("{left} links to no source_document by work_has_source_document"));
    }

    let mut cids: HashMap<&str, String> = HashMap::new();
    for [capture, path, field, entity, class] in mapped {
        let document = documents.get(capture).ok_or(format!("map read {capture}, which has no source_document"))?;
        let cid = match cids.get(entity.as_str()) {
            Some(cid) => cid.clone(),
            None => {
                let value = read(&outputs.files, entity).filter(|_| outputs.entities.contains(entity));
                let cid = cid_of_value(&value.ok_or(format!("Unknown relationship source: {entity}"))?);
                cids.insert(entity, cid.clone());
                cid
            }
        };
        let (held, owners) = works.entry(document.clone()).or_default();
        held.maps.insert((class.clone(), cid.clone(), path.clone(), field.clone()));
        owners.entry((class.clone(), cid)).or_insert_with(|| entity.clone());
    }

    for (at, (document, (held, owners))) in works.iter().enumerate() {
        let cid = cid_of_value(&read(&outputs.files, document).ok_or(format!("Unknown relationship target: {document}"))?);
        let named = |error: String| format!("The work ledger of {document}: {error}");
        let value = ledger::encode(held, &cid).map_err(named)?;
        // As `validate` reads back the CAR: a ledger that does not give back what it was made of is not written.
        if ledger::decode(&value).map_err(named)? != *held {
            return Err(format!("The work ledger of {document} does not read back to what it was made of"));
        }
        let work = format!("work_ledger_{}", at + 1);
        outputs.entity(work.clone(), value)?;
        outputs.relationship(format!("{work}_has_source_document"), kind.to_string(), &work, document)?;
        for (from, ((class, _), entity)) in owners.iter().enumerate() {
            outputs.relationship(format!("{class}_has_{work}_{}", from + 1), format!("{class}_has_work"), entity, &work)?;
        }
    }
    Ok(())
}

fn cid_of_value(value: &Value) -> String {
    let text = canonical(value);
    cids::of_json(value, &text).to_string()
}

/// Remove scratch/temp directory paths from any user-visible string.
fn sanitize(text: &str, work_dir: Option<&Path>) -> String {
    let mut cleaned = text.to_string();
    if let Some(dir) = work_dir {
        let base = dir.to_string_lossy();
        for suffix in ["/data/", "/out/", "/", ""] {
            let needle = format!("{base}{suffix}");
            if !needle.is_empty() {
                cleaned = cleaned.replace(&needle, "");
            }
        }
    }
    // Run the full temp-path regex BEFORE stripping `std::env::temp_dir()`, so
    // `/tmp/elephant-package-.../out/property.car` is redacted as `<temp>` rather
    // than leaving `elephant-package-...` behind when `work_dir` is None.
    cleaned = TEMP_PATH_RE.replace_all(&cleaned, "<temp>").into_owned();
    let tmp = std::env::temp_dir();
    let tmp_str = tmp.to_string_lossy();
    if !tmp_str.is_empty() {
        let with_slash = if tmp_str.ends_with('/') { tmp_str.into_owned() } else { format!("{tmp_str}/") };
        cleaned = cleaned.replace(&with_slash, "");
    }
    let trimmed = cleaned.trim();
    if trimmed.len() <= 1024 {
        return trimmed.to_string();
    }
    let mut end = 1024;
    while end > 0 && !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &trimmed[..end])
}

/// Sanitize an error message for `package` output, stripping temp paths and bounding length.
pub fn sanitize_error(text: &str) -> String {
    sanitize(text, None)
}

fn fail_done(
    kind: ErrorKind,
    message: String,
    rows: Vec<Row>,
    fallback_property: Option<(&str, &str)>,
    work_dir: Option<&Path>,
) -> Done {
    let message = sanitize(&message, work_dir);
    let total_findings = rows.len();
    let listed: Vec<Value> = rows
        .into_iter()
        .take(MAX_FINDINGS)
        .map(|row| {
            let property_cid = match fallback_property {
                Some((fallback, dir_name)) if row.property.is_empty() || row.property == dir_name => fallback.to_string(),
                _ => row.property,
            };
            json!({
                "property_cid": sanitize(&property_cid, work_dir),
                "data_group_cid": sanitize(&row.group, work_dir),
                "file_path": sanitize(&row.file, work_dir),
                "error_path": sanitize(&row.path, work_dir),
                "error_message": sanitize(&row.message, work_dir),
            })
        })
        .collect();
    let mut doc = Map::new();
    doc.insert("schema_version".to_string(), json!(1));
    doc.insert("ok".to_string(), json!(false));
    doc.insert("error_kind".to_string(), json!(kind.as_str()));
    doc.insert("message".to_string(), json!(message));
    doc.insert("findings".to_string(), Value::Array(listed));
    doc.insert("total_findings".to_string(), json!(total_findings));
    let text = format!("Package failed ({}): {message}\n", kind.as_str());
    Done { json: Value::Object(doc), text, passed: false }
}

/// The blocks over `limit` bytes, largest first: CID and size.
fn oversize_blocks(blocks: &BTreeMap<String, Vec<u8>>, limit: usize) -> Vec<(String, usize)> {
    let mut over: Vec<(String, usize)> =
        blocks.iter().filter(|(_, bytes)| bytes.len() > limit).map(|(cid, bytes)| (cid.clone(), bytes.len())).collect();
    over.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    over
}

fn read_handler_source(path: &Path) -> Result<String, Fail> {
    let meta = std::fs::metadata(path).map_err(|error| format!("cannot read handler {}: {error}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("handler {} is not a regular file", path.display()).into());
    }
    let mut file = File::open(path).map_err(|error| format!("cannot read handler {}: {error}", path.display()))?;
    let buf = property::read_bounded(&mut file, MAX_HANDLER_BYTES, &format!("handler {}", path.display()))?;
    String::from_utf8(buf).map_err(|error| format!("handler {} is not valid UTF-8: {error}", path.display()).into())
}

fn parse_required_object(files: &BTreeMap<String, Vec<u8>>, name: &str) -> Result<Value, String> {
    let Some(bytes) = files.get(name) else {
        return Err(format!("Missing required input file: {name}"));
    };
    let parsed: Value = serde_json::from_slice(bytes).map_err(|error| format!("{name} is not valid JSON: {error}"))?;
    if !parsed.is_object() {
        return Err(format!("{name} must be a JSON object"));
    }
    Ok(parsed)
}

/// OS-released exclusive advisory lock (`flock` on Unix) held directly on the open
/// `--output-dir` directory descriptor. Serializes concurrent `package` processes
/// targeting the same destination regardless of `TMPDIR`, creates zero lock files on
/// disk, and is released automatically by the OS kernel if a writer terminates.
struct OutputLock(
    #[cfg(unix)]
    #[allow(dead_code)]
    File,
);

#[cfg(unix)]
extern "C" {
    fn flock(fd: std::ffi::c_int, operation: std::ffi::c_int) -> std::ffi::c_int;
}

#[cfg(unix)]
const OUTPUT_LOCK_TIMEOUT: Duration = Duration::from_secs(2);

impl OutputLock {
    fn acquire(output_dir: &Path, work_dir: Option<&Path>) -> Result<OutputLock, Fail> {
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            let dir = File::open(output_dir)
                .map_err(|error| sanitize(&format!("cannot open output directory for locking: {error}"), work_dir))?;
            let meta = dir
                .metadata()
                .map_err(|error| sanitize(&format!("cannot stat output directory for locking: {error}"), work_dir))?;
            if !meta.is_dir() {
                return Err("output path is not a directory".into());
            }
            // `LOCK_EX` (2) and `LOCK_NB` (4) are identical across macOS, BSD, and Linux (x86_64 & aarch64).
            const LOCK_EX: std::ffi::c_int = 2;
            const LOCK_NB: std::ffi::c_int = 4;
            let deadline = Instant::now() + OUTPUT_LOCK_TIMEOUT;
            loop {
                // SAFETY: `dir.as_raw_fd()` is a valid open directory descriptor owned by `dir`.
                let rc = unsafe { flock(dir.as_raw_fd(), LOCK_EX | LOCK_NB) };
                if rc == 0 {
                    break;
                }
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                if err.kind() == std::io::ErrorKind::WouldBlock {
                    if Instant::now() >= deadline {
                        return Err("timed out waiting for output directory lock".into());
                    }
                    std::thread::sleep(Duration::from_millis(10));
                    continue;
                }
                return Err(sanitize(&format!("cannot lock output directory: {err}"), work_dir).into());
            }
            Ok(OutputLock(dir))
        }
        #[cfg(not(unix))]
        {
            let _ = work_dir;
            if !output_dir.is_dir() {
                return Err("output path is not a directory".into());
            }
            Ok(OutputLock())
        }
    }
}

fn same_path_or_inode(a: &Path, b: &Path) -> bool {
    #[cfg(unix)]
    if let (Ok(ma), Ok(mb)) = (std::fs::symlink_metadata(a), std::fs::symlink_metadata(b)) {
        use std::os::unix::fs::MetadataExt;
        if ma.dev() == mb.dev() && ma.ino() == mb.ino() {
            return true;
        }
    }
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => matches!((std::path::absolute(a), std::path::absolute(b)), (Ok(pa), Ok(pb)) if pa == pb),
    }
}

/// Resolve a path left-to-right for directory-overlap checks: canonicalizes every
/// existing prefix and collapses `.` / `..` segments even across not-yet-existing
/// parents (such as `missing/../prepared/out`).
fn resolve_for_overlap(path: &Path) -> Option<PathBuf> {
    let abs = std::path::absolute(path).ok()?;
    let mut resolved = PathBuf::new();
    for component in abs.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if let Ok(canon) = std::fs::canonicalize(&resolved) {
                    resolved = canon;
                }
                resolved.pop();
            }
            other => {
                resolved.push(other.as_os_str());
                if let Ok(canon) = std::fs::canonicalize(&resolved) {
                    resolved = canon;
                }
            }
        }
    }
    Some(resolved)
}

/// Refuse to proceed if `--output-dir` overlaps `--input-dir` or if any supplied input
/// or handler path collides with one of the three output artifact paths inside `--output-dir`,
/// so stale cleanup can never delete caller inputs or handlers.
fn check_output_collisions(options: &Options<'_>) -> Result<(), Fail> {
    let input_path = match options.input {
        Input::Zip(path) | Input::Dir(path) => path,
    };
    if let Input::Dir(input_dir) = options.input {
        if same_path_or_inode(options.output_dir, input_dir) {
            return Err("output directory must not overlap input directory".into());
        }
        if let (Some(out_path), Some(in_path)) = (resolve_for_overlap(options.output_dir), resolve_for_overlap(input_dir)) {
            if out_path.starts_with(&in_path) {
                return Err("output directory must not be inside input directory".into());
            }
        }
    }
    for name in ARTIFACTS {
        let target = options.output_dir.join(name);
        if options.seed_evidence.is_some_and(|path| same_path_or_inode(&target, path)) {
            return Err(format!("Seed evidence path collides with output artifact {name}").into());
        }
        if same_path_or_inode(&target, input_path) {
            return Err(format!("input path collides with output artifact {name}").into());
        }
        if same_path_or_inode(&target, options.handler) {
            return Err(format!("handler path collides with output artifact {name}").into());
        }
    }
    Ok(())
}

/// Remove stale artifacts from a reused `--output-dir` so a failed run never leaves
/// previous outputs behind. Only removes regular files; propagates removal errors.
fn clear_stale_artifacts(output_dir: &Path) -> Result<(), Fail> {
    if !output_dir.is_dir() {
        return Ok(());
    }
    let _lock = OutputLock::acquire(output_dir, None)?;
    for name in ARTIFACTS {
        let target = output_dir.join(name);
        if std::fs::symlink_metadata(&target).is_ok_and(|meta| meta.file_type().is_file()) {
            std::fs::remove_file(&target)
                .map_err(|error| sanitize(&format!("cannot remove stale artifact {name}: {error}"), None))?;
        }
    }
    Ok(())
}

/// Publish all three artifacts into `output_dir` as a consistent, serialized set:
/// 1. Acquire OS-released exclusive lock for `output_dir`.
/// 2. Pre-check that no destination path is a directory or symlink.
/// 3. Exclusively create unique hidden `.tmp` files (`create_new(true)`) and copy via file handles.
/// 4. Rename all three into place; remove only files created by this invocation if any step fails.
fn publish_artifacts(staged_out: &Path, output_dir: &Path, work_dir: &Path) -> Result<(), Fail> {
    std::fs::create_dir_all(output_dir)
        .map_err(|error| sanitize(&format!("cannot create output directory: {error}"), Some(work_dir)))?;
    let _lock = OutputLock::acquire(output_dir, Some(work_dir))?;
    for name in ARTIFACTS {
        let dst = output_dir.join(name);
        if let Ok(meta) = std::fs::symlink_metadata(&dst) {
            if meta.file_type().is_symlink() || meta.is_dir() {
                return Err(format!("output path {name} already exists and is not a regular file").into());
            }
        }
    }
    let pid = std::process::id();
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos();
    let mut created_temps: Vec<(&str, std::path::PathBuf)> = Vec::with_capacity(ARTIFACTS.len());
    let cleanup = |temps: &[(&str, std::path::PathBuf)]| {
        for (_, temp) in temps {
            let _ = std::fs::remove_file(temp);
        }
    };
    for name in ARTIFACTS {
        let temp_path = output_dir.join(format!(".{name}.tmp-{pid}-{stamp:x}"));
        let mut dst_file = match std::fs::OpenOptions::new().write(true).create_new(true).open(&temp_path) {
            Ok(file) => file,
            Err(error) => {
                cleanup(&created_temps);
                return Err(sanitize(&format!("cannot create staging file for {name}: {error}"), Some(work_dir)).into());
            }
        };
        created_temps.push((name, temp_path));
        let mut src_file = match File::open(staged_out.join(name)) {
            Ok(file) => file,
            Err(error) => {
                cleanup(&created_temps);
                return Err(sanitize(&format!("cannot read staged {name}: {error}"), Some(work_dir)).into());
            }
        };
        if let Err(error) = std::io::copy(&mut src_file, &mut dst_file) {
            drop(dst_file);
            cleanup(&created_temps);
            return Err(sanitize(&format!("cannot stage output {name}: {error}"), Some(work_dir)).into());
        }
    }
    let mut published = Vec::new();
    for (name, temp) in &created_temps {
        let dst = output_dir.join(name);
        if let Err(error) = std::fs::rename(temp, &dst) {
            cleanup(&created_temps);
            for done in published {
                let _ = std::fs::remove_file(done);
            }
            return Err(sanitize(&format!("cannot publish output {name}: {error}"), Some(work_dir)).into());
        }
        published.push(dst);
    }
    Ok(())
}

/// Run the full single-process `package` pipeline.
/// Returns `Ok(PackageDone)` for exit 0 (`passed: true`) and typed exit 1 (`passed: false`),
/// and `Err(Fail)` for exit 2 (unexpected runtime, schema cache/network, or I/O errors),
/// sanitized so temp/scratch paths never leak on exit 2 either.
pub fn run(options: &Options<'_>, schemas: &mut Schemas) -> Result<Done, Fail> {
    let mut work_dir: Option<PathBuf> = None;
    run_inner(options, schemas, &mut work_dir).map_err(|error| sanitize(&error.to_string(), work_dir.as_deref()).into())
}

fn run_inner(options: &Options<'_>, schemas: &mut Schemas, active_work: &mut Option<PathBuf>) -> Result<Done, Fail> {
    // Refuse to delete caller inputs/handler if they collide with output artifact paths.
    check_output_collisions(options)?;
    // Clear any stale artifacts from a reused --output-dir before running checks.
    clear_stale_artifacts(options.output_dir)?;

    if options.data_group.trim().is_empty() {
        return Ok(fail_done(ErrorKind::InvalidInput, "--data-group must not be empty".to_string(), Vec::new(), None, None));
    }

    // 1. Read handler source from disk (IO errors -> exit 2).
    let handler_source = read_handler_source(options.handler)?;

    // 2. Safely load input ZIP or input directory into bounded in-memory map.
    let loaded_input = match options.input {
        Input::Zip(path) => property::read_input_zip(path)?,
        Input::Dir(path) => property::read_input_dir(path)?,
    };
    let input_files = match loaded_input {
        Ok(files) => files,
        Err(reason) => return Ok(fail_done(ErrorKind::InvalidInput, reason, Vec::new(), None, None)),
    };

    // 3. Parse and validate mandatory input files before running the handler.
    let captures = match parse_required_object(&input_files, "captures.json") {
        Ok(value) => value,
        Err(reason) => return Ok(fail_done(ErrorKind::InvalidInput, reason, Vec::new(), None, None)),
    };
    if !captures.get("captures").is_some_and(Value::is_array) {
        return Ok(fail_done(
            ErrorKind::InvalidInput,
            "captures.json must contain a \"captures\" array".to_string(),
            Vec::new(),
            None,
            None,
        ));
    }
    // A Mortgage input with neither address.json nor parcel.json is Seedless (a loan secured by an address no parcel
    // is known for): no Seed is staged, the handler gets `input.address` and `input.parcel` as null, and the group is
    // keyed by its own root CID. Every other input needs the Seed files, as before.
    let seedless = options.data_group == "Mortgage"
        && !options.property_seed
        && !input_files.contains_key("address.json")
        && !input_files.contains_key("parcel.json");
    if seedless && options.seed_evidence.is_some() {
        return Ok(fail_done(
            ErrorKind::InvalidInput,
            "--seed-evidence needs a Seed; a Mortgage input with no address.json or parcel.json has none".to_string(),
            Vec::new(),
            None,
            None,
        ));
    }
    // The Seed is the address and the parcel. With --property-seed, an input with no address.json gets the Seed
    // the lexicon allows without an address (property_has_parcel): its property.json and the parcel.
    let seed_property = if options.property_seed && !input_files.contains_key("address.json") {
        match parse_required_object(&input_files, "property.json") {
            Ok(value) => Some(value),
            Err(reason) => return Ok(fail_done(ErrorKind::InvalidInput, reason, Vec::new(), None, None)),
        }
    } else {
        None
    };
    let address = match &seed_property {
        Some(_) => Value::Null,
        None if seedless => Value::Null,
        None => match parse_required_object(&input_files, "address.json") {
            Ok(value) => value,
            Err(reason) => return Ok(fail_done(ErrorKind::InvalidInput, reason, Vec::new(), None, None)),
        },
    };
    let parcel = match seedless {
        true => Value::Null,
        false => match parse_required_object(&input_files, "parcel.json") {
            Ok(value) => value,
            Err(reason) => return Ok(fail_done(ErrorKind::InvalidInput, reason, Vec::new(), None, None)),
        },
    };
    let source_http_request = if input_files.contains_key("source_http_request.json") {
        match parse_required_object(&input_files, "source_http_request.json") {
            Ok(value) => Some(value),
            Err(reason) => return Ok(fail_done(ErrorKind::InvalidInput, reason, Vec::new(), None, None)),
        }
    } else {
        None
    };

    // 4. Resolve Seed and target data-group schemas (missing manifest/cache -> exit 2).
    let seed_cid = schemas
        .group("Seed")
        .map_err(|error| format!("Schema error: {error}"))?
        .ok_or("Schema not found for data group type: Seed")?;
    let group_cid = match schemas.group(options.data_group).map_err(|error| format!("Schema error: {error}"))? {
        Some(cid) => cid,
        None => {
            return Ok(fail_done(
                ErrorKind::InvalidInput,
                format!("Unknown data group label: {}", options.data_group),
                Vec::new(),
                None,
                None,
            ));
        }
    };
    if group_cid == seed_cid || options.data_group.eq_ignore_ascii_case("Seed") {
        return Ok(fail_done(
            ErrorKind::InvalidInput,
            "Data group label \"Seed\" is reserved".to_string(),
            Vec::new(),
            None,
            None,
        ));
    }
    let group_schema = schemas.get(&group_cid).map_err(|error| format!("Schema error: {error}"))?;

    // A Seedless input stages no Seed, so it does not need the Seed schema.
    let sourced_seed = match seedless {
        true => false,
        false => capture::requires_source(&schemas.get(&seed_cid).map_err(|error| format!("Schema error: {error}"))?),
    };
    if !sourced_seed && options.seed_evidence.is_some() {
        return Ok(fail_done(
            ErrorKind::InvalidInput,
            "--seed-evidence requires a Seed schema with mandatory sources".to_string(),
            Vec::new(),
            None,
            None,
        ));
    }

    // 5. Stage immutable Seed files in temp workspace BEFORE running the handler.
    let work = Work::new("package")?;
    let work_dir = work.0.clone();
    *active_work = Some(work_dir.clone());
    let data = work_dir.join("data");
    std::fs::create_dir_all(&data)?;
    // The data group's files, held in memory: a handler that records work writes tens of thousands of them, and
    // one file each (written, read back to validate and hash, then deleted) cost far more than the work itself.
    let mut files: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    // The Seed's first entity and its relationship to the parcel: the address (address_has_parcel), or the
    // property when the input has no address (property_has_parcel).
    let (seed_entity, seed_value, seed_relation) = match &seed_property {
        None => ("address", &address, "address_has_parcel"),
        Some(property) => ("property", property, "property_has_parcel"),
    };
    if !seedless {
        save_compact(&mut files, format!("{seed_entity}.json"), seed_value);
        save_compact(&mut files, "parcel.json".to_string(), &parcel);
        save_compact(
            &mut files,
            format!("{seed_relation}.json"),
            &json!({ "from": link(&format!("{seed_entity}.json")), "to": link("parcel.json") }),
        );
    }
    let mut seed = json!({ "label": "Seed", "relationships": { seed_relation: link(&format!("{seed_relation}.json")) } });
    let mut resolved_seed = seed_root(seed_value, &parcel, seed_relation);
    let mut new_evidence = None;

    // A Seedless input has no Seed files to protect: the handler names its own address, as `transform` lets it.
    let mut reserved: HashSet<String> = RESERVED_OUTPUTS
        .iter()
        .filter(|_| !seedless)
        .map(|name| (*name).to_string())
        .chain([seed_cid.clone(), group_cid.clone()])
        .collect();
    if seed_property.is_some() {
        reserved.extend(["property".to_string(), "property_has_parcel".to_string()]);
    }
    let mut entities: HashSet<String> = [seed_entity, "parcel"].into_iter().filter(|_| !seedless).map(str::to_string).collect();
    let staged_captures = if options.embed_captures || sourced_seed || capture::requires_source(&group_schema) {
        let staged = capture::stage_manifest(&captures, &mut files, &mut reserved, &mut entities, |raw_path| {
            let normalized =
                property::validate_entry_path(raw_path.as_bytes()).map_err(|_| format!("Invalid capture path: {raw_path}"))?;
            input_files
                .get(&normalized)
                .map(|bytes| std::borrow::Cow::Borrowed(bytes.as_slice()))
                .ok_or_else(|| format!("Invalid capture path: {raw_path}"))
        });
        match staged {
            Ok(staged) => Some(staged),
            Err(reason) => return Ok(fail_done(ErrorKind::InvalidInput, reason, Vec::new(), None, Some(&work_dir))),
        }
    } else {
        None
    };
    if sourced_seed {
        reserved.extend(["seed_request", "seed_document", "seed_source"].map(str::to_string));
        let first = staged_captures.as_ref().and_then(|staged| staged.stems.first()).ok_or("Seed requires a capture")?;
        let (evidence, save) = match seed_evidence(
            options.seed_evidence,
            &cid_of_value(&resolved_seed),
            source_http_request.as_ref(),
            &captures,
            files.get(&format!("{first}.json")).map(Vec::as_slice),
        ) {
            Ok(result) => result,
            Err(reason) => return Ok(fail_done(ErrorKind::InvalidInput, reason, Vec::new(), None, Some(&work_dir))),
        };
        save_compact(&mut files, "seed_request.json".to_string(), &evidence["request"]);
        save_compact(&mut files, "seed_document.json".to_string(), &evidence["document"]);
        save_compact(
            &mut files,
            "seed_source.json".to_string(),
            &json!({"from":link("seed_request.json"),"to":link("seed_document.json")}),
        );
        seed["relationships"][SOURCE_LINK] = json!([link("seed_source.json")]);
        let edge = json!({"from":{"/":cid_of_value(&evidence["request"])}, "to":{"/":cid_of_value(&evidence["document"])}});
        resolved_seed["relationships"][SOURCE_LINK] = json!([{"/":cid_of_value(&edge)}]);
        if save {
            new_evidence = Some(evidence);
        }
    }
    if !seedless {
        save_compact(&mut files, format!("{seed_cid}.json"), &seed);
    }
    // A Seedless group has no property CID: its findings leave it empty until the group is hashed.
    let seed_property_cid = match seedless {
        true => String::new(),
        false => cid_of_value(&resolved_seed),
    };
    // 6. Execute the handler with an immutable Seed and a hard timeout.
    let mut outputs = Outputs {
        reserved: &reserved,
        max_files: options.max_output_files,
        files,
        written: HashSet::new(),
        entities,
        relations: Vec::new(),
        bytes: 0,
    };
    let documents = staged_captures.as_ref().map(|staged| staged.by_name.clone()).unwrap_or_default();
    let mut mapped: Vec<[String; 5]> = Vec::new();
    let flag_timeout_ms = options.timeout_ms;
    let mut effective_timeout_ms = flag_timeout_ms;

    let mut bridge = |name: &str, mut arguments: Value| -> Result<Value, String> {
        let text = |at: usize| arguments[at].as_str().unwrap_or_default().to_string();
        match name {
            "limit" => {
                let asked = arguments[0].as_f64();
                if asked.is_some_and(|asked| !asked.is_finite() || asked.fract() != 0.0 || !(1.0..=600_000.0).contains(&asked))
                    || !(arguments[0].is_null() || asked.is_some())
                {
                    return Err("Transform v2 timeoutMs must be an integer between 1ms and 600000ms".to_string());
                }
                if let Some(asked) = asked {
                    effective_timeout_ms = flag_timeout_ms.min(asked as u64);
                }
                Ok(json!(effective_timeout_ms))
            }
            "input" => {
                let mut input = json!({
                    "address": address,
                    "parcel": parcel,
                    "captures": captures,
                });
                if let Some(source) = &source_http_request {
                    input["source_http_request"] = source.clone();
                }
                if let Some(property) = &seed_property {
                    input["property"] = property.clone();
                }
                if let Some(staged) = &staged_captures {
                    input["capture_documents"] = json!(staged.by_name);
                }
                Ok(input)
            }
            "readCapture" | "readCaptureBytes" => {
                let wanted = text(0);
                let listed = captures["captures"].as_array().into_iter().flatten();
                let found = listed.clone().find(|capture| capture["name"] == wanted.as_str());
                let raw_path =
                    found.and_then(|capture| capture["path"].as_str()).ok_or_else(|| format!("Unknown capture: {wanted}"))?;
                let normalized = property::validate_entry_path(raw_path.as_bytes())
                    .map_err(|_| format!("Invalid capture path: {raw_path}"))?;
                let bytes = input_files.get(&normalized).ok_or_else(|| format!("Invalid capture path: {raw_path}"))?;
                if name == "readCaptureBytes" {
                    return Ok(json!(cid::multibase::Base::Base64Pad.encode(bytes)));
                }
                Ok(json!(String::from_utf8_lossy(bytes)))
            }
            "writeJson" => {
                let output_name = arguments.get(0).and_then(Value::as_str).unwrap_or_default().to_string();
                let payload = arguments.as_array_mut().and_then(|items| items.get_mut(1)).map(Value::take).unwrap_or(Value::Null);
                outputs.entity(output_name, payload).map(|()| Value::Null)
            }
            "writeRelationship" => {
                let Some(obj) = arguments[0].as_object() else {
                    return Err("writeRelationship requires an object argument".to_string());
                };
                let field = |key: &str| obj.get(key).and_then(Value::as_str).unwrap_or_default().to_string();
                outputs.relationship(field("name"), field("type"), &field("from"), &field("to")).map(|()| Value::Null)
            }
            // What `map` remembered, in one call per chunk: each is `[capture, path, field, entity, class]`, for
            // the work ledgers written after the handler returns.
            "writeMapped" => {
                let records = serde_json::from_value::<Vec<[String; 5]>>(arguments[0].take());
                mapped.extend(records.map_err(|error| format!("writeMapped: {error}"))?);
                Ok(Value::Null)
            }
            "recordWork" => Ok(json!(options.record_work)),
            other => Err(format!("{other} is not part of the transform v2 API")),
        }
    };

    let watchdog_state = Arc::new((
        Mutex::new(Deadline {
            done: false,
            at: Instant::now() + Duration::from_millis(flag_timeout_ms),
            timeout_ms: flag_timeout_ms,
        }),
        Condvar::new(),
    ));
    let watchdog_thread = {
        let pair = watchdog_state.clone();
        let cleanup_dir = work_dir.clone();
        let json_output = options.json_output;
        std::thread::spawn(move || {
            let (lock, cvar) = &*pair;
            let mut guard = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            loop {
                if guard.done {
                    return;
                }
                let hard_at = guard.at + WATCHDOG_GRACE;
                let now = Instant::now();
                if now >= hard_at {
                    let ms = guard.timeout_ms;
                    drop(guard);
                    let _ = std::fs::remove_dir_all(&cleanup_dir);
                    let done = fail_done(
                        ErrorKind::Timeout,
                        format!("Handler timed out after {ms}ms"),
                        Vec::new(),
                        None,
                        Some(&cleanup_dir),
                    );
                    let mut stdout = std::io::stdout().lock();
                    if json_output {
                        let _ = writeln!(stdout, "{}", done.json);
                    } else {
                        let _ = write!(stdout, "{}", done.text);
                    }
                    let _ = stdout.flush();
                    std::process::exit(1);
                }
                let wait = hard_at.saturating_duration_since(now);
                let (next, _) = cvar.wait_timeout(guard, wait).unwrap_or_else(|poisoned| poisoned.into_inner());
                guard = next;
            }
        })
    };

    let sandbox = StrictSandbox {
        timeout: Duration::from_millis(flag_timeout_ms),
        output_cap: OUTPUT_BUFFER_CAP,
        call_arg_cap: MAX_CALL_ARG_BYTES,
        watchdog: Some(watchdog_state.clone()),
    };
    let ran = js::run_strict(&handler_source, transform::HANDLER, &sandbox, &mut bridge);
    {
        let (lock, cvar) = &*watchdog_state;
        let mut guard = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.done = true;
        cvar.notify_all();
    }
    let _ = watchdog_thread.join();

    if let Err(failed) = ran {
        if failed.timed_out {
            return Ok(fail_done(
                ErrorKind::Timeout,
                format!("Handler timed out after {effective_timeout_ms}ms"),
                Vec::new(),
                None,
                Some(&work_dir),
            ));
        }
        let reason = failed
            .error
            .as_deref()
            .and_then(|err| err.trim().lines().next())
            .filter(|line| !line.is_empty())
            .unwrap_or("Handler execution failed");
        return Ok(fail_done(
            ErrorKind::Script,
            reason.trim_start_matches("Error: ").to_string(),
            Vec::new(),
            None,
            Some(&work_dir),
        ));
    }

    if let Err(reason) = ledgers(&mut outputs, &documents, &mapped) {
        return Ok(fail_done(ErrorKind::Script, reason, Vec::new(), None, Some(&work_dir)));
    }
    let Outputs { mut files, mut written, mut entities, mut relations, .. } = outputs;

    // 7. Auto-link embedded captures, enforce non-empty data group, and build data-group root.
    if let Some(staged) = &staged_captures {
        if let Err(reason) = capture::autolink(
            staged,
            &mut files,
            options.data_group,
            &group_schema,
            &captures,
            source_http_request.as_ref(),
            &mut written,
            &mut entities,
            &mut relations,
        ) {
            return Ok(fail_done(ErrorKind::Validation, reason, Vec::new(), None, Some(&work_dir)));
        }
    }
    if relations.is_empty() {
        return Ok(fail_done(
            ErrorKind::EmptyGroup,
            format!("Handler emitted no relationships for data group \"{}\"", options.data_group),
            Vec::new(),
            None,
            Some(&work_dir),
        ));
    }
    let mut relationships = Map::new();
    let mut root_findings = Vec::new();
    for (kind, files) in relations {
        let declared = &group_schema["properties"]["relationships"]["properties"][&kind];
        if !declared.is_object() {
            root_findings.push(Row {
                property: seed_property_cid.clone(),
                group: group_cid.clone(),
                file: format!("{group_cid}.json"),
                path: format!("/relationships/{kind}"),
                message: format!("Relationship type \"{kind}\" is not valid for {}", options.data_group),
                value: String::new(),
            });
            continue;
        }
        let many = declared["type"] == "array"
            || declared["type"].as_array().is_some_and(|kinds| kinds.iter().any(|kind| kind == "array"));
        if !many && files.len() > 1 {
            root_findings.push(Row {
                property: seed_property_cid.clone(),
                group: group_cid.clone(),
                file: format!("{group_cid}.json"),
                path: format!("/relationships/{kind}"),
                message: format!("Relationship type \"{kind}\" only allows one relationship"),
                value: String::new(),
            });
            continue;
        }
        let links: Vec<Value> = files.iter().map(|file| link(file)).collect();
        relationships.insert(kind, if many { Value::Array(links) } else { links[0].clone() });
    }
    if !root_findings.is_empty() {
        let first = root_findings[0].message.clone();
        return Ok(fail_done(ErrorKind::Validation, first, root_findings, None, Some(&work_dir)));
    }
    save_compact(
        &mut files,
        format!("{group_cid}.json"),
        &json!({ "label": options.data_group, "relationships": relationships }),
    );

    // 8. Pre-compile both data-group schemas so missing offline schemas always exit 2.
    let shared = Shared::new(std::mem::replace(schemas, Schemas::new(None, true)));
    {
        let mut guard = shared.lock().expect("shared state");
        let Shared { lexicon, schemas: cached } = &mut *guard;
        for cid in [&seed_cid, &group_cid].into_iter().filter(|cid| !seedless || **cid == group_cid) {
            match &*lexicon.group(cid, cached) {
                Group::Missing(reason) | Group::Broken(reason) => {
                    return Err(format!("Schema error for {cid}: {reason}").into());
                }
                Group::Invalid => {
                    return Err(format!("Schema CID {cid} is not a valid data group schema").into());
                }
                Group::Ready { .. } => {}
            }
        }
    }

    // 9. Validate property files against lexicon.
    let opened = Property::staged(&data, files).map_err(|error| format!("Cannot open staged property: {error}"))?;
    let checked = validate::property(&opened, &shared).map_err(|error| format!("Property validation error: {error}"))?;
    if !checked.rows.is_empty() {
        let count = checked.rows.len();
        return Ok(fail_done(
            ErrorKind::Validation,
            format!("Property failed validation with {count} finding(s)"),
            checked.rows,
            Some((&seed_property_cid, &opened.name)),
            Some(&work_dir),
        ));
    }

    // 10. Hash property with packed=true. A data group `packed::pack` refuses (most often because its
    // packed block would pass 1 MiB) stays linked, one block per file, exactly as `hash` writes it.
    let hashed = match hash::property(&opened, &shared, true) {
        Ok(hashed) => hashed,
        Err(reason) => return Ok(fail_done(ErrorKind::Hash, reason, Vec::new(), None, Some(&work_dir))),
    };
    if !hashed.errors.is_empty() {
        let findings: Vec<Row> = hashed
            .errors
            .iter()
            .map(|(file, reason)| Row {
                property: hashed.cid.clone(),
                group: String::new(),
                file: file.clone(),
                path: "hash".to_string(),
                message: reason.clone(),
                value: String::new(),
            })
            .collect();
        return Ok(fail_done(
            ErrorKind::Hash,
            format!("Hashing failed with {} error(s)", hashed.errors.len()),
            findings,
            None,
            Some(&work_dir),
        ));
    }

    // 10b. Refuse a block IPFS would not take: most often the linked root of a data group with tens of
    // thousands of relationships, which lists them all.
    let oversize = oversize_blocks(&hashed.blocks, options.max_block_bytes);
    if let Some((largest, size)) = oversize.first() {
        let limit = options.max_block_bytes;
        let root = |cid: &str| hashed.groups.iter().find(|(_, root, _)| root == cid);
        let what = |cid: &str| match root(cid) {
            Some((group, _, _)) if *group == group_cid => format!("the root of the {} data group", options.data_group),
            Some(_) => "a data-group root".to_string(),
            None => "an entity or relationship".to_string(),
        };
        let findings: Vec<Row> = oversize
            .iter()
            .map(|(cid, size)| Row {
                property: hashed.cid.clone(),
                group: root(cid).map(|(group, _, _)| group.clone()).unwrap_or_default(),
                file: format!("{cid}.json"),
                path: "block".to_string(),
                message: format!("Block is {size} bytes, over the {limit}-byte limit ({})", what(cid)),
                value: String::new(),
            })
            .collect();
        return Ok(fail_done(
            ErrorKind::BlockTooLarge,
            format!(
                "{} block(s) over the {limit}-byte IPFS block limit; the largest, {}, is {size} bytes",
                oversize.len(),
                what(largest)
            ),
            findings,
            None,
            Some(&work_dir),
        ));
    }

    // 11. Stage property.car, hashed.zip, and hash-results.csv inside scratch dir.
    let staged_out = work_dir.join("out");
    std::fs::create_dir_all(&staged_out)?;
    let staged_car = staged_out.join("property.car");
    let staged_zip = staged_out.join("hashed.zip");
    let staged_csv = staged_out.join("hash-results.csv");

    let mut archive = hash::Archive::create(&staged_car)?;
    archive.add(&hashed)?;
    let (blocks, root_cid) = archive.close()?;

    hash::zip(&staged_zip, &opened, &hashed).map_err(|error| format!("Failed writing hashed.zip: {error}"))?;
    // A Seedless group has no property: its CSV row and findings leave the property empty, as `hash` writes them.
    let owner = if hashed.seeded { hashed.cid.as_str() } else { "" };
    {
        let mut csv = BufWriter::new(File::create(&staged_csv)?);
        writeln!(csv, "propertyCid,dataGroupCid,dataCid,filePath,uploadedAt")?;
        for (group, cid, file) in &hashed.groups {
            writeln!(csv, "{owner},{group},{cid},{file},")?;
        }
        csv.flush()?;
    }

    // 12. Self-validate the staged property.car before publishing anything to --output-dir.
    let mut car_report = Report::collect();
    let car_summary = {
        let mut guard = shared.lock().expect("shared state");
        county::validate(&staged_car, &mut guard.schemas, &mut car_report, 1, county::DEFAULT_MAX_ARCHIVE_URIS)
            .map_err(|error| format!("CAR self-validation error: {error}"))?
    };
    let car_errors: u64 = car_summary.errors.iter().sum();
    if car_errors > 0 {
        return Ok(fail_done(
            ErrorKind::Validation,
            format!("Generated CAR failed self-validation with {car_errors} error(s)"),
            car_report.into_rows(),
            Some((owner, &opened.name)),
            Some(&work_dir),
        ));
    }

    // Never replace a snapshot another producer has already committed.
    if let (Some(path), Some(evidence)) = (options.seed_evidence, new_evidence) {
        let mut file = File::create_new(path).map_err(|error| format!("Cannot create Seed evidence: {error}"))?;
        file.write_all(stringify(&evidence).as_bytes())?;
    }

    // 13. All stages succeeded: publish the exact three artifacts into --output-dir as a consistent set.
    publish_artifacts(&staged_out, options.output_dir, &work_dir)?;

    let linked = hashed.groups.len().saturating_sub(hashed.packed);
    let groups_json: Vec<Value> = hashed
        .groups
        .iter()
        .map(|(data_group_cid, data_cid, file)| {
            json!({
                "data_group_cid": data_group_cid,
                "data_cid": data_cid,
                "file": file,
            })
        })
        .collect();
    // A property is reported by its property CID, a Seedless Mortgage group by its own root CID.
    let (key, label) = match hashed.seeded {
        true => ("property_cid", "Property CID:"),
        false => ("group_cid", "Group CID:   "),
    };
    let doc = json!({
        "schema_version": 1,
        "ok": true,
        "layout": "packed",
        key: hashed.cid,
        "root_cid": root_cid,
        "counts": {
            "blocks": blocks,
            "data_groups": hashed.groups.len(),
            "packed": hashed.packed,
            "linked": linked,
        },
        "groups": groups_json,
        "files": {
            "car": "property.car",
            "hashed_zip": "hashed.zip",
            "hash_csv": "hash-results.csv",
        },
    });
    let text = format!(
        "Package report\n  {label}  {}\n  Root CID:      {root_cid}\n  Blocks:        {blocks}\n  Data groups:   {} (packed: {}, linked: {linked})\n  Output dir:    {}\n",
        hashed.cid,
        hashed.groups.len(),
        hashed.packed,
        options.output_dir.display()
    );
    Ok(Done { json: doc, text, passed: true })
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A temporary directory of its own: tests run in parallel, and `Work` names alone can collide.
    fn new_scratch() -> Work {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        Work::new(&format!("package-unit-{}", NEXT.fetch_add(1, Ordering::Relaxed))).unwrap()
    }

    const PROPERTY: &str = "await writeJson('property', { parcel_identifier: input.parcel.parcel_identifier, \
        property_legal_description_text: LEGAL, property_type: 'SingleFamily' });\n  \
        await writeRelationship({ type: 'property_has_address', name: 'rel_prop_addr', from: 'property', to: 'address' });";

    /// Run `package` in-process on the v2 fixture input with `handler` and the fixture lexicon.
    /// `LEGAL` in `handler` is bound to `legal`.
    fn package(scratch: &Path, legal: &str, body: &str, max_block_bytes: usize) -> Done {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        let handler = scratch.join("handler.js");
        std::fs::write(
            &handler,
            format!(
                "const LEGAL = {legal};\nexport async function handler({{ input, writeJson, writeRelationship }}) {{\n  {PROPERTY}\n  {body}\n}}\n"
            ),
        )
        .unwrap();
        let options = Options {
            input: Input::Dir(&root.join("transform/v2/input")),
            handler: &handler,
            data_group: "County",
            output_dir: &scratch.join("out"),
            timeout_ms: 60_000,
            max_output_files: DEFAULT_MAX_OUTPUT_FILES,
            max_block_bytes,
            json_output: true,
            property_seed: false,
            seed_evidence: None,
            embed_captures: false,
            record_work: false,
        };
        run(&options, &mut Schemas::new(Some(root.join("lexicon-source-class")), true)).unwrap_or_else(|fail| panic!("{fail}"))
    }

    /// `property_has_layout` relationships to `count` layouts.
    fn layouts(count: usize) -> String {
        format!(
            "for (let i = 1; i <= {count}; i++) {{\n    await writeJson(`layout_${{i}}`, {{ space_type: 'Bedroom', space_type_index: `1.${{i}}`, \
             flooring_material_type: null, size_square_feet: 120, has_windows: true, window_design_type: null, \
             window_material_type: null, window_treatment_type: null, is_finished: true, furnished: null, paint_condition: null, \
             flooring_wear: null, clutter_level: null, visible_damage: null, countertop_material: null, cabinet_style: null, \
             fixture_finish_quality: null, design_style: null, natural_light_quality: null, decor_elements: null, pool_type: null, \
             pool_equipment: null, spa_type: null, safety_features: null, view_type: null, lighting_features: null, \
             condition_issues: null, is_exterior: false, pool_condition: null, pool_surface_type: null, pool_water_quality: null }});\n    \
             await writeRelationship({{ type: 'property_has_layout', name: `rel_layout_${{i}}`, from: 'property', to: `layout_${{i}}` }});\n  }}"
        )
    }

    fn counts(done: &Done) -> (u64, u64, u64) {
        let counts = &done.json["counts"];
        (counts["packed"].as_u64().unwrap(), counts["linked"].as_u64().unwrap(), counts["blocks"].as_u64().unwrap())
    }

    fn artifacts(scratch: &Path) -> Vec<bool> {
        ARTIFACTS.iter().map(|name| scratch.join("out").join(name).exists()).collect()
    }

    #[test]
    fn oversize_blocks_are_those_over_the_limit_largest_first() {
        let blocks: BTreeMap<String, Vec<u8>> = [("a", 10), ("b", 11), ("c", 12), ("d", 9)]
            .into_iter()
            .map(|(cid, size)| (cid.to_string(), vec![b'x'; size]))
            .collect();
        assert_eq!(oversize_blocks(&blocks, 10), vec![("c".to_string(), 12), ("b".to_string(), 11)]);
        assert!(oversize_blocks(&blocks, 12).is_empty(), "a block of exactly the limit is allowed");
        assert_eq!(MAX_BLOCK_BYTES, 2_097_152);
    }

    #[test]
    fn packs_a_data_group_that_fits_in_one_block() {
        let scratch = new_scratch();
        let done = package(&scratch.0, "'LOT 1'", &layouts(50), MAX_BLOCK_BYTES);
        assert!(done.passed, "{}", done.json);
        // The Seed is always linked (4 blocks); County is one packed block; then the shard and index.
        assert_eq!(counts(&done), (1, 1, 7), "{}", done.json);
        assert_eq!(done.json["layout"], json!("packed"));
        assert_eq!(artifacts(&scratch.0), vec![true; 3]);
    }

    #[test]
    fn keeps_a_data_group_linked_when_its_packed_block_would_pass_1_mib() {
        let scratch = new_scratch();
        // One entity of 1.2 MB: the packed block would pass 1 MiB, every linked block stays under 2 MiB.
        let done = package(&scratch.0, "'A'.repeat(1200000)", &layouts(50), MAX_BLOCK_BYTES);
        assert!(done.passed, "{}", done.json);
        // County linked: its root, the property, 50 layouts and 51 relationships (address is the Seed's).
        assert_eq!(counts(&done), (0, 2, 4 + 1 + 1 + 50 + 51 + 2), "{}", done.json);
        assert_eq!(done.json["layout"], json!("packed"), "the layout Transform accepts is kept");
        let county = &done.json["groups"][1];
        assert_eq!(county["data_group_cid"], json!("bafkreigmlappl7ccyadumjaij2yfy72ryxa66mo6ffjszb5yxk7hyytgzm"));
        assert!(county["data_cid"].as_str().unwrap().starts_with("baguqeera"), "a linked dag-json root");
        assert_eq!(artifacts(&scratch.0), vec![true; 3]);
    }

    #[test]
    fn writes_every_linked_block_to_the_zip_under_the_property() {
        let scratch = new_scratch();
        let done = package(&scratch.0, "'A'.repeat(1200000)", &layouts(3), MAX_BLOCK_BYTES);
        assert!(done.passed, "{}", done.json);
        let zip = scratch.0.join("out/hashed.zip");
        let mut archive = zip::ZipArchive::new(File::open(&zip).unwrap()).unwrap();
        let names: Vec<String> = (0..archive.len()).map(|at| archive.by_index(at).unwrap().name().unwrap().to_string()).collect();
        let property = done.json["property_cid"].as_str().unwrap();
        // Every block but the CAR's shard and index is in the ZIP, by CID, the County root among them.
        assert_eq!(names.len() as u64, counts(&done).2 - 2, "{names:?}");
        let root = done.json["groups"][1]["data_cid"].as_str().unwrap();
        assert!(names.contains(&format!("{property}/{root}.json")), "{names:?}");
        assert!(names.iter().all(|name| name.starts_with(&format!("{property}/baguqeera"))), "{names:?}");
    }

    #[test]
    fn fails_block_too_large_for_an_entity_over_2_mib_and_writes_nothing() {
        let scratch = new_scratch();
        let done = package(&scratch.0, "'A'.repeat(2200000)", "", MAX_BLOCK_BYTES);
        assert!(!done.passed, "{}", done.json);
        assert_eq!(done.json["error_kind"], json!("block_too_large"), "{}", done.json);
        let message = done.json["message"].as_str().unwrap();
        assert!(message.starts_with("1 block(s) over the 2097152-byte IPFS block limit"), "{message}");
        assert!(message.contains("an entity or relationship"), "{message}");
        assert_eq!(done.json["total_findings"], json!(1));
        assert_eq!(done.json["findings"][0]["error_path"], json!("block"));
        assert_eq!(artifacts(&scratch.0), vec![false; 3]);
    }

    #[test]
    fn fails_block_too_large_for_a_data_group_root_over_the_limit() {
        // A lower limit than 2 MiB: a real root over 2 MiB is split instead (tests/package.rs runs that one).
        // Small entities: the group packs into one block of about 60 KB, over 8 KiB.
        let scratch = new_scratch();
        let done = package(&scratch.0, "'LOT 1'", &layouts(100), 8_192);
        assert_eq!(done.json["error_kind"], json!("block_too_large"), "{}", done.json);
        assert!(done.json["message"].as_str().unwrap().contains("the root of the County data group"), "{}", done.json);
        assert_eq!(artifacts(&scratch.0), vec![false; 3]);

        // A 1.2 MB entity keeps the group linked: the entity and the linked root (101 links) are both over.
        let scratch = new_scratch();
        let done = package(&scratch.0, "'A'.repeat(1200000)", &layouts(100), 4_096);
        assert_eq!(done.json["error_kind"], json!("block_too_large"), "{}", done.json);
        let message = done.json["message"].as_str().unwrap();
        assert!(message.starts_with("2 block(s) over the 4096-byte IPFS block limit; the largest, an entity"), "{message}");
        let findings = done.json["findings"].as_array().unwrap();
        assert_eq!(findings.len(), 2, "{}", done.json);
        let at_root = findings.iter().find(|finding| !finding["data_group_cid"].as_str().unwrap().is_empty()).unwrap();
        assert_eq!(at_root["data_group_cid"], json!("bafkreigmlappl7ccyadumjaij2yfy72ryxa66mo6ffjszb5yxk7hyytgzm"));
        assert!(at_root["error_message"].as_str().unwrap().contains("the root of the County data group"), "{at_root}");
        assert_eq!(artifacts(&scratch.0), vec![false; 3]);
    }

    /// The DCAD request both Denton Seeds below carry.
    fn dcad() -> Value {
        json!({ "method": "GET", "url": "https://dentoncad.net/data/_uploaded/files/datafiles/2026/CertifiedDataJSON/2026%20CERTIFIED%20DATA%20-%20JSON.zip" })
    }

    /// The address Seed keeps the property CID it always had: Denton pID 10 as published on Atlas
    /// (counties/TX/denton.json, County group), whose Seed is address_has_parcel.
    #[test]
    fn address_seed_keeps_published_property_cid() {
        let address = json!({ "latitude": 33.0447131185, "longitude": -97.0306620056, "request_identifier": "10",
            "source_http_request": dcad(), "unnormalized_address": "1462 APPLEGATE DR, LEWISVILLE, TX 75067" });
        let parcel = json!({ "parcel_identifier": "10", "request_identifier": "10", "source_http_request": dcad() });
        assert_eq!(
            seed_property_cid(&address, &parcel, "address_has_parcel"),
            "baguqeeraemdri6l4gm4vtloltfetxg5g2scmhvyehjjhdagcswmyyannxj7q"
        );
        // the formula package used before the property Seed existed
        let relation = cid_of_value(&json!({ "from": { "/": cid_of_value(&address) }, "to": { "/": cid_of_value(&parcel) } }));
        assert_eq!(
            seed_property_cid(&address, &parcel, "address_has_parcel"),
            cid_of_value(&json!({ "label": "Seed", "relationships": { "address_has_parcel": { "/": relation } } }))
        );
    }

    /// The Seed without an address reproduces Atlas: Denton pID 1002229 (no situs) was published with a
    /// property_has_parcel Seed (lexicon #217); its property and parcel are the published entities.
    #[test]
    fn property_seed_reproduces_published_property_cid() {
        let property = json!({ "build_status": "VacantLand", "livable_floor_area": null, "number_of_units": null,
            "ownership_estate_type": null, "parcel_identifier": "1002229", "property_effective_built_year": null,
            "property_legal_description_text": "A1384A WHITE, TR 8(ROW), 0.1459 ACRES", "property_structure_built_year": null,
            "property_type": "VacantLand", "property_usage_type": "Unknown", "request_identifier": "1002229",
            "source_http_request": dcad(), "structure_form": null, "total_area": null, "zoning": null });
        let parcel = json!({ "parcel_identifier": "1002229", "request_identifier": "1002229", "source_http_request": dcad() });
        assert_eq!(cid_of_value(&property), "baguqeera5st7o7amebdo5joz2dsdss35ole7vigrom3yofjmrc7455cuzzma");
        assert_eq!(cid_of_value(&parcel), "baguqeeraxo2pft252stsiuwquvaqhyeiy3vogs7msihxm3mgnxkdrdzm7l6q");
        assert_eq!(
            seed_property_cid(&property, &parcel, "property_has_parcel"),
            "baguqeerafvw35bfp4knafx667da6vi6sjnxdza5ono3mrhwzhi5xb2lxpewa"
        );
    }
}
