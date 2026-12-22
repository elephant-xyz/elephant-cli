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

use crate::{
    acquire, given, property, schemas, scripts, stray, transform_with, validate, Cli, Command, Done, Fail, Prepare, Serve,
};
use clap::{CommandFactory, FromArgMatches};
use elephant_cli::diag;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::num::NonZeroU64;
use std::sync::{mpsc, Arc, Mutex};

const PROTOCOL_VERSION: u64 = 1;
const CAPABILITIES: &[&str] = &["prepare.fetch", "transform", "validate"];
const WORKER_STACK_BYTES: usize = 16 * 1024 * 1024;
const SCHEMA_CACHE_LIMIT: usize = 64;

#[derive(Default)]
struct State {
    stores: scripts::StoreCache,
    schemas: Mutex<HashMap<schemas::SchemaConfig, Arc<Mutex<crate::validate::Shared>>>>,
}

impl State {
    fn shared_schemas(&self, config: &schemas::SchemaConfig) -> Arc<Mutex<crate::validate::Shared>> {
        let mut map = self.schemas.lock().unwrap_or_else(|e| e.into_inner());
        if map.len() >= SCHEMA_CACHE_LIMIT && !map.contains_key(config) {
            map.clear();
        }
        let shared = map
            .entry(config.clone())
            .or_insert_with(|| Arc::new(crate::validate::Shared::new(schemas::Schemas::with_config(config.clone()))))
            .clone();
        drop(map);
        shared.lock().unwrap_or_else(|e| e.into_inner()).schemas.reset_manifest();
        shared
    }

    fn evict_schemas(&self, config: &schemas::SchemaConfig) {
        self.schemas.lock().unwrap_or_else(|e| e.into_inner()).remove(config);
    }
}

#[derive(Deserialize)]
struct Job {
    id: u64,
    args: Vec<String>,
    #[serde(default)]
    env: Option<HashMap<String, String>>,
    #[serde(default)]
    timeout_ms: Option<NonZeroU64>,
}

struct Response {
    id: u64,
    exit_code: u8,
    report: Value,
    stderr: String,
}

impl Response {
    fn to_ndjson(&self) -> String {
        json!({ "id": self.id, "exit_code": self.exit_code, "report": self.report, "stderr": self.stderr }).to_string()
    }

    fn fail(id: u64, reason: impl Into<String>, kind: Option<&str>) -> Self {
        let reason = reason.into();
        let mut report = json!({ "error": reason });
        if let Some(kind) = kind {
            report["error_kind"] = json!(kind);
        }
        Self { id, exit_code: 2, report, stderr: format!("error: {reason}\n") }
    }
}

fn parse_boolish(raw: &str) -> Result<bool, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "" | "0" | "false" | "f" | "no" | "n" | "off" => Ok(false),
        "1" | "true" | "t" | "yes" | "y" | "on" => Ok(true),
        _ => Err(format!("invalid boolean value '{raw}' for ELEPHANT_OFFLINE")),
    }
}

fn env_get(overrides: Option<&HashMap<String, String>>, key: &str) -> Option<String> {
    overrides.and_then(|map| map.get(key).cloned()).or_else(|| std::env::var(key).ok())
}

/// Clone the root clap `Command` with all `env` bindings stripped so per-request
/// parsing never reads global process environment variables directly.
fn strip_env(cmd: clap::Command) -> clap::Command {
    cmd.mut_args(|arg| arg.env(None)).mut_subcommands(strip_env)
}

/// First subcommand token after leading global flags, used only when clap fails so
/// missing-arg calls to unsupported commands (e.g. `["upload"]`) still report `unsupported_in_serve`.
fn first_command(args: &[String]) -> Option<&str> {
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--json" | "--offline" => i += 1,
            "--schema-cache" => i += 2,
            arg if arg.starts_with("--schema-cache=") => i += 1,
            arg => return Some(arg),
        }
    }
    None
}

fn parse_request_line(line: &[u8]) -> Result<Result<Job, Response>, String> {
    let value: Value = serde_json::from_slice(line).map_err(|error| format!("invalid JSON: {error}"))?;
    let id = value
        .as_object()
        .and_then(|obj| obj.get("id"))
        .and_then(Value::as_u64)
        .filter(|&id| id > 0)
        .ok_or_else(|| "request missing positive integer `id`".to_string())?;
    Ok(serde_json::from_value::<Job>(value).map_err(|error| Response::fail(id, error.to_string(), Some("invalid_request"))))
}

fn execute_job(job: &Job, state: &State, http_pool: &mut acquire::HttpPool) -> Response {
    let unsupported = |reason: String| Response::fail(job.id, reason, Some("unsupported_in_serve"));
    if job.args.is_empty() {
        return Response::fail(job.id, "missing command", Some("invalid_request"));
    }

    let argv = std::iter::once("elephant-cli").chain(job.args.iter().map(String::as_str));
    let (mut cli, matches) =
        match strip_env(Cli::command()).try_get_matches_from(argv).and_then(|m| Cli::from_arg_matches(&m).map(|c| (c, m))) {
            Ok(parsed) => parsed,
            Err(error) => {
                if error.exit_code() == 0 {
                    return unsupported("help/version output is not supported in serve mode".into());
                }
                if let Some(cmd) = first_command(&job.args) {
                    if matches!(cmd, "hash" | "export-tables" | "upload" | "units" | "learn-selectors" | "update" | "serve") {
                        return unsupported(format!("command `{cmd}` is not supported in serve mode"));
                    }
                }
                let message = error.render().to_string();
                let raw = message.lines().next().unwrap_or("invalid arguments").trim_start_matches("error: ");
                return Response { id: job.id, exit_code: 2, report: json!({ "error": raw }), stderr: message };
            }
        };

    match &cli.command {
        Command::Prepare(Prepare { operation: Some(operation), .. }) if matches!(operation.as_ref(), acquire::Operation::Fetch { workflow, .. } if workflow.cdp_url.is_none() && workflow.bidi_url.is_none()) =>
            {}
        Command::Prepare(_) => {
            return unsupported("only `prepare fetch` (without browser attachment) is supported in serve mode".into());
        }
        Command::Transform(_) => {}
        Command::Validate(args) => {
            if args.input.to_string_lossy().to_ascii_lowercase().ends_with(".car") {
                return unsupported("county CAR (.car) validation is not supported in serve mode".into());
            }
            if matches!(args.output_csv.to_str(), Some("-" | "/dev/stdout" | "/dev/fd/1" | "/proc/self/fd/1")) {
                return unsupported("`validate --output-csv` cannot write to stdout in serve mode".into());
            }
            if !property::children(&args.input).is_empty() {
                return unsupported("batch directory validation is not supported in serve mode".into());
            }
        }
        Command::Hash(_)
        | Command::ExportTables(_)
        | Command::Upload(_)
        | Command::Units(_)
        | Command::LearnSelectors(_)
        | Command::Update(_)
        | Command::Serve(_) => {
            return unsupported("command is not supported in serve mode".into());
        }
    }

    if let Some(reason) = stray(&cli, &matches) {
        return Response::fail(job.id, reason, None);
    }

    let overrides = job.env.as_ref();
    if !given(&matches, "offline") {
        if let Some(raw) = env_get(overrides, "ELEPHANT_OFFLINE") {
            match parse_boolish(&raw) {
                Ok(flag) => cli.offline = flag,
                Err(reason) => return Response::fail(job.id, reason, None),
            }
        }
    }
    if !given(&matches, "schema_cache") {
        if let Some(dir) = env_get(overrides, "ELEPHANT_SCHEMA_CACHE_DIR").filter(|v| !v.is_empty()) {
            cli.schema_cache = Some(dir.into());
        }
    }

    let config_ctx = scripts::ConfigContext::from_lookup(|key| env_get(overrides, key).filter(|v| !v.is_empty()), cli.offline);
    let schema_cfg = schemas::SchemaConfig::from_lookup(cli.schema_cache.clone(), cli.offline, |key| env_get(overrides, key));
    let timeout_ms = job.timeout_ms.map(NonZeroU64::get);

    let (result, mut stderr) = diag::capture_unwind(std::panic::AssertUnwindSafe(|| -> Result<Done, Fail> {
        match &cli.command {
            Command::Prepare(Prepare { operation: Some(operation), .. }) => {
                let mut rt = acquire::Runtime {
                    config: Some((&config_ctx, &state.stores)),
                    http_pool: Some(http_pool),
                    timeout_override_ms: timeout_ms,
                };
                acquire::run_with(operation, &mut rt)
            }
            Command::Transform(args) => {
                let shared = state.shared_schemas(&schema_cfg);
                transform_with(args, &shared, Some((&config_ctx, &state.stores)), timeout_ms)
            }
            Command::Validate(args) => {
                let shared = state.shared_schemas(&schema_cfg);
                validate(args, &cli, Some(&shared))
            }
            _ => unreachable!("unsupported commands filtered above"),
        }
    }));

    match result {
        Ok(Ok(done)) => Response { id: job.id, exit_code: u8::from(!done.passed), report: done.json, stderr },
        Ok(Err(error)) => {
            stderr.push_str(&format!("error: {error}\n"));
            let report = match &cli.command {
                Command::Prepare(Prepare { operation: Some(operation), .. }) => operation.failure(&error),
                _ => json!({ "error": error.to_string() }),
            };
            Response { id: job.id, exit_code: 2, report, stderr }
        }
        Err(payload) => {
            state.evict_schemas(&schema_cfg);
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
    let threads =
        args.threads.map(usize::from).unwrap_or_else(|| std::thread::available_parallelism().map_or(8, usize::from).clamp(8, 32));
    let handshake = json!({
        "protocol": PROTOCOL_VERSION,
        "version": env!("CARGO_PKG_VERSION"),
        "capabilities": CAPABILITIES,
    })
    .to_string();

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

    let state = Arc::new(State::default());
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
            .spawn(move || {
                let mut http_pool = acquire::HttpPool::default();
                loop {
                    let job = {
                        let guard = rx.lock().unwrap_or_else(|e| e.into_inner());
                        guard.recv()
                    };
                    let Ok(job) = job else { break };
                    let response = execute_job(&job, &state, &mut http_pool);
                    if tx.send(response.to_ndjson()).is_err() {
                        break;
                    }
                }
            })
            .map_err(|e| format!("failed to spawn serve worker thread {idx}: {e}"))?;
        workers.push(handle);
    }

    // Read NDJSON requests byte-delimited so invalid UTF-8 never aborts subsequent lines.
    let stdin = std::io::stdin();
    for raw in BufReader::new(stdin.lock()).split(b'\n') {
        let bytes = match raw {
            Ok(bytes) => bytes,
            Err(error) => {
                eprintln!("serve: stdin read error: {error}");
                break;
            }
        };
        if bytes.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        match parse_request_line(&bytes) {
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

    // Graceful shutdown: stop accepting new jobs, drain in-flight workers, then flush stdout writer.
    drop(job_tx);
    for worker in workers {
        let _ = worker.join();
    }
    drop(resp_tx);
    let _ = writer.join();
    Ok(())
}
