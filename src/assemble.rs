//! Offline dataset assembly (`prepare assemble`): compose declared source prepared ZIPs
//! into deterministic per-record prepared ZIPs plus a streaming `index.jsonl`.

use crate::canonical::pretty;
use crate::capture;
use crate::js::{self, Sandbox};
use crate::property::Work;
use crate::{nonempty, scripts, Done, Fail};
use cid::multibase::Base;
use clap::Args as ClapArgs;
use serde::de::{DeserializeSeed, MapAccess, SeqAccess, Visitor};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

const MAX_READ_BYTES: u64 = 64 << 20;
const MAX_FORWARD_BYTES: u64 = 255 << 20;
const MAX_META_BYTES: u64 = 4 << 20;
const DEFAULT_MAX_LINE_BYTES: usize = 16 << 20;
const DEFAULT_CHUNK_BYTES: usize = 65_536;
const MAX_CHUNK_BYTES: usize = 4 << 20;
const MAX_OPEN_STREAMS: usize = 64;
const MAX_SPILL_STORES: usize = 16;
const MAX_SPILL_BUCKETS: usize = 1024;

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

struct Resolved {
    loaded: scripts::CountyManifest,
    dataset_sources: Vec<String>,
    handler: scripts::Handler,
}

#[derive(Clone)]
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

#[derive(Clone)]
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

struct SpillStore {
    dir: PathBuf,
    buckets: usize,
    writers: HashMap<usize, BufWriter<File>>,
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

    fn put(&mut self, key: &str, value: &Value) -> Result<(), String> {
        if key.is_empty() {
            return Err("spill store key must be non-empty".to_string());
        }
        let bucket = self.bucket_for(key);
        let path = self.bucket_path(bucket);
        let writer = match self.writers.entry(bucket) {
            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::hash_map::Entry::Vacant(slot) => {
                let file = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&path)
                    .map_err(|error| format!("cannot open spill bucket: {error}"))?;
                slot.insert(BufWriter::new(file))
            }
        };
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

fn read_chunk_next(stream: &mut ChunkStream) -> Result<Value, String> {
    if stream.done {
        return Ok(json!({ "offset": stream.byte_offset, "bytes_base64": "", "done": true }));
    }
    let mut buf = vec![0u8; stream.chunk_bytes];
    let mut filled = 0usize;
    while filled < buf.len() {
        let n = stream.reader.read(&mut buf[filled..]).map_err(|error| format!("chunk read failed: {error}"))?;
        if n == 0 {
            stream.done = true;
            break;
        }
        filled += n;
    }
    let offset = stream.byte_offset;
    stream.byte_offset += filled as u64;
    let encoded = if filled == 0 { String::new() } else { Base::Base64Pad.encode(&buf[..filled]) };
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
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            continue;
        }
        let parsed: Value = serde_json::from_str(trimmed).map_err(|error| format!("corrupt spill entry: {error}"))?;
        items.push(parsed);
    }
    Ok(json!({ "items": items, "done": cursor.done }))
}

/// Parse JSON while rejecting duplicate object keys at every nesting level.
fn parse_strict_json(bytes: &[u8]) -> Result<Value, String> {
    struct StrictValue;
    struct StrictVisitor;

    impl<'de> DeserializeSeed<'de> for StrictValue {
        type Value = Value;
        fn deserialize<D: serde::Deserializer<'de>>(self, deserializer: D) -> Result<Value, D::Error> {
            deserializer.deserialize_any(StrictVisitor)
        }
    }

    impl<'de> Visitor<'de> for StrictVisitor {
        type Value = Value;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("any valid JSON value")
        }
        fn visit_bool<E>(self, v: bool) -> Result<Value, E> {
            Ok(Value::Bool(v))
        }
        fn visit_i64<E>(self, v: i64) -> Result<Value, E> {
            Ok(Value::from(v))
        }
        fn visit_u64<E>(self, v: u64) -> Result<Value, E> {
            Ok(Value::from(v))
        }
        fn visit_f64<E: serde::de::Error>(self, v: f64) -> Result<Value, E> {
            serde_json::Number::from_f64(v).map(Value::Number).ok_or_else(|| E::custom("non-finite JSON number"))
        }
        fn visit_str<E>(self, v: &str) -> Result<Value, E> {
            Ok(Value::String(v.to_owned()))
        }
        fn visit_string<E>(self, v: String) -> Result<Value, E> {
            Ok(Value::String(v))
        }
        fn visit_unit<E>(self) -> Result<Value, E> {
            Ok(Value::Null)
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
            let mut items = Vec::new();
            while let Some(item) = seq.next_element_seed(StrictValue)? {
                items.push(item);
            }
            Ok(Value::Array(items))
        }
        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
            let mut entries = Map::new();
            while let Some(key) = map.next_key::<String>()? {
                if entries.contains_key(&key) {
                    return Err(serde::de::Error::custom(format!("duplicate JSON key \"{key}\"")));
                }
                let value = map.next_value_seed(StrictValue)?;
                entries.insert(key, value);
            }
            Ok(Value::Object(entries))
        }
    }

    let mut de = serde_json::Deserializer::from_slice(bytes);
    let value = StrictValue.deserialize(&mut de).map_err(|error| error.to_string())?;
    de.end().map_err(|error| error.to_string())?;
    Ok(value)
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

fn sha256_file(path: &Path) -> Result<String, Fail> {
    let mut file = File::open(path).map_err(|error| format!("Cannot read {}: {error}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 65536];
    loop {
        let read = file.read(&mut buf)?;
        if read == 0 {
            break;
        }
        hasher.update(&buf[..read]);
    }
    Ok(hasher.finalize().iter().map(|b| format!("{b:02x}")).collect())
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

fn slugify_capture_name(raw: &str) -> String {
    let mut out = String::new();
    let mut prev_sep = true;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_sep = false;
        } else if matches!(ch, '-' | '_') && !prev_sep {
            out.push(ch);
            prev_sep = true;
        } else if !prev_sep {
            out.push('-');
            prev_sep = true;
        }
    }
    let trimmed = out.trim_matches(|c| c == '-' || c == '_');
    if trimmed.is_empty() {
        "capture".to_string()
    } else {
        trimmed.to_string()
    }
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

/// Open a bounded streaming reader over a single ZIP member on disk without unpacking it into RAM.
fn open_zip_entry_stream(zip_path: &Path, entry_name: &str, gunzip: bool) -> Result<Box<dyn Read>, String> {
    let file = File::open(zip_path).map_err(|error| format!("cannot open archive: {error}"))?;
    let mut archive = zip::ZipArchive::new(file).map_err(|error| format!("invalid ZIP archive: {error}"))?;
    let (data_start, compressed_size, method) = {
        let entry = archive.by_name(entry_name).map_err(|error| format!("missing ZIP member \"{entry_name}\": {error}"))?;
        if entry.is_dir() || entry.is_symlink() || entry.enclosed_name().is_none() {
            return Err(format!("ZIP member \"{entry_name}\" is not a safe regular file"));
        }
        let start = entry.data_start().ok_or_else(|| format!("cannot determine data offset for \"{entry_name}\""))?;
        (start, entry.compressed_size(), entry.compression())
    };
    let mut raw = File::open(zip_path).map_err(|error| format!("cannot reopen archive: {error}"))?;
    raw.seek(SeekFrom::Start(data_start)).map_err(|error| format!("seek failed for \"{entry_name}\": {error}"))?;
    let bounded = raw.take(compressed_size);
    let stream: Box<dyn Read> = match method {
        zip::CompressionMethod::Stored => Box::new(bounded),
        zip::CompressionMethod::Deflated => Box::new(flate2::read::DeflateDecoder::new(bounded)),
        other => return Err(format!("unsupported ZIP compression method {other:?} for \"{entry_name}\"")),
    };
    if gunzip {
        Ok(Box::new(flate2::read::MultiGzDecoder::new(stream)))
    } else {
        Ok(stream)
    }
}

/// Spill a nested ZIP capture once to a private scratch file in `work_dir` so its members can be inspected and streamed.
fn ensure_nested_zip<'a>(
    work_dir: &Path,
    cache: &'a mut HashMap<usize, PathBuf>,
    inputs: &[LoadedInput],
    cap: &LoadedCapture,
    cap_idx: usize,
) -> Result<&'a Path, String> {
    if let std::collections::hash_map::Entry::Vacant(slot) = cache.entry(cap_idx) {
        let src_input = &inputs[cap.input_index];
        let mut outer = zip::ZipArchive::new(
            File::open(&src_input.archive_path).map_err(|error| format!("cannot open input archive: {error}"))?,
        )
        .map_err(|error| error.to_string())?;
        let mut entry = outer.by_name(&cap.path).map_err(|error| format!("missing capture {}: {error}", cap.path))?;
        let spilled = work_dir.join(format!("nested-{cap_idx}.zip"));
        let mut out = File::create_new(&spilled).map_err(|error| format!("cannot stage nested zip: {error}"))?;
        std::io::copy(&mut entry, &mut out).map_err(|error| format!("cannot read nested zip \"{}\": {error}", cap.name))?;
        out.flush().map_err(|error| error.to_string())?;
        // Validate central directory immediately: no duplicate names, no symlinks, no path traversal.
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
        slot.insert(spilled);
    }
    Ok(cache.get(&cap_idx).expect("just inserted").as_path())
}

fn open_target_stream(
    work_dir: &Path,
    nested_cache: &mut HashMap<usize, PathBuf>,
    inputs: &[LoadedInput],
    captures: &[LoadedCapture],
    capture_by_id: &HashMap<String, usize>,
    target: &Value,
    gunzip: bool,
) -> Result<Box<dyn Read>, String> {
    let cap_id = target["capture"].as_str().ok_or("missing capture id")?;
    let &cap_idx = capture_by_id.get(cap_id).ok_or_else(|| format!("unknown capture \"{cap_id}\""))?;
    let cap = &captures[cap_idx];
    if let Some(member) = target["member"].as_str() {
        if !safe_relative_entry(member) {
            return Err(format!("unsafe ZIP member name \"{member}\""));
        }
        let nested_path = ensure_nested_zip(work_dir, nested_cache, inputs, cap, cap_idx)?;
        open_zip_entry_stream(nested_path, member, gunzip)
    } else {
        open_zip_entry_stream(&inputs[cap.input_index].archive_path, &cap.path, gunzip)
    }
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
    let mut buf = Vec::new();
    while lines.len() < cap && !stream.done {
        buf.clear();
        let mut total = 0usize;
        loop {
            let chunk = stream.reader.fill_buf().map_err(|error| format!("stream read failed: {error}"))?;
            if chunk.is_empty() {
                if total == 0 {
                    stream.done = true;
                }
                break;
            }
            if let Some(pos) = chunk.iter().position(|&b| b == b'\n') {
                let take = pos + 1;
                if total + take > stream.max_line_bytes {
                    return Err(format!("line {} exceeds maxLineBytes ({})", stream.line_num + 1, stream.max_line_bytes));
                }
                buf.extend_from_slice(&chunk[..take]);
                stream.reader.consume(take);
                total += take;
                break;
            }
            let take = chunk.len();
            if total + take > stream.max_line_bytes {
                return Err(format!("line {} exceeds maxLineBytes ({})", stream.line_num + 1, stream.max_line_bytes));
            }
            buf.extend_from_slice(chunk);
            stream.reader.consume(take);
            total += take;
        }
        if total == 0 {
            break;
        }
        let offset = stream.byte_offset;
        stream.byte_offset += total as u64;
        stream.line_num += 1;
        let mut slice = buf.as_slice();
        if let Some(stripped) = slice.strip_suffix(b"\n") {
            slice = stripped;
        }
        if let Some(stripped) = slice.strip_suffix(b"\r") {
            slice = stripped;
        }
        let text = decode_text(slice, &stream.encoding)?;
        lines.push(json!({ "line": stream.line_num, "offset": offset, "text": text }));
    }
    Ok(json!({ "lines": lines, "done": stream.done }))
}

fn resolve(args: &Args) -> Result<Resolved, Fail> {
    let state = nonempty(&args.state, "--state")?;
    let county = nonempty(&args.county, "--county")?;
    if !elephant_cli::manifest::valid_id(&args.dataset) {
        return Err(format!("invalid dataset id \"{}\"", args.dataset).into());
    }
    let store = scripts::available()?;
    let loaded = store.manifest(state, county)?;
    let Some(dataset) = loaded.manifest.datasets.get(&args.dataset) else {
        let known: Vec<&str> = loaded.manifest.datasets.keys().map(String::as_str).collect();
        return Err(format!("{} has no dataset \"{}\"; it has: {}", loaded.path, args.dataset, known.join(", ")).into());
    };
    let dataset_sources = dataset.sources.clone();
    let Some(handler) = store.dataset_assembler(state, county, &args.dataset)? else {
        return Err(format!(
            "dataset \"{}\" in {}/{} has no assemble handler (single-source passthrough datasets bypass prepare assemble)",
            args.dataset, loaded.state, loaded.county
        )
        .into());
    };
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
    }
    let abs = std::path::absolute(output).map_err(|error| format!("invalid --output {}: {error}", output.display()))?;
    let parent = abs.parent().ok_or_else(|| format!("--output {} must have a parent directory", output.display()))?.to_path_buf();
    std::fs::create_dir_all(&parent).map_err(|error| format!("cannot create {}: {error}", parent.display()))?;
    Ok((abs, parent))
}

fn load_inputs(args: &Args, raw: &[u8], resolved: &Resolved) -> Result<LoadedInputs, String> {
    let doc = parse_strict_json(raw).map_err(|error| format!("{} is invalid JSON: {error}", args.inputs.display()))?;
    let root = doc.as_object().ok_or("--inputs must contain a JSON object")?;
    for key in root.keys() {
        if !matches!(key.as_str(), "version" | "config_commit" | "inputs") {
            return Err(format!("unknown field \"{key}\" in --inputs"));
        }
    }
    match root.get("version") {
        Some(Value::Number(num)) if num.as_u64() == Some(1) => {}
        _ => return Err("--inputs requires integer \"version\": 1".to_string()),
    }
    if let Some(pin) = root.get("config_commit") {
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

    let entries = root
        .get("inputs")
        .and_then(Value::as_array)
        .filter(|list| !list.is_empty())
        .ok_or("--inputs requires a non-empty \"inputs\" array")?;

    let declared: BTreeSet<&str> = resolved.dataset_sources.iter().map(String::as_str).collect();
    let base_dir = args.inputs.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));

    let mut counts: BTreeMap<String, usize> = declared.iter().map(|s| ((*s).to_string(), 0)).collect();
    let mut seen_keys: HashSet<(String, String)> = HashSet::new();
    let mut seen_paths: HashSet<(String, PathBuf)> = HashSet::new();
    let mut loaded_inputs = Vec::with_capacity(entries.len());
    let mut loaded_captures = Vec::new();

    for (idx, item) in entries.iter().enumerate() {
        let obj = item.as_object().ok_or_else(|| format!("inputs[{idx}] must be an object"))?;
        for field in obj.keys() {
            if !matches!(field.as_str(), "source_id" | "key" | "archive" | "ref" | "sha256") {
                return Err(format!("unknown field \"{field}\" in inputs[{idx}]"));
            }
        }
        let source_id =
            obj.get("source_id").and_then(Value::as_str).ok_or_else(|| format!("inputs[{idx}].source_id must be a string"))?;
        if !elephant_cli::manifest::valid_id(source_id) {
            return Err(format!("inputs[{idx}].source_id \"{source_id}\" is not a valid logical id"));
        }
        if !declared.contains(source_id) {
            return Err(format!("inputs[{idx}].source_id \"{source_id}\" is not declared by dataset \"{}\"", args.dataset));
        }
        let key = obj.get("key").and_then(Value::as_str).ok_or_else(|| format!("inputs[{idx}].key must be a string"))?;
        if !valid_string_key(key) {
            return Err(format!("inputs[{idx}].key must be a non-empty single-line string"));
        }
        if !seen_keys.insert((source_id.to_string(), key.to_string())) {
            return Err(format!("duplicate input key \"{key}\" for source \"{source_id}\""));
        }
        let archive_raw =
            obj.get("archive").and_then(Value::as_str).ok_or_else(|| format!("inputs[{idx}].archive must be a string"))?;
        let input_ref = match obj.get("ref") {
            None | Some(Value::Null) => None,
            Some(Value::String(text)) if valid_string_key(text) => Some(text.clone()),
            _ => return Err(format!("inputs[{idx}].ref must be a non-empty single-line string")),
        };
        let expected_sha = match obj.get("sha256") {
            None => None,
            Some(Value::String(text)) if hex_of_len(text, 64) => Some(text.as_str()),
            _ => return Err(format!("inputs[{idx}].sha256 must be a 64-character lowercase hex string")),
        };

        let archive_path = resolve_input_archive(archive_raw, base_dir)?;
        let canonical = archive_path.canonicalize().map_err(|error| format!("cannot resolve {archive_raw}: {error}"))?;
        if !seen_paths.insert((source_id.to_string(), canonical)) {
            return Err(format!("duplicate input archive \"{archive_raw}\" for source \"{source_id}\""));
        }

        let actual_sha = sha256_file(&archive_path).map_err(|error| error.to_string())?;
        if let Some(expected) = expected_sha {
            if actual_sha != expected {
                return Err(format!(
                    "inputs[{idx}] archive \"{archive_raw}\" sha256 {actual_sha} does not match expected {expected}"
                ));
            }
        }

        let file = File::open(&archive_path).map_err(|error| format!("cannot open \"{archive_raw}\": {error}"))?;
        let mut zip =
            zip::ZipArchive::new(file).map_err(|error| format!("inputs[{idx}] \"{archive_raw}\" is not a valid ZIP: {error}"))?;
        if zip.has_duplicate_names() {
            return Err(format!("inputs[{idx}] \"{archive_raw}\" contains duplicate ZIP entries"));
        }
        let mut entry_sizes: HashMap<String, u64> = HashMap::new();
        for at in 0..zip.len() {
            let entry = zip.by_index_raw(at).map_err(|error| format!("inputs[{idx}] \"{archive_raw}\": {error}"))?;
            if entry.is_symlink() || entry.enclosed_name().is_none() {
                return Err(format!("inputs[{idx}] \"{archive_raw}\" contains an unsafe ZIP entry"));
            }
            if !entry.is_dir() {
                let name = entry.name().map_err(|error| format!("inputs[{idx}] \"{archive_raw}\": {error}"))?;
                entry_sizes.insert(name.to_string(), entry.size());
            }
        }

        let captures_bytes = read_zip_small(&mut zip, "captures.json")?
            .ok_or_else(|| format!("inputs[{idx}] \"{archive_raw}\" is missing captures.json"))?;
        let captures_doc: Value = serde_json::from_slice(&captures_bytes)
            .map_err(|error| format!("inputs[{idx}] \"{archive_raw}\" has invalid captures.json: {error}"))?;
        let listed = captures_doc["captures"]
            .as_array()
            .filter(|list| !list.is_empty())
            .ok_or_else(|| format!("inputs[{idx}] \"{archive_raw}\" captures.json must contain a non-empty captures array"))?;

        let read_optional_json = |zip: &mut zip::ZipArchive<File>, candidates: &[&str]| -> Result<Option<Value>, String> {
            for candidate in candidates {
                if let Some(bytes) = read_zip_small(zip, candidate)? {
                    let parsed: Value = serde_json::from_slice(&bytes)
                        .map_err(|error| format!("inputs[{idx}] \"{archive_raw}\" has invalid {candidate}: {error}"))?;
                    if !parsed.is_object() {
                        return Err(format!("inputs[{idx}] \"{archive_raw}\" {candidate} must be a JSON object"));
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
            _ => return Err(format!("inputs[{idx}] \"{archive_raw}\" captures.json request_identifier must be a string")),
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

        *counts.entry(source_id.to_string()).or_insert(0) += 1;
        loaded_inputs.push(LoadedInput {
            id: format!("in_{input_index}"),
            source_id: source_id.to_string(),
            key: key.to_string(),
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

#[allow(clippy::too_many_arguments)]
fn write_assembled_record(
    stage_dir: &Path,
    index_writer: &mut BufWriter<File>,
    emitted_keys: &mut HashSet<String>,
    resolved: &Resolved,
    dataset_id: &str,
    inputs: &[LoadedInput],
    captures: &[LoadedCapture],
    capture_by_id: &HashMap<String, usize>,
    record: &Value,
) -> Result<(), String> {
    let record_key = record["record_key"]
        .as_str()
        .filter(|key| valid_string_key(key))
        .ok_or("emit() record_key must be a non-empty single-line string")?;
    if !emitted_keys.insert(record_key.to_string()) {
        return Err(format!("duplicate emitted record_key \"{record_key}\""));
    }

    let check_optional_object = |field: &str| -> Result<Option<&Value>, String> {
        match record.get(field) {
            None | Some(Value::Null) => Ok(None),
            Some(value) if value.is_object() => Ok(Some(value)),
            _ => Err(format!("emit() {field} must be a JSON object or null")),
        }
    };
    let parcel = check_optional_object("parcel")?;
    let address = check_optional_object("address")?;
    let explicit_request = check_optional_object("source_http_request")?;

    let cap_specs =
        record["captures"].as_array().filter(|list| !list.is_empty()).ok_or("emit() requires a non-empty captures array")?;

    let mut used_names: HashSet<String> = HashSet::new();
    let mut manifest_entries: Vec<Value> = Vec::with_capacity(cap_specs.len());
    let mut zip_files: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let mut contributing: BTreeMap<(String, String), usize> = BTreeMap::new();
    let mut distinct_requests: BTreeMap<String, Value> = BTreeMap::new();
    let mut first_url: Option<String> = None;

    for (idx, spec) in cap_specs.iter().enumerate() {
        let mode = spec["kind"].as_str().unwrap_or("capture");
        let (src_cap, src_input, out_name, out_kind, raw_bytes, mut prov_map) = match mode {
            "capture" => {
                let from_id = spec["from"].as_str().ok_or_else(|| format!("captures[{idx}] requires a valid source capture"))?;
                let Some(&cap_idx) = capture_by_id.get(from_id) else {
                    return Err(format!("captures[{idx}] references unknown capture \"{from_id}\""));
                };
                let src_cap = &captures[cap_idx];
                let src_input = &inputs[src_cap.input_index];
                let out_name = match spec.get("name") {
                    Some(Value::String(name)) => {
                        if !valid_capture_name(name) {
                            return Err(format!(
                                "invalid capture name \"{name}\"; use lowercase ASCII letters, digits, '-' or '_'"
                            ));
                        }
                        name.clone()
                    }
                    None | Some(Value::Null) => format!("{}--{}", src_input.source_id, slugify_capture_name(&src_cap.name)),
                    _ => return Err(format!("captures[{idx}].name must be a string")),
                };
                let input_file =
                    File::open(&src_input.archive_path).map_err(|error| format!("cannot open input archive: {error}"))?;
                let mut src_zip = zip::ZipArchive::new(input_file).map_err(|error| error.to_string())?;
                let src_entry =
                    src_zip.by_name(&src_cap.path).map_err(|error| format!("missing capture {}: {error}", src_cap.path))?;
                let mut raw_bytes = Vec::new();
                src_entry.take(MAX_FORWARD_BYTES + 1).read_to_end(&mut raw_bytes).map_err(|error| error.to_string())?;
                if raw_bytes.len() as u64 > MAX_FORWARD_BYTES {
                    return Err(format!(
                        "forwarded capture \"{out_name}\" exceeds 255 MiB limit; extract per-record evidence instead of copying a bulk archive"
                    ));
                }
                (src_cap, src_input, out_name, src_cap.kind.clone(), raw_bytes, Map::new())
            }
            "extract" => {
                let prov_obj =
                    spec["provenance"].as_object().ok_or_else(|| format!("captures[{idx}] requires a provenance object"))?;
                let from_id = prov_obj
                    .get("from")
                    .and_then(Value::as_str)
                    .ok_or_else(|| format!("captures[{idx}].provenance.from must reference a source capture"))?;
                let Some(&cap_idx) = capture_by_id.get(from_id) else {
                    return Err(format!("captures[{idx}] references unknown capture \"{from_id}\""));
                };
                let src_cap = &captures[cap_idx];
                let src_input = &inputs[src_cap.input_index];
                let out_name = spec["name"]
                    .as_str()
                    .filter(|name| valid_capture_name(name))
                    .ok_or_else(|| {
                        format!(
                            "captures[{idx}] extracted capture requires a valid lowercase ASCII name (letters, digits, '-' or '_')"
                        )
                    })?
                    .to_string();
                let (default_kind, raw_bytes) = if let Some(json_val) = spec.get("json") {
                    ("json", pretty(json_val).into_bytes())
                } else if let Some(text) = spec.get("text").and_then(Value::as_str) {
                    ("txt", text.as_bytes().to_vec())
                } else if let Some(b64) = spec.get("bytes_base64").and_then(Value::as_str) {
                    let bytes =
                        Base::Base64Pad.decode(b64).map_err(|error| format!("captures[{idx}] invalid binary bytes: {error}"))?;
                    ("bin", bytes)
                } else {
                    return Err(format!("captures[{idx}] extracted capture requires json, text, or bytes"));
                };
                let out_kind = match spec.get("type") {
                    None | Some(Value::Null) => default_kind.to_string(),
                    Some(Value::String(kind)) => parse_kind_token(kind)
                        .ok_or_else(|| format!("captures[{idx}] unsupported capture type \"{kind}\""))?
                        .to_string(),
                    _ => return Err(format!("captures[{idx}].type must be a string")),
                };
                let mut extra = Map::new();
                validate_extract_provenance(prov_obj, &mut extra)?;
                (src_cap, src_input, out_name, out_kind, raw_bytes, extra)
            }
            other => return Err(format!("unsupported capture mode \"{other}\"")),
        };

        if !used_names.insert(out_name.clone()) {
            return Err(format!(
                "duplicate capture name \"{out_name}\" in record \"{record_key}\"; supply an explicit unique name"
            ));
        }
        if raw_bytes.is_empty() {
            return Err(format!("capture \"{out_name}\" in record \"{record_key}\" is empty"));
        }

        let out_path = format!("captures/{out_name}.{out_kind}");
        zip_files.insert(out_path.clone(), raw_bytes);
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
        prov.extend(std::mem::take(&mut prov_map));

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
            let input = &inputs[input_index];
            json!({
                "source_id": input.source_id,
                "key": input.key,
                "ref": input.input_ref,
                "sha256": input.sha256,
            })
        })
        .collect();

    let assembler_id = match &resolved.handler.kind {
        scripts::HandlerKind::Assembler { id } => id.as_str(),
        _ => "",
    };
    let captures_manifest = json!({
        "version": 2,
        "request_identifier": record_key,
        "sourceUrl": first_url,
        "assembly": {
            "dataset": dataset_id,
            "assembler": assembler_id,
            "record_key": record_key,
            "config_commit": resolved.loaded.origin.commit(),
            "sources": sources_meta,
        },
        "captures": manifest_entries,
    });
    zip_files.insert("captures.json".to_string(), pretty(&captures_manifest).into_bytes());

    if let Some(parcel) = parcel {
        zip_files.insert("parcel.json".to_string(), pretty(parcel).into_bytes());
    }
    if let Some(address) = address {
        zip_files.insert("address.json".to_string(), pretty(address).into_bytes());
    }
    if let Some(req) = explicit_request {
        zip_files.insert("source_http_request.json".to_string(), pretty(req).into_bytes());
    } else if distinct_requests.len() == 1 {
        let only_req = distinct_requests.values().next().expect("length checked");
        zip_files.insert("source_http_request.json".to_string(), pretty(only_req).into_bytes());
    }

    let key_hash = sha256_hex(record_key.as_bytes());
    let rel_archive = format!("records/{}/{key_hash}.zip", &key_hash[..2]);
    let full_archive = stage_dir.join(&rel_archive);
    if let Some(parent) = full_archive.parent() {
        std::fs::create_dir_all(parent).map_err(|error| format!("cannot create {}: {error}", parent.display()))?;
    }

    let mut archive_buf = Vec::new();
    {
        let mut writer = zip::ZipWriter::new(std::io::Cursor::new(&mut archive_buf));
        let opts = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        for (name, bytes) in &zip_files {
            writer.start_file(name.as_str(), opts).map_err(|error| error.to_string())?;
            writer.write_all(bytes).map_err(|error| error.to_string())?;
        }
        writer.finish().map_err(|error| error.to_string())?;
    }
    let archive_sha256 = sha256_hex(&archive_buf);
    std::fs::write(&full_archive, &archive_buf).map_err(|error| format!("cannot write {}: {error}", full_archive.display()))?;

    let index_row = json!({
        "record_key": record_key,
        "archive": rel_archive,
        "archive_sha256": archive_sha256,
        "captures": manifest_entries.len(),
        "sources": sources_meta,
    });
    serde_json::to_writer(&mut *index_writer, &index_row).map_err(|error| error.to_string())?;
    index_writer.write_all(b"\n").map_err(|error| error.to_string())?;
    Ok(())
}

pub fn run(args: &Args) -> Result<Done, Fail> {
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

    let deadline = Instant::now().checked_add(Duration::from_millis(args.timeout_ms)).ok_or("--timeout-ms is too large")?;
    let timeout_err = || crate::browser::Timeout(format!("Assembly timed out after {}ms", args.timeout_ms));

    let script_work = Work::new("assemble-script")?;
    let entry = script_work.0.join("handler.js");
    std::fs::write(&entry, &resolved.handler.bytes)?;

    let scratch_work = Work::new("assemble-scratch")?;
    let stage_dir = tempfile::Builder::new()
        .prefix(".assemble-")
        .tempdir_in(&output_parent)
        .map_err(|error| format!("cannot create staging directory in {}: {error}", output_parent.display()))?;
    let index_file = File::create_new(stage_dir.path().join("index.jsonl"))?;
    let mut index_writer = BufWriter::new(index_file);

    let capture_by_id: HashMap<String, usize> = captures.iter().enumerate().map(|(i, c)| (c.id.clone(), i)).collect();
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

    let mut nested_zips: HashMap<usize, PathBuf> = HashMap::new();
    let mut line_streams: HashMap<u64, LineStream> = HashMap::new();
    let mut chunk_streams: HashMap<u64, ChunkStream> = HashMap::new();
    let mut spill_stores: HashMap<u64, SpillStore> = HashMap::new();
    let mut spill_cursors: HashMap<u64, SpillCursor> = HashMap::new();
    let mut next_handle: u64 = 1;
    let mut emitted_keys: HashSet<String> = HashSet::new();
    let mut finished = false;

    let mut bridge = |method: &str, arguments: Value| -> Result<Value, String> {
        match method {
            "context" => Ok(context_payload.clone()),
            "readText" => {
                let opts = &arguments[1];
                let gunzip = opts["gunzip"].as_bool().unwrap_or(false);
                let encoding = opts["encoding"].as_str().unwrap_or("utf8");
                let stream = open_target_stream(
                    &scratch_work.0,
                    &mut nested_zips,
                    &inputs,
                    &captures,
                    &capture_by_id,
                    &arguments[0],
                    gunzip,
                )?;
                let bytes = read_bounded(stream, "capture")?;
                Ok(Value::String(decode_text(&bytes, encoding)?))
            }
            "readBytes" => {
                let gunzip = arguments[1]["gunzip"].as_bool().unwrap_or(false);
                let stream = open_target_stream(
                    &scratch_work.0,
                    &mut nested_zips,
                    &inputs,
                    &captures,
                    &capture_by_id,
                    &arguments[0],
                    gunzip,
                )?;
                let bytes = read_bounded(stream, "capture")?;
                Ok(Value::String(Base::Base64Pad.encode(&bytes)))
            }
            "listZipMembers" => {
                let cap_id = arguments[0].as_str().ok_or("missing capture id")?;
                let &cap_idx = capture_by_id.get(cap_id).ok_or_else(|| format!("unknown capture \"{cap_id}\""))?;
                let nested_path = ensure_nested_zip(&scratch_work.0, &mut nested_zips, &inputs, &captures[cap_idx], cap_idx)?;
                let mut inner = zip::ZipArchive::new(File::open(nested_path).map_err(|error| error.to_string())?)
                    .map_err(|e| e.to_string())?;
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
                let stream = open_target_stream(
                    &scratch_work.0,
                    &mut nested_zips,
                    &inputs,
                    &captures,
                    &capture_by_id,
                    &arguments[0],
                    gunzip,
                )?;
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
            "closeStream" => {
                if let Some(handle) = arguments[0].as_u64() {
                    line_streams.remove(&handle);
                }
                Ok(Value::Null)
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
                let stream = open_target_stream(
                    &scratch_work.0,
                    &mut nested_zips,
                    &inputs,
                    &captures,
                    &capture_by_id,
                    &arguments[0],
                    gunzip,
                )?;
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
            "closeChunkStream" => {
                if let Some(handle) = arguments[0].as_u64() {
                    chunk_streams.remove(&handle);
                }
                Ok(Value::Null)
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
                let dir = scratch_work.0.join(format!("spill-{handle}"));
                std::fs::create_dir_all(&dir).map_err(|error| format!("cannot create spill store: {error}"))?;
                spill_stores.insert(handle, SpillStore { dir, buckets, writers: HashMap::new() });
                Ok(json!({ "handle": handle, "buckets": buckets }))
            }
            "spillPut" => {
                let handle = arguments[0].as_u64().ok_or("invalid spill store handle")?;
                let key = arguments[1].as_str().ok_or("spill store key must be a string")?;
                let store = spill_stores.get_mut(&handle).ok_or("spill store is closed or unknown")?;
                store.put(key, &arguments[2])?;
                Ok(Value::Null)
            }
            "spillPutBatch" => {
                let handle = arguments[0].as_u64().ok_or("invalid spill store handle")?;
                let entries = arguments[1].as_array().ok_or("spillPutBatch requires an array")?;
                let store = spill_stores.get_mut(&handle).ok_or("spill store is closed or unknown")?;
                for pair in entries {
                    let pair = pair.as_array().filter(|p| p.len() == 2).ok_or("each batch item must be [key, value]")?;
                    let key = pair[0].as_str().ok_or("spill store key must be a string")?;
                    store.put(key, &pair[1])?;
                }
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
            "spillCloseBucket" => {
                if let Some(cursor_handle) = arguments[0].as_u64() {
                    spill_cursors.remove(&cursor_handle);
                }
                Ok(Value::Null)
            }
            "spillClose" => {
                if let Some(handle) = arguments[0].as_u64() {
                    spill_stores.remove(&handle);
                }
                Ok(Value::Null)
            }
            "emit" => {
                write_assembled_record(
                    stage_dir.path(),
                    &mut index_writer,
                    &mut emitted_keys,
                    &resolved,
                    &args.dataset,
                    &inputs,
                    &captures,
                    &capture_by_id,
                    &arguments[0],
                )?;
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
    index_writer.flush()?;
    drop(index_writer);

    if output_abs.exists() {
        let backup = tempfile::Builder::new()
            .prefix(".assemble-old-")
            .tempdir_in(&output_parent)
            .map_err(|error| format!("cannot prepare output replacement in {}: {error}", output_parent.display()))?;
        let old_slot = backup.path().join("old");
        std::fs::rename(&output_abs, &old_slot).map_err(|error| format!("cannot replace {}: {error}", args.output.display()))?;
        if let Err(error) = std::fs::rename(stage_dir.path(), &output_abs) {
            let _ = std::fs::rename(&old_slot, &output_abs);
            return Err(format!("cannot publish {}: {error}", args.output.display()).into());
        }
        let _ = stage_dir.keep();
    } else {
        std::fs::rename(stage_dir.path(), &output_abs)
            .map_err(|error| format!("cannot publish {}: {error}", args.output.display()))?;
        let _ = stage_dir.keep();
    }

    let count = emitted_keys.len();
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
