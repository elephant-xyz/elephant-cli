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

use crate::{acquire, given, schemas, scripts, stray, transform_with, validate, Cli, Command, Done, Fail, Prepare, Serve};
use clap::{CommandFactory, FromArgMatches};
use elephant_cli::diag;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::Path;
use std::sync::{mpsc, Arc, Mutex};

const PROTOCOL_VERSION: u64 = 1;
const CAPABILITIES: &[&str] = &["prepare.fetch", "transform", "validate"];
const WORKER_STACK_BYTES: usize = 16 * 1024 * 1024;
const SCHEMA_CACHE_LIMIT: usize = 64;

struct State {
    stores: scripts::StoreCache,
    schemas: Mutex<HashMap<schemas::SchemaConfig, Arc<Mutex<crate::validate::Shared>>>>,
}

impl State {
    fn new() -> Self {
        Self { stores: scripts::StoreCache::new(), schemas: Mutex::new(HashMap::new()) }
    }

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

struct Job {
    id: u64,
    args: Vec<String>,
    env: HashMap<String, String>,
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

fn env_get(overrides: &HashMap<String, String>, key: &str) -> Option<String> {
    overrides.get(key).cloned().or_else(|| std::env::var(key).ok())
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

fn is_stdout_path(path: &Path) -> bool {
    matches!(path.to_str(), Some("-" | "/dev/stdout" | "/proc/self/fd/1"))
}

fn parse_request_line(line: &[u8]) -> Result<Result<Job, Response>, String> {
    let value: Value = serde_json::from_slice(line).map_err(|error| format!("invalid JSON: {error}"))?;
    let Some(obj) = value.as_object() else {
        return Err("request line must be a JSON object".into());
    };
    let Some(id) = obj.get("id").and_then(Value::as_u64).filter(|&id| id > 0) else {
        return Err("request missing positive integer `id`".into());
    };
    let Some(raw_args) = obj.get("args").and_then(Value::as_array) else {
        return Ok(Err(Response::fail(id, "`args` must be an array of strings", Some("invalid_request"))));
    };
    let mut args = Vec::with_capacity(raw_args.len());
    for item in raw_args {
        let Some(text) = item.as_str() else {
            return Ok(Err(Response::fail(id, "every element of `args` must be a string", Some("invalid_request"))));
        };
        args.push(text.to_string());
    }
    let mut env = HashMap::new();
    if let Some(env_val) = obj.get("env").filter(|v| !v.is_null()) {
        let Some(env_obj) = env_val.as_object() else {
            return Ok(Err(Response::fail(id, "`env` must be an object of string values", Some("invalid_request"))));
        };
        for (k, v) in env_obj {
            let Some(text) = v.as_str() else {
                return Ok(Err(Response::fail(id, format!("`env.{k}` must be a string"), Some("invalid_request"))));
            };
            env.insert(k.clone(), text.to_string());
        }
    }
    let timeout_ms = match obj.get("timeout_ms") {
        None | Some(Value::Null) => None,
        Some(v) => match v.as_u64().filter(|&ms| ms > 0) {
            Some(ms) => Some(ms),
            None => return Ok(Err(Response::fail(id, "`timeout_ms` must be a positive integer", Some("invalid_request")))),
        },
    };
    Ok(Ok(Job { id, args, env, timeout_ms }))
}

fn execute_job(job: &Job, state: &State, http_pool: &mut acquire::HttpPool) -> Response {
    if job.args.is_empty() {
        return Response::fail(job.id, "missing command", Some("invalid_request"));
    }

    let argv = std::iter::once("elephant-cli").chain(job.args.iter().map(String::as_str));
    let (mut cli, matches) =
        match strip_env(Cli::command()).try_get_matches_from(argv).and_then(|m| Cli::from_arg_matches(&m).map(|c| (c, m))) {
            Ok(parsed) => parsed,
            Err(error) => {
                if error.exit_code() == 0 {
                    return Response::fail(
                        job.id,
                        "help/version output is not supported in serve mode",
                        Some("unsupported_in_serve"),
                    );
                }
                if let Some(cmd) = first_command(&job.args) {
                    if matches!(cmd, "hash" | "export-tables" | "upload" | "units" | "learn-selectors" | "update" | "serve") {
                        return Response::fail(
                            job.id,
                            format!("command `{cmd}` is not supported in serve mode"),
                            Some("unsupported_in_serve"),
                        );
                    }
                }
                let message = error.render().to_string();
                let raw = message.lines().next().unwrap_or("invalid arguments").trim_start_matches("error: ");
                return Response { id: job.id, exit_code: 2, report: json!({ "error": raw }), stderr: message };
            }
        };

    match &cli.command {
        Command::Prepare(Prepare { operation: Some(operation), .. }) => match operation.as_ref() {
            acquire::Operation::Fetch { workflow, .. } => {
                if workflow.cdp_url.is_some() || workflow.bidi_url.is_some() {
                    return Response::fail(
                        job.id,
                        "browser-attached `prepare fetch` (--cdp-url / --bidi-url) is not supported in serve mode",
                        Some("unsupported_in_serve"),
                    );
                }
            }
            acquire::Operation::List { .. } => {
                return Response::fail(
                    job.id,
                    "command `prepare list` is not supported in serve mode",
                    Some("unsupported_in_serve"),
                );
            }
            acquire::Operation::Assemble(_) => {
                return Response::fail(
                    job.id,
                    "command `prepare assemble` is not supported in serve mode",
                    Some("unsupported_in_serve"),
                );
            }
        },
        Command::Prepare(_) => {
            return Response::fail(
                job.id,
                "only `prepare fetch` (without browser attachment) is supported in serve mode",
                Some("unsupported_in_serve"),
            );
        }
        Command::Transform(_) => {}
        Command::Validate(args) => {
            if args.input.to_string_lossy().to_ascii_lowercase().ends_with(".car") {
                return Response::fail(
                    job.id,
                    "county CAR (.car) validation is not supported in serve mode",
                    Some("unsupported_in_serve"),
                );
            }
            if is_stdout_path(&args.output_csv) {
                return Response::fail(
                    job.id,
                    "`validate --output-csv` cannot write to stdout in serve mode",
                    Some("unsupported_in_serve"),
                );
            }
        }
        Command::Hash(_)
        | Command::ExportTables(_)
        | Command::Upload(_)
        | Command::Units(_)
        | Command::LearnSelectors(_)
        | Command::Update(_)
        | Command::Serve(_) => {
            return Response::fail(job.id, "command is not supported in serve mode", Some("unsupported_in_serve"));
        }
    }

    if let Some(reason) = stray(&cli, &matches) {
        return Response::fail(job.id, reason, None);
    }

    if !given(&matches, "offline") {
        if let Some(raw) = env_get(&job.env, "ELEPHANT_OFFLINE") {
            match parse_boolish(&raw) {
                Ok(flag) => cli.offline = flag,
                Err(reason) => return Response::fail(job.id, reason, None),
            }
        }
    }
    if !given(&matches, "schema_cache") {
        if let Some(dir) = env_get(&job.env, "ELEPHANT_SCHEMA_CACHE_DIR").filter(|v| !v.is_empty()) {
            cli.schema_cache = Some(dir.into());
        }
    }

    let config_ctx = scripts::ConfigContext::from_lookup(|key| env_get(&job.env, key).filter(|v| !v.is_empty()), cli.offline);
    let schema_cfg = schemas::SchemaConfig::from_lookup(cli.schema_cache.clone(), cli.offline, |key| env_get(&job.env, key));
    let uses_schemas = matches!(&cli.command, Command::Transform(_) | Command::Validate(_));

    let (result, mut stderr) = diag::capture_unwind(std::panic::AssertUnwindSafe(|| -> Result<Done, Fail> {
        match &cli.command {
            Command::Prepare(Prepare { operation: Some(operation), .. }) => {
                let mut rt = acquire::Runtime {
                    config: Some((&config_ctx, &state.stores)),
                    http_pool: Some(http_pool),
                    timeout_override_ms: job.timeout_ms,
                };
                acquire::run_with(operation, &mut rt)
            }
            Command::Transform(args) => {
                let shared = state.shared_schemas(&schema_cfg);
                transform_with(args, &shared, Some((&config_ctx, &state.stores)), job.timeout_ms)
            }
            Command::Validate(args) => {
                let shared = state.shared_schemas(&schema_cfg);
                validate(args, &cli, Some((&shared, 1)))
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
            if uses_schemas {
                state.evict_schemas(&schema_cfg);
            }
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
            .spawn(move || {
                let mut http_pool = acquire::HttpPool::new();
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
