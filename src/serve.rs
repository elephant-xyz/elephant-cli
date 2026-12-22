//! `elephant-cli serve`: long-lived NDJSON multiplexed worker process for
//! `prepare fetch`, `transform`, and single-property `validate`.
//!
//! Wire protocol (single-line UTF-8 NDJSON on stdin/stdout; nothing else ever touches stdout):
//! - Handshake (first stdout line):
//!   `{"protocol":1,"version":"<CARGO_PKG_VERSION>","capabilities":["prepare.fetch","transform","validate"]}`
//! - Request (stdin line):
//!   `{"id":1,"args":[...],"env":{...},"timeout_ms":300000}`
//! - Response (stdout line):
//!   `{"id":1,"exit_code":0,"report":{...},"stderr":""}`
//! - Shutdown: EOF on stdin drains in-flight workers and exits `0`.

use crate::{acquire, schemas, scripts, stray, transform_with, validate_with, Cli, Command, Done, Fail, Prepare, Serve};
use clap::parser::ValueSource;
use clap::{CommandFactory, FromArgMatches};
use elephant_cli::diag;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Mutex, RwLock};

const PROTOCOL_VERSION: u64 = 1;
const CAPABILITIES: &[&str] = &["prepare.fetch", "transform", "validate"];
const WORKER_STACK_BYTES: usize = 16 * 1024 * 1024;
const SCHEMA_CACHE_LIMIT: usize = 64;

type SchemaCacheKey = (PathBuf, bool, String, Vec<String>);

struct State {
    stores: scripts::StoreCache,
    http_pool: acquire::HttpPool,
    schemas: RwLock<HashMap<SchemaCacheKey, Arc<Mutex<crate::validate::Shared>>>>,
}

impl State {
    fn new() -> Self {
        Self { stores: scripts::StoreCache::new(), http_pool: acquire::HttpPool::new(), schemas: RwLock::new(HashMap::new()) }
    }

    fn shared_schemas(&self, config: schemas::SchemaConfig) -> Arc<Mutex<crate::validate::Shared>> {
        let key = config.cache_key();
        let refresh = config.refresh_minutes.clone();
        if let Some(shared) = self.schemas.read().unwrap_or_else(|e| e.into_inner()).get(&key).cloned() {
            shared.lock().unwrap_or_else(|e| e.into_inner()).schemas.prepare_request(refresh);
            return shared;
        }
        let created = Arc::new(crate::validate::Shared::new(schemas::Schemas::with_config(config)));
        let mut map = self.schemas.write().unwrap_or_else(|e| e.into_inner());
        if map.len() >= SCHEMA_CACHE_LIMIT && !map.contains_key(&key) {
            map.clear();
        }
        let shared = map.entry(key).or_insert_with(|| Arc::clone(&created)).clone();
        drop(map);
        shared.lock().unwrap_or_else(|e| e.into_inner()).schemas.prepare_request(refresh);
        shared
    }
}

struct RequestEnv {
    overrides: HashMap<String, String>,
}

impl RequestEnv {
    fn get(&self, key: &str) -> Option<String> {
        if let Some(value) = self.overrides.get(key) {
            return Some(value.clone());
        }
        std::env::var(key).ok()
    }

    fn nonempty(&self, key: &str) -> Option<String> {
        self.get(key).filter(|value| !value.is_empty())
    }
}

struct Job {
    id: u64,
    args: Vec<String>,
    env: RequestEnv,
    timeout_ms: Option<u64>,
}

struct Response {
    id: u64,
    exit_code: u8,
    report: Value,
    stderr: String,
}

impl Response {
    fn to_ndjson(&self) -> String {
        serde_json::to_string(&json!({
            "id": self.id,
            "exit_code": self.exit_code,
            "report": self.report,
            "stderr": self.stderr,
        }))
        .unwrap_or_else(|_| {
            format!(
                "{{\"id\":{},\"exit_code\":2,\"report\":{{\"error\":\"failed to serialize response\"}},\"stderr\":\"\"}}",
                self.id
            )
        })
    }

    fn unsupported(id: u64, reason: impl Into<String>) -> Self {
        let reason = reason.into();
        let stderr = format!("error: {reason}\n");
        Self { id, exit_code: 2, report: json!({ "error": reason, "error_kind": "unsupported_in_serve" }), stderr }
    }

    fn invalid_request(id: u64, reason: impl Into<String>) -> Self {
        let reason = reason.into();
        let stderr = format!("error: {reason}\n");
        Self { id, exit_code: 2, report: json!({ "error": reason, "error_kind": "invalid_request" }), stderr }
    }
}

fn default_threads() -> usize {
    std::thread::available_parallelism().map_or(8, usize::from).clamp(8, 32)
}

fn parse_boolish(raw: &str) -> Result<bool, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "" | "0" | "false" | "f" | "no" | "n" | "off" => Ok(false),
        "1" | "true" | "t" | "yes" | "y" | "on" => Ok(true),
        _ => Err(format!("invalid boolean value '{raw}' for ELEPHANT_OFFLINE")),
    }
}

/// Clone the root clap `Command` with all `env` bindings stripped so per-request
/// parsing never reads global process environment variables directly.
fn strip_env(cmd: clap::Command) -> clap::Command {
    cmd.mut_args(|arg| arg.env(None)).mut_subcommands(strip_env)
}

/// Detect clearly unsupported commands or help/version flags before clap arg validation
/// so invocations like `["upload"]` or `["prepare", "list"]` return `unsupported_in_serve`
/// instead of a clap missing-argument error.
fn unsupported_before_parse(args: &[String]) -> Option<String> {
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        if matches!(arg, "--json" | "--offline") {
            i += 1;
            continue;
        }
        if arg == "--schema-cache" {
            i += 2;
            continue;
        }
        if arg.starts_with("--schema-cache=") {
            i += 1;
            continue;
        }
        if matches!(arg, "-h" | "--help" | "-V" | "--version") {
            return Some(format!("flag `{arg}` is not supported in serve mode"));
        }
        match arg {
            "hash" | "export-tables" | "upload" | "units" | "learn-selectors" | "update" | "serve" => {
                return Some(format!("command `{arg}` is not supported in serve mode"));
            }
            "prepare" => {
                let rest = &args[i + 1..];
                let mut j = 0;
                while j < rest.len() {
                    let tok = rest[j].as_str();
                    if matches!(tok, "--json" | "--offline") {
                        j += 1;
                        continue;
                    }
                    if tok == "--schema-cache" {
                        j += 2;
                        continue;
                    }
                    if tok.starts_with("--schema-cache=") {
                        j += 1;
                        continue;
                    }
                    if tok == "fetch" {
                        if rest[j + 1..].iter().any(|t| {
                            t == "--cdp-url" || t.starts_with("--cdp-url=") || t == "--bidi-url" || t.starts_with("--bidi-url=")
                        }) {
                            return Some(
                                "browser-attached `prepare fetch` (--cdp-url / --bidi-url) is not supported in serve mode".into(),
                            );
                        }
                        if rest[j + 1..].iter().any(|t| matches!(t.as_str(), "-h" | "--help" | "-V" | "--version")) {
                            return Some("help/version flags are not supported in serve mode".into());
                        }
                        return None;
                    }
                    if tok == "list" {
                        return Some("command `prepare list` is not supported in serve mode".into());
                    }
                    if tok == "assemble" {
                        return Some("command `prepare assemble` is not supported in serve mode".into());
                    }
                    if tok == "--plan" {
                        return Some("command `prepare --plan` is not supported in serve mode".into());
                    }
                    return Some("only `prepare fetch` (without browser attachment) is supported in serve mode".into());
                }
                return Some("only `prepare fetch` (without browser attachment) is supported in serve mode".into());
            }
            "transform" | "validate" => {
                if args[i + 1..].iter().any(|t| matches!(t.as_str(), "-h" | "--help" | "-V" | "--version")) {
                    return Some("help/version flags are not supported in serve mode".into());
                }
                return None;
            }
            _ => return None,
        }
    }
    None
}

fn parse_request_line(line: &str) -> Result<Result<Job, Response>, String> {
    let value: Value = serde_json::from_str(line).map_err(|error| format!("invalid JSON: {error}"))?;
    let Some(obj) = value.as_object() else {
        return Err("request line must be a JSON object".into());
    };
    let Some(id) = obj.get("id").and_then(Value::as_u64).filter(|&id| id > 0) else {
        return Err("request missing positive integer `id`".into());
    };
    let Some(raw_args) = obj.get("args").and_then(Value::as_array) else {
        return Ok(Err(Response::invalid_request(id, "`args` must be an array of strings")));
    };
    let mut args = Vec::with_capacity(raw_args.len());
    for item in raw_args {
        let Some(text) = item.as_str() else {
            return Ok(Err(Response::invalid_request(id, "every element of `args` must be a string")));
        };
        args.push(text.to_string());
    }
    let mut overrides = HashMap::new();
    if let Some(env_val) = obj.get("env").filter(|v| !v.is_null()) {
        let Some(env_obj) = env_val.as_object() else {
            return Ok(Err(Response::invalid_request(id, "`env` must be an object of string values")));
        };
        for (k, v) in env_obj {
            let Some(text) = v.as_str() else {
                return Ok(Err(Response::invalid_request(id, format!("`env.{k}` must be a string"))));
            };
            overrides.insert(k.clone(), text.to_string());
        }
    }
    let timeout_ms = match obj.get("timeout_ms") {
        None | Some(Value::Null) => None,
        Some(v) => match v.as_u64().filter(|&ms| ms > 0) {
            Some(ms) => Some(ms),
            None => return Ok(Err(Response::invalid_request(id, "`timeout_ms` must be a positive integer"))),
        },
    };
    Ok(Ok(Job { id, args, env: RequestEnv { overrides }, timeout_ms }))
}

fn execute_job(job: &Job, state: &State) -> Response {
    if let Some(reason) = unsupported_before_parse(&job.args) {
        return Response::unsupported(job.id, reason);
    }

    let argv = std::iter::once("elephant-cli").chain(job.args.iter().map(String::as_str));
    let matches = match strip_env(Cli::command()).try_get_matches_from(argv) {
        Ok(matches) => matches,
        Err(error) => {
            if error.exit_code() == 0 {
                return Response::unsupported(job.id, "help/version output is not supported in serve mode");
            }
            let message = error.render().to_string();
            let raw = message.lines().next().unwrap_or("invalid arguments").trim_start_matches("error: ");
            return Response { id: job.id, exit_code: 2, report: json!({ "error": raw }), stderr: message };
        }
    };
    let mut cli = match Cli::from_arg_matches(&matches) {
        Ok(cli) => cli,
        Err(error) => {
            let message = error.render().to_string();
            let raw = message.lines().next().unwrap_or("invalid arguments").trim_start_matches("error: ");
            return Response { id: job.id, exit_code: 2, report: json!({ "error": raw }), stderr: message };
        }
    };

    // Enforce supported command set after full clap parsing.
    match &cli.command {
        Command::Prepare(Prepare { operation: Some(operation), .. }) => match operation.as_ref() {
            acquire::Operation::Fetch { workflow, .. } => {
                if workflow.cdp_url.is_some() || workflow.bidi_url.is_some() {
                    return Response::unsupported(
                        job.id,
                        "browser-attached `prepare fetch` (--cdp-url / --bidi-url) is not supported in serve mode",
                    );
                }
            }
            acquire::Operation::List { .. } => {
                return Response::unsupported(job.id, "command `prepare list` is not supported in serve mode");
            }
            acquire::Operation::Assemble(_) => {
                return Response::unsupported(job.id, "command `prepare assemble` is not supported in serve mode");
            }
        },
        Command::Prepare(_) => {
            return Response::unsupported(job.id, "only `prepare fetch` (without browser attachment) is supported in serve mode");
        }
        Command::Transform(_) => {}
        Command::Validate(args) => {
            if args.input.to_string_lossy().to_ascii_lowercase().ends_with(".car") {
                return Response::unsupported(job.id, "county CAR (.car) validation is not supported in serve mode");
            }
            if args.output_csv == Path::new("-") {
                return Response::unsupported(job.id, "`validate --output-csv -` is not supported in serve mode");
            }
        }
        Command::Hash(_)
        | Command::ExportTables(_)
        | Command::Upload(_)
        | Command::Units(_)
        | Command::LearnSelectors(_)
        | Command::Update(_)
        | Command::Serve(_) => {
            return Response::unsupported(job.id, "command is not supported in serve mode");
        }
    }

    if let Some(reason) = stray(&cli, &matches) {
        return Response { id: job.id, exit_code: 2, report: json!({ "error": reason }), stderr: format!("error: {reason}\n") };
    }

    // Apply per-request env for global options when not explicitly given on CLI args.
    let cli_gave = |id: &str| {
        matches.value_source(id) == Some(ValueSource::CommandLine)
            || matches.subcommand().is_some_and(|(_, inner)| {
                inner.value_source(id) == Some(ValueSource::CommandLine)
                    || inner.subcommand().is_some_and(|(_, leaf)| leaf.value_source(id) == Some(ValueSource::CommandLine))
            })
    };
    if !cli_gave("offline") {
        if let Some(raw) = job.env.get("ELEPHANT_OFFLINE") {
            match parse_boolish(&raw) {
                Ok(flag) => cli.offline = flag,
                Err(reason) => {
                    return Response {
                        id: job.id,
                        exit_code: 2,
                        report: json!({ "error": reason }),
                        stderr: format!("error: {reason}\n"),
                    };
                }
            }
        }
    }
    if !cli_gave("schema_cache") {
        if let Some(dir) = job.env.nonempty("ELEPHANT_SCHEMA_CACHE_DIR") {
            cli.schema_cache = Some(PathBuf::from(dir));
        }
    }

    let config_ctx = scripts::ConfigContext::from_lookup(|key| job.env.nonempty(key), cli.offline);
    let schema_cfg = schemas::SchemaConfig::from_lookup(cli.schema_cache.clone(), cli.offline, |key| job.env.get(key));

    let (result, mut stderr) = diag::capture_unwind(std::panic::AssertUnwindSafe(|| -> Result<Done, Fail> {
        match &cli.command {
            Command::Prepare(Prepare { operation: Some(operation), .. }) => {
                let rt = acquire::Runtime {
                    config: Some(&config_ctx),
                    store_cache: Some(&state.stores),
                    http_pool: Some(&state.http_pool),
                    timeout_override_ms: job.timeout_ms,
                };
                acquire::run_with(operation, &rt)
            }
            Command::Transform(args) => {
                let shared = state.shared_schemas(schema_cfg);
                let mut access = crate::transform::SchemaAccess::Shared(&shared);
                transform_with(args, &mut access, Some((&config_ctx, &state.stores)), job.timeout_ms)
            }
            Command::Validate(args) => {
                let shared = state.shared_schemas(schema_cfg);
                validate_with(args, &cli, &shared, 1)
            }
            _ => unreachable!("unsupported commands filtered above"),
        }
    }));

    match result {
        Ok(Ok(done)) => Response { id: job.id, exit_code: u8::from(!done.passed), report: done.json, stderr },
        Ok(Err(error)) => {
            stderr.push_str(&format!("error: {error}\n"));
            let report = match &cli.command {
                Command::Prepare(Prepare { operation: Some(operation), .. }) => {
                    let rt = acquire::Runtime {
                        config: Some(&config_ctx),
                        store_cache: Some(&state.stores),
                        http_pool: Some(&state.http_pool),
                        timeout_override_ms: job.timeout_ms,
                    };
                    operation.failure_with(&error, &rt)
                }
                _ => json!({ "error": error.to_string() }),
            };
            Response { id: job.id, exit_code: 2, report, stderr }
        }
        Err(payload) => {
            let msg = payload
                .downcast_ref::<&str>()
                .copied()
                .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
                .unwrap_or("unknown panic");
            stderr.push_str(&format!("error: internal worker panic: {msg}\n"));
            Response { id: job.id, exit_code: 2, report: json!({ "error": format!("internal worker panic: {msg}") }), stderr }
        }
    }
}

pub fn run(args: &Serve) -> Result<(), Fail> {
    let threads = args.threads.map(usize::from).unwrap_or_else(default_threads);
    let handshake = serde_json::to_string(&json!({
        "protocol": PROTOCOL_VERSION,
        "version": env!("CARGO_PKG_VERSION"),
        "capabilities": CAPABILITIES,
    }))?;

    // Dedicated stdout writer thread: owns stdout exclusively and flushes every NDJSON line.
    let (resp_tx, resp_rx) = mpsc::channel::<String>();
    let writer = std::thread::Builder::new()
        .name("serve-writer".into())
        .spawn(move || {
            let mut out = BufWriter::new(std::io::stdout());
            for line in resp_rx {
                if out.write_all(line.as_bytes()).is_err() || out.write_all(b"\n").is_err() || out.flush().is_err() {
                    break;
                }
            }
        })
        .map_err(|e| format!("failed to spawn serve writer thread: {e}"))?;

    // First line written on boot is always the protocol handshake.
    let _ = resp_tx.send(handshake);

    let state = Arc::new(State::new());
    let (job_tx, job_rx) = mpsc::channel::<Job>();
    let job_rx = Arc::new(Mutex::new(job_rx));

    let mut workers = Vec::with_capacity(threads);
    for idx in 0..threads {
        let rx = Arc::clone(&job_rx);
        let tx = resp_tx.clone();
        let state = Arc::clone(&state);
        let handle = std::thread::Builder::new()
            .name(format!("serve-worker-{idx}"))
            .stack_size(WORKER_STACK_BYTES)
            .spawn(move || loop {
                let job = {
                    let guard = rx.lock().unwrap_or_else(|e| e.into_inner());
                    guard.recv()
                };
                let Ok(job) = job else { break };
                let response = execute_job(&job, &state);
                if tx.send(response.to_ndjson()).is_err() {
                    break;
                }
            })
            .map_err(|e| format!("failed to spawn serve worker thread {idx}: {e}"))?;
        workers.push(handle);
    }

    // Read NDJSON requests from stdin until EOF.
    let stdin = std::io::stdin();
    let mut reader = BufReader::new(stdin.lock());
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                match parse_request_line(trimmed) {
                    Ok(Ok(job)) => {
                        if job_tx.send(job).is_err() {
                            break;
                        }
                    }
                    Ok(Err(error_response)) => {
                        let _ = resp_tx.send(error_response.to_ndjson());
                    }
                    Err(reason) => {
                        eprintln!("serve: ignoring malformed request: {reason}");
                    }
                }
            }
            Err(error) => {
                eprintln!("serve: stdin read error: {error}");
                break;
            }
        }
    }

    // Graceful shutdown: stop accepting new jobs, drain in-flight workers, then flush stdout writer.
    drop(job_tx);
    for worker in workers {
        let _ = worker.join();
    }
    drop(resp_tx);
    let _ = writer.join();
    Ok(())
}
