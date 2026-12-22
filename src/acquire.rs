//! Run a prepare workflow once and publish its result only after the handler succeeds.
use crate::{
    capture, flow, js, nonempty, prepare,
    property::{load, Work},
    ConfigScript, Done, Fail,
};
use cid::multibase::Base;
use clap::{Args, Subcommand};
use elephant_cli::diag;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant, SystemTime};

use ureq::RequestExt;

const HTTP_POOL_LIMIT: usize = 64;
const COOKIE_JAR_LIMIT: usize = 256;

#[derive(Clone)]
struct PooledAgent {
    agent: ureq::Agent,
    /// Set once at least one response has completed on this agent, meaning the pool
    /// may hold an idle keep-alive connection that can go stale on a subsequent GET.
    may_have_idle: Arc<AtomicBool>,
}

impl PooledAgent {
    fn new(agent: ureq::Agent) -> Self {
        Self { agent, may_have_idle: Arc::new(AtomicBool::new(false)) }
    }

    fn may_have_idle(&self) -> bool {
        self.may_have_idle.load(Ordering::Relaxed)
    }

    fn mark_used(&self) {
        self.may_have_idle.store(true, Ordering::Relaxed);
    }
}

/// Thread-safe pool of warm `ureq::Agent`s keyed by `Option<u16>` (`source_proxy` port).
/// Because `ureq` is compiled without the `cookies` feature, pooled agents share only TCP/TLS
/// connections and never share cookies across concurrent requests.
#[derive(Default)]
pub struct HttpPool {
    agents: RwLock<HashMap<Option<u16>, PooledAgent>>,
}

impl HttpPool {
    pub fn new() -> Self {
        Self::default()
    }

    fn agent(&self, proxy_port: Option<u16>) -> Result<PooledAgent, Fail> {
        if let Some(agent) = self.agents.read().unwrap_or_else(|e| e.into_inner()).get(&proxy_port) {
            return Ok(agent.clone());
        }
        let agent = PooledAgent::new(build_agent(proxy_port, true)?);
        let mut map = self.agents.write().unwrap_or_else(|e| e.into_inner());
        if map.len() >= HTTP_POOL_LIMIT && !map.contains_key(&proxy_port) {
            map.clear();
        }
        Ok(map.entry(proxy_port).or_insert(agent).clone())
    }
}

fn build_agent(proxy_port: Option<u16>, pooled: bool) -> Result<ureq::Agent, Fail> {
    let mut config = ureq::Agent::config_builder().max_redirects(0).http_status_as_error(false);
    if pooled {
        config = config.max_idle_connections(64).max_idle_connections_per_host(16).max_idle_age(Duration::from_secs(60));
    }
    if let Some(port) = proxy_port {
        config = config.proxy(Some(ureq::Proxy::new(&format!("socks5h://127.0.0.1:{port}"))?));
    }
    Ok(config.build().new_agent())
}

/// Optional execution context passed by `serve` to share warm pools/caches and avoid global state.
#[derive(Default)]
pub struct Runtime<'a> {
    pub config: Option<&'a crate::scripts::ConfigContext>,
    pub store_cache: Option<&'a crate::scripts::StoreCache>,
    pub http_pool: Option<&'a HttpPool>,
    pub timeout_override_ms: Option<u64>,
}

enum Package<'a> {
    Bytes(&'a [u8]),
    Zip(&'a Path),
}

/// Total decoded byte limit across all `tools.capture.download` calls in one `prepare fetch`
/// invocation (2 GiB), keeping archives within standard ZIP32 and single-PUT object storage limits.
const BULK_DOWNLOAD_LIMIT: u64 = 2 << 30;

#[derive(Subcommand)]
pub enum Operation {
    /// List records in an inclusive calendar date range
    #[command(
        after_help = "Manifest sources require mode `list`.\nPass --source-proxy socks5://127.0.0.1:<port> on manifest sources without browser attachment to route acquisition HTTP(S) traffic through a local SOCKS5 proxy with proxy-side DNS (fails closed with no direct fallback).\n\nelephant-cli prepare list --prepare-zip workflow.zip --from 2026-01-01 --to 2026-01-31 --output-jsonl rows.jsonl --json\nelephant-cli prepare list --state CA --county Sacramento --source permits_services1 --from 2026-01-01 --to 2026-01-31 --output-jsonl rows.jsonl --json\nelephant-cli prepare list --state CA --county Sacramento --source permits_services1 --from 2026-01-01 --to 2026-01-31 --source-proxy socks5://127.0.0.1:1080 --output-jsonl rows.jsonl --json"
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
        after_help = "Parcel and address records are optional. The ZIP can also supply a request inside either record.\nAn existing captures.json is extended. Capture names and paths must be unique.\nManifest sources support direct, list and bulk modes. Manifest bulk sources may stream large captures (up to 2 GiB total) via tools.capture.download(name, { url }) for HTTP(S) GET or tools.capture.download(name, { url, postback: { target, filename } }) for a single public ASP.NET __EVENTTARGET form POST that returns a matching attachment ZIP.\nPass --source-proxy socks5://127.0.0.1:<port> on manifest sources without browser attachment to route acquisition HTTP(S) traffic (tools.http.* and tools.capture.download) through a local SOCKS5 proxy with proxy-side DNS (fails closed with no direct fallback).\n\nelephant-cli prepare fetch --prepare-zip workflow.zip --input record.json --output-zip prepared.zip --json\nelephant-cli prepare fetch --prepare-zip workflow.zip --input request.zip --output-zip prepared.zip --json\nelephant-cli prepare fetch --state AZ --county Pinal --source assessor --input record.json --output-zip prepared.zip --json\nelephant-cli prepare fetch --state AZ --county Pinal --source assessor --input record.json --source-proxy socks5://127.0.0.1:1080 --output-zip prepared.zip --json"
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
    pub cdp_url: Option<String>,
    /// Attach to WebDriver BiDi (ws://) for navigation, forms, downloads and PNG screenshots
    #[arg(long, group = "endpoint")]
    pub bidi_url: Option<String>,
    /// Use this existing tab or browsing context and leave it open
    #[arg(long, requires = "endpoint", value_parser = clap::builder::NonEmptyStringValueParser::new())]
    target_id: Option<String>,
    /// Total workflow deadline in milliseconds
    #[arg(long, default_value_t = 300_000, value_parser = clap::value_parser!(u64).range(1..))]
    timeout_ms: u64,
    /// Route manifest workflow acquisition HTTP(S) traffic through a local SOCKS5 proxy (socks5://127.0.0.1:<port>)
    #[arg(long, value_name = "URL", conflicts_with_all = ["prepare_zip", "data_group", "cdp_url", "bidi_url", "target_id"])]
    source_proxy: Option<String>,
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
        self.failure_with(error, &Runtime::default())
    }

    pub fn failure_with(&self, error: &Fail, runtime: &Runtime<'_>) -> Value {
        let workflow = match self {
            Self::Assemble(args) => return crate::assemble::failure(args, error),
            Self::Fetch { workflow, .. } | Self::List { workflow, .. } => workflow,
        };
        let resolved = workflow.resolve_with(runtime).ok().flatten();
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
    run_with(operation, &Runtime::default())
}

pub fn run_with(operation: &Operation, runtime: &Runtime<'_>) -> Result<Done, Fail> {
    let workflow = match operation {
        Operation::Assemble(args) => return crate::assemble::run(args),
        Operation::Fetch { workflow, .. } | Operation::List { workflow, .. } => workflow,
    };
    let read = |path: &Path| std::fs::read(path).map_err(|e| format!("Cannot read {}: {e}", path.display()));
    // --state --county --source (manifest) or --state --county --data-group --source (legacy):
    // resolve before executing or writing anything, and enforce list-mode on `prepare list`.
    let bundled = workflow.resolve_with(runtime)?;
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
    let package = match (&bundled, &workflow.prepare_zip) {
        (Some(found), _) => Package::Bytes(found.bytes()),
        (None, Some(path)) => Package::Zip(path.as_path()),
        (None, None) => return Err("one of --prepare-zip or --state is required".into()),
    };
    let params = match &workflow.params {
        Some(path) => match serde_json::from_slice::<Value>(&read(path)?) {
            Ok(value) if value.is_object() => value,
            _ => return Ok(operation.invalid(bundled.as_ref(), "--params requires a JSON object")),
        },
        None => json!({}),
    };
    let timeout_ms = runtime.timeout_override_ms.map_or(workflow.timeout_ms, |cap| workflow.timeout_ms.min(cap));
    let deadline = Instant::now().checked_add(Duration::from_millis(timeout_ms)).ok_or("--timeout-ms is too large")?;
    let bulk_download = matches!(
        &bundled,
        Some(ConfigScript::Manifest(handler))
            if matches!(handler.kind, crate::scripts::HandlerKind::Source { mode: elephant_cli::manifest::SourceMode::Bulk, .. })
    );

    let mut result =
        workflow.execute(package, action, &record, &params, deadline, timeout_ms, &prepared.0, bulk_download, runtime)?;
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
        return Err(crate::browser::Timeout(format!("Workflow timed out after {timeout_ms}ms")).into());
    }
    out.persist(output).map_err(|e| format!("Cannot write {}: {e}", output.display()))?;
    let text = text + &bundled.as_ref().map(ConfigScript::line).unwrap_or_default();
    Ok(Done { json: report, text, passed: true })
}

impl Workflow {
    /// Resolve either a legacy 4-flag workflow (`--data-group` present) or a manifest v1 source
    /// (`--data-group` omitted), using per-request context/cache in `serve` or `scripts::available` in one-shot.
    fn resolve_with(&self, runtime: &Runtime<'_>) -> Result<Option<ConfigScript>, Fail> {
        self.source_proxy.as_deref().map(parse_source_proxy).transpose()?;
        let (Some(state), Some(county), Some(source)) = (&self.state, &self.county, &self.source) else {
            return Ok(None);
        };
        if let Some(group) = &self.data_group {
            let name = crate::scripts::Name { state, county, group, source };
            let found = match (runtime.config, runtime.store_cache) {
                (Some(ctx), Some(cache)) => cache.get_or_load(ctx, (state, county))?.find(&name, "prepare")?,
                (Some(ctx), None) => crate::scripts::Store::load_with(ctx, (state, county))?.find(&name, "prepare")?,
                (None, _) => crate::scripts::find(&name, "prepare")?,
            };
            return Ok(Some(ConfigScript::Legacy(found)));
        }
        let state = nonempty(state, "--state")?;
        let county = nonempty(county, "--county")?;
        if !elephant_cli::manifest::valid_id(source) {
            return Err(format!("invalid source id \"{source}\" (a legacy source host needs --data-group)").into());
        }
        let handler = match (runtime.config, runtime.store_cache) {
            (Some(ctx), Some(cache)) => cache.get_or_load(ctx, (state, county))?.source(state, county, source)?,
            (Some(ctx), None) => crate::scripts::Store::load_with(ctx, (state, county))?.source(state, county, source)?,
            (None, _) => crate::scripts::available(state, county)?.source(state, county, source)?,
        };
        Ok(Some(ConfigScript::Manifest(handler)))
    }

    #[allow(clippy::too_many_arguments)]
    fn execute(
        &self,
        package: Package<'_>,
        action: &str,
        record: &Value,
        params: &Value,
        deadline: Instant,
        timeout_ms: u64,
        prepared: &Path,
        bulk_download: bool,
        runtime: &Runtime<'_>,
    ) -> Result<Value, Fail> {
        let mut result = None;
        let timeout = || crate::browser::Timeout(format!("Workflow timed out after {timeout_ms}ms"));
        let work = Work::new("workflow")?;
        let entry = work.0.join("handler.js");
        match package {
            Package::Bytes(bytes) => {
                std::fs::write(&entry, bytes)?;
            }
            Package::Zip(path) => {
                unpack(path, &work.0)?;
                if !entry.is_file() {
                    return Err("--prepare-zip needs handler.js at its root".into());
                }
            }
        }
        let proxy_port = self.source_proxy.as_deref().map(parse_source_proxy).transpose()?;
        let agent = match runtime.http_pool {
            Some(pool) => pool.agent(proxy_port)?,
            None => PooledAgent::new(build_agent(proxy_port, false)?),
        };
        let mut cookies = CookieJar::default();
        let mut captures = Vec::new();
        let mut source_url = None;
        let prior = load(&prepared.join("captures.json")).unwrap_or_default();
        let taken = |name: &str, saved: &[Value]| {
            !flow::kebab(name)
                || prior["captures"].as_array().into_iter().flatten().chain(saved).any(|entry| entry["name"] == name)
        };
        let mut remaining_bulk_bytes = BULK_DOWNLOAD_LIMIT;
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
                "http" => request(&agent, &mut cookies, &args[0], deadline).map_err(|e| e.to_string()),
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
                    if taken(name, &captures) {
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
                    if taken(name, &captures) {
                        return Err(format!("Invalid or duplicate capture name: {name}"));
                    }
                    let spec = parse_download_spec(&args[1])?;
                    match stream_download(&agent, &mut cookies, name, &spec, prepared, deadline, remaining_bulk_bytes) {
                        Ok((entry, written)) => {
                            remaining_bulk_bytes -= written;
                            source_url.get_or_insert(spec.url);
                            captures.push(entry);
                            Ok(Value::Null)
                        }
                        Err(error) => {
                            let message = error.to_string();
                            if let Ok(rate) = error.downcast::<RateLimit>() {
                                limited = Some(*rate);
                            }
                            Err(message)
                        }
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
            watch: None,
        };
        let ran = js::run(&entry, include_str!("prepare.js"), &sandbox, &mut bridge);
        let outcome = match ran {
            Ok(out) => {
                diag::write(&out.stdout);
                diag::write(&out.stderr);
                Ok(())
            }
            Err(failure) => {
                let (logs, error) = failure.stderr.split_at(failure.log_bytes);
                diag::write(&failure.stdout);
                diag::write(logs);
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

fn parse_source_proxy(raw: &str) -> Result<u16, Fail> {
    raw.strip_prefix("socks5://127.0.0.1:")
        .filter(|port| !port.starts_with('0') && port.bytes().all(|byte| byte.is_ascii_digit()))
        .and_then(|port| port.parse::<u16>().ok())
        .ok_or_else(|| {
            "Invalid --source-proxy: expected socks5://127.0.0.1:<port> with decimal port 1..65535 (no leading zeros, userinfo, path, or extra components)".into()
        })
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

fn is_stale_keepalive(error: &ureq::Error) -> bool {
    matches!(
        error,
        ureq::Error::Io(io)
            if matches!(
                io.kind(),
                std::io::ErrorKind::UnexpectedEof
                    | std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::ConnectionAborted
                    | std::io::ErrorKind::BrokenPipe
            )
    )
}

#[derive(Clone)]
struct StoredCookie {
    name: String,
    value: String,
    domain: String,
    host_only: bool,
    path: String,
    secure: bool,
    expires: Option<SystemTime>,
}

/// Request-scoped RFC 6265 cookie jar: carries cookies across multiple HTTP calls within
/// a single `prepare fetch` / `prepare list` invocation without sharing state across requests.
#[derive(Default)]
struct CookieJar {
    cookies: Vec<StoredCookie>,
}

fn is_ip_host(host: &str) -> bool {
    host.parse::<std::net::IpAddr>().is_ok() || host.starts_with('[')
}

fn domain_matches(req_host: &str, cookie_domain: &str, host_only: bool) -> bool {
    if req_host.eq_ignore_ascii_case(cookie_domain) {
        return true;
    }
    if host_only || is_ip_host(req_host) {
        return false;
    }
    let req_lower = req_host.to_ascii_lowercase();
    req_lower.ends_with(cookie_domain)
        && req_lower.len() > cookie_domain.len()
        && req_lower.as_bytes()[req_lower.len() - cookie_domain.len() - 1] == b'.'
}

fn default_cookie_path(req_path: &str) -> String {
    if !req_path.starts_with('/') {
        return "/".to_string();
    }
    match req_path.rfind('/') {
        Some(0) | None => "/".to_string(),
        Some(idx) => req_path[..idx].to_string(),
    }
}

fn path_matches(req_path: &str, cookie_path: &str) -> bool {
    if req_path == cookie_path {
        return true;
    }
    req_path.starts_with(cookie_path) && (cookie_path.ends_with('/') || req_path.as_bytes().get(cookie_path.len()) == Some(&b'/'))
}

impl CookieJar {
    fn store_response(&mut self, url: &url::Url, headers: &ureq::http::HeaderMap) {
        let Some(req_host) = url.host_str() else { return };
        let req_host_lower = req_host.to_ascii_lowercase();
        let now = SystemTime::now();
        for header in headers.get_all("set-cookie") {
            let Ok(raw) = header.to_str() else { continue };
            let mut parts = raw.split(';');
            let Some(pair) = parts.next() else { continue };
            let Some((name, value)) = pair.split_once('=') else { continue };
            let (name, value) = (name.trim(), value.trim());
            if name.is_empty() {
                continue;
            }
            let mut domain = req_host_lower.clone();
            let mut host_only = true;
            let mut path = default_cookie_path(url.path());
            let mut secure = false;
            let mut max_age: Option<i64> = None;
            let mut expires_at: Option<SystemTime> = None;
            let mut invalid_domain = false;
            for attr in parts {
                let attr = attr.trim();
                if attr.is_empty() {
                    continue;
                }
                let (k, v) = attr.split_once('=').map_or((attr, ""), |(k, v)| (k.trim(), v.trim()));
                if k.eq_ignore_ascii_case("domain") {
                    let dom = v.trim_start_matches('.').to_ascii_lowercase();
                    if dom.is_empty() || !domain_matches(&req_host_lower, &dom, false) {
                        invalid_domain = true;
                        break;
                    }
                    domain = dom;
                    host_only = false;
                } else if k.eq_ignore_ascii_case("path") && v.starts_with('/') {
                    path = v.to_string();
                } else if k.eq_ignore_ascii_case("secure") {
                    secure = true;
                } else if k.eq_ignore_ascii_case("max-age") {
                    if let Ok(secs) = v.parse::<i64>() {
                        max_age = Some(secs);
                    }
                } else if k.eq_ignore_ascii_case("expires") && max_age.is_none() {
                    if let Ok(dt) = chrono::DateTime::parse_from_rfc2822(v) {
                        let secs = dt.timestamp();
                        expires_at = if secs <= 0 {
                            Some(SystemTime::UNIX_EPOCH)
                        } else {
                            Some(SystemTime::UNIX_EPOCH + Duration::from_secs(secs as u64))
                        };
                    }
                }
            }
            if invalid_domain {
                continue;
            }
            let expires = match max_age {
                Some(secs) if secs <= 0 => {
                    self.cookies.retain(|c| !(c.name == name && c.domain == domain && c.path == path));
                    continue;
                }
                Some(secs) => Some(now + Duration::from_secs(secs as u64)),
                None => expires_at,
            };
            if expires.is_some_and(|exp| exp <= now) {
                self.cookies.retain(|c| !(c.name == name && c.domain == domain && c.path == path));
                continue;
            }
            let cookie =
                StoredCookie { name: name.to_string(), value: value.to_string(), domain, host_only, path, secure, expires };
            if let Some(existing) =
                self.cookies.iter_mut().find(|c| c.name == cookie.name && c.domain == cookie.domain && c.path == cookie.path)
            {
                *existing = cookie;
            } else {
                if self.cookies.len() >= COOKIE_JAR_LIMIT {
                    self.cookies.remove(0);
                }
                self.cookies.push(cookie);
            }
        }
    }

    fn header_value(&mut self, url: &url::Url) -> Option<String> {
        let now = SystemTime::now();
        self.cookies.retain(|c| c.expires.is_none_or(|exp| exp > now));
        let req_host = url.host_str()?;
        let req_path = if url.path().is_empty() { "/" } else { url.path() };
        let is_https = url.scheme().eq_ignore_ascii_case("https");
        let mut matched: Vec<(usize, &StoredCookie)> = self
            .cookies
            .iter()
            .enumerate()
            .filter(|(_, c)| {
                (!c.secure || is_https) && domain_matches(req_host, &c.domain, c.host_only) && path_matches(req_path, &c.path)
            })
            .collect();
        if matched.is_empty() {
            return None;
        }
        matched.sort_by(|(ia, a), (ib, b)| b.path.len().cmp(&a.path.len()).then_with(|| ia.cmp(ib)));
        Some(matched.into_iter().map(|(_, c)| format!("{}={}", c.name, c.value)).collect::<Vec<_>>().join("; "))
    }
}

fn request(agent: &PooledAgent, cookies: &mut CookieJar, spec: &Value, deadline: Instant) -> Result<Value, Fail> {
    let url = prepare::address(spec)?;
    let method = spec["method"].as_str().unwrap_or("GET");
    if !matches!(method, "GET" | "POST") {
        return Err("Expected a GET or POST request".into());
    }
    let mut source = capture::source_request_from_url(url.as_str())?;
    let mut mime = None;
    let mut req_headers: Vec<(String, String)> = Vec::new();
    let mut explicit_cookie: Option<String> = None;
    if let Some(headers) = spec["headers"].as_object() {
        for (name, value) in headers {
            let text = value.as_str().ok_or("Expected string HTTP headers")?;
            if name.eq_ignore_ascii_case("content-type") {
                mime = Some(text);
            }
            if name.eq_ignore_ascii_case("cookie") {
                match &mut explicit_cookie {
                    Some(prev) => {
                        prev.push_str("; ");
                        prev.push_str(text);
                    }
                    None => explicit_cookie = Some(text.to_string()),
                }
                continue;
            }
            req_headers.push((name.clone(), text.to_string()));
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
            req_headers.push(("content-type".to_string(), kind.to_string()));
        }
        source = post(source, kind, &body)?;
    } else if !body.is_empty() {
        return Err("GET cannot have a body".into());
    }
    let cookie_header = match (explicit_cookie, cookies.header_value(&url)) {
        (Some(exp), Some(jar)) => Some(format!("{exp}; {jar}")),
        (Some(exp), None) => Some(exp),
        (None, Some(jar)) => Some(jar),
        (None, None) => None,
    };
    let send = |fresh: bool| -> Result<ureq::http::Response<ureq::Body>, Fail> {
        let left = deadline.checked_duration_since(Instant::now()).ok_or("Workflow timed out")?;
        let mut builder = ureq::http::Request::builder().method(method).uri(url.as_str());
        for (name, value) in &req_headers {
            builder = builder.header(name.as_str(), value.as_str());
        }
        if let Some(ref cookie) = cookie_header {
            builder = builder.header("cookie", cookie.as_str());
        }
        let mut cfg = builder.body(body.clone())?.with_agent(&agent.agent).configure().timeout_global(Some(left));
        if fresh {
            cfg = cfg.max_idle_age(Duration::ZERO);
        }
        cfg.run().map_err(Into::into)
    };
    let had_idle = agent.may_have_idle();
    let mut response = match send(false) {
        Ok(resp) => resp,
        Err(err)
            if had_idle
                && method == "GET"
                && err.downcast_ref::<ureq::Error>().is_some_and(is_stale_keepalive)
                && deadline.checked_duration_since(Instant::now()).is_some() =>
        {
            send(true)?
        }
        Err(err) => return Err(err),
    };
    agent.mark_used();
    cookies.store_response(&url, response.headers());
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

const FORM_MIME: &str = "application/x-www-form-urlencoded";

struct Postback {
    target: String,
    filename: String,
}

struct DownloadSpec {
    url: String,
    postback: Option<Postback>,
}

fn valid_postback_target(target: &str) -> bool {
    target.len() <= 128
        && target.split('$').all(|part| {
            let bytes = part.as_bytes();
            bytes.first().is_some_and(u8::is_ascii_alphabetic)
                && bytes[1..].iter().all(|b| b.is_ascii_alphanumeric() || *b == b'_')
        })
}

fn valid_zip_basename(filename: &str) -> bool {
    filename.len() > 4
        && filename.len() <= 255
        && !filename.starts_with('.')
        && !filename.contains("..")
        && filename.as_bytes()[filename.len() - 4..].eq_ignore_ascii_case(b".zip")
        && filename.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

fn parse_download_spec(spec: &Value) -> Result<DownloadSpec, String> {
    let obj = spec.as_object().ok_or("tools.capture.download requires an options object with { url } or { url, postback }")?;
    if let Some(extra) = obj.keys().find(|key| !matches!(key.as_str(), "url" | "postback")) {
        return Err(format!("tools.capture.download does not support option \"{extra}\""));
    }
    let raw = obj.get("url").and_then(Value::as_str).ok_or("tools.capture.download requires a string url")?;
    let parsed = crate::assemble::validate_http_url(raw, "Download")?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("Download url cannot include credentials".into());
    }
    if parsed.fragment().is_some() {
        return Err("Download url cannot include a fragment".into());
    }
    let postback = obj.get("postback").map(parse_postback).transpose()?;
    Ok(DownloadSpec { url: parsed.into(), postback })
}

fn parse_postback(value: &Value) -> Result<Postback, String> {
    let obj =
        value.as_object().ok_or("tools.capture.download postback requires an object with exact keys { target, filename }")?;
    if let Some(extra) = obj.keys().find(|key| !matches!(key.as_str(), "target" | "filename")) {
        return Err(format!("tools.capture.download postback does not support option \"{extra}\""));
    }
    let target = obj
        .get("target")
        .and_then(Value::as_str)
        .filter(|target| valid_postback_target(target))
        .ok_or("tools.capture.download postback requires a valid ASP.NET control target")?;
    let filename = obj
        .get("filename")
        .and_then(Value::as_str)
        .filter(|filename| valid_zip_basename(filename))
        .ok_or("tools.capture.download postback requires a safe .zip basename filename")?;
    Ok(Postback { target: target.to_owned(), filename: filename.to_owned() })
}

fn verify_attachment_filename(headers: &ureq::http::HeaderMap, expected: &str) -> Result<(), Fail> {
    let err = |msg: &str| -> Fail { format!("Content-Disposition {msg} for \"{expected}\"").into() };
    let mut values = headers.get_all("content-disposition").iter();
    let header = values.next().ok_or_else(|| err("missing"))?.to_str().map_err(|_| err("invalid"))?;
    if values.next().is_some() {
        return Err(err("duplicate header"));
    }
    let trimmed = header.trim();
    let body = trimmed.strip_suffix(';').unwrap_or(trimmed);
    let mut parts = body.split(';');
    if !parts.next().is_some_and(|head| head.trim().eq_ignore_ascii_case("attachment")) {
        return Err(err("must be attachment"));
    }
    let (mut plain, mut ext) = (false, false);
    for raw in parts {
        let part = raw.trim();
        if part.contains('\\') {
            return Err(err("malformed parameter"));
        }
        let Some((key, val)) = part.split_once('=') else {
            return Err(err("malformed parameter"));
        };
        let key = key.trim().to_ascii_lowercase();
        let val = val.trim();
        if key.is_empty() || key.bytes().any(|b| !b.is_ascii_alphanumeric() && !matches!(b, b'-' | b'_' | b'*')) || val.is_empty()
        {
            return Err(err("malformed parameter"));
        }
        let quoted = val.strip_prefix('"').and_then(|s| s.strip_suffix('"'));
        let bad = match quoted {
            Some(inner) => inner.contains('"'),
            None => val.bytes().any(|b| b.is_ascii_whitespace() || b == b'"'),
        };
        if bad {
            return Err(err("malformed parameter value"));
        }
        if key == "filename" {
            if plain || quoted.unwrap_or(val) != expected {
                return Err(err("filename mismatch or duplicate"));
            }
            plain = true;
            continue;
        }
        if key == "filename*" {
            let matched = quoted.is_none()
                && val
                    .split_once('\'')
                    .and_then(|(charset, rest)| rest.split_once('\'').map(|(_, name)| (charset, name)))
                    .is_some_and(|(charset, name)| charset.eq_ignore_ascii_case("utf-8") && name == expected);
            if ext || !matched {
                return Err(err("filename* mismatch or duplicate"));
            }
            ext = true;
        }
    }
    if !plain && !ext {
        return Err(err("missing filename"));
    }
    Ok(())
}

fn verify_complete_zip(file: std::fs::File, written: u64) -> Result<(), Fail> {
    use std::io::{Seek, SeekFrom};
    // ZipArchive::new indexes the central directory in memory (bounded by BULK_DOWNLOAD_LIMIT on
    // official public hosts); by_index_raw checks local headers and bounds without decompressing.
    let mut archive =
        zip::ZipArchive::new(file).map_err(|e| format!("Postback download is not a complete valid ZIP archive: {e}"))?;
    if archive.offset() != 0 {
        return Err("Postback download contains unexpected data before ZIP header".into());
    }
    if archive.is_empty() {
        return Err("Postback download ZIP archive contains no entries".into());
    }
    for index in 0..archive.len() {
        let entry = archive
            .by_index_raw(index)
            .map_err(|e| format!("Postback download ZIP entry {index} is invalid or truncated: {e}"))?;
        let end = entry
            .data_start()
            .and_then(|start| start.checked_add(entry.compressed_size()))
            .ok_or("Postback download ZIP entry offset is invalid")?;
        if end > written {
            return Err(format!("Postback download ZIP entry {index} extends past end of file").into());
        }
    }
    let eocd_at = written
        .checked_sub(22 + archive.comment().len() as u64)
        .ok_or("Postback download ZIP end-of-central-directory is truncated")?;
    let mut file = archive.into_inner();
    file.seek(SeekFrom::Start(eocd_at))?;
    let mut sig = [0u8; 4];
    file.read_exact(&mut sig)?;
    if sig != *b"PK\x05\x06" {
        return Err("Postback download contains unexpected trailing data after ZIP archive".into());
    }
    Ok(())
}

fn stream_download(
    agent: &PooledAgent,
    cookies: &mut CookieJar,
    name: &str,
    spec: &DownloadSpec,
    prepared: &Path,
    deadline: Instant,
    limit: u64,
) -> Result<(Value, u64), Fail> {
    let raw_url = spec.url.as_str();
    let parsed_url = url::Url::parse(raw_url)?;
    let cookie_header = cookies.header_value(&parsed_url);
    let (request, mut response) = match &spec.postback {
        None => {
            let send_get = |fresh: bool| -> Result<ureq::http::Response<ureq::Body>, ureq::Error> {
                let left = deadline.saturating_duration_since(Instant::now());
                let mut builder = ureq::http::Request::builder().method("GET").uri(raw_url);
                if let Some(ref cookie) = cookie_header {
                    builder = builder.header("cookie", cookie.as_str());
                }
                let req = builder.body(()).expect("valid download GET request");
                let mut cfg = req.with_agent(&agent.agent).configure().timeout_global(Some(left));
                if fresh {
                    cfg = cfg.max_idle_age(Duration::ZERO);
                }
                cfg.run()
            };
            if deadline.checked_duration_since(Instant::now()).is_none() {
                return Err("Workflow timed out".into());
            }
            let had_idle = agent.may_have_idle();
            let resp = match send_get(false) {
                Ok(resp) => resp,
                Err(err) if had_idle && is_stale_keepalive(&err) && deadline.checked_duration_since(Instant::now()).is_some() => {
                    send_get(true).map_err(|e| format!("Download failed for {raw_url}: {e}"))?
                }
                Err(err) => return Err(format!("Download failed for {raw_url}: {err}").into()),
            };
            (capture::source_request_from_url(raw_url)?, resp)
        }
        Some(pb) => {
            let left = deadline.checked_duration_since(Instant::now()).ok_or("Workflow timed out")?;
            let body = url::form_urlencoded::Serializer::new(String::new())
                .append_pair("__EVENTTARGET", &pb.target)
                .append_pair("__EVENTARGUMENT", "")
                .finish();
            let mut builder = ureq::http::Request::builder().method("POST").uri(raw_url).header("content-type", FORM_MIME);
            if let Some(ref cookie) = cookie_header {
                builder = builder.header("cookie", cookie.as_str());
            }
            (
                post(capture::source_request_from_url(raw_url)?, FORM_MIME, &body)?,
                builder
                    .body(body.as_bytes())?
                    .with_agent(&agent.agent)
                    .configure()
                    .timeout_global(Some(left))
                    .run()
                    .map_err(|e| format!("Download failed for {raw_url}: {e}"))?,
            )
        }
    };
    agent.mark_used();
    cookies.store_response(&parsed_url, response.headers());
    let status = response.status().as_u16();
    if status == 429 {
        let retry_after = response.headers().get("retry-after").and_then(|v| v.to_str().ok()).map(str::to_owned);
        return Err(RateLimit(retry_after).into());
    }
    // Bulk downloads never request ranges. A partial body cannot stand in for the source file.
    if status != 200 || response.headers().contains_key("content-range") {
        return Err(format!("Expected a complete download, got HTTP {status} for {raw_url}").into());
    }
    if let Some(pb) = &spec.postback {
        verify_attachment_filename(response.headers(), &pb.filename)?;
    }
    let mime = response
        .body()
        .mime_type()
        .map(|m| m.trim().to_ascii_lowercase())
        .filter(|m| {
            m.split_once('/').is_some_and(|(k, s)| !k.is_empty() && !s.is_empty() && !s.contains('/'))
                && !m.contains(char::is_whitespace)
        })
        .unwrap_or_else(|| "application/octet-stream".into());
    if spec.postback.is_some()
        && !matches!(
            mime.as_str(),
            "application/octet-stream" | "application/zip" | "application/x-zip-compressed" | "application/x-zip"
        )
    {
        return Err(format!("Postback download expected binary/ZIP response, got Content-Type \"{mime}\"").into());
    }
    let kind = capture_kind(Some(&mime));
    let path = format!("captures/{name}.{kind}");
    if response.body().content_length().is_some_and(|len| len > limit) {
        return Err(format!("Bulk download exceeds {limit}-byte limit").into());
    }
    let captures_dir = prepared.join("captures");
    std::fs::create_dir_all(&captures_dir)?;
    let mut temp = tempfile::NamedTempFile::new_in(&captures_dir)?;
    let mut reader = response.body_mut().with_config().limit(limit).reader();
    let written = std::io::copy(&mut reader, &mut temp).map_err(|e| format!("Download failed for {raw_url}: {e}"))?;
    if written == 0 {
        return Err(format!("Capture \"{name}\" response body is empty").into());
    }
    if spec.postback.is_some() {
        verify_complete_zip(temp.reopen()?, written)?;
    }
    temp.persist_noclobber(prepared.join(&path)).map_err(|e| format!("{path}: {}", e.error))?;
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
                while reader.read_line(&mut String::new()).is_ok_and(|n| n > 2) {}
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{}\r\n0\r\n\r\n",
                    16_385,
                    "x".repeat(16_385)
                );
                let _ = stream.write_all(reply.as_bytes());
            }
        });

        let dir = tempfile::tempdir().unwrap();
        let agent =
            PooledAgent::new(ureq::Agent::config_builder().max_redirects(0).http_status_as_error(false).build().new_agent());
        let deadline = Instant::now() + Duration::from_secs(10);
        let blob = DownloadSpec { url: format!("http://{addr}/blob"), postback: None };

        let mut cookies = CookieJar::default();
        let over = stream_download(&agent, &mut cookies, "too-big", &blob, dir.path(), deadline, 16_384).unwrap_err().to_string();
        assert!(over.contains("limit"), "expected limit error, got: {over}");
        let leftover: Vec<_> = std::fs::read_dir(dir.path().join("captures")).unwrap().collect();
        assert!(leftover.is_empty(), "failed download must leave zero temp files behind");

        let (entry, written) = stream_download(&agent, &mut cookies, "exact", &blob, dir.path(), deadline, 16_385).unwrap();
        assert_eq!(written, 16_385);
        assert_eq!(entry["name"], "exact");
        assert_eq!(entry["content_type"], "application/octet-stream");
        assert_eq!(std::fs::metadata(dir.path().join("captures/exact.bin")).unwrap().len(), 16_385);
    }

    #[test]
    fn cookie_jar_enforces_domain_path_secure_expiry_and_deletion() {
        let mut jar = CookieJar::default();
        let origin = url::Url::parse("https://app.example.com/portal/search").unwrap();
        let mut headers = ureq::http::HeaderMap::new();
        headers.append("set-cookie", "host_only=1".parse().unwrap());
        headers.append("set-cookie", "shared=2; Domain=.example.com; Path=/; Secure".parse().unwrap());
        headers.append("set-cookie", "scoped=3; Path=/portal".parse().unwrap());
        headers.append("set-cookie", "evil=4; Domain=other.com".parse().unwrap());
        jar.store_response(&origin, &headers);

        // Same host, HTTPS, matching path gets all 3 valid cookies (longer path first: /portal before /).
        let same = url::Url::parse("https://app.example.com/portal/detail").unwrap();
        assert_eq!(jar.header_value(&same).as_deref(), Some("host_only=1; scoped=3; shared=2"));

        // Subdomain gets only Domain=.example.com cookie on HTTPS, NOT host_only or HTTP.
        let sub_https = url::Url::parse("https://api.example.com/v1").unwrap();
        assert_eq!(jar.header_value(&sub_https).as_deref(), Some("shared=2"));
        let sub_http = url::Url::parse("http://api.example.com/v1").unwrap();
        assert_eq!(jar.header_value(&sub_http), None);

        // Unrelated path segment `/portal2` must NOT match Path=/portal.
        let sibling = url::Url::parse("https://app.example.com/portal2").unwrap();
        assert_eq!(jar.header_value(&sibling).as_deref(), Some("shared=2"));

        // Max-Age=0 deletes cookie; updating value replaces in place.
        let mut update = ureq::http::HeaderMap::new();
        update.append("set-cookie", "scoped=gone; Path=/portal; Max-Age=0".parse().unwrap());
        update.append("set-cookie", "host_only=updated".parse().unwrap());
        jar.store_response(&origin, &update);
        assert_eq!(jar.header_value(&same).as_deref(), Some("host_only=updated; shared=2"));

        // Past Expires deletes cookie.
        let mut expire = ureq::http::HeaderMap::new();
        expire.append("set-cookie", "host_only=old; Expires=Thu, 01 Jan 1970 00:00:00 GMT".parse().unwrap());
        jar.store_response(&origin, &expire);
        assert_eq!(jar.header_value(&same).as_deref(), Some("shared=2"));
    }
}
