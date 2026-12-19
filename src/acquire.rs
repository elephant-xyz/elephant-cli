//! Run a prepare workflow once and publish its result only after the handler succeeds.
use crate::{
    capture, flow, js, nonempty, prepare,
    property::{load, Work},
    ConfigScript, Done, Fail,
};
use cid::multibase::Base;
use clap::{Args, Subcommand};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use ureq::RequestExt;

/// Total decoded byte limit across all `tools.capture.download` calls in one `prepare fetch`
/// invocation (2 GiB), keeping archives within standard ZIP32 and single-PUT object storage limits.
const BULK_DOWNLOAD_LIMIT: u64 = 2 << 30;

#[derive(Subcommand)]
pub enum Operation {
    /// List records in an inclusive calendar date range
    #[command(
        after_help = "Manifest sources require mode `list`.\n\nelephant-cli prepare list --prepare-zip workflow.zip --from 2026-01-01 --to 2026-01-31 --output-jsonl rows.jsonl --json\nelephant-cli prepare list --state CA --county Sacramento --source permits_services1 --from 2026-01-01 --to 2026-01-31 --output-jsonl rows.jsonl --json"
    )]
    List {
        #[command(flatten)]
        workflow: Workflow,
        /// First date to list (inclusive)
        #[arg(long, value_name = "YYYY-MM-DD")]
        from: String,
        /// Last date to list (inclusive)
        #[arg(long, value_name = "YYYY-MM-DD")]
        to: String,
        /// One JSON object per line for prepare fetch, with an optional text request_identifier
        #[arg(long)]
        output_jsonl: PathBuf,
    },
    /// Fetch one JSON record or request ZIP and save its named captures
    #[command(
        after_help = "Parcel and address records are optional. The ZIP can also supply a request inside either record.\nAn existing captures.json is extended. Capture names and paths must be unique.\nManifest sources support direct, list and bulk modes. Manifest bulk sources may stream large HTTP(S) GET captures (up to 2 GiB total) via tools.capture.download(name, { url }).\n\nelephant-cli prepare fetch --prepare-zip workflow.zip --input record.json --output-zip prepared.zip --json\nelephant-cli prepare fetch --prepare-zip workflow.zip --input request.zip --output-zip prepared.zip --json\nelephant-cli prepare fetch --state AZ --county Pinal --source assessor --input record.json --output-zip prepared.zip --json"
    )]
    Fetch {
        #[command(flatten)]
        workflow: Workflow,
        /// One JSON record or a ZIP with source_http_request.json and optional parcel and address records
        #[arg(long)]
        input: PathBuf,
        /// Prepared ZIP to pass to transform
        #[arg(long)]
        output_zip: PathBuf,
    },
    /// Assemble declared source archives offline into deterministic per-record prepared ZIPs and index.jsonl
    #[command(
        after_help = "Runs only for county manifest v1 datasets with an explicit `assemble` handler (single-source passthrough datasets bypass assemble).\nHandler execution is strictly offline (no browser, no schema/network fetch, no external JS filesystem access); pass --offline to keep cli-configurations lookup on cache only.\n\nelephant-cli prepare assemble --state CA --county \"San Diego\" --dataset permits_merged --inputs inputs.json --output ./assembled --offline --json"
    )]
    Assemble(crate::assemble::Args),
}

#[derive(Args)]
pub struct Workflow {
    /// Workflow ZIP with handler.js at its root
    #[arg(long, required_unless_present = "state", conflicts_with_all = ["state", "county", "data_group", "source"])]
    prepare_zip: Option<PathBuf>,
    /// Run the cli-configurations workflow for this state (such as AZ or FL), with --county and --source (add --data-group for legacy 4-flag scripts)
    #[arg(long, value_name = "STATE", requires_all = ["county", "source"])]
    state: Option<String>,
    /// County of the cli-configurations workflow (such as Pinal or Osceola), with --state
    #[arg(long, value_name = "COUNTY", requires = "state")]
    county: Option<String>,
    /// Legacy data group folder (such as Sales_History), with --state and a legacy host --source; omit for manifest sources
    #[arg(long, value_name = "LABEL", requires = "state")]
    data_group: Option<String>,
    /// Manifest source ID (such as assessor, without --data-group) or legacy source host (with --data-group), with --state
    #[arg(long, value_name = "ID_OR_HOST", requires = "state")]
    source: Option<String>,
    /// File containing a JSON object of workflow parameters
    #[arg(long, value_name = "PATH")]
    params: Option<PathBuf>,
    /// Attach to Chrome DevTools (ws://) for navigation, forms, downloads, PNG screenshots and WebSocket frames
    #[arg(long, group = "endpoint")]
    cdp_url: Option<String>,
    /// Attach to WebDriver BiDi (ws://) for navigation, forms, downloads and PNG screenshots
    #[arg(long, group = "endpoint")]
    bidi_url: Option<String>,
    /// Use this existing tab or browsing context and leave it open
    #[arg(long, requires = "endpoint", value_parser = clap::builder::NonEmptyStringValueParser::new())]
    target_id: Option<String>,
    /// Total workflow deadline in milliseconds
    #[arg(long, default_value_t = 300_000, value_parser = clap::value_parser!(u64).range(1..))]
    timeout_ms: u64,
}

#[derive(Debug)]
struct RateLimit(Option<String>);
impl std::fmt::Display for RateLimit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("HTTP 429 Too Many Requests")
    }
}
impl std::error::Error for RateLimit {}

impl Operation {
    pub fn failure(&self, error: &Fail) -> Value {
        let workflow = match self {
            Self::Assemble(args) => return crate::assemble::failure(args, error),
            Self::Fetch { workflow, .. } | Self::List { workflow, .. } => workflow,
        };
        let resolved = workflow.resolve().ok().flatten();
        let mut report = self.report(resolved.as_ref());
        report["error"] = json!(error.to_string());
        report["error_kind"] = json!("workflow_failed");
        if error.is::<crate::browser::Timeout>() {
            report["error_kind"] = json!("timeout");
        }
        if let Some(RateLimit(delay)) = error.downcast_ref::<RateLimit>() {
            report["error_kind"] = json!("rate_limited");
            report["http_status"] = json!(429);
            if let Some(raw) = delay {
                match raw.parse::<u64>() {
                    Ok(seconds) => report["retry_after_seconds"] = json!(seconds),
                    Err(_) => report["retry_after"] = json!(raw),
                }
            }
        }
        report
    }

    fn report(&self, script: Option<&ConfigScript>) -> Value {
        let (action, input) = match self {
            Self::Fetch { input, .. } => ("fetch", json!(input)),
            Self::List { from, to, .. } => ("list", json!({"from":from,"to":to})),
            Self::Assemble(args) => ("assemble", json!(args.inputs)),
        };
        let mut report = json!({"command":"prepare","operation":action,"input":input});
        // a cli-configurations workflow: name what ran, as a failed run's report too
        if let Some(script) = script {
            report["script"] = script.describe();
        }
        report
    }

    fn invalid(&self, script: Option<&ConfigScript>, message: &str) -> Done {
        let mut json = self.report(script);
        json["error_kind"] = json!("invalid_input");
        json["error"] = json!(message);
        Done { json, text: format!("Prepare failed: {message}\n"), passed: false }
    }
}

/// Reject ambiguous paths and bound both the archive and its expanded contents
/// before handing a workflow any files or carrying input files into the result.
fn unpack(file: &Path, into: &Path) -> Result<(), Fail> {
    const LIMIT: u64 = 64 * 1024 * 1024;
    let metadata =
        file.symlink_metadata().map_err(|e| std::io::Error::new(e.kind(), format!("Cannot read {}: {e}", file.display())))?;
    if !metadata.is_file() || metadata.len() > LIMIT {
        return Err("Expected a regular ZIP file of at most 64 MiB".into());
    }
    let mut zip = zip::ZipArchive::new(std::fs::File::open(file)?)?;
    if zip.has_duplicate_names() || zip.len() > 256 {
        return Err("Expected at most 256 unique ZIP entries".into());
    }
    let mut remaining = LIMIT;
    for index in 0..zip.len() {
        let entry = zip.by_index(index)?;
        let name = entry.enclosed_name().filter(|_| !entry.is_symlink()).ok_or("Unsafe ZIP entry")?;
        if entry.is_dir() {
            continue;
        }
        let path = into.join(name);
        std::fs::create_dir_all(path.parent().ok_or("Missing ZIP entry name")?)?;
        let mut out = std::fs::File::create_new(path)?;
        let written = std::io::copy(&mut entry.take(remaining + 1), &mut out)?;
        remaining = remaining.checked_sub(written).ok_or("Expanded ZIP exceeds 64 MiB")?;
    }
    Ok(())
}

/// Every list row must be usable as a single fetch input.
fn valid_row(row: &Value) -> bool {
    row.is_object() && matches!(row["request_identifier"], Value::Null | Value::String(_))
}

pub fn run(operation: &Operation) -> Result<Done, Fail> {
    let workflow = match operation {
        Operation::Assemble(args) => return crate::assemble::run(args),
        Operation::Fetch { workflow, .. } | Operation::List { workflow, .. } => workflow,
    };
    let read = |path: &Path| std::fs::read(path).map_err(|e| format!("Cannot read {}: {e}", path.display()));
    // --state --county --source (manifest) or --state --county --data-group --source (legacy):
    // resolve before executing or writing anything, and enforce list-mode on `prepare list`.
    let bundled = workflow.resolve()?;
    if let (Operation::List { .. }, Some(ConfigScript::Manifest(handler))) = (operation, &bundled) {
        match &handler.kind {
            crate::scripts::HandlerKind::Source { id, mode, .. } if *mode != elephant_cli::manifest::SourceMode::List => {
                return Err(format!(
                    "source \"{id}\" in {}/{} has mode \"{}\"; prepare list requires a list-mode source",
                    handler.state,
                    handler.county,
                    mode.as_str()
                )
                .into());
            }
            _ => {}
        }
    }
    let prepared = Work::new("prepared")?;
    let (action, record, output) = match operation {
        Operation::Fetch { input, output_zip, .. } => {
            let record = if input.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("zip")) {
                match unpack(input, &prepared.0).and_then(|_| record(&prepared.0)) {
                    Ok(record) => record,
                    Err(error) if error.is::<std::io::Error>() => return Err(error),
                    Err(error) => return Ok(operation.invalid(bundled.as_ref(), &error.to_string())),
                }
            } else {
                match serde_json::from_slice::<Value>(&read(input)?) {
                    Ok(item) if valid_row(&item) => item,
                    Ok(item) if item.is_object() => {
                        return Ok(operation.invalid(bundled.as_ref(), "request_identifier must be text"))
                    }
                    _ => return Ok(operation.invalid(bundled.as_ref(), "--input requires one JSON object or a request ZIP")),
                }
            };
            ("fetch", record, output_zip)
        }
        Operation::List { from, to, output_jsonl, .. } => {
            let valid =
                |date: &str| date.len() == 10 && date.parse::<chrono::NaiveDate>().is_ok_and(|day| day.to_string() == date);
            if !valid(from) || !valid(to) || from > to {
                return Ok(
                    operation.invalid(bundled.as_ref(), "Expected an inclusive YYYY-MM-DD range with --from no later than --to")
                );
            }
            ("list", json!({"from":from,"to":to}), output_jsonl)
        }
        Operation::Assemble(_) => unreachable!("handled above"),
    };
    let script = Work::new("county-script")?;
    let package = match (&bundled, &workflow.prepare_zip) {
        (Some(found), _) => found.zip(&script.0)?,
        (None, Some(path)) => path.clone(),
        (None, None) => return Err("one of --prepare-zip or --state is required".into()),
    };
    let params = match &workflow.params {
        Some(path) => match serde_json::from_slice::<Value>(&read(path)?) {
            Ok(value) if value.is_object() => value,
            _ => return Ok(operation.invalid(bundled.as_ref(), "--params requires a JSON object")),
        },
        None => json!({}),
    };
    let deadline = Instant::now().checked_add(Duration::from_millis(workflow.timeout_ms)).ok_or("--timeout-ms is too large")?;
    let bulk_download = action == "fetch"
        && matches!(
            &bundled,
            Some(ConfigScript::Manifest(handler))
                if matches!(handler.kind, crate::scripts::HandlerKind::Source { mode: elephant_cli::manifest::SourceMode::Bulk, .. })
        );

    let mut result = workflow.execute(&package, action, &record, &params, deadline, &prepared.0, bulk_download)?;
    let mut out = crate::temporary(output).map_err(|e| format!("Cannot write {}: {e}", output.display()))?;
    let mut report = operation.report(bundled.as_ref());
    let text = match operation {
        Operation::List { .. } => {
            let rows = result["rows"].take();
            let rows = rows.as_array().ok_or("list must return an array of records")?;
            let mut writer = std::io::BufWriter::new(&mut out);
            for row in rows {
                if !valid_row(row) {
                    return Err("Each list row must be an object with an optional text request_identifier".into());
                }
                serde_json::to_writer(&mut writer, row)?;
                writer.write_all(b"\n")?;
            }
            writer.flush()?;
            for key in ["portal_total", "listed_count", "truncated", "gaps"] {
                report[key] = result[key].take();
            }
            report["count"] = json!(rows.len());
            report["output_jsonl"] = json!(output);
            format!("Listed {} records: {}\n", rows.len(), output.display())
        }
        Operation::Fetch { .. } => {
            report["files"] = json!(prepare::write_zip(&prepared.0, &mut out)?);
            report["output_zip"] = json!(output);
            format!("Prepared ZIP: {}\n", output.display())
        }
        Operation::Assemble(_) => unreachable!("handled above"),
    };
    if Instant::now() >= deadline {
        return Err(crate::browser::Timeout(format!("Workflow timed out after {}ms", workflow.timeout_ms)).into());
    }
    out.persist(output).map_err(|e| format!("Cannot write {}: {e}", output.display()))?;
    let text = text + &bundled.as_ref().map(ConfigScript::line).unwrap_or_default();
    Ok(Done { json: report, text, passed: true })
}

impl Workflow {
    /// Resolve either a legacy 4-flag workflow (`--data-group` present) or a manifest v1 source
    /// (`--data-group` omitted) from the single pinned `scripts::available()` snapshot.
    fn resolve(&self) -> Result<Option<ConfigScript>, Fail> {
        let (Some(state), Some(county), Some(source)) = (&self.state, &self.county, &self.source) else {
            return Ok(None);
        };
        if let Some(group) = &self.data_group {
            let name = crate::scripts::Name { state, county, group, source };
            return Ok(Some(ConfigScript::Legacy(crate::scripts::find(&name, "prepare")?)));
        }
        let state = nonempty(state, "--state")?;
        let county = nonempty(county, "--county")?;
        if !elephant_cli::manifest::valid_id(source) {
            return Err(format!("invalid source id \"{source}\" (a legacy source host needs --data-group)").into());
        }
        Ok(Some(ConfigScript::Manifest(crate::scripts::available()?.source(state, county, source)?)))
    }

    #[allow(clippy::too_many_arguments)]
    fn execute(
        &self,
        package: &Path,
        action: &str,
        record: &Value,
        params: &Value,
        deadline: Instant,
        prepared: &Path,
        bulk_download: bool,
    ) -> Result<Value, Fail> {
        let mut result = None;
        let timeout = || crate::browser::Timeout(format!("Workflow timed out after {}ms", self.timeout_ms));
        let work = Work::new("workflow")?;
        let entry = work.0.join("handler.js");
        unpack(package, &work.0)?;
        if !entry.is_file() {
            return Err("--prepare-zip needs handler.js at its root".into());
        }
        let agent = ureq::Agent::config_builder().max_redirects(0).http_status_as_error(false).build().new_agent();
        let mut captures = Vec::new();
        let mut source_url = None;
        let prior_names = prior_capture_names(prepared);
        let mut remaining_bulk_bytes = BULK_DOWNLOAD_LIMIT;
        let endpoint = self.cdp_url.as_ref().or(self.bidi_url.as_ref());
        let mut page = endpoint
            .map(|url| crate::attached::Page::connect(url, self.bidi_url.is_some(), self.target_id.as_deref(), deadline))
            .transpose()
            .map_err(|e| if Instant::now() >= deadline { timeout().into() } else { e })?;
        let mut limited = None;
        let mut timed_out = false;
        let mut bridge = |method: &str, mut args: Value| -> Result<Value, String> {
            if limited.is_some() {
                return Err("HTTP 429 Too Many Requests".into());
            }
            if timed_out {
                return Err(timeout().to_string());
            }
            match method {
                "context" => Ok(json!({"action":action,"input":record,"params":params,"browser":page.is_some()})),
                "frames" => page
                    .as_mut()
                    .ok_or("Browser attachment required")?
                    .frames(args[0].as_u64().ok_or("Invalid since")?, args[1].as_u64())
                    .map_err(|e| e.to_string()),
                "screenshot" => page.as_mut().ok_or("Browser attachment required")?.screenshot().map_err(|e| e.to_string()),
                "goto" | "evaluate" => {
                    let tab = page.as_mut().ok_or("Browser attachment required")?;
                    let text = args[0].as_str().ok_or("Expected a string")?;
                    if method == "goto" {
                        if self.bidi_url.is_some() && args[2] == true {
                            return Err("WebSocket frames require CDP and are unsupported over BiDi".into());
                        }
                        return tab.goto(text, args[1].as_u64()).map_err(|e| e.to_string());
                    }
                    tab.evaluate(text).map_err(|e| e.to_string())
                }
                "post" => post(
                    json!({}),
                    args[0].as_str().ok_or("Expected a content type")?,
                    args[1].as_str().ok_or("Expected a string body")?,
                )
                .map_err(|e| e.to_string()),
                "http" => request(&agent, &args[0], deadline).map_err(|e| e.to_string()),
                "rateLimit" => {
                    let error = RateLimit(args[0].as_str().map(str::to_owned));
                    let message = error.to_string();
                    limited = Some(error);
                    Err(message)
                }
                "finish" => {
                    result = args.as_array_mut().and_then(|args| args.pop());
                    Ok(Value::Null)
                }
                "save" => {
                    let name = args[0].as_str().unwrap_or_default();
                    if !flow::kebab(name)
                        || prior_names.contains(name)
                        || captures.iter().any(|entry: &Value| entry["name"] == name)
                    {
                        return Err(format!("Invalid or duplicate capture name: {name}"));
                    }
                    let reply = &args[1];
                    let kind = capture_kind(reply["type"].as_str());
                    let path = format!("captures/{name}.{kind}");
                    let bytes = if let Some(html) = reply["html"].as_str() {
                        html.as_bytes().to_vec()
                    } else {
                        Base::Base64Pad
                            .decode(reply["encoded"].as_str().ok_or("Missing capture bytes")?)
                            .map_err(|e| e.to_string())?
                    };
                    let url = reply["url"].as_str().ok_or("Missing capture URL")?;
                    let mut request = match reply.get("request") {
                        Some(request) => request.clone(),
                        None if !url.starts_with("https://") && !url.starts_with("http://") => {
                            return Err("A browser capture needs an HTTP or HTTPS source URL".into());
                        }
                        None => capture::source_request_from_url(url)?,
                    };
                    if let Some(post) = reply["post"].as_object() {
                        request.as_object_mut().ok_or("Invalid capture request")?.extend(post.clone());
                    }
                    std::fs::create_dir_all(prepared.join("captures")).map_err(|e| e.to_string())?;
                    std::fs::File::create_new(prepared.join(&path))
                        .and_then(|mut file| file.write_all(&bytes))
                        .map_err(|e| format!("{path}: {e}"))?;
                    source_url.get_or_insert_with(|| url.to_owned());
                    captures.push(json!({"name":name,"path":path,"type":kind,"request":request}));
                    Ok(Value::Null)
                }
                "download" => {
                    if !bulk_download {
                        return Err("tools.capture.download is only available for manifest mode: bulk prepare fetch".into());
                    }
                    let name = args[0].as_str().unwrap_or_default();
                    if !flow::kebab(name)
                        || prior_names.contains(name)
                        || captures.iter().any(|entry: &Value| entry["name"] == name)
                    {
                        return Err(format!("Invalid or duplicate capture name: {name}"));
                    }
                    let url = download_url(&args[1], &args[2])?;
                    match stream_download(&agent, name, &url, prepared, deadline, remaining_bulk_bytes) {
                        Ok((entry, written)) => {
                            remaining_bulk_bytes -= written;
                            source_url.get_or_insert(url);
                            captures.push(entry);
                            Ok(Value::Null)
                        }
                        Err(DownloadError::RateLimit(delay)) => {
                            let error = RateLimit(delay);
                            let message = error.to_string();
                            limited = Some(error);
                            Err(message)
                        }
                        Err(DownloadError::Timeout(message)) => {
                            timed_out = true;
                            Err(message)
                        }
                        Err(DownloadError::Other(message)) => Err(message),
                    }
                }
                _ => Err(format!("Unknown workflow call {method}")),
            }
        };
        let sandbox = js::Sandbox {
            root: work.0.clone(),
            cwd: work.0.clone(),
            timeout: deadline.saturating_duration_since(Instant::now()),
            network: false,
            ambient: true,
        };
        let ran = js::run(&entry, include_str!("prepare.js"), &sandbox, &mut bridge);
        let outcome = match ran {
            Ok(out) => {
                eprint!("{}{}", out.stdout, out.stderr);
                Ok(())
            }
            Err(failure) => {
                let (logs, error) = failure.stderr.split_at(failure.log_bytes);
                eprint!("{}{logs}", failure.stdout);
                if failure.timed_out && limited.is_none() {
                    return Err(timeout().into());
                }
                let message = if error.is_empty() {
                    format!("Workflow exited with code {}", failure.code)
                } else {
                    error.trim_end().replace(&format!("{}/", work.0.display()), "")
                };
                Err(message)
            }
        };
        if let Some(error) = limited {
            return Err(error.into());
        }
        if timed_out || Instant::now() >= deadline {
            return Err(timeout().into());
        }
        outcome?;
        let result = result.ok_or("Workflow exited before completing")?;
        if action == "fetch" {
            let source = source_url.as_deref().ok_or("fetch must save at least one capture")?;
            let source_file = prepared.join("source_http_request.json");
            if captures.len() == 1 && !source_file.exists() && !prepared.join("captures.json").exists() {
                std::fs::write(source_file, crate::canonical::pretty(&captures[0]["request"]))?;
            }
            prepare::append(prepared, record["request_identifier"].as_str(), Some(source), captures)?;
        }
        Ok(result)
    }
}

fn record(dir: &Path) -> Result<Value, Fail> {
    let mut input = prepare::record(dir, true)?;
    let property = dir.join("property.json");
    input["property"] = if property.is_file() { load(&property)? } else { Value::Null };
    let request = &input["source_http_request"];
    input["url"] = if request.is_null() { Value::Null } else { json!(prepare::address(request)?.as_str()) };
    Ok(input)
}

// Manifest numbers pass through JavaScript. A rounded record number can
// make the captured request identify a different document.
fn unsafe_integer(value: &Value) -> bool {
    match value {
        Value::Number(n) => n.as_f64().is_some_and(|n| n.abs() > 9_007_199_254_740_991.0),
        Value::Array(items) => items.iter().any(unsafe_integer),
        Value::Object(fields) => fields.values().any(unsafe_integer),
        _ => false,
    }
}

// Record the same POST metadata for browser and HTTP captures. Never retain credentials from headers.
fn post(mut source: Value, kind: &str, body: &str) -> Result<Value, Fail> {
    let kind = kind.split_once(';').map_or(kind, |(mime, _)| mime).trim().to_ascii_lowercase();
    source["method"] = json!("POST");
    source["headers"] = json!({"content-type":kind});
    if kind == "application/json" {
        let value: Value = serde_json::from_str(body).map_err(|e| format!("Invalid JSON POST body: {e}"))?;
        if !value.is_object() && !value.is_array() {
            return Err("JSON POST body must be an object or array".into());
        }
        if unsafe_integer(&value) {
            return Err("JSON POST number outside the JavaScript safe integer range. Send large identifiers as strings.".into());
        }
        source["json"] = value;
    } else {
        source["body"] = json!(body);
    }
    Ok(source)
}

fn request(agent: &ureq::Agent, spec: &Value, deadline: Instant) -> Result<Value, Fail> {
    let url = prepare::address(spec)?;
    let method = spec["method"].as_str().unwrap_or("GET");
    if !matches!(method, "GET" | "POST") {
        return Err("Expected a GET or POST request".into());
    }
    let mut builder = ureq::http::Request::builder().method(method).uri(url.as_str());
    let mut source = capture::source_request_from_url(url.as_str())?;
    let mut mime = None;
    if let Some(headers) = spec["headers"].as_object() {
        for (name, value) in headers {
            let text = value.as_str().ok_or("Expected string HTTP headers")?;
            if name.eq_ignore_ascii_case("content-type") {
                mime = Some(text);
            }
            builder = builder.header(name, text);
        }
    }
    let body = match (&spec["json"], &spec["body"]) {
        (Value::Null, Value::Null) => String::new(),
        (Value::Null, body) => body.as_str().ok_or("Expected a string body")?.to_owned(),
        (json, Value::Null) => json.to_string(),
        _ => return Err("Pass either json or body".into()),
    };
    if method == "POST" {
        let kind = mime.unwrap_or(if spec["json"].is_null() { "application/x-www-form-urlencoded" } else { "application/json" });
        if mime.is_none() {
            builder = builder.header("content-type", kind);
        }
        source = post(source, kind, &body)?;
    } else if !body.is_empty() {
        return Err("GET cannot have a body".into());
    }
    let left = deadline.checked_duration_since(Instant::now()).ok_or("Workflow timed out")?;
    let mut response = builder.body(body)?.with_agent(agent).configure().timeout_global(Some(left)).run()?;
    let status = response.status().as_u16();
    let headers: serde_json::Map<_, _> =
        response.headers().iter().map(|(k, v)| (k.to_string(), json!(v.to_str().unwrap_or_default()))).collect();
    if status == 429 {
        return Ok(json!({"status":status,"headers":headers}));
    }
    let bytes = response.body_mut().with_config().limit(64 << 20).read_to_vec()?;
    Ok(json!({"status":status,"headers":headers,"encoded":Base::Base64Pad.encode(bytes),"request":source,"url":url.as_str()}))
}

fn capture_kind(mime: Option<&str>) -> &'static str {
    match mime {
        Some("application/json") => "json",
        Some("application/pdf") => "pdf",
        Some("text/html") | None => "html",
        Some("text/csv") => "csv",
        Some("text/tab-separated-values") => "tsv",
        Some("application/xml" | "text/xml") => "xml",
        Some("image/png") => "png",
        Some("image/jpeg") => "jpg",
        Some("text/plain") => "txt",
        _ => "bin",
    }
}

fn prior_capture_names(prepared: &Path) -> HashSet<String> {
    let path = prepared.join("captures.json");
    if !path.is_file() {
        return HashSet::new();
    }
    load(&path)
        .ok()
        .and_then(|doc| doc["captures"].as_array().cloned())
        .into_iter()
        .flatten()
        .filter_map(|entry| entry["name"].as_str().map(str::to_owned))
        .collect()
}

fn raw_mime(header: Option<&str>) -> String {
    let Some(raw) = header else {
        return "application/octet-stream".to_string();
    };
    let media = raw.split_once(';').map_or(raw, |(head, _)| head).trim().to_ascii_lowercase();
    let valid = media.split_once('/').is_some_and(|(kind, sub)| !kind.is_empty() && !sub.is_empty() && !sub.contains('/'))
        && !media.chars().any(|c| c.is_whitespace() || c.is_control());
    if valid {
        return media;
    }
    "application/octet-stream".to_string()
}

fn download_url(spec: &Value, keys: &Value) -> Result<String, String> {
    let obj = spec.as_object().ok_or("tools.capture.download requires an options object with only { url }")?;
    let key_list = keys.as_array().into_iter().flatten().filter_map(Value::as_str);
    if let Some(extra) = key_list.chain(obj.keys().map(String::as_str)).find(|key| *key != "url") {
        return Err(format!("tools.capture.download does not support option \"{extra}\""));
    }
    let raw = obj.get("url").and_then(Value::as_str).ok_or("tools.capture.download requires a string url")?;
    if raw.is_empty() || raw.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("tools.capture.download requires a valid http(s) url string".into());
    }
    let parsed = url::Url::parse(raw).map_err(|e| format!("Invalid download url \"{raw}\": {e}"))?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none_or(str::is_empty) {
        return Err(format!("Download url \"{raw}\" must use http or https with a host"));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("Download url cannot include credentials".into());
    }
    if parsed.fragment().is_some() {
        return Err("Download url cannot include a fragment".into());
    }
    Ok(parsed.into())
}

enum DownloadError {
    RateLimit(Option<String>),
    Timeout(String),
    Other(String),
}

fn is_io_timeout(err: &std::io::Error) -> bool {
    err.kind() == std::io::ErrorKind::TimedOut
        || err.get_ref().and_then(|e| e.downcast_ref::<ureq::Error>()).is_some_and(|e| matches!(e, ureq::Error::Timeout(_)))
}

fn is_body_limit(err: &std::io::Error) -> bool {
    err.get_ref().and_then(|e| e.downcast_ref::<ureq::Error>()).is_some_and(|e| matches!(e, ureq::Error::BodyExceedsLimit(_)))
}

fn stream_download(
    agent: &ureq::Agent,
    name: &str,
    raw_url: &str,
    prepared: &Path,
    deadline: Instant,
    limit: u64,
) -> Result<(Value, u64), DownloadError> {
    let request = capture::source_request_from_url(raw_url).map_err(DownloadError::Other)?;
    let left =
        deadline.checked_duration_since(Instant::now()).ok_or_else(|| DownloadError::Timeout("Workflow timed out".into()))?;
    let req =
        ureq::http::Request::builder().method("GET").uri(raw_url).body(()).map_err(|e| DownloadError::Other(e.to_string()))?;
    let mut response = req.with_agent(agent).configure().timeout_global(Some(left)).run().map_err(|e| {
        if matches!(e, ureq::Error::Timeout(_)) {
            return DownloadError::Timeout(e.to_string());
        }
        DownloadError::Other(format!("Download failed for {raw_url}: {e}"))
    })?;
    let status = response.status().as_u16();
    if status == 429 {
        let retry_after = response.headers().get("retry-after").and_then(|v| v.to_str().ok()).map(str::to_owned);
        return Err(DownloadError::RateLimit(retry_after));
    }
    if (300..400).contains(&status) {
        return Err(DownloadError::Other(format!("HTTP {status} redirect is not allowed for {raw_url}")));
    }
    if !(200..300).contains(&status) {
        return Err(DownloadError::Other(format!("HTTP {status} for {raw_url}")));
    }
    let mime = raw_mime(response.headers().get("content-type").and_then(|v| v.to_str().ok()));
    let kind = capture_kind(Some(&mime));
    let path = format!("captures/{name}.{kind}");
    let target = prepared.join(&path);
    if target.symlink_metadata().is_ok() {
        return Err(DownloadError::Other(format!("{path}: file already exists")));
    }
    if response.headers().get("content-encoding").is_none() {
        if let Some(len) = response.body().content_length() {
            if len == 0 {
                return Err(DownloadError::Other(format!("Capture \"{name}\" response body is empty")));
            }
            if len > limit {
                return Err(DownloadError::Other(format!("Bulk download exceeds {limit}-byte limit")));
            }
        }
    }
    let captures_dir = prepared.join("captures");
    std::fs::create_dir_all(&captures_dir).map_err(|e| DownloadError::Other(e.to_string()))?;
    let mut temp = tempfile::NamedTempFile::new_in(&captures_dir).map_err(|e| DownloadError::Other(e.to_string()))?;
    let mut reader = response.body_mut().with_config().limit(limit).reader();
    let mut buf = vec![0u8; 64 * 1024];
    let mut written: u64 = 0;
    loop {
        if Instant::now() >= deadline {
            return Err(DownloadError::Timeout("Workflow timed out".into()));
        }
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                temp.as_file_mut().write_all(&buf[..n]).map_err(|e| DownloadError::Other(format!("{path}: {e}")))?;
                written += n as u64;
            }
            Err(err) => {
                if is_io_timeout(&err) {
                    return Err(DownloadError::Timeout(err.to_string()));
                }
                if is_body_limit(&err) {
                    return Err(DownloadError::Other(format!("Bulk download exceeds {limit}-byte limit")));
                }
                return Err(DownloadError::Other(format!("Download failed for {raw_url}: {err}")));
            }
        }
    }
    if written == 0 {
        return Err(DownloadError::Other(format!("Capture \"{name}\" response body is empty")));
    }
    temp.as_file_mut().flush().map_err(|e| DownloadError::Other(format!("{path}: {e}")))?;
    temp.persist_noclobber(&target).map_err(|e| DownloadError::Other(format!("{path}: {}", e.error)))?;
    Ok((json!({"name": name, "path": path, "type": kind, "content_type": mime, "request": request}), written))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufRead;
    use std::net::TcpListener;

    #[test]
    fn stream_download_enforces_streaming_chunked_limit_and_cleans_up_temp_file() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let mut reader = std::io::BufReader::new(&mut stream);
                let mut line = String::new();
                if reader.read_line(&mut line).is_err() {
                    continue;
                }
                let path = line.split_whitespace().nth(1).unwrap_or("").to_string();
                loop {
                    let mut hdr = String::new();
                    if reader.read_line(&mut hdr).is_err() || hdr.trim().is_empty() {
                        break;
                    }
                }
                let total: usize = if path == "/exact" { 16_384 } else { 16_385 };
                let head = "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
                let _ = stream.write_all(head.as_bytes());
                let mut rem = total;
                while rem > 0 {
                    let chunk = rem.min(4096);
                    if stream.write_all(format!("{chunk:x}\r\n").as_bytes()).is_err()
                        || stream.write_all(&vec![b'x'; chunk]).is_err()
                        || stream.write_all(b"\r\n").is_err()
                    {
                        break;
                    }
                    rem -= chunk;
                }
                let _ = stream.write_all(b"0\r\n\r\n");
            }
        });

        let dir = tempfile::tempdir().unwrap();
        let agent = ureq::Agent::config_builder().max_redirects(0).http_status_as_error(false).build().new_agent();
        let deadline = Instant::now() + Duration::from_secs(10);

        let over = stream_download(&agent, "too-big", &format!("http://{addr}/over"), dir.path(), deadline, 16_384);
        assert!(matches!(over, Err(DownloadError::Other(ref msg)) if msg.contains("limit")), "expected limit error");
        let leftover: Vec<_> = std::fs::read_dir(dir.path().join("captures")).unwrap().collect();
        assert!(leftover.is_empty(), "failed download must leave zero temp files behind");

        let (entry, written) = stream_download(&agent, "exact", &format!("http://{addr}/exact"), dir.path(), deadline, 16_384)
            .map_err(|e| match e {
                DownloadError::Other(m) | DownloadError::Timeout(m) => m,
                DownloadError::RateLimit(_) => "429".into(),
            })
            .unwrap();
        assert_eq!(written, 16_384);
        assert_eq!(entry["name"], "exact");
        assert_eq!(entry["content_type"], "application/octet-stream");
        assert_eq!(std::fs::metadata(dir.path().join("captures/exact.bin")).unwrap().len(), 16_384);
    }
}
