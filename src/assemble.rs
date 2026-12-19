//! Offline dataset assembly (`prepare assemble`): compose declared source prepared ZIPs
//! into deterministic per-record prepared ZIPs plus a streaming `index.jsonl`.

use crate::canonical::pretty;
use crate::capture;
use crate::js::{self, Sandbox};
use crate::property::Work;
use crate::{nonempty, scripts, Done, Fail};
use cid::multibase::Base;
use clap::Args as ClapArgs;
use serde::Deserialize;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

const MAX_READ_BYTES: u64 = 64 << 20;
const MAX_FORWARD_BYTES: u64 = 255 << 20;
const MAX_META_BYTES: u64 = 4 << 20;
const DEFAULT_MAX_LINE_BYTES: usize = 16 << 20;
const MAX_LINE_BATCH_BYTES: usize = 4 << 20;
const DEFAULT_CHUNK_BYTES: usize = 65_536;
const MAX_CHUNK_BYTES: usize = 4 << 20;
const MAX_OPEN_STREAMS: usize = 64;
const MAX_SPILL_STORES: usize = 4;
const MAX_SPILL_BUCKETS: usize = 1024;
const MAX_OPEN_SPILL_WRITERS: usize = 32;

#[derive(ClapArgs)]
pub struct Args {
    /// County state folder (such as FL or CA)
    #[arg(long, value_name = "STATE")]
    pub state: String,
    /// County folder (such as Duval or "san diego")
    #[arg(long, value_name = "COUNTY")]
    pub county: String,
    /// Manifest dataset ID with an explicit `assemble` handler
    #[arg(long, value_name = "ID")]
    pub dataset: String,
    /// JSON file declaring prepared input archives for every source of the dataset
    #[arg(long, value_name = "PATH")]
    pub inputs: PathBuf,
    /// Directory to write `index.jsonl` and deterministic `records/<aa>/<sha256>.zip` archives
    #[arg(long, value_name = "DIR")]
    pub output: PathBuf,
    /// Optional JSON object file of assembler parameters
    #[arg(long, value_name = "PATH")]
    pub params: Option<PathBuf>,
    /// Total assembly deadline in milliseconds
    #[arg(long, default_value_t = 300_000, value_parser = clap::value_parser!(u64).range(1..))]
    pub timeout_ms: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InputsManifest {
    version: Value,
    #[serde(default)]
    config_commit: Option<Value>,
    inputs: Vec<InputEntry>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InputEntry {
    source_id: String,
    key: String,
    archive: String,
    #[serde(rename = "ref", default)]
    input_ref: Option<Value>,
    #[serde(default)]
    sha256: Option<String>,
}

struct Resolved {
    loaded: scripts::CountyManifest,
    dataset_sources: Vec<String>,
    handler: scripts::Handler,
}

struct LoadedInput {
    id: String,
    source_id: String,
    key: String,
    input_ref: Option<String>,
    archive_path: PathBuf,
    sha256: String,
    request_identifier: Option<String>,
    source_url: Option<String>,
    source_http_request: Option<Value>,
    parcel: Option<Value>,
    address: Option<Value>,
    capture_indices: Vec<usize>,
}

struct LoadedCapture {
    id: String,
    input_index: usize,
    name: String,
    path: String,
    kind: String,
    content_type: String,
    size: u64,
    request: Option<Value>,
}

struct LoadedInputs {
    inputs: Vec<LoadedInput>,
    captures: Vec<LoadedCapture>,
    counts: BTreeMap<String, usize>,
}

struct LineStream {
    reader: BufReader<Box<dyn Read>>,
    encoding: String,
    max_line_bytes: usize,
    line_num: u64,
    byte_offset: u64,
    done: bool,
}

struct ChunkStream {
    reader: Box<dyn Read>,
    chunk_bytes: usize,
    byte_offset: u64,
    done: bool,
}

/// Streaming reader over a ZIP member that verifies exact uncompressed size and IEEE CRC-32 at EOF.
struct CheckedZipStream {
    inner: Box<dyn Read>,
    expected_crc: u32,
    expected_size: u64,
    crc: u32,
    read: u64,
    checked: bool,
}

impl Read for CheckedZipStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        if n > 0 {
            self.read += n as u64;
            self.crc = crc32_update(self.crc, &buf[..n]);
            return Ok(n);
        }
        if !self.checked {
            self.checked = true;
            if self.read != self.expected_size {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("ZIP member size mismatch: expected {} bytes, read {}", self.expected_size, self.read),
                ));
            }
            let actual = !self.crc;
            if actual != self.expected_crc {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("ZIP member CRC mismatch: expected {:08x}, got {:08x}", self.expected_crc, actual),
                ));
            }
        }
        Ok(0)
    }
}

fn crc32_update(mut crc: u32, bytes: &[u8]) -> u32 {
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320 & mask);
        }
    }
    crc
}

struct SpillStore {
    dir: PathBuf,
    buckets: usize,
    writers: HashMap<usize, BufWriter<File>>,
    order: VecDeque<usize>,
}

struct SpillCursor {
    reader: Option<BufReader<File>>,
    done: bool,
}

impl SpillStore {
    fn bucket_for(&self, key: &str) -> usize {
        let digest = Sha256::digest(key.as_bytes());
        let word = u64::from_le_bytes(digest[..8].try_into().expect("sha256 has 32 bytes"));
        (word as usize) % self.buckets
    }

    fn bucket_path(&self, bucket: usize) -> PathBuf {
        self.dir.join(format!("b-{bucket:04}.jsonl"))
    }

    fn evict_writer(&mut self) -> Result<(), String> {
        while self.writers.len() >= MAX_OPEN_SPILL_WRITERS {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if let Some(mut writer) = self.writers.remove(&oldest) {
                writer.flush().map_err(|error| error.to_string())?;
            }
        }
        Ok(())
    }

    fn put(&mut self, key: &str, value: &Value) -> Result<(), String> {
        if key.is_empty() {
            return Err("spill store key must be non-empty".to_string());
        }
        let bucket = self.bucket_for(key);
        if !self.writers.contains_key(&bucket) {
            self.evict_writer()?;
            let file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(self.bucket_path(bucket))
                .map_err(|error| format!("cannot open spill bucket: {error}"))?;
            self.writers.insert(bucket, BufWriter::new(file));
            self.order.push_back(bucket);
        }
        let writer = self.writers.get_mut(&bucket).ok_or("spill bucket unavailable")?;
        serde_json::to_writer(&mut *writer, &json!({ "key": key, "value": value })).map_err(|error| error.to_string())?;
        writer.write_all(b"\n").map_err(|error| error.to_string())?;
        Ok(())
    }

    fn open_bucket(&mut self, bucket: usize) -> Result<SpillCursor, String> {
        if bucket >= self.buckets {
            return Err(format!("spill bucket {bucket} out of range (0..{})", self.buckets));
        }
        if let Some(mut writer) = self.writers.remove(&bucket) {
            writer.flush().map_err(|error| error.to_string())?;
        }
        let path = self.bucket_path(bucket);
        if !path.is_file() {
            return Ok(SpillCursor { reader: None, done: true });
        }
        let file = File::open(&path).map_err(|error| format!("cannot open spill bucket: {error}"))?;
        Ok(SpillCursor { reader: Some(BufReader::with_capacity(64 * 1024, file)), done: false })
    }
}

impl Drop for SpillStore {
    fn drop(&mut self) {
        self.writers.clear();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

struct Session<'a> {
    scratch: &'a Path,
    stage: &'a Path,
    dataset: &'a str,
    resolved: &'a Resolved,
    inputs: &'a [LoadedInput],
    captures: &'a [LoadedCapture],
    by_id: HashMap<String, usize>,
    nested: HashMap<usize, PathBuf>,
    index: BufWriter<File>,
    emitted: HashSet<String>,
}

impl<'a> Session<'a> {
    fn ensure_nested(&mut self, cap_idx: usize) -> Result<&Path, String> {
        let cap = &self.captures[cap_idx];
        match self.nested.entry(cap_idx) {
            std::collections::hash_map::Entry::Occupied(entry) => Ok(entry.into_mut().as_path()),
            std::collections::hash_map::Entry::Vacant(slot) => {
                let src_input = &self.inputs[cap.input_index];
                let mut outer = zip::ZipArchive::new(
                    File::open(&src_input.archive_path).map_err(|error| format!("cannot open input archive: {error}"))?,
                )
                .map_err(|error| error.to_string())?;
                let mut entry = outer.by_name(&cap.path).map_err(|error| format!("missing capture {}: {error}", cap.path))?;
                let spilled = self.scratch.join(format!("nested-{cap_idx}.zip"));
                let mut out = File::create_new(&spilled).map_err(|error| format!("cannot stage nested zip: {error}"))?;
                std::io::copy(&mut entry, &mut out)
                    .map_err(|error| format!("cannot read nested zip \"{}\": {error}", cap.name))?;
                out.flush().map_err(|error| error.to_string())?;
                let mut inner = zip::ZipArchive::new(File::open(&spilled).map_err(|error| error.to_string())?)
                    .map_err(|error| format!("capture \"{}\" is not a valid ZIP archive: {error}", cap.name))?;
                if inner.has_duplicate_names() {
                    return Err(format!("nested ZIP capture \"{}\" contains duplicate member names", cap.name));
                }
                for i in 0..inner.len() {
                    let member = inner.by_index_raw(i).map_err(|error| error.to_string())?;
                    if member.is_symlink() || member.enclosed_name().is_none() {
                        return Err(format!("nested ZIP capture \"{}\" contains an unsafe member", cap.name));
                    }
                }
                Ok(slot.insert(spilled).as_path())
            }
        }
    }

    fn open_stream(&mut self, target: &Value, gunzip: bool) -> Result<Box<dyn Read>, String> {
        let cap_id = target["capture"].as_str().ok_or("missing capture id")?;
        let &cap_idx = self.by_id.get(cap_id).ok_or_else(|| format!("unknown capture \"{cap_id}\""))?;
        if let Some(member) = target["member"].as_str() {
            if !safe_relative_entry(member) {
                return Err(format!("unsafe ZIP member name \"{member}\""));
            }
            let nested = self.ensure_nested(cap_idx)?;
            return open_zip_entry_stream(nested, member, gunzip);
        }
        let cap = &self.captures[cap_idx];
        open_zip_entry_stream(&self.inputs[cap.input_index].archive_path, &cap.path, gunzip)
    }

    fn emit(&mut self, record: &Value) -> Result<(), String> {
        let record_key = record["record_key"]
            .as_str()
            .filter(|key| valid_string_key(key))
            .ok_or("emit() requires a non-empty single-line string record_key")?;
        if !self.emitted.insert(record_key.to_string()) {
            return Err(format!("duplicate emitted record_key \"{record_key}\""));
        }

        let optional_object = |field: &str| -> Result<Option<&Value>, String> {
            match record.get(field) {
                None | Some(Value::Null) => Ok(None),
                Some(value) if value.is_object() => Ok(Some(value)),
                _ => Err(format!("emit() {field} must be a JSON object or null")),
            }
        };
        let parcel = optional_object("parcel")?;
        let address = optional_object("address")?;
        let explicit_request = optional_object("source_http_request")?;

        let specs =
            record["captures"].as_array().filter(|list| !list.is_empty()).ok_or("emit() requires a non-empty captures array")?;

        enum Payload {
            Forward { archive: PathBuf, entry: String },
            Bytes(Vec<u8>),
        }

        let mut used_names: HashSet<String> = HashSet::new();
        let mut manifest_entries: Vec<Value> = Vec::with_capacity(specs.len());
        let mut zip_entries: BTreeMap<String, Payload> = BTreeMap::new();
        let mut contributing: BTreeMap<(String, String), usize> = BTreeMap::new();
        let mut distinct_requests: BTreeMap<String, Value> = BTreeMap::new();
        let mut first_url: Option<String> = None;

        for (idx, spec) in specs.iter().enumerate() {
            let mode = spec["kind"].as_str().unwrap_or("capture");
            let (src_cap, src_input, out_name, out_kind, payload, extra_prov) = match mode {
                "capture" => {
                    let from_id =
                        spec["from"].as_str().ok_or_else(|| format!("captures[{idx}] requires a valid source capture"))?;
                    let &cap_idx = self
                        .by_id
                        .get(from_id)
                        .ok_or_else(|| format!("captures[{idx}] references unknown capture \"{from_id}\""))?;
                    let src_cap = &self.captures[cap_idx];
                    let src_input = &self.inputs[src_cap.input_index];
                    if src_cap.size == 0 {
                        return Err(format!("capture \"{}\" in record \"{record_key}\" is empty", src_cap.name));
                    }
                    if src_cap.size > MAX_FORWARD_BYTES {
                        return Err(format!(
                            "forwarded capture \"{}\" exceeds 255 MiB limit; extract per-record evidence instead of copying a bulk archive",
                            src_cap.name
                        ));
                    }
                    let out_name = match spec.get("name") {
                        Some(Value::String(name)) => name.clone(),
                        None | Some(Value::Null) => default_capture_name(&src_input.source_id, &src_cap.name),
                        _ => return Err(format!("captures[{idx}].name must be a string")),
                    };
                    (
                        src_cap,
                        src_input,
                        out_name,
                        src_cap.kind.clone(),
                        Payload::Forward { archive: src_input.archive_path.clone(), entry: src_cap.path.clone() },
                        Map::new(),
                    )
                }
                "extract" => {
                    let prov_obj =
                        spec["provenance"].as_object().ok_or_else(|| format!("captures[{idx}] requires a provenance object"))?;
                    let from_id = prov_obj
                        .get("from")
                        .and_then(Value::as_str)
                        .ok_or_else(|| format!("captures[{idx}].provenance.from must reference a source capture"))?;
                    let &cap_idx = self
                        .by_id
                        .get(from_id)
                        .ok_or_else(|| format!("captures[{idx}] references unknown capture \"{from_id}\""))?;
                    let src_cap = &self.captures[cap_idx];
                    let src_input = &self.inputs[src_cap.input_index];
                    let out_name = spec["name"]
                        .as_str()
                        .ok_or_else(|| format!("captures[{idx}] extracted capture requires a string name"))?
                        .to_string();
                    let (default_kind, bytes) = if let Some(json_val) = spec.get("json") {
                        ("json", pretty(json_val).into_bytes())
                    } else if let Some(text) = spec.get("text").and_then(Value::as_str) {
                        ("txt", text.as_bytes().to_vec())
                    } else if let Some(b64) = spec.get("bytes_base64").and_then(Value::as_str) {
                        let decoded = Base::Base64Pad
                            .decode(b64)
                            .map_err(|error| format!("captures[{idx}] invalid binary bytes: {error}"))?;
                        ("bin", decoded)
                    } else {
                        return Err(format!("captures[{idx}] extracted capture requires json, text, or bytes"));
                    };
                    if bytes.is_empty() {
                        return Err(format!("capture \"{out_name}\" in record \"{record_key}\" is empty"));
                    }
                    let out_kind = match spec.get("type") {
                        None | Some(Value::Null) => default_kind.to_string(),
                        Some(Value::String(kind)) => parse_kind_token(kind)
                            .ok_or_else(|| format!("captures[{idx}] unsupported capture type \"{kind}\""))?
                            .to_string(),
                        _ => return Err(format!("captures[{idx}].type must be a string")),
                    };
                    let mut extra = Map::new();
                    validate_extract_provenance(prov_obj, &mut extra)?;
                    (src_cap, src_input, out_name, out_kind, Payload::Bytes(bytes), extra)
                }
                other => return Err(format!("unsupported capture mode \"{other}\"")),
            };

            if !valid_capture_name(&out_name) {
                return Err(format!(
                    "invalid capture name \"{out_name}\"; use 1..=128 lowercase ASCII letters, digits, '-' or '_'"
                ));
            }
            if !used_names.insert(out_name.clone()) {
                return Err(format!(
                    "duplicate capture name \"{out_name}\" in record \"{record_key}\"; supply an explicit unique name"
                ));
            }

            let out_path = format!("captures/{out_name}.{out_kind}");
            zip_entries.insert(out_path.clone(), payload);
            contributing.entry((src_input.source_id.clone(), src_input.key.clone())).or_insert(src_cap.input_index);

            let mut prov = Map::new();
            prov.insert("kind".to_string(), json!(mode));
            prov.insert("source_id".to_string(), json!(src_input.source_id));
            prov.insert("input_key".to_string(), json!(src_input.key));
            prov.insert("input_ref".to_string(), json!(src_input.input_ref));
            prov.insert("input_sha256".to_string(), json!(src_input.sha256));
            prov.insert("original_name".to_string(), json!(src_cap.name));
            prov.insert("original_path".to_string(), json!(src_cap.path));
            prov.insert("original_content_type".to_string(), json!(src_cap.content_type));
            prov.insert("original_request".to_string(), json!(src_cap.request));
            prov.extend(extra_prov);

            let mut cap_entry = json!({
                "name": out_name,
                "path": out_path,
                "type": out_kind,
                "provenance": Value::Object(prov),
            });
            if let Some(req) = &src_cap.request {
                cap_entry["request"] = req.clone();
                distinct_requests.entry(crate::canonical::stringify(req)).or_insert_with(|| req.clone());
                if first_url.is_none() {
                    first_url = req["url"].as_str().map(str::to_string);
                }
            }
            manifest_entries.push(cap_entry);
        }

        let sources_meta: Vec<Value> = contributing
            .values()
            .map(|&input_index| {
                let input = &self.inputs[input_index];
                json!({
                    "source_id": input.source_id,
                    "key": input.key,
                    "ref": input.input_ref,
                    "sha256": input.sha256,
                })
            })
            .collect();

        let assembler_id = match &self.resolved.handler.kind {
            scripts::HandlerKind::Assembler { id } => id.as_str(),
            _ => "",
        };
        let captures_manifest = json!({
            "version": 2,
            "request_identifier": record_key,
            "sourceUrl": first_url,
            "assembly": {
                "dataset": self.dataset,
                "assembler": assembler_id,
                "record_key": record_key,
                "config_commit": self.resolved.loaded.origin.commit(),
                "sources": sources_meta,
            },
            "captures": manifest_entries,
        });
        zip_entries.insert("captures.json".to_string(), Payload::Bytes(pretty(&captures_manifest).into_bytes()));

        if let Some(parcel) = parcel {
            zip_entries.insert("parcel.json".to_string(), Payload::Bytes(pretty(parcel).into_bytes()));
        }
        if let Some(address) = address {
            zip_entries.insert("address.json".to_string(), Payload::Bytes(pretty(address).into_bytes()));
        }
        if let Some(req) = explicit_request {
            zip_entries.insert("source_http_request.json".to_string(), Payload::Bytes(pretty(req).into_bytes()));
        } else {
            let mut reqs = distinct_requests.values();
            if let (Some(only), None) = (reqs.next(), reqs.next()) {
                zip_entries.insert("source_http_request.json".to_string(), Payload::Bytes(pretty(only).into_bytes()));
            }
        }

        let key_hash = sha256_hex(record_key.as_bytes());
        let rel_archive = format!("records/{}/{key_hash}.zip", &key_hash[..2]);
        let full_archive = self.stage.join(&rel_archive);
        if let Some(parent) = full_archive.parent() {
            std::fs::create_dir_all(parent).map_err(|error| format!("cannot create {}: {error}", parent.display()))?;
        }

        let fixed_epoch = zip::DateTime::from_date_and_time(1980, 1, 1, 0, 0, 0).expect("valid DOS epoch");
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated)
            .last_modified_time(fixed_epoch)
            .unix_permissions(0o644);
        {
            let file =
                File::create_new(&full_archive).map_err(|error| format!("cannot write {}: {error}", full_archive.display()))?;
            let mut writer = zip::ZipWriter::new(file);
            for (name, payload) in zip_entries {
                writer.start_file(name.as_str(), opts).map_err(|error| error.to_string())?;
                match payload {
                    Payload::Bytes(bytes) => writer.write_all(&bytes).map_err(|error| error.to_string())?,
                    Payload::Forward { archive, entry } => {
                        let mut src_zip = zip::ZipArchive::new(
                            File::open(&archive).map_err(|error| format!("cannot open input archive: {error}"))?,
                        )
                        .map_err(|error| error.to_string())?;
                        let src_entry = src_zip.by_name(&entry).map_err(|error| format!("missing capture {entry}: {error}"))?;
                        let copied = std::io::copy(&mut src_entry.take(MAX_FORWARD_BYTES + 1), &mut writer)
                            .map_err(|error| error.to_string())?;
                        if copied == 0 {
                            return Err(format!("capture \"{name}\" in record \"{record_key}\" is empty"));
                        }
                        if copied > MAX_FORWARD_BYTES {
                            return Err(format!("forwarded capture \"{name}\" exceeds 255 MiB limit"));
                        }
                    }
                }
            }
            writer.finish().map_err(|error| error.to_string())?;
        }

        let archive_sha256 = sha256_file(&full_archive).map_err(|error| error.to_string())?;
        let row = json!({
            "record_key": record_key,
            "archive": rel_archive,
            "archive_sha256": archive_sha256,
            "captures": manifest_entries.len(),
            "sources": sources_meta,
        });
        serde_json::to_writer(&mut self.index, &row).map_err(|error| error.to_string())?;
        self.index.write_all(b"\n").map_err(|error| error.to_string())?;
        Ok(())
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn sha256_file(path: &Path) -> Result<String, Fail> {
    let mut file = File::open(path).map_err(|error| format!("Cannot read {}: {error}", path.display()))?;
    let mut hasher = Sha256::new();
    std::io::copy(&mut file, &mut hasher)?;
    Ok(format!("{:x}", hasher.finalize()))
}

fn hex_of_len(text: &str, len: usize) -> bool {
    text.len() == len && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn valid_string_key(value: &str) -> bool {
    !value.trim().is_empty() && !value.bytes().any(|b| matches!(b, b'\0' | b'\r' | b'\n'))
}

fn valid_capture_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    (1..=128).contains(&bytes.len())
        && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        && (bytes[bytes.len() - 1].is_ascii_lowercase() || bytes[bytes.len() - 1].is_ascii_digit())
        && bytes.iter().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'))
}

fn default_capture_name(source_id: &str, raw: &str) -> String {
    let mut slug = String::new();
    let mut prev_sep = true;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            prev_sep = false;
            continue;
        }
        if !prev_sep {
            slug.push(if ch == '_' { '_' } else { '-' });
            prev_sep = true;
        }
    }
    let trimmed = slug.trim_matches(['-', '_']);
    let suffix = if trimmed.is_empty() { "capture" } else { trimmed };
    let mut combined = format!("{source_id}--{suffix}");
    if combined.len() > 128 {
        combined.truncate(128);
        combined = combined.trim_end_matches(['-', '_']).to_string();
    }
    combined
}

fn parse_kind_token(token: &str) -> Option<&'static str> {
    match token.trim().to_ascii_lowercase().as_str() {
        "html" | "htm" | "text/html" => Some("html"),
        "json" | "ndjson" | "application/json" => Some("json"),
        "csv" | "text/csv" => Some("csv"),
        "tsv" | "text/tab-separated-values" => Some("tsv"),
        "xml" | "text/xml" | "application/xml" => Some("xml"),
        "txt" | "text" | "text/plain" => Some("txt"),
        "pdf" | "application/pdf" => Some("pdf"),
        "png" | "image/png" => Some("png"),
        "jpg" | "jpeg" | "image/jpeg" => Some("jpg"),
        "bin" | "application/octet-stream" => Some("bin"),
        _ => None,
    }
}

fn normalize_kind(declared: Option<&str>, path: &str) -> &'static str {
    if let Some(found) = declared.and_then(parse_kind_token) {
        return found;
    }
    if let Some((_, ext)) = path.rsplit_once('.') {
        if let Some(found) = parse_kind_token(ext) {
            return found;
        }
    }
    "bin"
}

fn safe_relative_entry(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with('/')
        && !path.contains('\\')
        && !path.contains('\0')
        && Path::new(path).components().all(|c| matches!(c, Component::Normal(_)))
}

fn resolve_input_archive(raw: &str, base_dir: &Path) -> Result<PathBuf, String> {
    if raw.trim().is_empty() || raw.contains('\0') || raw.contains('\\') {
        return Err(format!("unsafe archive path \"{raw}\""));
    }
    let candidate = Path::new(raw);
    if candidate.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(format!("unsafe archive path \"{raw}\": parent traversal is forbidden"));
    }
    let resolved = if candidate.is_absolute() { candidate.to_path_buf() } else { base_dir.join(candidate) };
    let meta = resolved.symlink_metadata().map_err(|error| format!("archive \"{raw}\" is not readable: {error}"))?;
    if meta.file_type().is_symlink() {
        return Err(format!("refusing to follow symlinked archive \"{raw}\""));
    }
    if !meta.is_file() {
        return Err(format!("archive \"{raw}\" is not a regular file"));
    }
    Ok(resolved)
}

fn read_zip_small(archive: &mut zip::ZipArchive<File>, name: &str) -> Result<Option<Vec<u8>>, String> {
    let Ok(entry) = archive.by_name(name) else {
        return Ok(None);
    };
    if entry.is_dir() || entry.is_symlink() {
        return Err(format!("ZIP entry \"{name}\" is not a regular file"));
    }
    let mut bytes = Vec::new();
    entry
        .take(MAX_META_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("cannot read ZIP entry \"{name}\": {error}"))?;
    if bytes.len() as u64 > MAX_META_BYTES {
        return Err(format!("metadata entry \"{name}\" exceeds 4 MiB"));
    }
    Ok(Some(bytes))
}

fn open_zip_entry_stream(zip_path: &Path, entry_name: &str, gunzip: bool) -> Result<Box<dyn Read>, String> {
    let file = File::open(zip_path).map_err(|error| format!("cannot open archive: {error}"))?;
    let mut archive = zip::ZipArchive::new(file).map_err(|error| format!("invalid ZIP archive: {error}"))?;
    let (data_start, compressed_size, uncompressed_size, expected_crc, method) = {
        let entry = archive.by_name(entry_name).map_err(|error| format!("missing ZIP member \"{entry_name}\": {error}"))?;
        if entry.is_dir() || entry.is_symlink() || entry.enclosed_name().is_none() {
            return Err(format!("ZIP member \"{entry_name}\" is not a safe regular file"));
        }
        let start = entry.data_start().ok_or_else(|| format!("cannot determine data offset for \"{entry_name}\""))?;
        (start, entry.compressed_size(), entry.size(), entry.crc32(), entry.compression())
    };
    let mut raw = File::open(zip_path).map_err(|error| format!("cannot reopen archive: {error}"))?;
    raw.seek(SeekFrom::Start(data_start)).map_err(|error| format!("seek failed for \"{entry_name}\": {error}"))?;
    let bounded = raw.take(compressed_size);
    let inner: Box<dyn Read> = match method {
        zip::CompressionMethod::Stored => Box::new(bounded),
        zip::CompressionMethod::Deflated => Box::new(flate2::read::DeflateDecoder::new(bounded)),
        other => return Err(format!("unsupported ZIP compression method {other:?} for \"{entry_name}\"")),
    };
    let checked = CheckedZipStream { inner, expected_crc, expected_size: uncompressed_size, crc: !0, read: 0, checked: false };
    if gunzip {
        return Ok(Box::new(flate2::read::MultiGzDecoder::new(checked)));
    }
    Ok(Box::new(checked))
}

fn read_bounded(stream: Box<dyn Read>, label: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    stream.take(MAX_READ_BYTES + 1).read_to_end(&mut out).map_err(|error| format!("failed reading {label}: {error}"))?;
    if out.len() as u64 > MAX_READ_BYTES {
        return Err(format!("{label} exceeds 64 MiB read limit; use streaming readers instead"));
    }
    Ok(out)
}

fn decode_text(bytes: &[u8], encoding: &str) -> Result<String, String> {
    match encoding.to_ascii_lowercase().as_str() {
        "utf8" | "utf-8" => Ok(String::from_utf8_lossy(bytes).into_owned()),
        "latin1" | "iso-8859-1" => Ok(bytes.iter().map(|&b| b as char).collect()),
        other => Err(format!("unsupported text encoding \"{other}\"; expected utf8 or latin1")),
    }
}

fn read_lines_batch(stream: &mut LineStream, max_lines: usize) -> Result<Value, String> {
    let cap = max_lines.clamp(1, 4096);
    let mut lines = Vec::with_capacity(cap.min(256));
    let mut batch_bytes = 0usize;
    let mut buf = Vec::new();
    while lines.len() < cap && !stream.done {
        buf.clear();
        let n = (&mut stream.reader)
            .take(stream.max_line_bytes as u64 + 1)
            .read_until(b'\n', &mut buf)
            .map_err(|error| format!("stream read failed: {error}"))?;
        if n == 0 {
            stream.done = true;
            break;
        }
        if n > stream.max_line_bytes {
            return Err(format!("line {} exceeds maxLineBytes ({})", stream.line_num + 1, stream.max_line_bytes));
        }
        let offset = stream.byte_offset;
        stream.byte_offset += n as u64;
        stream.line_num += 1;
        let slice = buf.strip_suffix(b"\n").unwrap_or(&buf);
        let slice = slice.strip_suffix(b"\r").unwrap_or(slice);
        let text = decode_text(slice, &stream.encoding)?;
        lines.push(json!({ "line": stream.line_num, "offset": offset, "text": text }));
        batch_bytes += n;
        if batch_bytes >= MAX_LINE_BATCH_BYTES {
            break;
        }
    }
    Ok(json!({ "lines": lines, "done": stream.done }))
}

fn read_chunk_next(stream: &mut ChunkStream) -> Result<Value, String> {
    let mut buf = Vec::with_capacity(stream.chunk_bytes.min(65_536));
    let n = (&mut stream.reader)
        .take(stream.chunk_bytes as u64)
        .read_to_end(&mut buf)
        .map_err(|error| format!("chunk read failed: {error}"))?;
    if n < stream.chunk_bytes {
        stream.done = true;
    }
    let offset = stream.byte_offset;
    stream.byte_offset += n as u64;
    let encoded = if n == 0 { String::new() } else { Base::Base64Pad.encode(&buf) };
    Ok(json!({ "offset": offset, "bytes_base64": encoded, "done": stream.done }))
}

fn read_spill_batch(cursor: &mut SpillCursor, max_items: usize) -> Result<Value, String> {
    let cap = max_items.clamp(1, 4096);
    let mut items = Vec::new();
    let Some(reader) = cursor.reader.as_mut() else {
        cursor.done = true;
        return Ok(json!({ "items": [], "done": true }));
    };
    let mut line = String::new();
    while items.len() < cap {
        line.clear();
        let n = reader.read_line(&mut line).map_err(|error| format!("spill read failed: {error}"))?;
        if n == 0 {
            cursor.done = true;
            break;
        }
        let parsed: Value = serde_json::from_str(&line).map_err(|error| format!("corrupt spill entry: {error}"))?;
        items.push(parsed);
    }
    Ok(json!({ "items": items, "done": cursor.done }))
}

fn resolve(args: &Args) -> Result<Resolved, Fail> {
    let state = nonempty(&args.state, "--state")?;
    let county = nonempty(&args.county, "--county")?;
    if !elephant_cli::manifest::valid_id(&args.dataset) {
        return Err(format!("invalid dataset id \"{}\"", args.dataset).into());
    }
    let store = scripts::available()?;
    let handler = match store.dataset_assembler(state, county, &args.dataset)? {
        Some(handler) => handler,
        None => {
            return Err(format!(
                "dataset \"{}\" in {state}/{county} has no assemble handler (single-source passthrough datasets bypass prepare assemble)",
                args.dataset
            )
            .into());
        }
    };
    let loaded = store.manifest(state, county)?;
    let dataset_sources = loaded.manifest.datasets[&args.dataset].sources.clone();
    Ok(Resolved { loaded, dataset_sources, handler })
}

fn report_base(args: &Args, resolved: Option<&Resolved>) -> Value {
    let (state, county, commit) = match resolved {
        Some(res) => (res.loaded.state.as_str(), res.loaded.county.as_str(), res.loaded.origin.commit()),
        None => (args.state.as_str(), args.county.as_str(), None),
    };
    let mut doc = json!({
        "command": "prepare",
        "operation": "assemble",
        "input": {
            "state": state,
            "county": county,
            "dataset": args.dataset,
            "inputs": args.inputs,
        },
        "config_commit": commit,
    });
    if let Some(res) = resolved {
        doc["script"] = res.handler.describe();
    }
    doc
}

pub fn failure(args: &Args, error: &Fail) -> Value {
    let resolved = resolve(args).ok();
    let mut report = report_base(args, resolved.as_ref());
    report["error"] = json!(error.to_string());
    report["error_kind"] = json!(if error.is::<crate::browser::Timeout>() { "timeout" } else { "workflow_failed" });
    report
}

fn invalid(args: &Args, resolved: &Resolved, message: &str) -> Done {
    let mut json = report_base(args, Some(resolved));
    json["error_kind"] = json!("invalid_input");
    json["error"] = json!(message);
    Done { json, text: format!("Prepare assemble failed: {message}\n"), passed: false }
}

/// Verify `--output` is safe to write: either does not exist yet, is an empty directory,
/// or is a prior assembly output directory (containing only `index.jsonl` and optional `records/`).
fn check_output_target(output: &Path) -> Result<(PathBuf, PathBuf), Fail> {
    let raw = output.to_string_lossy();
    if raw.trim().is_empty() || raw.contains('\0') {
        return Err("--output must be a valid directory path".into());
    }
    if output == Path::new(".") || output == Path::new("/") {
        return Err("--output must name a subdirectory path, not '.' or '/'".into());
    }
    if let Ok(meta) = output.symlink_metadata() {
        if meta.file_type().is_symlink() {
            return Err(format!("refusing to write through symlink {}", output.display()).into());
        }
        if !meta.is_dir() {
            return Err(format!("--output {} exists and is not a directory", output.display()).into());
        }
        let mut names = Vec::new();
        for entry in std::fs::read_dir(output).map_err(|error| format!("cannot read {}: {error}", output.display()))? {
            let entry = entry?;
            names.push(entry.file_name().to_string_lossy().into_owned());
        }
        if !names.is_empty() {
            let has_index = names.iter().any(|n| n == "index.jsonl");
            let only_assembly = names.iter().all(|n| n == "index.jsonl" || n == "records");
            if !has_index || !only_assembly {
                return Err(format!(
                    "refusing to overwrite non-empty directory {} that is not a prior assembly output",
                    output.display()
                )
                .into());
            }
        }
    }
    let abs = std::path::absolute(output).map_err(|error| format!("invalid --output {}: {error}", output.display()))?;
    let parent = abs.parent().ok_or_else(|| format!("--output {} must have a parent directory", output.display()))?.to_path_buf();
    std::fs::create_dir_all(&parent).map_err(|error| format!("cannot create {}: {error}", parent.display()))?;
    Ok((abs, parent))
}

fn load_inputs(args: &Args, raw: &[u8], resolved: &Resolved) -> Result<LoadedInputs, String> {
    let manifest: InputsManifest =
        serde_json::from_slice(raw).map_err(|error| format!("{} is invalid --inputs JSON: {error}", args.inputs.display()))?;
    match &manifest.version {
        Value::Number(num) if num.as_u64() == Some(1) => {}
        _ => return Err("--inputs requires integer \"version\": 1".to_string()),
    }
    if let Some(pin) = &manifest.config_commit {
        match (pin, resolved.loaded.origin.commit()) {
            (Value::Null, None) => {}
            (Value::Null, Some(actual)) => {
                return Err(format!("--inputs config_commit is null, expected pinned commit {actual}"));
            }
            (Value::String(expected), Some(actual)) => {
                if !hex_of_len(expected, 40) {
                    return Err(format!("--inputs config_commit \"{expected}\" must be a 40-character lowercase hex SHA"));
                }
                if expected != actual {
                    return Err(format!("--inputs config_commit {expected} does not match loaded config_commit {actual}"));
                }
            }
            (Value::String(expected), None) => {
                return Err(format!("--inputs pins config_commit {expected}, but local checkout has no immutable commit SHA"));
            }
            _ => return Err("--inputs config_commit must be a 40-character lowercase hex string or null".to_string()),
        }
    }
    if manifest.inputs.is_empty() {
        return Err("--inputs requires a non-empty \"inputs\" array".to_string());
    }

    let declared: BTreeSet<&str> = resolved.dataset_sources.iter().map(String::as_str).collect();
    let base_dir = args.inputs.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));

    let mut counts: BTreeMap<String, usize> = declared.iter().map(|s| ((*s).to_string(), 0)).collect();
    let mut seen_keys: HashSet<(String, String)> = HashSet::new();
    let mut seen_paths: HashSet<(String, PathBuf)> = HashSet::new();
    let mut loaded_inputs = Vec::with_capacity(manifest.inputs.len());
    let mut loaded_captures = Vec::new();

    for (idx, item) in manifest.inputs.into_iter().enumerate() {
        if !elephant_cli::manifest::valid_id(&item.source_id) {
            return Err(format!("inputs[{idx}].source_id \"{}\" is not a valid logical id", item.source_id));
        }
        if !declared.contains(item.source_id.as_str()) {
            return Err(format!(
                "inputs[{idx}].source_id \"{}\" is not declared by dataset \"{}\"",
                item.source_id, args.dataset
            ));
        }
        if !valid_string_key(&item.key) {
            return Err(format!("inputs[{idx}].key must be a non-empty single-line string"));
        }
        if !seen_keys.insert((item.source_id.clone(), item.key.clone())) {
            return Err(format!("duplicate input key \"{}\" for source \"{}\"", item.key, item.source_id));
        }
        let input_ref = match item.input_ref {
            None | Some(Value::Null) => None,
            Some(Value::String(text)) if valid_string_key(&text) => Some(text),
            _ => return Err(format!("inputs[{idx}].ref must be a non-empty single-line string")),
        };
        if let Some(expected) = item.sha256.as_deref() {
            if !hex_of_len(expected, 64) {
                return Err(format!("inputs[{idx}].sha256 must be a 64-character lowercase hex string"));
            }
        }

        let archive_path = resolve_input_archive(&item.archive, base_dir)?;
        let canonical = archive_path.canonicalize().map_err(|error| format!("cannot resolve {}: {error}", item.archive))?;
        if !seen_paths.insert((item.source_id.clone(), canonical)) {
            return Err(format!("duplicate input archive \"{}\" for source \"{}\"", item.archive, item.source_id));
        }

        let actual_sha = sha256_file(&archive_path).map_err(|error| error.to_string())?;
        if let Some(expected) = item.sha256.as_deref() {
            if actual_sha != expected {
                return Err(format!(
                    "inputs[{idx}] archive \"{}\" sha256 {actual_sha} does not match expected {expected}",
                    item.archive
                ));
            }
        }

        let file = File::open(&archive_path).map_err(|error| format!("cannot open \"{}\": {error}", item.archive))?;
        let mut zip = zip::ZipArchive::new(file)
            .map_err(|error| format!("inputs[{idx}] \"{}\" is not a valid ZIP: {error}", item.archive))?;
        if zip.has_duplicate_names() {
            return Err(format!("inputs[{idx}] \"{}\" contains duplicate ZIP entries", item.archive));
        }
        let mut entry_sizes: HashMap<String, u64> = HashMap::new();
        for at in 0..zip.len() {
            let entry = zip.by_index_raw(at).map_err(|error| format!("inputs[{idx}] \"{}\": {error}", item.archive))?;
            if entry.is_symlink() || entry.enclosed_name().is_none() {
                return Err(format!("inputs[{idx}] \"{}\" contains an unsafe ZIP entry", item.archive));
            }
            if !entry.is_dir() {
                let name = entry.name().map_err(|error| format!("inputs[{idx}] \"{}\": {error}", item.archive))?;
                entry_sizes.insert(name.to_string(), entry.size());
            }
        }

        let captures_bytes = read_zip_small(&mut zip, "captures.json")?
            .ok_or_else(|| format!("inputs[{idx}] \"{}\" is missing captures.json", item.archive))?;
        let captures_doc: Value = serde_json::from_slice(&captures_bytes)
            .map_err(|error| format!("inputs[{idx}] \"{}\" has invalid captures.json: {error}", item.archive))?;
        let listed = captures_doc["captures"]
            .as_array()
            .filter(|list| !list.is_empty())
            .ok_or_else(|| format!("inputs[{idx}] \"{}\" captures.json must contain a non-empty captures array", item.archive))?;

        let read_optional_json = |zip: &mut zip::ZipArchive<File>, candidates: &[&str]| -> Result<Option<Value>, String> {
            for candidate in candidates {
                if let Some(bytes) = read_zip_small(zip, candidate)? {
                    let parsed: Value = serde_json::from_slice(&bytes)
                        .map_err(|error| format!("inputs[{idx}] \"{}\" has invalid {candidate}: {error}", item.archive))?;
                    if !parsed.is_object() {
                        return Err(format!("inputs[{idx}] \"{}\" {candidate} must be a JSON object", item.archive));
                    }
                    return Ok(Some(parsed));
                }
            }
            Ok(None)
        };
        let source_http_request = read_optional_json(&mut zip, &["source_http_request.json"])?;
        let parcel = read_optional_json(&mut zip, &["parcel.json", "property_seed.json"])?;
        let address = read_optional_json(&mut zip, &["address.json", "unnormalized_address.json"])?;
        let source_url = captures_doc["sourceUrl"].as_str().map(str::to_string);
        let request_identifier = match &captures_doc["request_identifier"] {
            Value::Null => None,
            Value::String(text) => Some(text.clone()),
            _ => return Err(format!("inputs[{idx}] \"{}\" captures.json request_identifier must be a string", item.archive)),
        };
        let default_request = match (&source_http_request, &source_url) {
            (Some(req), _) => Some(req.clone()),
            (None, Some(url)) => capture::source_request_from_url(url).ok(),
            (None, None) => None,
        };

        let input_index = loaded_inputs.len();
        let mut capture_indices = Vec::with_capacity(listed.len());
        let mut seen_cap_names = HashSet::new();
        for (cidx, cap) in listed.iter().enumerate() {
            let cap_name = cap["name"]
                .as_str()
                .filter(|name| !name.trim().is_empty())
                .ok_or_else(|| format!("inputs[{idx}] captures[{cidx}] is missing a string name"))?;
            if !seen_cap_names.insert(cap_name.to_string()) {
                return Err(format!("inputs[{idx}] captures.json lists duplicate capture name \"{cap_name}\""));
            }
            let cap_path = cap["path"]
                .as_str()
                .filter(|path| safe_relative_entry(path))
                .ok_or_else(|| format!("inputs[{idx}] capture \"{cap_name}\" has an invalid path"))?;
            let Some(&size) = entry_sizes.get(cap_path) else {
                return Err(format!("inputs[{idx}] capture \"{cap_name}\" path \"{cap_path}\" is missing from archive"));
            };
            let kind = normalize_kind(cap["type"].as_str(), cap_path).to_string();
            let content_type = capture::content_type(Some(&kind), cap_path).to_string();
            let request = match cap.get("request") {
                Some(req) if req.is_object() => Some(req.clone()),
                Some(Value::Null) | None => default_request.clone(),
                _ => return Err(format!("inputs[{idx}] capture \"{cap_name}\" request must be a JSON object")),
            };
            let cap_index = loaded_captures.len();
            loaded_captures.push(LoadedCapture {
                id: format!("cap_{cap_index}"),
                input_index,
                name: cap_name.to_string(),
                path: cap_path.to_string(),
                kind,
                content_type,
                size,
                request,
            });
            capture_indices.push(cap_index);
        }

        *counts.entry(item.source_id.clone()).or_insert(0) += 1;
        loaded_inputs.push(LoadedInput {
            id: format!("in_{input_index}"),
            source_id: item.source_id,
            key: item.key,
            input_ref,
            archive_path,
            sha256: actual_sha,
            request_identifier,
            source_url,
            source_http_request,
            parcel,
            address,
            capture_indices,
        });
    }

    let missing: Vec<&str> = counts.iter().filter(|(_, count)| **count == 0).map(|(id, _)| id.as_str()).collect();
    if !missing.is_empty() {
        return Err(format!("missing inputs for declared dataset source(s): {}", missing.join(", ")));
    }
    Ok(LoadedInputs { inputs: loaded_inputs, captures: loaded_captures, counts })
}

fn validate_extract_provenance(prov_obj: &Map<String, Value>, target: &mut Map<String, Value>) -> Result<(), String> {
    for (field, value) in prov_obj {
        match field.as_str() {
            "from" => {}
            "member" | "selector" | "note" => {
                let text = value
                    .as_str()
                    .filter(|s| valid_string_key(s))
                    .ok_or_else(|| format!("provenance.{field} must be a non-empty single-line string"))?;
                target.insert(field.clone(), json!(text));
            }
            "byte_offset" | "byte_length" | "line" | "record_index" => {
                let num = value.as_u64().ok_or_else(|| format!("provenance.{field} must be a non-negative integer"))?;
                target.insert(field.clone(), json!(num));
            }
            "row" => {
                if value.as_u64().is_none() && value.as_str().filter(|s| valid_string_key(s)).is_none() {
                    return Err("provenance.row must be a non-negative integer or non-empty string".to_string());
                }
                target.insert(field.clone(), value.clone());
            }
            "lines" => {
                let arr = value.as_array().ok_or("provenance.lines must be an array of non-negative integers")?;
                if arr.iter().any(|item| item.as_u64().is_none()) {
                    return Err("provenance.lines must contain only non-negative integers".to_string());
                }
                target.insert(field.clone(), value.clone());
            }
            "rows" => {
                let arr = value.as_array().ok_or("provenance.rows must be an array")?;
                if arr.iter().any(|item| item.as_u64().is_none() && item.as_str().filter(|s| valid_string_key(s)).is_none()) {
                    return Err("provenance.rows must contain non-negative integers or non-empty strings".to_string());
                }
                target.insert(field.clone(), value.clone());
            }
            other => return Err(format!("unknown provenance field \"{other}\"")),
        }
    }
    Ok(())
}

fn publish_dir(stage_dir: tempfile::TempDir, output_abs: &Path, output_parent: &Path, display: &Path) -> Result<(), Fail> {
    if !output_abs.exists() {
        std::fs::rename(stage_dir.path(), output_abs)
            .map_err(|error| format!("cannot publish {}: {error}", display.display()))?;
        let _ = stage_dir.keep();
        return Ok(());
    }
    let backup = tempfile::Builder::new()
        .prefix(".assemble-old-")
        .tempdir_in(output_parent)
        .map_err(|error| format!("cannot prepare output replacement in {}: {error}", output_parent.display()))?;
    let old_slot = backup.path().join("old");
    std::fs::rename(output_abs, &old_slot).map_err(|error| format!("cannot replace {}: {error}", display.display()))?;
    if let Err(error) = std::fs::rename(stage_dir.path(), output_abs) {
        let _ = std::fs::rename(&old_slot, output_abs);
        return Err(format!("cannot publish {}: {error}", display.display()).into());
    }
    let _ = stage_dir.keep();
    Ok(())
}

pub fn run(args: &Args) -> Result<Done, Fail> {
    let deadline = Instant::now().checked_add(Duration::from_millis(args.timeout_ms)).ok_or("--timeout-ms is too large")?;
    let timeout_err = || crate::browser::Timeout(format!("Assembly timed out after {}ms", args.timeout_ms));

    let resolved = resolve(args)?;
    let (output_abs, output_parent) = check_output_target(&args.output)?;
    let params = match &args.params {
        Some(path) => {
            let bytes = std::fs::read(path).map_err(|error| format!("Cannot read {}: {error}", path.display()))?;
            match serde_json::from_slice::<Value>(&bytes) {
                Ok(value) if value.is_object() => value,
                _ => return Ok(invalid(args, &resolved, "--params requires a JSON object")),
            }
        }
        None => json!({}),
    };
    let raw_inputs = std::fs::read(&args.inputs).map_err(|error| format!("Cannot read {}: {error}", args.inputs.display()))?;
    let LoadedInputs { inputs, captures, counts: source_counts } = match load_inputs(args, &raw_inputs, &resolved) {
        Ok(loaded) => loaded,
        Err(reason) => return Ok(invalid(args, &resolved, &reason)),
    };
    if Instant::now() >= deadline {
        return Err(timeout_err().into());
    }

    let script_work = Work::new("assemble-script")?;
    let entry = script_work.0.join("handler.js");
    std::fs::write(&entry, &resolved.handler.bytes)?;

    let scratch_work = Work::new("assemble-scratch")?;
    let stage_dir = tempfile::Builder::new()
        .prefix(".assemble-")
        .tempdir_in(&output_parent)
        .map_err(|error| format!("cannot create staging directory in {}: {error}", output_parent.display()))?;
    let index_file = File::create_new(stage_dir.path().join("index.jsonl"))?;

    let assembler_id = match &resolved.handler.kind {
        scripts::HandlerKind::Assembler { id } => id.clone(),
        _ => String::new(),
    };
    let context_payload = json!({
        "dataset": {
            "state": resolved.loaded.state,
            "county": resolved.loaded.county,
            "id": args.dataset,
            "assembler": assembler_id,
            "sources": resolved.dataset_sources,
        },
        "inputs": inputs.iter().map(|input| {
            let caps: Vec<Value> = input.capture_indices.iter().map(|&idx| {
                let c = &captures[idx];
                json!({
                    "id": c.id,
                    "input_id": input.id,
                    "source_id": input.source_id,
                    "input_key": input.key,
                    "input_ref": input.input_ref,
                    "name": c.name,
                    "path": c.path,
                    "type": c.kind,
                    "content_type": c.content_type,
                    "size": c.size,
                    "request": c.request,
                })
            }).collect();
            json!({
                "id": input.id,
                "source_id": input.source_id,
                "key": input.key,
                "ref": input.input_ref,
                "sha256": input.sha256,
                "request_identifier": input.request_identifier,
                "source_url": input.source_url,
                "source_http_request": input.source_http_request,
                "parcel": input.parcel,
                "address": input.address,
                "captures": caps,
            })
        }).collect::<Vec<_>>(),
        "params": params,
    });

    let mut session = Session {
        scratch: &scratch_work.0,
        stage: stage_dir.path(),
        dataset: &args.dataset,
        resolved: &resolved,
        inputs: &inputs,
        captures: &captures,
        by_id: captures.iter().enumerate().map(|(i, c)| (c.id.clone(), i)).collect(),
        nested: HashMap::new(),
        index: BufWriter::new(index_file),
        emitted: HashSet::new(),
    };
    let mut line_streams: HashMap<u64, LineStream> = HashMap::new();
    let mut chunk_streams: HashMap<u64, ChunkStream> = HashMap::new();
    let mut spill_stores: HashMap<u64, SpillStore> = HashMap::new();
    let mut spill_cursors: HashMap<u64, SpillCursor> = HashMap::new();
    let mut next_handle: u64 = 1;
    let mut finished = false;

    let mut bridge = |method: &str, arguments: Value| -> Result<Value, String> {
        match method {
            "context" => Ok(context_payload.clone()),
            "readText" => {
                let opts = &arguments[1];
                let gunzip = opts["gunzip"].as_bool().unwrap_or(false);
                let encoding = opts["encoding"].as_str().unwrap_or("utf8");
                let stream = session.open_stream(&arguments[0], gunzip)?;
                let bytes = read_bounded(stream, "capture")?;
                Ok(Value::String(decode_text(&bytes, encoding)?))
            }
            "readBytes" => {
                let gunzip = arguments[1]["gunzip"].as_bool().unwrap_or(false);
                let stream = session.open_stream(&arguments[0], gunzip)?;
                let bytes = read_bounded(stream, "capture")?;
                Ok(Value::String(Base::Base64Pad.encode(&bytes)))
            }
            "listZipMembers" => {
                let cap_id = arguments[0].as_str().ok_or("missing capture id")?;
                let &cap_idx = session.by_id.get(cap_id).ok_or_else(|| format!("unknown capture \"{cap_id}\""))?;
                let nested = session.ensure_nested(cap_idx)?;
                let mut inner =
                    zip::ZipArchive::new(File::open(nested).map_err(|error| error.to_string())?).map_err(|e| e.to_string())?;
                let mut members = Vec::with_capacity(inner.len());
                for i in 0..inner.len() {
                    let entry = inner.by_index_raw(i).map_err(|error| error.to_string())?;
                    let name = entry.name().map_err(|error| error.to_string())?;
                    members.push(json!({
                        "name": name,
                        "size": entry.size(),
                        "compressed_size": entry.compressed_size(),
                        "is_dir": entry.is_dir(),
                    }));
                }
                Ok(Value::Array(members))
            }
            "openLines" => {
                if line_streams.len() + chunk_streams.len() >= MAX_OPEN_STREAMS {
                    return Err(format!("too many open streams (limit {MAX_OPEN_STREAMS}); close finished readers"));
                }
                let opts = &arguments[1];
                let gunzip = opts["gunzip"].as_bool().unwrap_or(false);
                let encoding = opts["encoding"].as_str().unwrap_or("utf8").to_string();
                let _ = decode_text(&[], &encoding)?;
                let max_line_bytes =
                    opts["maxLineBytes"].as_u64().map(|n| n.clamp(1, MAX_READ_BYTES) as usize).unwrap_or(DEFAULT_MAX_LINE_BYTES);
                let stream = session.open_stream(&arguments[0], gunzip)?;
                let handle = next_handle;
                next_handle += 1;
                line_streams.insert(
                    handle,
                    LineStream {
                        reader: BufReader::with_capacity(64 * 1024, stream),
                        encoding,
                        max_line_bytes,
                        line_num: 0,
                        byte_offset: 0,
                        done: false,
                    },
                );
                Ok(json!(handle))
            }
            "readLines" => {
                let handle = arguments[0].as_u64().ok_or("invalid stream handle")?;
                let max_lines = arguments[1].as_u64().unwrap_or(256) as usize;
                let stream = line_streams.get_mut(&handle).ok_or("stream is closed or unknown")?;
                let result = read_lines_batch(stream, max_lines)?;
                if stream.done {
                    line_streams.remove(&handle);
                }
                Ok(result)
            }
            "openChunks" => {
                if line_streams.len() + chunk_streams.len() >= MAX_OPEN_STREAMS {
                    return Err(format!("too many open streams (limit {MAX_OPEN_STREAMS}); close finished readers"));
                }
                let opts = &arguments[1];
                let gunzip = opts["gunzip"].as_bool().unwrap_or(false);
                let chunk_bytes = opts["chunkBytes"]
                    .as_u64()
                    .map(|n| n.clamp(1, MAX_CHUNK_BYTES as u64) as usize)
                    .unwrap_or(DEFAULT_CHUNK_BYTES);
                let stream = session.open_stream(&arguments[0], gunzip)?;
                let handle = next_handle;
                next_handle += 1;
                chunk_streams.insert(handle, ChunkStream { reader: stream, chunk_bytes, byte_offset: 0, done: false });
                Ok(json!(handle))
            }
            "readChunk" => {
                let handle = arguments[0].as_u64().ok_or("invalid chunk stream handle")?;
                let stream = chunk_streams.get_mut(&handle).ok_or("chunk stream is closed or unknown")?;
                let result = read_chunk_next(stream)?;
                if stream.done {
                    chunk_streams.remove(&handle);
                }
                Ok(result)
            }
            "spillCreate" => {
                if spill_stores.len() >= MAX_SPILL_STORES {
                    return Err(format!("too many open spill stores (limit {MAX_SPILL_STORES})"));
                }
                let buckets = match arguments[0].get("buckets") {
                    None | Some(Value::Null) => 64usize,
                    Some(v) => {
                        let n = v.as_u64().ok_or("spill store buckets must be a positive integer")? as usize;
                        if !(1..=MAX_SPILL_BUCKETS).contains(&n) {
                            return Err(format!("spill store buckets must be between 1 and {MAX_SPILL_BUCKETS}"));
                        }
                        n
                    }
                };
                let handle = next_handle;
                next_handle += 1;
                let dir = session.scratch.join(format!("spill-{handle}"));
                std::fs::create_dir_all(&dir).map_err(|error| format!("cannot create spill store: {error}"))?;
                spill_stores.insert(handle, SpillStore { dir, buckets, writers: HashMap::new(), order: VecDeque::new() });
                Ok(json!({ "handle": handle, "buckets": buckets }))
            }
            "spillPut" => {
                let handle = arguments[0].as_u64().ok_or("invalid spill store handle")?;
                let key = arguments[1].as_str().ok_or("spill store key must be a string")?;
                let store = spill_stores.get_mut(&handle).ok_or("spill store is closed or unknown")?;
                store.put(key, &arguments[2])?;
                Ok(Value::Null)
            }
            "spillOpenBucket" => {
                if spill_cursors.len() >= MAX_OPEN_STREAMS {
                    return Err(format!("too many open spill bucket cursors (limit {MAX_OPEN_STREAMS})"));
                }
                let handle = arguments[0].as_u64().ok_or("invalid spill store handle")?;
                let bucket = arguments[1].as_u64().ok_or("bucket index must be a non-negative integer")? as usize;
                let store = spill_stores.get_mut(&handle).ok_or("spill store is closed or unknown")?;
                let cursor = store.open_bucket(bucket)?;
                let cursor_handle = next_handle;
                next_handle += 1;
                spill_cursors.insert(cursor_handle, cursor);
                Ok(json!(cursor_handle))
            }
            "spillReadBucket" => {
                let cursor_handle = arguments[0].as_u64().ok_or("invalid spill cursor")?;
                let max_items = arguments[1].as_u64().unwrap_or(256) as usize;
                let cursor = spill_cursors.get_mut(&cursor_handle).ok_or("spill cursor is closed or unknown")?;
                let res = read_spill_batch(cursor, max_items)?;
                if cursor.done {
                    spill_cursors.remove(&cursor_handle);
                }
                Ok(res)
            }
            "close" => {
                if let Some(handle) = arguments[0].as_u64() {
                    line_streams.remove(&handle);
                    chunk_streams.remove(&handle);
                    spill_stores.remove(&handle);
                    spill_cursors.remove(&handle);
                }
                Ok(Value::Null)
            }
            "emit" => {
                session.emit(&arguments[0])?;
                Ok(Value::Null)
            }
            "finish" => {
                finished = true;
                Ok(Value::Null)
            }
            other => Err(format!("Unknown assembler call {other}")),
        }
    };

    let sandbox = Sandbox {
        root: script_work.0.clone(),
        cwd: script_work.0.clone(),
        timeout: deadline.saturating_duration_since(Instant::now()),
        network: false,
        ambient: false,
    };
    let ran = js::run(&entry, include_str!("assemble.js"), &sandbox, &mut bridge);
    match ran {
        Ok(out) => eprint!("{}{}", out.stdout, out.stderr),
        Err(failed) => {
            let (logs, error) = failed.stderr.split_at(failed.log_bytes);
            eprint!("{}{logs}", failed.stdout);
            if failed.timed_out {
                return Err(timeout_err().into());
            }
            let message = if error.is_empty() {
                format!("Assembler exited with code {}", failed.code)
            } else {
                error.trim_end().replace(&format!("{}/", script_work.0.display()), "")
            };
            return Err(message.into());
        }
    }
    if Instant::now() >= deadline {
        return Err(timeout_err().into());
    }
    if !finished {
        return Err("Assembler exited before completing".into());
    }
    session.index.flush()?;
    let count = session.emitted.len();
    drop(session);

    publish_dir(stage_dir, &output_abs, &output_parent, &args.output)?;

    let index_path = args.output.join("index.jsonl");
    let mut report = report_base(args, Some(&resolved));
    report["output_dir"] = json!(args.output);
    report["index"] = json!(index_path);
    report["count"] = json!(count);
    report["sources"] = json!(source_counts);

    let text = format!(
        "Assembled {count} records: {}\n  Dataset:        {}/{}/{}\n  Index:          {}\n  Config commit:  {}\n{}",
        args.output.display(),
        resolved.loaded.state,
        resolved.loaded.county,
        args.dataset,
        index_path.display(),
        resolved.loaded.origin.commit().unwrap_or("local"),
        resolved.handler.line(),
    );
    Ok(Done { json: report, text, passed: true })
}
