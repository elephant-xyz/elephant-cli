//! `package`: single-process strict-sandbox transform -> validate -> packed hash -> CAR self-check.
//!
//! Produces exactly three deterministic artifacts inside `--output-dir` ONLY when
//! every stage succeeds: `property.car`, `hashed.zip`, and `hash-results.csv`.

use crate::canonical::{canonical, stringify};
use crate::cids;
use crate::county;
use crate::hash;
use crate::js::{self, Deadline, StrictSandbox};
use crate::lexicon::Group;
use crate::property::{self, Property, Work};
use crate::report::{Report, Row};
use crate::schemas::Schemas;
use crate::transform::{stamp_entity, stem};
use crate::validate::{self, Shared};
use crate::Fail;
use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashSet};
use std::fs::File;
use std::io::{BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, LazyLock, Mutex};
use std::time::{Duration, Instant};

pub const DEFAULT_TIMEOUT_MS: u64 = 15_000;
const MAX_TIMEOUT_MS: u64 = 600_000;
pub const DEFAULT_MEMORY_LIMIT_BYTES: usize = 256 * 1024 * 1024;
const MIN_MEMORY_LIMIT_BYTES: usize = 1024 * 1024;
const OUTPUT_BUFFER_CAP: usize = 64 * 1024;
const MAX_CALL_ARG_BYTES: usize = 4 * 1024 * 1024;
const MAX_OUTPUT_FILES: usize = 512;
const MAX_OUTPUT_TOTAL_BYTES: usize = 16 * 1024 * 1024;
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
    pub memory_limit_bytes: Option<u64>,
    pub timeout_ms: u64,
    pub json_output: bool,
}

#[derive(Clone, Copy)]
pub enum ErrorKind {
    InvalidInput,
    Timeout,
    Memory,
    Script,
    Validation,
    Hash,
    NotPacked,
    EmptyGroup,
}

impl ErrorKind {
    fn as_str(self) -> &'static str {
        match self {
            ErrorKind::InvalidInput => "invalid_input",
            ErrorKind::Timeout => "timeout",
            ErrorKind::Memory => "memory",
            ErrorKind::Script => "script",
            ErrorKind::Validation => "validation",
            ErrorKind::Hash => "hash",
            ErrorKind::NotPacked => "not_packed",
            ErrorKind::EmptyGroup => "empty_group",
        }
    }
}

pub struct PackageFinding {
    pub property_cid: String,
    pub data_group_cid: String,
    pub file_path: String,
    pub error_path: String,
    pub error_message: String,
}

pub struct PackageDone {
    pub json: Value,
    pub text: String,
    pub passed: bool,
}

/// Entrypoint glue pre-compiled before user module code executes; `clampLimit` is
/// never exposed on `globalThis` or passed to user handler code.
const PACKAGE_HANDLER: &str = r#"(async (module, call, clampLimit) => {
  const exported = module && typeof module.handler === 'function' ? module : (module && module.default) || {};
  if (typeof exported.handler !== 'function') {
    throw new Error('Transform v2 package must export a handler function');
  }
  const requested = ((exported && exported.config) || (module && module.config) || {}).timeoutMs;
  const effective = call('limit', requested === undefined ? null : requested);
  clampLimit(effective);
  const input = call('input');
  const readCapture = async (name) => call('readCapture', name);
  const writeJson = async (name, value) => {
    if (!value || typeof value !== 'object' || Array.isArray(value)) {
      throw new TypeError('writeJson value must be a JSON object');
    }
    call('writeJson', name, value);
  };
  const writeRelationship = async (relationship) => void call('writeRelationship', relationship);
  const logger = Object.fromEntries(
    ['info', 'success', 'error', 'warn', 'log', 'debug', 'technical', 'progress'].map((level) => [
      level,
      (...args) => console.log(...args),
    ])
  );
  await exported.handler({ input: { ...input, readCapture }, readCapture, writeJson, writeRelationship, logger });
})"#;

fn link(name: &str) -> Value {
    json!({ "/": format!("./{name}") })
}

fn save_compact(file: &Path, value: &Value) -> Result<(), Fail> {
    Ok(std::fs::write(file, stringify(value))?)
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
    let tmp = std::env::temp_dir();
    let tmp_str = tmp.to_string_lossy();
    if !tmp_str.is_empty() {
        let with_slash = if tmp_str.ends_with('/') { tmp_str.into_owned() } else { format!("{tmp_str}/") };
        cleaned = cleaned.replace(&with_slash, "");
    }
    cleaned = TEMP_PATH_RE.replace_all(&cleaned, "<temp>").into_owned();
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

fn fail_done(kind: ErrorKind, message: String, findings: Vec<PackageFinding>, work_dir: Option<&Path>) -> PackageDone {
    let message = sanitize(&message, work_dir);
    let total_findings = findings.len();
    let listed: Vec<Value> = findings
        .into_iter()
        .take(MAX_FINDINGS)
        .map(|finding| {
            json!({
                "property_cid": sanitize(&finding.property_cid, work_dir),
                "data_group_cid": sanitize(&finding.data_group_cid, work_dir),
                "file_path": sanitize(&finding.file_path, work_dir),
                "error_path": sanitize(&finding.error_path, work_dir),
                "error_message": sanitize(&finding.error_message, work_dir),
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
    PackageDone { json: Value::Object(doc), text, passed: false }
}

fn read_handler_source(path: &Path) -> Result<String, Fail> {
    let meta = std::fs::metadata(path).map_err(|error| format!("cannot read handler {}: {error}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("handler {} is not a regular file", path.display()).into());
    }
    if meta.len() > MAX_HANDLER_BYTES {
        return Err(format!("handler {} exceeds maximum size ({MAX_HANDLER_BYTES} bytes)", path.display()).into());
    }
    let file = File::open(path).map_err(|error| format!("cannot read handler {}: {error}", path.display()))?;
    let mut buf = Vec::new();
    file.take(MAX_HANDLER_BYTES + 1)
        .read_to_end(&mut buf)
        .map_err(|error| format!("cannot read handler {}: {error}", path.display()))?;
    if (buf.len() as u64) > MAX_HANDLER_BYTES {
        return Err(format!("handler {} exceeds maximum size ({MAX_HANDLER_BYTES} bytes)", path.display()).into());
    }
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

fn rows_to_findings(rows: Vec<Row>, fallback_property_cid: &str, data_dir_name: &str) -> Vec<PackageFinding> {
    rows.into_iter()
        .map(|row| {
            let property_cid = if row.property.is_empty() || row.property == data_dir_name {
                fallback_property_cid.to_string()
            } else {
                row.property
            };
            PackageFinding {
                property_cid,
                data_group_cid: row.group,
                file_path: row.file,
                error_path: row.path,
                error_message: row.message,
            }
        })
        .collect()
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
pub fn run(options: &Options<'_>, schemas: &mut Schemas) -> Result<PackageDone, Fail> {
    run_inner(options, schemas).map_err(|error| sanitize(&error.to_string(), None).into())
}

fn run_inner(options: &Options<'_>, schemas: &mut Schemas) -> Result<PackageDone, Fail> {
    if options.timeout_ms == 0 || options.timeout_ms > MAX_TIMEOUT_MS {
        return Err(format!("--timeout-ms must be between 1 and {MAX_TIMEOUT_MS}").into());
    }
    let memory_limit = match options.memory_limit_bytes {
        Some(bytes) if bytes < MIN_MEMORY_LIMIT_BYTES as u64 => {
            return Err(format!("--memory-limit-bytes must be at least {MIN_MEMORY_LIMIT_BYTES} (1 MiB)").into());
        }
        Some(bytes) => usize::try_from(bytes).unwrap_or(usize::MAX),
        None => DEFAULT_MEMORY_LIMIT_BYTES,
    };
    // Refuse to delete caller inputs/handler if they collide with output artifact paths.
    check_output_collisions(options)?;
    // Clear any stale artifacts from a reused --output-dir before running checks.
    clear_stale_artifacts(options.output_dir)?;

    if options.data_group.trim().is_empty() {
        return Ok(fail_done(ErrorKind::InvalidInput, "--data-group must not be empty".to_string(), Vec::new(), None));
    }

    // 1. Read handler source from disk (IO errors -> exit 2, sanitized).
    let handler_source = read_handler_source(options.handler).map_err(|error| sanitize(&error.to_string(), None))?;

    // 2. Safely load input ZIP or input directory into bounded in-memory map.
    let loaded_input = match options.input {
        Input::Zip(path) => property::read_input_zip(path).map_err(|error| sanitize(&error.to_string(), None))?,
        Input::Dir(path) => property::read_input_dir(path).map_err(|error| sanitize(&error.to_string(), None))?,
    };
    let input_files = match loaded_input {
        Ok(files) => files,
        Err(reason) => return Ok(fail_done(ErrorKind::InvalidInput, reason, Vec::new(), None)),
    };

    // 3. Parse and validate mandatory input files before running the handler.
    let captures = match parse_required_object(&input_files, "captures.json") {
        Ok(value) => value,
        Err(reason) => return Ok(fail_done(ErrorKind::InvalidInput, reason, Vec::new(), None)),
    };
    if !captures.get("captures").is_some_and(Value::is_array) {
        return Ok(fail_done(
            ErrorKind::InvalidInput,
            "captures.json must contain a \"captures\" array".to_string(),
            Vec::new(),
            None,
        ));
    }
    let address = match parse_required_object(&input_files, "address.json") {
        Ok(value) => value,
        Err(reason) => return Ok(fail_done(ErrorKind::InvalidInput, reason, Vec::new(), None)),
    };
    let parcel = match parse_required_object(&input_files, "parcel.json") {
        Ok(value) => value,
        Err(reason) => return Ok(fail_done(ErrorKind::InvalidInput, reason, Vec::new(), None)),
    };
    if !parcel.get("source_http_request").is_some_and(Value::is_object) {
        return Ok(fail_done(
            ErrorKind::InvalidInput,
            "parcel.json missing required object field: source_http_request".to_string(),
            Vec::new(),
            None,
        ));
    }
    if parcel.get("request_identifier").and_then(Value::as_str).is_none_or(str::is_empty) {
        return Ok(fail_done(
            ErrorKind::InvalidInput,
            "parcel.json missing required string field: request_identifier".to_string(),
            Vec::new(),
            None,
        ));
    }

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
            ));
        }
    };
    if group_cid == seed_cid || options.data_group.eq_ignore_ascii_case("Seed") {
        return Ok(fail_done(ErrorKind::InvalidInput, "Data group label \"Seed\" is reserved".to_string(), Vec::new(), None));
    }
    let group_schema = schemas.get(&group_cid).map_err(|error| format!("Schema error: {error}"))?;

    // 5. Stage immutable Seed files in temp workspace BEFORE running the handler.
    let work = Work::new("package")?;
    let work_dir = work.0.clone();
    let data = work_dir.join("data");
    std::fs::create_dir_all(&data)?;
    save_compact(&data.join("address.json"), &address)?;
    save_compact(&data.join("parcel.json"), &parcel)?;
    save_compact(&data.join("address_has_parcel.json"), &json!({ "from": link("address.json"), "to": link("parcel.json") }))?;
    save_compact(
        &data.join(format!("{seed_cid}.json")),
        &json!({ "label": "Seed", "relationships": { "address_has_parcel": link("address_has_parcel.json") } }),
    )?;

    // Pre-compute the immutable Seed property_cid so validation findings carry the true property_cid.
    let addr_cid = cid_of_value(&address);
    let parcel_cid = cid_of_value(&parcel);
    let seed_rel_cid = cid_of_value(&json!({ "from": { "/": addr_cid }, "to": { "/": parcel_cid } }));
    let seed_property_cid =
        cid_of_value(&json!({ "label": "Seed", "relationships": { "address_has_parcel": { "/": seed_rel_cid } } }));

    // 6. Execute handler inside strict rquickjs sandbox with a hard-timeout watchdog thread.
    let reserved: HashSet<String> =
        RESERVED_OUTPUTS.iter().map(|name| (*name).to_string()).chain([seed_cid.clone(), group_cid.clone()]).collect();
    let mut written: HashSet<String> = HashSet::new();
    let mut entities: HashSet<String> = ["address", "parcel"].into_iter().map(str::to_string).collect();
    let mut relations: Vec<(String, Vec<String>)> = Vec::new();
    let mut output_files_count: usize = 0;
    let mut output_total_bytes: usize = 0;
    let flag_timeout_ms = options.timeout_ms;
    let mut effective_timeout_ms = flag_timeout_ms;
    let mut host_io_error: Option<String> = None;

    let mut bridge = |name: &str, mut arguments: Value| -> Result<Value, String> {
        let text = |at: usize| arguments[at].as_str().unwrap_or_default().to_string();
        let validate_name = |candidate: &str, written: &HashSet<String>| -> Result<(), String> {
            if candidate.len() > MAX_OUTPUT_NAME_LEN {
                return Err(format!("Output name exceeds maximum length ({MAX_OUTPUT_NAME_LEN} bytes)"));
            }
            if reserved.contains(candidate) {
                return Err(format!("Reserved output name: {candidate}"));
            }
            if !stem(candidate) {
                return Err(format!("Invalid output name \"{candidate}\". Output names must be snake_case stems."));
            }
            if written.contains(candidate) {
                return Err(format!("Duplicate output name: {candidate}"));
            }
            Ok(())
        };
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
            "input" => Ok(json!({
                "request_identifier": parcel["request_identifier"],
                "source_http_request": parcel["source_http_request"],
                "address": address,
                "parcel": parcel,
                "captures": captures,
            })),
            "readCapture" => {
                let wanted = text(0);
                let listed = captures["captures"].as_array().into_iter().flatten();
                let found = listed.clone().find(|capture| capture["name"] == wanted.as_str());
                let raw_path =
                    found.and_then(|capture| capture["path"].as_str()).ok_or_else(|| format!("Unknown capture: {wanted}"))?;
                let normalized = property::validate_entry_path(raw_path.as_bytes())
                    .map_err(|_| format!("Invalid capture path: {raw_path}"))?;
                let bytes = input_files.get(&normalized).ok_or_else(|| format!("Invalid capture path: {raw_path}"))?;
                Ok(json!(String::from_utf8_lossy(bytes)))
            }
            "writeJson" => {
                if output_files_count >= MAX_OUTPUT_FILES {
                    return Err(format!("Output file count limit exceeded ({MAX_OUTPUT_FILES})"));
                }
                let output_name = arguments.get(0).and_then(Value::as_str).unwrap_or_default().to_string();
                validate_name(&output_name, &written)?;
                let payload = arguments.as_array_mut().and_then(|items| items.get_mut(1)).map(Value::take).unwrap_or(Value::Null);
                let stamped = stamp_entity(payload, &parcel)?;
                let serialized = stringify(&stamped);
                if output_total_bytes.saturating_add(serialized.len()) > MAX_OUTPUT_TOTAL_BYTES {
                    return Err(format!("Output size limit exceeded ({MAX_OUTPUT_TOTAL_BYTES} bytes)"));
                }
                if let Err(error) = std::fs::write(data.join(format!("{output_name}.json")), &serialized) {
                    host_io_error = Some(format!("Failed writing staged entity {output_name}.json: {error}"));
                    return Err("Host staging I/O error".to_string());
                }
                written.insert(output_name.clone());
                output_files_count += 1;
                output_total_bytes += serialized.len();
                entities.insert(output_name);
                Ok(Value::Null)
            }
            "writeRelationship" => {
                let Some(obj) = arguments[0].as_object() else {
                    return Err("writeRelationship requires an object argument".to_string());
                };
                if output_files_count >= MAX_OUTPUT_FILES {
                    return Err(format!("Output file count limit exceeded ({MAX_OUTPUT_FILES})"));
                }
                let field = |key: &str| obj.get(key).and_then(Value::as_str).unwrap_or_default().to_string();
                let output_name = field("name");
                validate_name(&output_name, &written)?;
                let (from, to, kind) = (field("from"), field("to"), field("type"));
                if kind.len() > MAX_OUTPUT_NAME_LEN {
                    return Err(format!("Relationship type exceeds maximum length ({MAX_OUTPUT_NAME_LEN} bytes)"));
                }
                if !entities.contains(&from) {
                    return Err(format!("Unknown relationship source: {from}"));
                }
                if !entities.contains(&to) {
                    return Err(format!("Unknown relationship target: {to}"));
                }
                let body = json!({ "from": link(&format!("{from}.json")), "to": link(&format!("{to}.json")) });
                let serialized = stringify(&body);
                if output_total_bytes.saturating_add(serialized.len()) > MAX_OUTPUT_TOTAL_BYTES {
                    return Err(format!("Output size limit exceeded ({MAX_OUTPUT_TOTAL_BYTES} bytes)"));
                }
                if let Err(error) = std::fs::write(data.join(format!("{output_name}.json")), &serialized) {
                    host_io_error = Some(format!("Failed writing staged relationship {output_name}.json: {error}"));
                    return Err("Host staging I/O error".to_string());
                }
                written.insert(output_name.clone());
                output_files_count += 1;
                output_total_bytes += serialized.len();
                match relations.iter_mut().find(|(known, _)| *known == kind) {
                    Some((_, files)) => files.push(format!("{output_name}.json")),
                    None => relations.push((kind, vec![format!("{output_name}.json")])),
                }
                Ok(Value::Null)
            }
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
                    let done =
                        fail_done(ErrorKind::Timeout, format!("Handler timed out after {ms}ms"), Vec::new(), Some(&cleanup_dir));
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
        memory_limit,
        output_cap: OUTPUT_BUFFER_CAP,
        call_arg_cap: MAX_CALL_ARG_BYTES,
        watchdog: Some(watchdog_state.clone()),
    };
    let ran = js::run_strict(&handler_source, PACKAGE_HANDLER, &sandbox, &mut bridge);
    {
        let (lock, cvar) = &*watchdog_state;
        let mut guard = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.done = true;
        cvar.notify_all();
    }
    let _ = watchdog_thread.join();

    if let Some(io_err) = host_io_error {
        return Err(sanitize(&io_err, Some(&work_dir)).into());
    }
    if let Err(failed) = ran {
        if failed.out_of_memory {
            return Ok(fail_done(
                ErrorKind::Memory,
                format!("JavaScript memory limit exceeded ({memory_limit} bytes)"),
                Vec::new(),
                Some(&work_dir),
            ));
        }
        if failed.timed_out {
            return Ok(fail_done(
                ErrorKind::Timeout,
                format!("Handler timed out after {effective_timeout_ms}ms"),
                Vec::new(),
                Some(&work_dir),
            ));
        }
        let reason = failed
            .error
            .as_deref()
            .and_then(|err| err.trim().lines().next())
            .filter(|line| !line.is_empty())
            .unwrap_or("Handler execution failed");
        return Ok(fail_done(ErrorKind::Script, reason.trim_start_matches("Error: ").to_string(), Vec::new(), Some(&work_dir)));
    }

    // 7. Enforce non-empty data group and build data-group root.
    if relations.is_empty() {
        return Ok(fail_done(
            ErrorKind::EmptyGroup,
            format!("Handler emitted no relationships for data group \"{}\"", options.data_group),
            Vec::new(),
            Some(&work_dir),
        ));
    }
    let mut relationships = Map::new();
    let mut root_findings = Vec::new();
    for (kind, files) in relations {
        let declared = &group_schema["properties"]["relationships"]["properties"][&kind];
        if !declared.is_object() {
            root_findings.push(PackageFinding {
                property_cid: seed_property_cid.clone(),
                data_group_cid: group_cid.clone(),
                file_path: format!("{group_cid}.json"),
                error_path: format!("/relationships/{kind}"),
                error_message: format!("Relationship type \"{kind}\" is not valid for {}", options.data_group),
            });
            continue;
        }
        let many = declared["type"] == "array"
            || declared["type"].as_array().is_some_and(|kinds| kinds.iter().any(|kind| kind == "array"));
        if !many && files.len() > 1 {
            root_findings.push(PackageFinding {
                property_cid: seed_property_cid.clone(),
                data_group_cid: group_cid.clone(),
                file_path: format!("{group_cid}.json"),
                error_path: format!("/relationships/{kind}"),
                error_message: format!("Relationship type \"{kind}\" only allows one relationship"),
            });
            continue;
        }
        let links: Vec<Value> = files.iter().map(|file| link(file)).collect();
        relationships.insert(kind, if many { Value::Array(links) } else { links[0].clone() });
    }
    if !root_findings.is_empty() {
        let first = root_findings[0].error_message.clone();
        return Ok(fail_done(ErrorKind::Validation, first, root_findings, Some(&work_dir)));
    }
    save_compact(
        &data.join(format!("{group_cid}.json")),
        &json!({ "label": options.data_group, "relationships": relationships }),
    )?;

    // 8. Pre-compile both data-group schemas so missing offline schemas always exit 2.
    let shared = Shared::new(std::mem::replace(schemas, Schemas::new(None, true)));
    {
        let mut guard = shared.lock().expect("shared state");
        let Shared { lexicon, schemas: cached } = &mut *guard;
        for cid in [&seed_cid, &group_cid] {
            match &*lexicon.group(cid, cached) {
                Group::Missing(reason) | Group::Broken(reason) => {
                    return Err(sanitize(&format!("Schema error for {cid}: {reason}"), Some(&work_dir)).into());
                }
                Group::Invalid => {
                    return Err(format!("Schema CID {cid} is not a valid data group schema").into());
                }
                Group::Ready { .. } => {}
            }
        }
    }

    // 9. Validate property files against lexicon.
    let opened =
        Property::open(&data).map_err(|error| sanitize(&format!("Cannot open staged property: {error}"), Some(&work_dir)))?;
    let checked = validate::property(&opened, &shared)
        .map_err(|error| sanitize(&format!("Property validation error: {error}"), Some(&work_dir)))?;
    if !checked.rows.is_empty() {
        let count = checked.rows.len();
        let findings = rows_to_findings(checked.rows, &seed_property_cid, &opened.name);
        return Ok(fail_done(
            ErrorKind::Validation,
            format!("Property failed validation with {count} finding(s)"),
            findings,
            Some(&work_dir),
        ));
    }

    // 10. Hash property with packed=true and enforce packed-only layout for non-Seed groups.
    let hashed = match hash::property(&opened, &shared, true) {
        Ok(hashed) => hashed,
        Err(reason) => return Ok(fail_done(ErrorKind::Hash, reason, Vec::new(), Some(&work_dir))),
    };
    if !hashed.errors.is_empty() {
        let findings: Vec<PackageFinding> = hashed
            .errors
            .iter()
            .map(|(file, reason)| PackageFinding {
                property_cid: hashed.cid.clone(),
                data_group_cid: String::new(),
                file_path: file.clone(),
                error_path: "hash".to_string(),
                error_message: reason.clone(),
            })
            .collect();
        return Ok(fail_done(
            ErrorKind::Hash,
            format!("Hashing failed with {} error(s)", hashed.errors.len()),
            findings,
            Some(&work_dir),
        ));
    }
    if !hashed.left.is_empty() {
        return Ok(fail_done(
            ErrorKind::NotPacked,
            format!("Data group(s) could not be packed and stayed linked: {}", hashed.left.join(", ")),
            Vec::new(),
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

    hash::zip(&staged_zip, &opened, &hashed)
        .map_err(|error| sanitize(&format!("Failed writing hashed.zip: {error}"), Some(&work_dir)))?;
    {
        let mut csv = BufWriter::new(File::create(&staged_csv)?);
        writeln!(csv, "propertyCid,dataGroupCid,dataCid,filePath,uploadedAt")?;
        for (group, cid, file) in &hashed.groups {
            writeln!(csv, "{},{group},{cid},{file},", hashed.cid)?;
        }
        csv.flush()?;
    }

    // 12. Self-validate the staged property.car before publishing anything to --output-dir.
    let mut car_report = Report::collect();
    let car_summary = {
        let mut guard = shared.lock().expect("shared state");
        county::validate(&staged_car, &mut guard.schemas, &mut car_report, 1)
            .map_err(|error| sanitize(&format!("CAR self-validation error: {error}"), Some(&work_dir)))?
    };
    let car_errors: u64 = car_summary.errors.iter().sum();
    if car_errors > 0 {
        let findings = rows_to_findings(car_report.into_rows(), &hashed.cid, &opened.name);
        return Ok(fail_done(
            ErrorKind::Validation,
            format!("Generated CAR failed self-validation with {car_errors} error(s)"),
            findings,
            Some(&work_dir),
        ));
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
    let doc = json!({
        "schema_version": 1,
        "ok": true,
        "layout": "packed",
        "property_cid": hashed.cid,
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
        "Package report\n  Property CID:  {}\n  Root CID:      {root_cid}\n  Blocks:        {blocks}\n  Data groups:   {} (packed: {}, linked: {linked})\n  Output dir:    {}\n",
        hashed.cid,
        hashed.groups.len(),
        hashed.packed,
        options.output_dir.display()
    );
    Ok(PackageDone { json: doc, text, passed: true })
}
