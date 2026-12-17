//! Run a prepare workflow once and publish its result only after the handler succeeds.
use crate::{
    capture, flow, js, prepare,
    property::{load, Work},
    Done, Fail,
};
use cid::multibase::Base;
use clap::{Args, Subcommand};
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use ureq::RequestExt;

#[derive(Subcommand)]
pub enum Operation {
    /// List records in an inclusive calendar date range
    #[command(
        after_help = "elephant-cli prepare list --prepare-zip workflow.zip --from 2026-01-01 --to 2026-01-31 --output-jsonl rows.jsonl --json"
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
        after_help = "Parcel and address records are optional. The ZIP can also supply a request inside either record.\nAn existing captures.json is extended. Capture names and paths must be unique.\n\nelephant-cli prepare fetch --prepare-zip workflow.zip --input record.json --output-zip prepared.zip --json\nelephant-cli prepare fetch --prepare-zip workflow.zip --input request.zip --output-zip prepared.zip --json"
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
}

#[derive(Args)]
pub struct Workflow {
    /// Workflow ZIP with handler.js at its root
    #[arg(long, required_unless_present = "state", conflicts_with = "state")]
    prepare_zip: Option<PathBuf>,
    /// Run the bundled workflow for this state (such as TX), with --county, --data-group and --source
    #[arg(long, value_name = "STATE", requires_all = ["county", "data_group", "source"])]
    state: Option<String>,
    /// County of the bundled workflow (such as Bexar), with --state
    #[arg(long, value_name = "COUNTY", requires = "state")]
    county: Option<String>,
    /// Data group the bundled workflow prepares (such as Property_Improvement), with --state
    #[arg(long, value_name = "LABEL", requires = "state")]
    data_group: Option<String>,
    /// Source host of the bundled workflow (such as aca-prod.accela.com), with --state
    #[arg(long, value_name = "HOST", requires = "state")]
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
        let mut report = self.report();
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

    fn report(&self) -> Value {
        let (action, input, workflow) = match self {
            Self::Fetch { input, workflow, .. } => ("fetch", json!(input), workflow),
            Self::List { from, to, workflow, .. } => ("list", json!({"from":from,"to":to}), workflow),
        };
        let mut report = json!({"command":"prepare","operation":action,"input":input});
        // a workflow bundled for --county: name what ran, as a failed run's report too
        if let Some(name) = workflow.name() {
            if let Ok(found) = crate::scripts::find(&name, "prepare") {
                report["script"] = found.describe();
            }
        }
        report
    }

    fn invalid(&self, message: &str) -> Done {
        let mut json = self.report();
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
    let read = |path: &Path| std::fs::read(path).map_err(|e| format!("Cannot read {}: {e}", path.display()));
    let prepared = Work::new("prepared")?;
    let (workflow, action, record, output) = match operation {
        Operation::Fetch { workflow, input, output_zip } => {
            let record = if input.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("zip")) {
                match unpack(input, &prepared.0).and_then(|_| record(&prepared.0)) {
                    Ok(record) => record,
                    Err(error) if error.is::<std::io::Error>() => return Err(error),
                    Err(error) => return Ok(operation.invalid(&error.to_string())),
                }
            } else {
                match serde_json::from_slice::<Value>(&read(input)?) {
                    Ok(item) if valid_row(&item) => item,
                    Ok(item) if item.is_object() => return Ok(operation.invalid("request_identifier must be text")),
                    _ => return Ok(operation.invalid("--input requires one JSON object or a request ZIP")),
                }
            };
            (workflow, "fetch", record, output_zip)
        }
        Operation::List { workflow, from, to, output_jsonl } => {
            let valid =
                |date: &str| date.len() == 10 && date.parse::<chrono::NaiveDate>().is_ok_and(|day| day.to_string() == date);
            if !valid(from) || !valid(to) || from > to {
                return Ok(operation.invalid("Expected an inclusive YYYY-MM-DD range with --from no later than --to"));
            }
            (workflow, "list", json!({"from":from,"to":to}), output_jsonl)
        }
    };
    // --state --county --data-group --source: the bundled workflow, written where --prepare-zip would name it, and its default params,
    // which the caller's --params override key by key
    let bundled = match workflow.name() {
        Some(name) => Some(crate::scripts::find(&name, "prepare")?),
        _ => None,
    };
    let script = Work::new("county-script")?;
    let package = match (&bundled, &workflow.prepare_zip) {
        (Some(found), _) => found.zip(&script.0)?,
        (None, Some(path)) => path.clone(),
        (None, None) => return Err("one of --prepare-zip or --state is required".into()),
    };
    let given = match &workflow.params {
        Some(path) => match serde_json::from_slice::<Value>(&read(path)?) {
            Ok(Value::Object(value)) => value,
            _ => return Ok(operation.invalid("--params requires a JSON object")),
        },
        None => serde_json::Map::new(),
    };
    let defaults = bundled.as_ref().map(crate::scripts::Found::params).unwrap_or_else(|| json!({}));
    let params = Value::Object(defaults.as_object().cloned().unwrap_or_default().into_iter().chain(given).collect());
    let deadline = Instant::now().checked_add(Duration::from_millis(workflow.timeout_ms)).ok_or("--timeout-ms is too large")?;

    let mut result = workflow.execute(&package, action, &record, &params, deadline, &prepared.0)?;
    let parent = output.parent().filter(|path| !path.as_os_str().is_empty()).unwrap_or(Path::new("."));
    std::fs::create_dir_all(parent)?;
    let mut builder = tempfile::Builder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = match output.symlink_metadata() {
            Ok(meta) => meta.permissions().mode() & 0o666,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0o666,
            Err(e) => return Err(format!("Cannot inspect {}: {e}", output.display()).into()),
        };
        builder.permissions(std::fs::Permissions::from_mode(mode));
    }
    let mut out = builder.tempfile_in(parent)?;
    let mut report = operation.report();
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
    };
    if Instant::now() >= deadline {
        return Err(crate::browser::Timeout(format!("Workflow timed out after {}ms", workflow.timeout_ms)).into());
    }
    out.persist(output).map_err(|e| format!("Cannot write {}: {e}", output.display()))?;
    let text = text + &bundled.as_ref().map(crate::scripts::Found::line).unwrap_or_default();
    Ok(Done { json: report, text, passed: true })
}

impl Workflow {
    /// The bundled workflow the four flags name, when --state is given (clap requires the other three with it).
    fn name(&self) -> Option<crate::scripts::Name<'_>> {
        match (&self.state, &self.county, &self.data_group, &self.source) {
            (Some(state), Some(county), Some(group), Some(source)) => Some(crate::scripts::Name { state, county, group, source }),
            _ => None,
        }
    }

    fn execute(
        &self,
        package: &Path,
        action: &str,
        record: &Value,
        params: &Value,
        deadline: Instant,
        prepared: &Path,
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
        let endpoint = self.cdp_url.as_ref().or(self.bidi_url.as_ref());
        let mut page = endpoint
            .map(|url| crate::attached::Page::connect(url, self.bidi_url.is_some(), self.target_id.as_deref(), deadline))
            .transpose()
            .map_err(|e| if Instant::now() >= deadline { timeout().into() } else { e })?;
        let mut limited = None;
        let mut bridge = |method: &str, mut args: Value| -> Result<Value, String> {
            if limited.is_some() {
                return Err("HTTP 429 Too Many Requests".into());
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
                    if !flow::kebab(name) || captures.iter().any(|entry: &Value| entry["name"] == name) {
                        return Err(format!("Invalid or duplicate capture name: {name}"));
                    }
                    let reply = &args[1];
                    let kind = match reply["type"].as_str() {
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
                    };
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
                _ => Err(format!("Unknown workflow call {method}")),
            }
        };
        let sandbox = js::Sandbox {
            root: work.0.clone(),
            cwd: work.0.clone(),
            timeout: deadline.saturating_duration_since(Instant::now()),
            network: false,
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
        if Instant::now() >= deadline {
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
