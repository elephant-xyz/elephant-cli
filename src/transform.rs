//! `transform`: turn what `prepare` captured for one parcel into lexicon
//! data-group files, ready for `validate` and `hash`.
//!
//! Two modes, chosen by the options given:
//! - **seed** (`--input-zip` only): a `seed.csv` row becomes the seed records.
//! - **handler** (`--transform-zip`): a Transform v2 handler package writes
//!   entities and relationships through a small API, and the CLI builds the
//!   data-group root from the relationships it was given.

use crate::canonical::stringify;
use crate::capture;
use crate::js::{self, MemFs, Sandbox};
use crate::ledger;
use crate::property::Property;
use crate::validate::Shared;
use crate::Fail;
use elephant_cli::diag;
use regex::Regex;
use serde_json::{json, Map, Value};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

static REASON: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Z][A-Z0-9_]{0,63}$").expect("static regex"));

const WORK_ROOT: &str = "/work";
const MAX_ZIP_ENTRIES: usize = 65_536;
const MAX_ZIP_BYTES: u64 = 1 << 30;
const MAX_ZIP_CD_BYTES: u64 = 64 << 20;
const MAX_ZIP64_EXTENSIBLE_BYTES: u64 = 64 * 1024;
const IO_CHUNK_BYTES: usize = 64 * 1024;
/// Larger outputs are packed on disk, so that parallel transforms need little memory.
const MAX_BUFFERED_BYTES: usize = 4 << 20;

pub enum Package<'a> {
    Bytes(&'a [u8]),
    Zip(&'a Path),
}

pub struct Options<'a> {
    pub input: &'a Path,
    pub output: &'a Path,
    /// Takes the bytes of the output ZIP, which is then not written to `output`.
    pub kept: Option<&'a RefCell<Vec<u8>>>,
    pub package: Option<Package<'a>>,
    pub group: Option<&'a str>,
    pub embed_captures: bool,
    pub allow_outcomes: bool,
    pub validate: bool,
    pub timeout_ms: Option<u64>,
}

pub struct Decision {
    pub outcome: &'static str,
    pub reason: String,
}

pub enum Done {
    Produced {
        mode: &'static str,
        /// The files written under `data/` in the output ZIP.
        files: Vec<String>,
        validation: Option<crate::validate::Checked>,
    },
    Invalid {
        mode: &'static str,
        validation: crate::validate::Checked,
    },
    Decided(Decision),
}

/// Write a value the way 1.x did: compact, as `JSON.stringify` prints it.
fn save(fs: &mut MemFs, rel: &str, value: &Value) -> Result<(), Fail> {
    Ok(fs.write(rel, stringify(value).into_bytes())?)
}

fn parse_json(name: &str, bytes: &[u8]) -> Result<Value, Fail> {
    Ok(serde_json::from_slice(bytes).map_err(|error| format!("{name}: {error}"))?)
}

fn link(name: &str) -> Value {
    json!({ "/": format!("./{name}") })
}

fn check_interrupted() -> Result<(), Fail> {
    if let Some(sig) = crate::signal::caught() {
        return Err(format!("Transform interrupted by signal {sig}").into());
    }
    Ok(())
}

fn le_u32(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

fn le_u64(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes([
        bytes[at],
        bytes[at + 1],
        bytes[at + 2],
        bytes[at + 3],
        bytes[at + 4],
        bytes[at + 5],
        bytes[at + 6],
        bytes[at + 7],
    ])
}

fn absolute_zip_name(raw: &str) -> bool {
    raw.starts_with(['/', '\\'])
        || raw.split(['/', '\\']).any(|part| part.as_bytes().get(1) == Some(&b':') && part.as_bytes()[0].is_ascii_alphabetic())
}

/// Fail closed on ZIP EOCD/ZIP64 entry-count, disk metadata, and central-directory bounds
/// before `ZipArchive::new` allocates the central-directory index.
fn check_zip_directory(opened: &mut std::fs::File, file: &Path, len: u64) -> Result<(), Fail> {
    let invalid = |why: &str| Fail::from(format!("{} is not a ZIP file: {why}", file.display()));
    if len < 22 {
        return Err(invalid("archive is truncated"));
    }
    let tail_start = len.saturating_sub(65_557 + 20);
    opened.seek(SeekFrom::Start(tail_start))?;
    let mut tail = Vec::new();
    opened.read_to_end(&mut tail)?;
    if tail.len() < 22 {
        return Err(invalid("archive is truncated"));
    }
    let Some(pos) = (0..=tail.len() - 22).rev().find(|&pos| {
        tail[pos..pos + 4] == [0x50, 0x4b, 0x05, 0x06]
            && pos + 22 + usize::from(u16::from_le_bytes([tail[pos + 20], tail[pos + 21]])) == tail.len()
    }) else {
        return Err(invalid("missing end of central directory"));
    };
    let eocd_abs = tail_start + pos as u64;
    let disk_num = u16::from_le_bytes([tail[pos + 4], tail[pos + 5]]);
    let cd_disk = u16::from_le_bytes([tail[pos + 6], tail[pos + 7]]);
    let disk_entries = u64::from(u16::from_le_bytes([tail[pos + 8], tail[pos + 9]]));
    let mut entries = u64::from(u16::from_le_bytes([tail[pos + 10], tail[pos + 11]]));
    let mut cd_size = u64::from(le_u32(&tail, pos + 12));
    let mut cd_offset = u64::from(le_u32(&tail, pos + 16));
    let mut cd_limit = eocd_abs;
    let has_z64_locator = pos >= 20 && tail[pos - 20..pos - 16] == [0x50, 0x4b, 0x06, 0x07];
    if (cd_size == 0xFFFF_FFFF || cd_offset == 0xFFFF_FFFF) && !has_z64_locator {
        return Err(invalid("missing ZIP64 end of central directory locator"));
    }
    if has_z64_locator {
        let loc_pos = pos - 20;
        let z64_disk = le_u32(&tail, loc_pos + 4);
        let z64_off = le_u64(&tail, loc_pos + 8);
        let total_disks = le_u32(&tail, loc_pos + 16);
        let loc_abs = tail_start + loc_pos as u64;
        if z64_disk != 0 || total_disks > 1 {
            return Err(invalid("multi-disk ZIP64 archives are not supported"));
        }
        if z64_off.checked_add(56).is_none_or(|end| end > loc_abs) {
            return Err(invalid("invalid ZIP64 end of central directory offset"));
        }
        opened.seek(SeekFrom::Start(z64_off))?;
        let mut z64 = [0u8; 56];
        opened.read_exact(&mut z64)?;
        if z64[0..4] != [0x50, 0x4b, 0x06, 0x06] {
            return Err(invalid("invalid ZIP64 end of central directory signature"));
        }
        let z64_size = le_u64(&z64, 4);
        if z64_size < 44
            || z64_size - 44 > MAX_ZIP64_EXTENSIBLE_BYTES
            || z64_off.checked_add(12).and_then(|v| v.checked_add(z64_size)) != Some(loc_abs)
        {
            return Err(invalid("invalid ZIP64 end of central directory record size"));
        }
        if le_u32(&z64, 16) != 0 || le_u32(&z64, 20) != 0 {
            return Err(invalid("multi-disk ZIP64 archives are not supported"));
        }
        let z64_disk_entries = le_u64(&z64, 24);
        entries = le_u64(&z64, 32);
        if z64_disk_entries != entries {
            return Err(invalid("inconsistent ZIP64 disk entry count"));
        }
        cd_size = le_u64(&z64, 40);
        cd_offset = le_u64(&z64, 48);
        cd_limit = z64_off;
    } else if disk_num != 0 || cd_disk != 0 || disk_entries != entries {
        return Err(invalid("multi-disk or inconsistent ZIP end of central directory"));
    }
    if entries > MAX_ZIP_ENTRIES as u64 {
        return Err(format!("{}: archive exceeds {MAX_ZIP_ENTRIES} entries", file.display()).into());
    }
    if cd_size > MAX_ZIP_CD_BYTES {
        return Err(format!("{}: archive central directory exceeds {MAX_ZIP_CD_BYTES} bytes", file.display()).into());
    }
    if cd_offset.checked_add(cd_size) != Some(cd_limit) {
        return Err(invalid("central directory bounds do not match archive footer"));
    }
    if entries.saturating_mul(46) > cd_size {
        return Err(invalid("central directory entry count exceeds directory size"));
    }
    // Walk the bounded central directory sequentially so `ZipArchive::new` is guaranteed
    // to accept this exact footer (no fallback to an earlier ambiguous EOCD).
    opened.seek(SeekFrom::Start(cd_offset))?;
    let mut reader = BufReader::with_capacity(IO_CHUNK_BYTES, &mut *opened);
    let mut cursor = 0u64;
    let mut seen = 0u64;
    let mut header = [0u8; 46];
    while cursor < cd_size {
        check_interrupted()?;
        if seen >= entries || cd_size - cursor < 46 {
            return Err(invalid("invalid central directory entry header"));
        }
        reader.read_exact(&mut header)?;
        if header[0..4] != [0x50, 0x4b, 0x01, 0x02] {
            return Err(invalid("invalid central directory entry header"));
        }
        let skip = u64::from(u16::from_le_bytes([header[28], header[29]]))
            + u64::from(u16::from_le_bytes([header[30], header[31]]))
            + u64::from(u16::from_le_bytes([header[32], header[33]]));
        let step = 46 + skip;
        if step > cd_size - cursor {
            return Err(invalid("truncated central directory entry"));
        }
        std::io::copy(&mut (&mut reader).take(skip), &mut std::io::sink())?;
        cursor += step;
        seen += 1;
    }
    if seen != entries {
        return Err(invalid("central directory entry count mismatch"));
    }
    opened.seek(SeekFrom::Start(0))?;
    Ok(())
}

/// Unpack a ZIP archive into `prefix/` inside `fs` without touching the host filesystem.
/// Entries escaping the archive root or using absolute/drive-qualified paths are ignored;
/// total entries and bytes are bounded.
fn unzip_into(file: &Path, fs: &mut MemFs, prefix: &str) -> Result<(), Fail> {
    let mut opened = std::fs::File::open(file).map_err(|error| format!("cannot read {}: {error}", file.display()))?;
    let len = opened.metadata()?.len();
    if len > MAX_ZIP_BYTES {
        return Err(format!("{}: archive size exceeds {MAX_ZIP_BYTES} bytes", file.display()).into());
    }
    check_zip_directory(&mut opened, file, len)?;
    let mut archive = zip::ZipArchive::new(opened).map_err(|error| format!("{} is not a ZIP file: {error}", file.display()))?;
    if archive.has_duplicate_names() {
        return Err(format!("{}: archive contains duplicate entry names", file.display()).into());
    }
    if archive.len() > MAX_ZIP_ENTRIES {
        return Err(format!("{}: archive exceeds {MAX_ZIP_ENTRIES} entries", file.display()).into());
    }
    fs.mkdir(prefix, true)?;
    let mut chunk = [0u8; IO_CHUNK_BYTES];
    for at in 0..archive.len() {
        check_interrupted()?;
        let mut entry = archive.by_index(at)?;
        if entry.name().is_ok_and(|raw| absolute_zip_name(&raw)) {
            continue;
        }
        let Some(name) = entry.enclosed_name() else {
            continue;
        };
        let name_str = name.to_string_lossy();
        if name_str.is_empty() {
            continue;
        }
        let rel = format!("{prefix}/{name_str}");
        if entry.is_dir() {
            fs.mkdir(&rel, true)?;
            continue;
        }
        if fs.is_file(&rel) {
            return Err(format!("{}: duplicate normalized entry {name_str}", file.display()).into());
        }
        if let Some((parent, _)) = rel.rsplit_once('/') {
            fs.mkdir(parent, true)?;
        }
        let declared = entry.size();
        let budget = fs.remaining_bytes();
        if declared > budget {
            return Err(format!("{}: unpacked size exceeds {MAX_ZIP_BYTES} bytes", file.display()).into());
        }
        let mut bytes = Vec::new();
        loop {
            check_interrupted()?;
            let read = entry.read(&mut chunk)?;
            if read == 0 {
                break;
            }
            if bytes.len() as u64 + read as u64 > budget {
                return Err(format!("{}: unpacked size exceeds {MAX_ZIP_BYTES} bytes", file.display()).into());
            }
            bytes.extend_from_slice(&chunk[..read]);
        }
        if bytes.len() as u64 != declared {
            return Err(format!(
                "{}: entry {name_str} size mismatch (declared {declared}, read {})",
                file.display(),
                bytes.len()
            )
            .into());
        }
        fs.write(&rel, bytes)?;
    }
    Ok(())
}

/// Verify every staged JSON file parses and every individual source links to a tar.gz archive.
fn check_sources(data: &BTreeMap<String, Vec<u8>>) -> Result<(), Fail> {
    for (name, bytes) in data.iter().filter(|(name, _)| name.ends_with(".json")) {
        check_interrupted()?;
        let parsed = parse_json(name, bytes)?;
        for doc in crate::archive::documents(&parsed) {
            crate::archive::pointer(doc).map_err(|error| format!("{name}: {error}"))?;
        }
    }
    Ok(())
}

fn zip_stem(path: &Path) -> String {
    let resolved = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let name = resolved.file_name().unwrap_or_default().to_string_lossy();
    if name.to_ascii_lowercase().ends_with(".zip") {
        name[..name.len() - 4].to_string()
    } else {
        name.into_owned()
    }
}

/// Pack staged `data/` files into a destination-side temporary ZIP and persist atomically.
fn pack(data: BTreeMap<String, Vec<u8>>, output: &Path) -> Result<Vec<String>, Fail> {
    check_interrupted()?;
    let (dest, existing_perms) = match output.symlink_metadata() {
        Ok(meta) if meta.file_type().is_symlink() => {
            let resolved =
                std::fs::canonicalize(output).map_err(|error| format!("cannot write {}: {error}", output.display()))?;
            let target_meta =
                std::fs::metadata(&resolved).map_err(|error| format!("cannot write {}: {error}", output.display()))?;
            if !target_meta.is_file() {
                return Err(format!("cannot write {}: destination is not a regular file", output.display()).into());
            }
            (resolved, Some(target_meta.permissions()))
        }
        Ok(meta) if !meta.file_type().is_file() => {
            return Err(format!("cannot write {}: destination is not a regular file", output.display()).into());
        }
        Ok(meta) => (output.to_path_buf(), Some(meta.permissions())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => (output.to_path_buf(), None),
        Err(error) => return Err(format!("cannot write {}: {error}", output.display()).into()),
    };
    if existing_perms.is_some() {
        // Verify write access without truncating an existing destination before staging.
        std::fs::OpenOptions::new()
            .write(true)
            .open(&dest)
            .map_err(|error| format!("cannot write {}: {error}", output.display()))?;
    }
    let mut temp = crate::temporary(&dest).map_err(|error| format!("cannot write {}: {error}", output.display()))?;
    if let Some(perms) = existing_perms {
        temp.as_file().set_permissions(perms).map_err(|error| format!("cannot write {}: {error}", output.display()))?;
    }
    let failed = |error: std::io::Error| format!("cannot write {}: {error}", output.display());
    // The ZIP writer seeks back over every entry it finishes, and each seek is a write to the file.
    let (temp, listed) = if data.values().map(Vec::len).sum::<usize>() <= MAX_BUFFERED_BYTES {
        let (packed, listed) = zip_data(std::io::Cursor::new(Vec::new()), data)?;
        temp.write_all(packed.get_ref()).map_err(failed)?;
        (temp, listed)
    } else {
        let (buffered, listed) = zip_data(BufWriter::with_capacity(256 * 1024, temp), data)?;
        (buffered.into_inner().map_err(|error| failed(error.into_error()))?, listed)
    };
    check_interrupted()?;
    temp.persist(&dest).map_err(|error| format!("cannot write {}: {}", output.display(), error.error))?;
    Ok(listed)
}

fn zip_data<W: Write + Seek>(to: W, data: BTreeMap<String, Vec<u8>>) -> Result<(W, Vec<String>), Fail> {
    let mut writer = zip::ZipWriter::new(to);
    let options = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    let mut listed = Vec::with_capacity(data.len());
    for (name, bytes) in data {
        check_interrupted()?;
        writer.start_file(format!("data/{name}"), options)?;
        for slice in bytes.chunks(IO_CHUNK_BYTES) {
            check_interrupted()?;
            writer.write_all(slice)?;
        }
        listed.push(name);
    }
    Ok((writer.finish()?, listed))
}

/// Seed mode: turn the first row of seed.csv into the Seed records and data-group root.
fn seed(fs: &mut MemFs, shared: &Mutex<Shared>) -> Result<(), Fail> {
    let text = fs.read("input/seed.csv").map_err(|_| "seed.csv is required in the input ZIP when --transform-zip is omitted")?;
    let mut reader = csv::Reader::from_reader(text);
    let headers = reader.headers()?.clone();
    let row = reader.records().next().ok_or("seed.csv has no data row")??;
    let field =
        |name: &str| headers.iter().position(|header| header == name).and_then(|at| row.get(at)).unwrap_or("").to_string();
    let filled = |name: &str| Some(field(name)).filter(|value| !value.is_empty());
    let county = filled("county").ok_or("County field is required in seed.csv and cannot be empty")?;
    // `{'a':['b']}` is accepted as well as JSON
    let query = match filled("multiValueQueryString") {
        None => json!({}),
        Some(text) => serde_json::from_str(&text)
            .or_else(|_| serde_json::from_str::<Value>(&text.replace("\\'", "\u{0}").replace('\'', "\"").replace('\u{0}', "'")))
            .map_err(|error| format!("multiValueQueryString in seed.csv is not JSON: {error}"))?,
    };
    let mut request = Map::new();
    request.insert("url".to_string(), json!(field("url")));
    request.insert("method".to_string(), json!(field("method")));
    request.insert("multiValueQueryString".to_string(), query);
    if let Some(headers) = filled("headers") {
        request.insert(
            "headers".to_string(),
            serde_json::from_str(&headers).map_err(|error| format!("headers in seed.csv is not JSON: {error}"))?,
        );
    }
    match (filled("json"), filled("body")) {
        (Some(_), Some(_)) => {
            return Err(
                "Both json and body fields are present in seed.csv. Only one of these fields can be processed at a time.".into()
            )
        }
        (Some(text), None) => {
            let parsed: Value = serde_json::from_str(&text).map_err(|error| format!("json in seed.csv is not JSON: {error}"))?;
            let mut headers = request.get("headers").and_then(Value::as_object).cloned().unwrap_or_default();
            headers.insert("content-type".to_string(), json!("application/json"));
            request.insert("headers".to_string(), Value::Object(headers));
            request.insert("json".to_string(), parsed);
        }
        (None, Some(text)) => {
            request.insert("body".to_string(), json!(text));
        }
        (None, None) => {}
    }
    let request = Value::Object(request);
    let street: Vec<String> =
        ["street_pre_directional", "street_number", "street_name", "street_suffix", "street_post_directional", "unit_identifier"]
            .iter()
            .filter_map(|name| filled(name))
            .collect();
    let zip = filled("postal_code").map(|code| match filled("plus_four_postal_code") {
        Some(plus) => format!("{code}-{plus}"),
        None => code,
    });
    let region: Vec<String> = [filled("state_code"), zip].into_iter().flatten().collect();
    let locality: Vec<String> =
        [filled("city_name"), Some(region.join(" ")).filter(|region| !region.is_empty())].into_iter().flatten().collect();
    let composed: Vec<String> = [street.join(" "), locality.join(", ")].into_iter().filter(|part| !part.is_empty()).collect();
    let address = filled("address").unwrap_or_else(|| composed.join(", "));
    let place = match (filled("longitude"), filled("latitude")) {
        (Some(longitude), Some(latitude)) => longitude.trim().parse::<f64>().ok().zip(latitude.trim().parse::<f64>().ok()),
        _ => None,
    };
    let coordinate = |at: usize| place.map_or(Value::Null, |place| json!([place.0, place.1][at]));
    save(
        fs,
        "data/address.json",
        &json!({
            "county_name": county,
            "unnormalized_address": address, "longitude": coordinate(0), "latitude": coordinate(1),
        }),
    )?;
    save(fs, "data/parcel.json", &json!({ "parcel_identifier": field("parcel_id") }))?;
    let mut unnormalized = json!({ "full_address": address, "county_jurisdiction": county });
    if place.is_some() {
        unnormalized["longitude"] = coordinate(0);
        unnormalized["latitude"] = coordinate(1);
    }
    save(fs, "data/unnormalized_address.json", &unnormalized)?;
    save(fs, "data/property_seed.json", &json!({ "parcel_id": field("parcel_id") }))?;
    save(fs, "data/source_http_request.json", &request)?;
    let cid = shared
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .schemas
        .group("Seed")?
        .ok_or("Schema not found for data group type: Seed")?;
    let root = json!({ "label": "Seed", "relationships": { "address_has_parcel": link("address_has_parcel.json") } });
    save(fs, &format!("data/{cid}.json"), &root)?;
    save(fs, "data/address_has_parcel.json", &json!({ "from": link("address.json"), "to": link("parcel.json") }))
}

/// What a Transform v2 handler is given, built around `call` into the CLI.
const HANDLER: &str = r#"(async (module, call, clampLimit, builtin) => {
  const exported = module && typeof module.handler === 'function' ? module : (module && module.default) || {};
  if (typeof exported.handler !== 'function') throw new Error('Transform v2 package must export a handler function');
  const limit = ((exported && exported.config) || (module && module.config) || {}).timeoutMs;
  clampLimit(call('limit', limit === undefined ? null : limit));
  const input = call('input');
  const readCapture = async (name) => call('readCapture', name);
  // the bytes of a capture as they are on disk, for a PDF or an image; `ocr(bytes)` reads its text, page by page
  const readCaptureBytes = (name) => Buffer.from(call('readCaptureBytes', name), 'base64');
  const ocr = builtin('ocr');
  const allowOutcomes = call('allowOutcomes');
  const writeJson = async (name, value) => {
    if (allowOutcomes) call('writing');
    if (!value || typeof value !== 'object' || Array.isArray(value)) {
      throw new TypeError('writeJson value must be a JSON object');
    }
    call('writeJson', name, value);
  };
  const writeRelationship = async (relationship) => {
    if (allowOutcomes) call('writing');
    call('writeRelationship', relationship);
  };
  // Count units even when a handler bypasses map or leaves a document unread.
  if (input.capture_documents) {
    const units = builtin('units');
    for (const index of input.captures.captures.keys()) {
      const text = call('source', index);
      if (text === null) continue;
      try {
        call('extracted', index, units.page(text).units.map(unit => unit.path));
      } catch (error) {
        call('extracted', index, null, error.message);
      }
    }
  }
  const pages = new Map();
  const page = (name) => {
    if (!pages.has(name)) {
      const text = call('readCapture', name);
      pages.set(name, /^\s*[[{]/.test(text) ? { json: JSON.parse(text) } : { $: builtin('cheerio').load(text) });
    }
    return pages.get(name);
  };
  const own = (node, step) => node !== null && typeof node === 'object' && Object.prototype.hasOwnProperty.call(node, step);
  // A selector made only of a leading `#id` (or `html`) and `>` child steps (`name`, `name:nth-of-type(n)`,
  // `name:nth-child(n)`), as a script builds from an element it already holds, is walked down the tree from
  // its start instead of searched for: a search tests every element of the page that matches its last step,
  // which on a page with thousands of table cells costs tens of milliseconds per call. Any other selector
  // is searched as before. The walk selects exactly the elements the search would, in document order.
  const STEP = /^(?:#([A-Za-z][A-Za-z0-9_-]*)|([a-z][a-z0-9-]*)(?::nth-(of-type|child)\((\d+)\))?)$/;
  const isElement = (node) => node && (node.type === 'tag' || node.type === 'script' || node.type === 'style');
  const ids = (found) => {
    if (!found.ids) {
      found.ids = new Map();
      found.$('[id]').each((_, el) => {
        const list = found.ids.get(el.attribs.id);
        if (list) list.push(el);
        else found.ids.set(el.attribs.id, [el]);
      });
    }
    return found.ids;
  };
  const walk = (found, selector) => {
    const steps = selector.split('>').map((part) => part.trim());
    if (steps.some((part) => !STEP.test(part))) return null;
    // A first step other than an id or `html` matches anywhere in the page, not only at its top: search it.
    if (!steps[0].startsWith('#') && steps[0] !== 'html') return null;
    let nodes = null;
    for (const [at, part] of steps.entries()) {
      const [, id, name, kind, nth] = STEP.exec(part);
      if (id) {
        if (at !== 0) return null;
        nodes = ids(found).get(id) || [];
        continue;
      }
      const roots = nodes === null ? [found.$.root()[0]] : nodes;
      const next = [];
      for (const parent of roots) {
        let index = 0;
        let typed = 0;
        for (const child of parent.children || []) {
          if (!isElement(child)) continue;
          index += 1;
          if (child.name !== name) continue;
          typed += 1;
          if (!kind || Number(nth) === (kind === 'of-type' ? typed : index)) next.push(child);
        }
      }
      nodes = next;
    }
    return found.$(nodes || []);
  };
  const map = (capture, selector, target) => {
    const { entity, field } = target || {};
    if (typeof capture !== 'string') throw new TypeError('map needs the name of a capture');
    if (typeof entity !== 'string' || typeof field !== 'string' || !/^[A-Za-z_][A-Za-z0-9_]*$/.test(field)) {
      throw new TypeError('map needs a target { entity, field } with the output name of the entity and a lexicon field name');
    }
    const found = page(capture);
    const record = (paths) => call('mapped', capture, entity, field, target.class || entity.replace(/(_\d+)+$/, ''), paths);
    if (Array.isArray(selector)) {
      if (!found.json) throw new TypeError(`map: capture ${capture} is HTML; select in it with a CSS selector`);
      if (input.capture_documents) record(builtin('units').withinJson(found.json, selector));
      return selector.reduce((node, step) => (own(node, step) ? node[step] : undefined), found.json);
    }
    if (typeof selector !== 'string') throw new TypeError('map needs a selector: a CSS selector for HTML, an array of keys for JSON');
    if (!found.$) throw new TypeError(`map: capture ${capture} is JSON; select in it with an array of keys`);
    const selection = walk(found, selector) || found.$(selector);
    if (input.capture_documents) record(builtin('units').within(selection).filter(path => !path.includes('/@')));
    return selection.text().trim();
  };
  const logger = Object.fromEntries(['info', 'success', 'error', 'warn', 'log', 'debug', 'technical', 'progress'].map((level) => [level, (...args) => console.log(...args)]));
  const context = { input: { ...input, readCapture, readCaptureBytes, ocr }, readCapture, readCaptureBytes, ocr, writeJson, writeRelationship, map, logger };
  if (allowOutcomes) {
    for (const kind of ['skip', 'reject', 'block', 'retry']) {
      context[kind] = (...args) => void call('outcome', kind, args.length, typeof args[0] === 'string' ? args[0] : null);
    }
  }
  const returned = await exported.handler(context);
  if (allowOutcomes && returned !== null && typeof returned === 'object' && 'outcome' in returned) {
    call('outcome', 'return');
  }
})"#;

/// A snake_case stem: `property`, `tax_2024`.
fn stem(name: &str) -> bool {
    let part = |part: &str| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit());
    name.starts_with(|first: char| first.is_ascii_lowercase()) && name.split('_').all(part)
}

fn relationship(
    fs: &mut MemFs,
    relations: &mut Vec<(String, Vec<String>)>,
    name: &str,
    kind: String,
    from: &str,
    to: &str,
) -> Result<(), String> {
    let file = format!("{name}.json");
    let body = json!({ "from": link(&format!("{from}.json")), "to": link(&format!("{to}.json")) });
    fs.write(&format!("data/{file}"), crate::canonical::pretty(&body).into_bytes())
        .map_err(|error| format!("{file}: {error}"))?;
    match relations.iter_mut().find(|(known, _)| *known == kind) {
        Some((_, files)) => files.push(file),
        None => relations.push((kind, vec![file])),
    }
    Ok(())
}

/// What the handler read from one capture. Output names become CIDs once all entities are staged.
#[derive(Default)]
struct Coverage {
    units: BTreeSet<String>,
    error: Option<String>,
    strip: BTreeMap<String, BTreeSet<String>>,
    reads: BTreeMap<(String, String, String), BTreeSet<String>>,
}

fn write_ledgers(
    fs: &Rc<RefCell<MemFs>>,
    ledgers: BTreeMap<String, Coverage>,
    entities: &HashSet<String>,
    written: &mut HashSet<String>,
    relations: &mut Vec<(String, Vec<String>)>,
) -> Result<(), Fail> {
    let property = Property::in_memory("data", PathBuf::from(WORK_ROOT).join("data"), Rc::clone(fs), "data");
    let mut targets = BTreeMap::new();
    for (at, (document, Coverage { units, error, mut strip, reads })) in ledgers.into_iter().enumerate() {
        let automatic = strip.is_empty() && reads.is_empty();
        let extracted = match strip.remove("extracted") {
            Some(paths) => {
                if let Some(path) = paths.difference(&units).next() {
                    return Err(format!("{document} has no source unit {path}").into());
                }
                paths
            }
            None => units,
        };
        let retained = strip.remove("retained").unwrap_or_else(|| extracted.clone());
        let mut held = ledger::Decoded { extracted, retained, ..Default::default() };
        let mut owners = BTreeMap::new();
        for ((class, entity, field), paths) in reads {
            if !stem(&class) || !entities.contains(&entity) || !written.contains(&entity) {
                return Err(format!("Invalid map target {class}: {entity}.{field}").into());
            }
            if !targets.contains_key(&entity) {
                let rel = format!("data/{entity}.json");
                let value = {
                    let store = fs.borrow();
                    let bytes = store.read(&rel).map_err(|error| format!("cannot read {rel}: {error}"))?;
                    parse_json(&rel, bytes)?
                };
                targets.insert(entity.clone(), (crate::hash::entity_cid(&property, &entity)?, value));
            }
            let (cid, value) = &targets[&entity];
            if value.get(&field).is_none() {
                return Err(format!("Missing map target field {entity}.{field}").into());
            }
            held.maps.extend(paths.into_iter().map(|path| (class.clone(), cid.clone(), path, field.clone())));
            owners.entry((class, cid.clone())).or_insert(entity);
        }
        let cid = crate::hash::entity_cid(&property, &document)?;
        let named = |error: String| format!("The work ledger of {document}: {error}");
        let value = match error.map_or_else(|| ledger::checked(&held, &cid), Err) {
            Ok(value) => value,
            Err(error) if automatic => {
                diag::writeln(&format!("Writing an empty work ledger for {document}: {error}"));
                ledger::checked(&ledger::Decoded::default(), &cid).map_err(named)?
            }
            Err(error) => return Err(named(error).into()),
        };
        let mut claim = |name: String| {
            if !written.insert(name.clone()) {
                return Err(format!("Reserved output name: {name}"));
            }
            Ok(name)
        };
        let work = claim(format!("work_ledger_{}", at + 1))?;
        let mut store = fs.borrow_mut();
        save(&mut store, &format!("data/{work}.json"), &value)?;
        let edge = claim(format!("{work}_has_source_document"))?;
        relationship(&mut store, relations, &edge, "work_has_source_document".into(), &work, &document)?;
        for (index, ((class, _), entity)) in owners.into_iter().enumerate() {
            let name = claim(format!("{class}_has_{work}_{}", index + 1))?;
            relationship(&mut store, relations, &name, format!("{class}_has_work"), &entity, &work)?;
        }
    }
    Ok(())
}

/// Handler mode: run the package's handler and build the data-group root from the relationships it wrote.
fn handled(
    fs: &Rc<RefCell<MemFs>>,
    label: &str,
    embed_captures: bool,
    allow_outcomes: bool,
    timeout_override_ms: Option<u64>,
    shared: &Mutex<Shared>,
) -> Result<Option<Decision>, Fail> {
    let (captures, address, parcel, source_http_request) = {
        let store = fs.borrow();
        if !store.is_file("handler/handler.js") {
            return Err("The transform package has no handler.js at its root".into());
        }
        let captures = store.read("input/captures.json").map_err(|_| "captures.json is required for transform v2")?;
        let captures: Value = serde_json::from_slice(captures).map_err(|_| "captures.json is invalid JSON")?;
        // Handlers can use either record when available, independently of the group label.
        let seed = |name: &str| -> Result<Value, Fail> {
            let rel = format!("input/{name}");
            match store.read(&rel) {
                Ok(bytes) => parse_json(&rel, bytes),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Value::Null),
                Err(error) => Err(format!("cannot read {rel}: {error}").into()),
            }
        };
        let address = seed("address.json")?;
        let parcel = seed("parcel.json")?;
        let source_http_request = match store.read("input/source_http_request.json") {
            Ok(bytes) => Some(parse_json("input/source_http_request.json", bytes)?),
            Err(_) => None,
        };
        (captures, address, parcel, source_http_request)
    };
    fs.borrow_mut().mkdir("data", true)?;
    let mut reserved: HashSet<String> = HashSet::new();
    let mut written: HashSet<String> = HashSet::new();
    let staged_captures =
        embed_captures.then(|| capture::stage_manifest(&captures, &mut fs.borrow_mut(), &mut reserved)).transpose()?;
    let mut entities = reserved.clone();
    let mut ledgers: BTreeMap<String, Coverage> = BTreeMap::new();
    let mut relations: Vec<(String, Vec<String>)> = Vec::new();
    let mut strips = BTreeMap::new();
    let mut timeout = 120_000u64;
    let mut wrote = false;
    let mut decision: Option<Decision> = None;
    let mut misuse: Option<String> = None;
    let mut bridge = |name: &str, mut arguments: Value| -> Result<Value, String> {
        let mut note = |message: String| -> String {
            misuse.get_or_insert_with(|| message.clone());
            message
        };
        let text = |at: usize| arguments[at].as_str().unwrap_or_default().to_string();
        let mut claim = |name: String| -> Result<String, String> {
            if !stem(&name) {
                return Err(format!("Invalid output name \"{name}\". Output names must be snake_case stems."));
            }
            if reserved.contains(&name) {
                return Err(format!("Reserved output name: {name}"));
            }
            if written.contains(&name) {
                return Err(format!("Duplicate output name: {name}"));
            }
            written.insert(name.clone());
            Ok(name)
        };
        wrote |= matches!(name, "writing" | "writeJson" | "writeRelationship");
        match name {
            "allowOutcomes" => Ok(json!(allow_outcomes)),
            "writing" => Ok(Value::Null),
            "outcome" => {
                if !allow_outcomes {
                    return Err(note("transform outcomes are only available to manifest transforms".to_string()));
                }
                let kind = text(0);
                let outcome = match kind.as_str() {
                    "skip" => "skipped",
                    "reject" => "rejected",
                    "block" => "blocked",
                    "retry" => "retryable",
                    "return" => {
                        return Err(note(
                            "transform outcomes must be emitted with skip(), reject(), block(), or retry(), not by returning an object"
                                .to_string(),
                        ))
                    }
                    _ => return Err(note("unknown transform outcome".to_string())),
                };
                if let Some(previous) = &decision {
                    return Err(note(format!(
                        "conflicting transform outcomes: already emitted {} ({}), cannot also emit {outcome}",
                        previous.outcome, previous.reason
                    )));
                }
                let Some(reason) = arguments[2].as_str().filter(|reason| arguments[1] == 1 && REASON.is_match(reason)) else {
                    return Err(note(format!("{kind}() takes exactly one reason matching {}", *REASON)));
                };
                decision = Some(Decision { outcome, reason: reason.to_string() });
                Ok(Value::Null)
            }
            "limit" => {
                let asked = arguments[0].as_f64();
                if asked.is_some_and(|asked| asked.fract() != 0.0 || !(1000.0..=600_000.0).contains(&asked))
                    || !(arguments[0].is_null() || asked.is_some())
                {
                    return Err("Transform v2 timeoutMs must be between 1000ms and 600000ms".to_string());
                }
                timeout = asked.map_or(timeout, |asked| asked as u64);
                Ok(json!(timeout))
            }
            "input" => {
                let mut payload = json!({
                    "address": address,
                    "parcel": parcel,
                    "captures": captures,
                });
                if let Some(source) = &source_http_request {
                    payload["source_http_request"] = source.clone();
                }
                if let Some(staged) = &staged_captures {
                    payload["capture_documents"] = json!(staged.by_name);
                }
                Ok(payload)
            }
            "source" | "extracted" => {
                let index = arguments[0].as_u64().ok_or("missing capture index")? as usize;
                let document =
                    staged_captures.as_ref().and_then(|staged| staged.stems.get(index)).ok_or("unknown capture index")?;
                let held = ledgers.entry(document.clone()).or_default();
                if name == "extracted" {
                    if let Some(reason) = arguments[2].as_str() {
                        held.error = Some(reason.to_owned());
                        return Ok(Value::Null);
                    }
                    held.units = serde_json::from_value(arguments[1].take()).map_err(|error| error.to_string())?;
                    return Ok(Value::Null);
                }
                let entry = &captures["captures"][index];
                let path = entry["path"].as_str().ok_or("missing capture path")?;
                let mime = capture::content_type(entry["type"].as_str(), path);
                if !matches!(mime, "text/html" | "application/json" | "text/plain") {
                    return Ok(Value::Null);
                }
                let bytes = capture::read(&fs.borrow(), path)?;
                let text = String::from_utf8_lossy(&bytes);
                // JavaScript's whitespace check also skips the byte order mark.
                let start = text.trim_start_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
                if mime == "text/plain" && !start.starts_with(['<', '[', '{']) {
                    return Ok(Value::Null);
                }
                Ok(json!(text))
            }
            "mapped" => {
                let (capture, entity, field, class) = (text(0), text(1), text(2), text(3));
                let document = staged_captures
                    .as_ref()
                    .and_then(|staged| staged.by_name.get(&capture))
                    .ok_or_else(|| format!("Unknown capture: {capture}"))?;
                let held = ledgers.entry(document.clone()).or_default();
                let mut paths: Vec<String> = serde_json::from_value(arguments[4].take()).map_err(|error| error.to_string())?;
                // A CSS read can return text even for a CSV. Only credit real units, before applying the strip.
                if held.error.is_none() {
                    paths.retain(|path| held.units.contains(path));
                }
                if !paths.is_empty() {
                    held.reads.entry((class, entity, field)).or_default().extend(paths);
                }
                Ok(Value::Null)
            }
            "readCapture" | "readCaptureBytes" => {
                let wanted = text(0);
                let listed = captures["captures"].as_array().into_iter().flatten();
                let found = listed.clone().find(|capture| capture["name"] == wanted.as_str());
                let path = found.and_then(|capture| capture["path"].as_str()).ok_or(format!("Unknown capture: {wanted}"))?;
                let bytes = capture::read(&fs.borrow(), path)?;
                if name == "readCaptureBytes" {
                    return Ok(json!(cid::multibase::Base::Base64Pad.encode(&bytes)));
                }
                Ok(json!(String::from_utf8_lossy(&bytes)))
            }
            "writeJson" => {
                let name = claim(text(0))?;
                if !arguments[1].is_object() {
                    return Err("writeJson value must be a JSON object".to_string());
                }
                // The strip wrapper emits intermediate path lists. Only the ledger goes into the ZIP.
                if let Some((stage @ ("extracted" | "retained"), _)) = name
                    .strip_prefix("strip_work_")
                    .and_then(|suffix| suffix.rsplit_once('_'))
                    .filter(|(_, n)| embed_captures && n.bytes().all(|digit| digit.is_ascii_digit()))
                {
                    let record = &arguments[1];
                    let paths = serde_json::from_value::<Vec<String>>(record["source_units"].clone())
                        .ok()
                        .filter(|_| record["stage"] == stage && record.as_object().is_some_and(|fields| fields.len() == 2))
                        .ok_or_else(|| format!("{name} needs stage '{stage}' and a source_units array of paths"))?;
                    strips.insert(name.clone(), (stage.to_string(), paths));
                    return Ok(Value::Null);
                }
                let pretty = crate::canonical::pretty(&arguments[1]);
                fs.borrow_mut().write(&format!("data/{name}.json"), pretty.into_bytes()).map_err(|error| error.to_string())?;
                entities.insert(name);
                Ok(Value::Null)
            }
            "writeRelationship" => {
                let field = |key: &str| arguments[0][key].as_str().unwrap_or_default().to_string();
                let name = claim(field("name"))?;
                let (from, to, kind) = (field("from"), field("to"), field("type"));
                if let Some(coverage) = ledgers.get_mut(&to).filter(|_| kind == "work_has_source_document") {
                    let (stage, paths) =
                        strips.remove(&from).ok_or_else(|| format!("{to} already has an automatic work ledger"))?;
                    coverage.strip.entry(stage).or_default().extend(paths);
                    return Ok(Value::Null);
                }
                if !entities.contains(&from) {
                    return Err(format!("Unknown relationship source: {from}"));
                }
                if !entities.contains(&to) {
                    return Err(format!("Unknown relationship target: {to}"));
                }
                relationship(&mut fs.borrow_mut(), &mut relations, &name, kind, &from, &to)?;
                Ok(Value::Null)
            }
            other => Err(format!("{other} is not part of the transform v2 API")),
        }
    };
    let offline = shared.lock().unwrap_or_else(|e| e.into_inner()).schemas.offline();
    let sandbox_timeout =
        timeout_override_ms.map_or(Duration::from_secs(600), |ms| Duration::from_millis(ms).min(Duration::from_secs(600)));
    let work = PathBuf::from(WORK_ROOT);
    let sandbox = Sandbox {
        root: work.clone(),
        cwd: work.join("handler"),
        timeout: sandbox_timeout,
        network: !offline,
        ambient: true,
        watch: allow_outcomes.then(|| work.join("data")),
        mem: Some(Rc::clone(fs)),
    };
    let entry = work.join("handler/handler.js");
    let ran = js::run(&entry, HANDLER, &sandbox, &mut bridge);
    // what the handler logged is not the result: it goes to stderr, as the CLI rules ask
    if let Ok(done) = &ran {
        diag::write(&done.stdout);
        diag::write(&done.stderr);
    }
    let mutated = ran.as_ref().is_ok_and(|done| done.mutated);
    if let Err(failed) = ran {
        if let Some(sig) = crate::signal::caught() {
            return Err(format!("Transform v2 interrupted by signal {sig}").into());
        }
        if failed.timed_out {
            let shown = timeout_override_ms.map_or(timeout, |cap| timeout.min(cap));
            return Err(format!("Transform v2 timed out after {shown}ms").into());
        }
        // the error's own line first, then whatever the handler printed
        let stderr = failed.stderr.trim_end();
        let reason = stderr.rsplit("\n\n").next().unwrap_or_default().lines().next().unwrap_or("the handler failed");
        let lines: Vec<_> = stderr.lines().collect();
        let tail = lines[lines.len().saturating_sub(60)..].join("\n");
        return Err(format!("{}\n--- stderr (tail) ---\n{tail}", reason.trim_start_matches("Error: ")).into());
    }
    if let Some(message) = misuse {
        return Err(message.into());
    }
    if let Some(decided) = decision {
        if wrote || mutated {
            return Err("cannot combine transform output writes with an explicit outcome".into());
        }
        return Ok(Some(decided));
    }
    if relations.is_empty() && staged_captures.is_none() {
        return Ok(None);
    }
    let (cid, schema) = {
        let mut guard = shared.lock().unwrap_or_else(|e| e.into_inner());
        let cid = guard.schemas.group(label)?.ok_or(format!("Schema not found for data group type: {label}"))?;
        let schema = guard.schemas.get(&cid)?;
        (cid, schema)
    };
    if let Some(staged) = &staged_captures {
        if let Some(name) = strips.keys().next() {
            return Err(format!("{name} links to no embedded source_document by work_has_source_document").into());
        }
        write_ledgers(fs, ledgers, &entities, &mut written, &mut relations)?;
        capture::autolink(
            staged,
            &mut fs.borrow_mut(),
            label,
            &schema,
            &captures,
            source_http_request.as_ref(),
            &mut written,
            &mut entities,
            &mut relations,
        )?;
    }
    if relations.is_empty() {
        return Ok(None);
    }
    let mut relationships = Map::new();
    for (kind, files) in relations {
        let declared = &schema["properties"]["relationships"]["properties"][&kind];
        if !declared.is_object() {
            return Err(format!("Relationship type \"{kind}\" is not valid for {label}").into());
        }
        let many = declared["type"] == "array"
            || declared["type"].as_array().is_some_and(|kinds| kinds.iter().any(|kind| kind == "array"));
        if !many && files.len() > 1 {
            return Err(format!("Relationship type \"{kind}\" only allows one relationship").into());
        }
        let links: Vec<Value> = files.iter().map(|file| link(file)).collect();
        relationships.insert(kind, if many { Value::Array(links) } else { links[0].clone() });
    }
    // Write the label as the group schema spells it, stray spaces included ("HOA " for publication HOA).
    let names: Vec<&str> = schema["properties"]["label"]["enum"]
        .as_array()
        .map(|all| all.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let spelled = names
        .iter()
        .find(|name| **name == label)
        .or_else(|| names.iter().find(|name| name.replace('_', " ").trim() == label.replace('_', " ").trim()))
        .copied()
        .unwrap_or(label);
    let root = json!({ "label": spelled, "relationships": relationships });
    fs.borrow_mut().write(&format!("data/{cid}.json"), serde_json::to_string_pretty(&root)?.into_bytes())?;
    Ok(None)
}

pub fn run(options: &Options, shared: &Mutex<Shared>) -> Result<Done, Fail> {
    if !options.input.is_file() {
        return Err(format!("input-zip not found: {}", options.input.display()).into());
    }
    let fs = Rc::new(RefCell::new(MemFs::new()));
    unzip_into(options.input, &mut fs.borrow_mut(), "input")?;
    let mode = if let Some(package) = &options.package {
        match package {
            Package::Bytes(bytes) => {
                let mut store = fs.borrow_mut();
                store.mkdir("handler", true)?;
                store.write("handler/handler.js", bytes.to_vec())?;
            }
            Package::Zip(path) => unzip_into(path, &mut fs.borrow_mut(), "handler")?,
        }
        if let Some(decided) = handled(
            &fs,
            options.group.unwrap_or("County"),
            options.embed_captures,
            options.allow_outcomes,
            options.timeout_ms,
            shared,
        )? {
            return Ok(Done::Decided(decided));
        }
        "handler"
    } else {
        let mut store = fs.borrow_mut();
        store.mkdir("data", true)?;
        seed(&mut store, shared)?;
        "seed"
    };
    let data = Rc::try_unwrap(fs)
        .map_err(|_| "internal error: transform filesystem still referenced")?
        .into_inner()
        .into_direct_files("data");
    check_sources(&data)?;
    let (data, validation) = if options.validate {
        if options.output.to_string_lossy().to_ascii_lowercase().ends_with(".car") {
            return Err(format!("--validate cannot check a .car destination: {}", options.output.display()).into());
        }
        let staged = Rc::new(data);
        let checked = crate::validate::property(
            &Property::staged_zip(zip_stem(options.output), PathBuf::new(), Rc::clone(&staged)),
            shared,
        )?;
        check_interrupted()?;
        if !checked.rows.is_empty() {
            return Ok(Done::Invalid { mode, validation: checked });
        }
        let data = Rc::try_unwrap(staged).map_err(|_| "internal error: staged data still referenced")?;
        (data, Some(checked))
    } else {
        (data, None)
    };
    let files = match options.kept {
        Some(kept) => {
            let (packed, files) = zip_data(std::io::Cursor::new(Vec::new()), data)?;
            kept.replace(packed.into_inner());
            files
        }
        None => pack(data, options.output)?,
    };
    Ok(Done::Produced { mode, files, validation })
}
