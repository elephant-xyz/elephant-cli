//! County JavaScript on QuickJS (through rquickjs, the binding AWS LLRT uses).
//!
//! A script runs as it would as a Node program: CommonJS or ES module, with
//! the built-ins in `node.js` (`fs`, `path`, `process`, `console`, `Buffer`,
//! timers, `http`, `https`, `fetch`) and `cheerio`. Unlike under Node, it can
//! only read and write inside the directory it is given, reaches the network
//! only through HTTP requests the sandbox allows, and is stopped at its
//! deadline.

use rquickjs::allocator::{Allocator, RustAllocator};
use rquickjs::context::EvalOptions;
use rquickjs::loader::{ImportAttributes, Loader, Resolver};
use rquickjs::module::{Declarations, Declared, Exports, ModuleDef};
use rquickjs::promise::PromiseState;
use rquickjs::{Context, Ctx, Exception, Function, Module, Object, Persistent, Promise, Runtime, TypedArray, Value};
use std::cell::{Cell, RefCell};
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

const NODE: &str = include_str!("node.js");
/// cheerio 1.1.2 (MIT), its browser build bundled into one CommonJS file by `scripts/bundle-cheerio.sh`.
const CHEERIO: &str = include_str!("../../assets/cheerio.js");

/// Where a script may read and write, and for how long it may run.
pub struct Sandbox {
    /// Nothing outside this directory is visible to the script.
    pub root: PathBuf,
    /// What `process.cwd()` returns and relative paths resolve against; inside `root`.
    pub cwd: PathBuf,
    pub timeout: Duration,
    /// Whether `http`, `https` and `fetch` may send requests.
    pub network: bool,
}

/// One HTTP exchange for a script: status, reason, headers and body.
type Exchange = (u16, String, Vec<(String, String)>, Vec<u8>);

/// GET `target` with the headers a script gave, following no redirect, as Node's `http.get`.
/// Failures start with the code Node gives the same failure.
fn exchange(target: &str, headers: &serde_json::Value, wait: Duration) -> Result<Exchange, String> {
    let config = ureq::Agent::config_builder().http_status_as_error(false).max_redirects(0).timeout_global(Some(wait));
    let agent: ureq::Agent = config.build().into();
    let mut request = ureq::http::Request::builder().method("GET").uri(target);
    for (name, value) in headers.as_object().into_iter().flatten() {
        request = request.header(name.as_str(), value.as_str().map(str::to_string).unwrap_or_else(|| value.to_string()));
    }
    let request = request.body(()).map_err(|error| format!("EINVAL: {error} for {target}"))?;
    let mut response = agent.run(request).map_err(|error| {
        let code = match &error {
            ureq::Error::HostNotFound => "ENOTFOUND",
            ureq::Error::Timeout(_) => "ETIMEDOUT",
            ureq::Error::ConnectionFailed => "ECONNREFUSED",
            ureq::Error::Io(io) if io.kind() == std::io::ErrorKind::ConnectionRefused => "ECONNREFUSED",
            _ => "ECONNRESET",
        };
        format!("{code}: {error} for {target}")
    })?;
    let status = response.status();
    let headers = response
        .headers()
        .iter()
        .map(|(name, value)| (name.as_str().to_string(), String::from_utf8_lossy(value.as_bytes()).into_owned()))
        .collect();
    let body = response
        .body_mut()
        .with_config()
        .limit(1 << 30)
        .read_to_vec()
        .map_err(|error| format!("ECONNRESET: {error} for {target}"))?;
    Ok((status.as_u16(), status.canonical_reason().unwrap_or_default().to_string(), headers, body))
}

#[cfg(test)]
mod tests {
    #[test]
    fn cleans_html_of_scripts_and_styles() {
        let html = "<!DOCTYPE html><html><head><style>b{}</style><link rel=\"stylesheet\" href=\"a.css\"></head><body><p style=\"color:red\">Hi</p><script>1</script></body></html>";
        assert_eq!(super::clean(html).unwrap(), "<!DOCTYPE html>\n<html><head></head><body><p>Hi</p></body></html>");
    }
}

#[derive(Default, Debug)]
pub struct Ran {
    pub stdout: String,
    pub stderr: String,
}

/// Shared deadline state for an optional hard-timeout watchdog thread.
pub struct Deadline {
    pub done: bool,
    pub at: Instant,
    pub timeout_ms: u64,
}

/// Strict sandbox configuration for `package`: no filesystem, no network,
/// hard memory ceiling, hard timeout, bounded bridge-call payloads, and bounded console buffers.
pub struct StrictSandbox {
    pub timeout: Duration,
    pub memory_limit: usize,
    pub output_cap: usize,
    pub call_arg_cap: usize,
    pub watchdog: Option<Arc<(Mutex<Deadline>, Condvar)>>,
}

#[derive(Debug)]
pub struct Failed {
    /// The exit code: 1 for an uncaught error, -1 when stopped at the deadline or OOM.
    pub code: i32,
    pub timed_out: bool,
    pub out_of_memory: bool,
    /// Dedicated failure reason, separate from capped `console.error` output.
    pub error: Option<String>,
    pub stdout: String,
    pub stderr: String,
}

/// The path, if it stays inside `root` once `.` and `..` are resolved.
fn inside(root: &Path, text: &str) -> Option<PathBuf> {
    let mut kept = PathBuf::new();
    for part in Path::new(text).components() {
        match part {
            Component::ParentDir => {
                kept.pop();
            }
            Component::CurDir => {}
            other => kept.push(other),
        }
    }
    kept.starts_with(root).then_some(kept)
}

/// A failure as Node words it: `CODE: text, call 'path'`.
fn refuse(ctx: &Ctx<'_>, error: &std::io::Error, call: &str, path: &str) -> rquickjs::Error {
    use std::io::ErrorKind as Kind;
    let (code, text) = match error.kind() {
        Kind::NotFound => ("ENOENT", "no such file or directory"),
        Kind::AlreadyExists => ("EEXIST", "file already exists"),
        Kind::PermissionDenied => ("EACCES", "permission denied"),
        Kind::NotADirectory => ("ENOTDIR", "not a directory"),
        Kind::IsADirectory => ("EISDIR", "illegal operation on a directory"),
        Kind::DirectoryNotEmpty => ("ENOTEMPTY", "directory not empty"),
        _ => ("EIO", "i/o error"),
    };
    Exception::throw_message(ctx, &format!("{code}: {text}, {call} '{path}'"))
}

/// Resolve a path the script named, or throw as Node does for a path it may not touch.
fn reach(ctx: &Ctx<'_>, root: &Path, call: &str, path: &str) -> rquickjs::Result<PathBuf> {
    inside(root, path).ok_or_else(|| Exception::throw_message(ctx, &format!("EACCES: permission denied, {call} '{path}'")))
}

/// The bytes of a typed array a script passed in.
fn bytes_of<'a>(array: &'a TypedArray<'_, u8>) -> &'a [u8] {
    // SAFETY: the slice is read before control returns to JavaScript, so the
    // buffer cannot be detached or resized while it is borrowed.
    unsafe { array.as_bytes() }.unwrap_or(&[])
}

/// What was thrown, as Node would print an uncaught error.
fn thrown<'js>(ctx: &Ctx<'js>, host: Option<&Object<'js>>, error: &rquickjs::Error) -> String {
    let value = ctx.catch();
    let describe = host.and_then(|host| host.get::<_, Function<'js>>("describe").ok());
    let described = describe.and_then(|describe| describe.call::<_, String>((value.clone(),)).ok());
    described.unwrap_or_else(|| format!("{error}: {value:?}"))
}

/// Whether source text is an ES module, the way Node guesses for a `.js` file: by `import`/`export` statements.
fn module(source: &str) -> bool {
    source.lines().any(|line| {
        let line = line.trim_start();
        let import = line.strip_prefix("import").is_some_and(|rest| rest.starts_with([' ', '{', '*', '"', '\'']));
        let export = line.strip_prefix("export").is_some_and(|rest| rest.starts_with([' ', '{', '*']));
        import || export
    })
}

/// ES module names: built-ins by name, files by their path inside the sandbox.
struct Files {
    root: PathBuf,
}

impl Resolver for Files {
    fn resolve<'js>(
        &mut self,
        ctx: &Ctx<'js>,
        base: &str,
        name: &str,
        _attributes: Option<ImportAttributes<'js>>,
    ) -> rquickjs::Result<String> {
        if !name.starts_with('.') && !name.starts_with('/') {
            return Ok(name.strip_prefix("node:").unwrap_or(name).to_string());
        }
        let from = Path::new(base).parent().unwrap_or(Path::new("/"));
        let wanted = from.join(name).to_string_lossy().into_owned();
        for candidate in [wanted.clone(), format!("{wanted}.js"), format!("{wanted}.mjs"), format!("{wanted}/index.js")] {
            if inside(&self.root, &candidate).is_some_and(|file| file.is_file()) {
                return Ok(inside(&self.root, &candidate).expect("just checked").to_string_lossy().into_owned());
            }
        }
        Err(Exception::throw_message(ctx, &format!("Cannot find module '{name}' imported from {base}")))
    }
}

impl Loader for Files {
    fn load<'js>(
        &mut self,
        ctx: &Ctx<'js>,
        name: &str,
        _attributes: Option<ImportAttributes<'js>>,
    ) -> rquickjs::Result<Module<'js, Declared>> {
        if name.starts_with('/') {
            let source = std::fs::read_to_string(name).map_err(|error| refuse(ctx, &error, "open", name))?;
            return Module::declare(ctx.clone(), name, source);
        }
        // A built-in: its CommonJS exports, re-exported by name.
        let host: Object = ctx.globals().get("__host")?;
        let found: Value = host.get::<_, Function>("builtin")?.call((name,))?;
        let Some(exports) = found.as_object() else {
            return Err(Exception::throw_message(ctx, &format!("Cannot find package '{name}'")));
        };
        let names: Vec<String> = exports.keys::<String>().flatten().collect();
        let plain = |name: &&String| {
            !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$') && *name != "default"
        };
        let named: Vec<&String> = names.iter().filter(plain).collect();
        let listed: Vec<String> = named.iter().map(|name| format!("export const {name} = __module.{name};")).collect();
        let source = format!(
            "const __module = globalThis.__host.builtin({});\nexport default __module;\n{}",
            serde_json::Value::String(name.to_string()),
            listed.join("\n")
        );
        Module::declare(ctx.clone(), name, source)
    }
}

/// Call a JavaScript function, given as source text, with one JSON argument; returns its JSON result.
/// The function sees no host: no files, no network, only the language and `prelude`.
fn compute(prelude: &str, function: &str, input: &serde_json::Value) -> Result<serde_json::Value, String> {
    let runtime = Runtime::new().map_err(|error| error.to_string())?;
    runtime.set_memory_limit(1 << 30);
    let deadline = Instant::now() + Duration::from_secs(60);
    runtime.set_interrupt_handler(Some(Box::new(move || Instant::now() > deadline)));
    let context = Context::full(&runtime).map_err(|error| error.to_string())?;
    context.with(|ctx| {
        let explain = |error: rquickjs::Error| {
            let thrown = ctx.catch();
            let message = thrown.as_exception().and_then(|error| error.message());
            message.unwrap_or_else(|| format!("{error}: {thrown:?}"))
        };
        let source = format!("(function (input) {{ {prelude}\n return JSON.stringify(({function})(JSON.parse(input))); }})");
        let call: Function = ctx.eval(source).map_err(explain)?;
        let answer: String = call.call((input.to_string(),)).map_err(explain)?;
        serde_json::from_str(&answer).map_err(|error| error.to_string())
    })
}

/// Clean captured HTML as 1.x did before formatting it: scripts, styles and
/// inline styles removed, top-level elements kept, the doctype put back.
pub fn clean(html: &str) -> Result<String, String> {
    let prelude = format!("const module = {{ exports: {{}} }}; (function (module, exports) {{ {CHEERIO}\n }})(module, module.exports); const cheerio = module.exports;");
    let function = r#"(html) => {
        const doctype = (/<!DOCTYPE[^>]*>/i.exec(html) || ['<!DOCTYPE html>'])[0];
        const $ = cheerio.load(html, { xmlMode: false });
        $('script, style, noscript').remove();
        $('link[rel~="stylesheet"]').remove();
        $('[style]').removeAttr('style');
        return doctype + '\n' + $.root().children().toArray().map((element) => $.html(element)).join('');
    }"#;
    let cleaned = compute(&prelude, function, &serde_json::Value::String(html.to_string()))?;
    cleaned.as_str().map(str::to_string).ok_or_else(|| "cleaning returned no text".to_string())
}

/// What a run is asked to do once the built-ins are in place.
pub enum Start<'a> {
    /// Run a file as the program.
    Script(&'a Path),
    /// Load a module and pass its exports, and a `call(name, ...args)` into the
    /// bridge, to `entry`: the source text of a JavaScript function.
    Call { file: &'a Path, entry: &'a str },
}

/// Functions a caller offers to JavaScript: called with a name and JSON arguments, answering with JSON.
pub type Bridge<'a> = &'a mut dyn FnMut(&str, serde_json::Value) -> Result<serde_json::Value, String>;

pub fn run(start: Start<'_>, sandbox: &Sandbox, bridge: Option<Bridge<'_>>) -> Result<Ran, Failed> {
    let out = Rc::new(RefCell::new(Ran::default()));
    let exit: Rc<Cell<Option<i32>>> = Rc::new(Cell::new(None));
    let unhandled: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
    let limit = Rc::new(Cell::new(Instant::now() + sandbox.timeout));
    let failed = |code: i32, timed_out: bool, text: String| {
        let mut out = out.borrow_mut();
        let error = (!text.is_empty()).then(|| text.clone());
        if !text.is_empty() {
            out.stderr.push_str(&text);
            out.stderr.push('\n');
        }
        Failed {
            code,
            timed_out,
            out_of_memory: false,
            error,
            stdout: std::mem::take(&mut out.stdout),
            stderr: std::mem::take(&mut out.stderr),
        }
    };
    let broken = |error: rquickjs::Error| failed(1, false, format!("JavaScript engine error: {error}"));
    let runtime = Runtime::new().map_err(broken)?;
    runtime.set_memory_limit(2 << 30);
    runtime.set_max_stack_size(8 << 20);
    let stop = limit.clone();
    runtime.set_interrupt_handler(Some(Box::new(move || Instant::now() > stop.get())));
    runtime.set_loader(Files { root: sandbox.root.clone() }, Files { root: sandbox.root.clone() });
    let rejections = unhandled.clone();
    runtime.set_host_promise_rejection_tracker(Some(Box::new(move |_ctx, _promise, reason, handled| {
        let mut waiting = rejections.borrow_mut();
        if handled {
            waiting.pop();
            return;
        }
        // what a `cause` says is often the actual reason, as with a failed fetch
        let cause = reason
            .as_object()
            .and_then(|error| error.get::<_, Value>("cause").ok())
            .and_then(|cause| cause.as_exception().and_then(|cause| cause.message()))
            .map(|message| format!("  [cause]: {message}\n"))
            .unwrap_or_default();
        let described = reason
            .as_exception()
            .map(|error| format!("{}\n{}{cause}", error.message().unwrap_or_default(), error.stack().unwrap_or_default()))
            .unwrap_or_else(|| describe_rejection_value(&reason));
        waiting.push(described);
    })));
    let context = Context::full(&runtime).map_err(broken)?;
    // The bridge lives on this stack frame; JavaScript reaches it only while `run` is on it.
    let bridge: Rc<RefCell<Option<Bridge<'_>>>> = Rc::new(RefCell::new(bridge));
    let bridge: Rc<RefCell<Option<Bridge<'static>>>> = unsafe { std::mem::transmute(bridge) };

    let outcome = context.with(|ctx| -> Result<(), Failed> {
        let fail = |described: String| -> Failed {
            if Instant::now() > limit.get() {
                return failed(
                    -1,
                    true,
                    format!("[runner] Stopped after {}ms: the time limit was reached.", sandbox.timeout.as_millis()),
                );
            }
            match exit.get() {
                Some(code) => failed(code, false, String::new()),
                None => failed(1, false, described),
            }
        };
        let host =
            build(&ctx, sandbox, &out, &exit, &limit, &bridge, &start).map_err(|error| fail(thrown(&ctx, None, &error)))?;
        let started = match &start {
            Start::Script(file) => {
                let name = file.to_string_lossy().into_owned();
                let source = std::fs::read_to_string(file).map_err(|error| failed(1, false, format!("{name}: {error}")))?;
                match module(&source) {
                    true => Module::evaluate(ctx.clone(), name, source).map(Some),
                    false => host.get::<_, Function>("main").and_then(|main| main.call::<_, Value>((name,))).map(|_| None),
                }
            }
            Start::Call { file, entry } => {
                let name = file.to_string_lossy().into_owned();
                let source = std::fs::read_to_string(file).map_err(|error| failed(1, false, format!("{name}: {error}")))?;
                let invoke = host.get::<_, Function>("invoke");
                invoke.and_then(|invoke| invoke.call::<_, Promise>((name, *entry, module(&source)))).map(Some)
            }
        };
        let promise = match started {
            Ok(promise) => promise,
            Err(_) if exit.get() == Some(0) => return Ok(()),
            Err(error) => return Err(fail(thrown(&ctx, Some(&host), &error))),
        };
        // The event loop: promise jobs, then timers, until nothing is left to run.
        let timers: Function = host.get("timers").map_err(|error| fail(thrown(&ctx, Some(&host), &error)))?;
        loop {
            while ctx.execute_pending_job() {}
            if let Some(code) = exit.get() {
                return if code == 0 { Ok(()) } else { Err(failed(code, false, String::new())) };
            }
            let wait: f64 = timers.call(()).map_err(|error| fail(thrown(&ctx, Some(&host), &error)))?;
            if ctx.execute_pending_job() {
                continue;
            }
            if Instant::now() > limit.get() {
                return Err(failed(
                    -1,
                    true,
                    format!("[runner] Stopped after {}ms: the time limit was reached.", sandbox.timeout.as_millis()),
                ));
            }
            if wait < 0.0 {
                break;
            }
            let remaining = limit.get().saturating_duration_since(Instant::now());
            let nap = Duration::try_from_secs_f64(wait / 1000.0).map_or(remaining, |delay| delay.min(remaining));
            std::thread::sleep(nap);
        }
        if let Some(promise) = promise {
            match promise.state() {
                PromiseState::Resolved => {}
                PromiseState::Pending => {
                    return Err(failed(
                        1,
                        false,
                        "The script stopped without finishing: a promise it awaits never settles.".to_string(),
                    ))
                }
                PromiseState::Rejected => {
                    let error = promise.result::<Value>().and_then(Result::err).unwrap_or(rquickjs::Error::Unknown);
                    return Err(fail(thrown(&ctx, Some(&host), &error)));
                }
            }
        }
        // As `node --unhandled-rejections=strict`: a rejection nobody handles fails the run.
        if let Some(reason) = unhandled.borrow().first() {
            return Err(failed(1, false, format!("Unhandled promise rejection: {reason}")));
        }
        Ok(())
    });
    drop(context);
    drop(runtime);
    outcome?;
    let ran = std::mem::take(&mut *out.borrow_mut());
    Ok(ran)
}

/// Install the host functions and the Node built-ins; returns the host object.
fn build<'js>(
    ctx: &Ctx<'js>,
    sandbox: &Sandbox,
    out: &Rc<RefCell<Ran>>,
    exit: &Rc<Cell<Option<i32>>>,
    limit: &Rc<Cell<Instant>>,
    bridge: &Rc<RefCell<Option<Bridge<'static>>>>,
    start: &Start<'_>,
) -> rquickjs::Result<Object<'js>> {
    let host = Object::new(ctx.clone())?;
    let entry = match start {
        Start::Script(file) | Start::Call { file, .. } => file.to_string_lossy().into_owned(),
    };
    host.set("cwd", sandbox.cwd.to_string_lossy().into_owned())?;
    host.set("entry", entry)?;
    let begun = Instant::now();
    let clock = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs_f64() * 1000.0;
    host.set("now", Function::new(ctx.clone(), move || clock + begun.elapsed().as_secs_f64() * 1000.0)?)?;
    host.set("cheerio", Function::new(ctx.clone(), || CHEERIO)?)?;
    let streams = out.clone();
    host.set(
        "print",
        Function::new(ctx.clone(), move |stream: i32, text: String| {
            let mut out = streams.borrow_mut();
            match stream {
                1 => out.stdout.push_str(&text),
                _ => out.stderr.push_str(&text),
            }
        })?,
    )?;
    let code = exit.clone();
    host.set("exit", Function::new(ctx.clone(), move |status: i32| code.set(Some(status)))?)?;
    // A script may shorten its own deadline, never extend it.
    let stop = limit.clone();
    host.set(
        "limit",
        Function::new(ctx.clone(), move |milliseconds: f64| {
            if let Ok(delay) = Duration::try_from_secs_f64(milliseconds.max(0.0) / 1000.0) {
                if let Some(target) = Instant::now().checked_add(delay) {
                    stop.set(stop.get().min(target));
                }
            }
        })?,
    )?;
    host.set(
        "sha256",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, bytes: TypedArray<'js, u8>| {
            let digest = <sha2::Sha256 as sha2::Digest>::digest(bytes_of(&bytes));
            TypedArray::<u8>::new_copy(ctx, digest.as_slice())
        })?,
    )?;
    host.set(
        "compile",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, body: String, file: String| -> rquickjs::Result<Function<'js>> {
            let mut options = EvalOptions::default();
            options.strict = false;
            options.filename = Some(file);
            ctx.eval_with_options(body, options)
        })?,
    )?;
    host.set(
        "utf8Encode",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, text: String| TypedArray::<u8>::new_copy(ctx, text.as_bytes()))?,
    )?;
    host.set(
        "utf8Decode",
        Function::new(ctx.clone(), |bytes: TypedArray<'js, u8>| String::from_utf8_lossy(bytes_of(&bytes)).into_owned())?,
    )?;
    // What `new URL(text, base)` reads, or nothing for text that is not a URL.
    host.set(
        "url",
        Function::new(ctx.clone(), |text: String, base: Option<String>| -> Option<String> {
            let base = match base {
                Some(base) => Some(url::Url::parse(&base).ok()?),
                None => None,
            };
            let url = url::Url::options().base_url(base.as_ref()).parse(&text).ok()?;
            let query: Vec<(String, String)> = url.query_pairs().into_owned().collect();
            let text = url::form_urlencoded::Serializer::new(String::new()).extend_pairs(&query).finish();
            let parts = serde_json::json!({
                "href": url::quirks::href(&url),
                "origin": url::quirks::origin(&url),
                "protocol": url::quirks::protocol(&url),
                "username": url::quirks::username(&url),
                "password": url::quirks::password(&url),
                "host": url::quirks::host(&url),
                "hostname": url::quirks::hostname(&url),
                "port": url::quirks::port(&url),
                "pathname": url::quirks::pathname(&url),
                "search": url::quirks::search(&url),
                "hash": url::quirks::hash(&url),
                "query": query,
                "queryText": text,
            });
            Some(parts.to_string())
        })?,
    )?;
    // `http.get` and `https.get`: one blocking exchange, within the script's deadline.
    let (online, stop) = (sandbox.network, limit.clone());
    host.set(
        "request",
        Function::new(ctx.clone(), move |ctx: Ctx<'js>, target: String, headers: String| -> rquickjs::Result<Object<'js>> {
            let headers: serde_json::Value = serde_json::from_str(&headers).unwrap_or_default();
            let left = stop.get().saturating_duration_since(Instant::now());
            let wait = Duration::from_secs(30).min(left).max(Duration::from_millis(1));
            let answered = match online {
                true => exchange(&target, &headers, wait),
                false => Err("EOFFLINE: the network is off for scripts while --offline is set".to_string()),
            };
            let (status, reason, headers, body) = answered.map_err(|reason| Exception::throw_message(&ctx, &reason))?;
            let headers: serde_json::Map<String, serde_json::Value> =
                headers.into_iter().fold(Default::default(), |mut all, (name, value)| {
                    // a header sent more than once reads as one, joined with a comma, as in Node
                    match all.get_mut(&name) {
                        Some(serde_json::Value::String(known)) => *known = format!("{known}, {value}"),
                        _ => drop(all.insert(name, value.into())),
                    }
                    all
                });
            let answer = Object::new(ctx.clone())?;
            answer.set("status", status)?;
            answer.set("reason", reason)?;
            answer.set("headers", serde_json::Value::Object(headers).to_string())?;
            answer.set("body", TypedArray::<u8>::new(ctx, body)?)?;
            Ok(answer)
        })?,
    )?;

    // The file system, confined to the sandbox root.
    let root = sandbox.root.clone();
    host.set("exists", Function::new(ctx.clone(), move |path: String| inside(&root, &path).is_some_and(|path| path.exists()))?)?;
    let root = sandbox.root.clone();
    host.set("isFile", Function::new(ctx.clone(), move |path: String| inside(&root, &path).is_some_and(|path| path.is_file()))?)?;
    let root = sandbox.root.clone();
    host.set(
        "stat",
        Function::new(ctx.clone(), move |ctx: Ctx<'js>, path: String| -> rquickjs::Result<Object<'js>> {
            let found =
                std::fs::metadata(reach(&ctx, &root, "stat", &path)?).map_err(|error| refuse(&ctx, &error, "stat", &path))?;
            let info = Object::new(ctx.clone())?;
            info.set("kind", if found.is_dir() { "dir" } else { "file" })?;
            info.set("size", found.len() as f64)?;
            let changed = found.modified().ok().and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok());
            info.set("mtime", changed.unwrap_or_default().as_secs_f64() * 1000.0)?;
            Ok(info)
        })?,
    )?;
    let root = sandbox.root.clone();
    host.set(
        "readText",
        Function::new(ctx.clone(), move |ctx: Ctx<'js>, path: String| -> rquickjs::Result<String> {
            let bytes = std::fs::read(reach(&ctx, &root, "open", &path)?).map_err(|error| refuse(&ctx, &error, "open", &path))?;
            Ok(String::from_utf8_lossy(&bytes).into_owned())
        })?,
    )?;
    let root = sandbox.root.clone();
    host.set(
        "readBytes",
        Function::new(ctx.clone(), move |ctx: Ctx<'js>, path: String| -> rquickjs::Result<TypedArray<'js, u8>> {
            let bytes = std::fs::read(reach(&ctx, &root, "open", &path)?).map_err(|error| refuse(&ctx, &error, "open", &path))?;
            TypedArray::<u8>::new(ctx, bytes)
        })?,
    )?;
    let root = sandbox.root.clone();
    host.set(
        "writeText",
        Function::new(ctx.clone(), move |ctx: Ctx<'js>, path: String, text: String| -> rquickjs::Result<()> {
            let file = reach(&ctx, &root, "open", &path)?;
            std::fs::write(file, text).map_err(|error| refuse(&ctx, &error, "open", &path))
        })?,
    )?;
    let root = sandbox.root.clone();
    host.set(
        "writeBytes",
        Function::new(ctx.clone(), move |ctx: Ctx<'js>, path: String, bytes: TypedArray<'js, u8>| -> rquickjs::Result<()> {
            let file = reach(&ctx, &root, "open", &path)?;
            std::fs::write(file, bytes_of(&bytes)).map_err(|error| refuse(&ctx, &error, "open", &path))
        })?,
    )?;
    let root = sandbox.root.clone();
    host.set(
        "mkdir",
        Function::new(ctx.clone(), move |ctx: Ctx<'js>, path: String, recursive: bool| -> rquickjs::Result<()> {
            let dir = reach(&ctx, &root, "mkdir", &path)?;
            let made = if recursive { std::fs::create_dir_all(dir) } else { std::fs::create_dir(dir) };
            made.map_err(|error| refuse(&ctx, &error, "mkdir", &path))
        })?,
    )?;
    let root = sandbox.root.clone();
    host.set(
        "list",
        Function::new(ctx.clone(), move |ctx: Ctx<'js>, path: String| -> rquickjs::Result<Vec<String>> {
            let entries = std::fs::read_dir(reach(&ctx, &root, "scandir", &path)?)
                .map_err(|error| refuse(&ctx, &error, "scandir", &path))?;
            let mut names: Vec<String> =
                entries.flatten().map(|entry| entry.file_name().to_string_lossy().into_owned()).collect();
            names.sort();
            Ok(names)
        })?,
    )?;
    let root = sandbox.root.clone();
    host.set(
        "remove",
        Function::new(ctx.clone(), move |ctx: Ctx<'js>, path: String, recursive: bool, force: bool| -> rquickjs::Result<()> {
            let target = reach(&ctx, &root, "unlink", &path)?;
            let removed = match (target.is_dir(), recursive) {
                (true, true) => std::fs::remove_dir_all(&target),
                (true, false) => std::fs::remove_dir(&target),
                _ => std::fs::remove_file(&target),
            };
            match removed {
                Err(error) if !(force && error.kind() == std::io::ErrorKind::NotFound) => {
                    Err(refuse(&ctx, &error, "unlink", &path))
                }
                _ => Ok(()),
            }
        })?,
    )?;
    let offered = bridge.clone();
    host.set(
        "call",
        Function::new(ctx.clone(), move |ctx: Ctx<'js>, name: String, arguments: String| -> rquickjs::Result<String> {
            let arguments = serde_json::from_str(&arguments)
                .map_err(|error| Exception::throw_message(&ctx, &format!("Invalid bridge call arguments: {error}")))?;
            let mut offered = offered.borrow_mut();
            let Some(bridge) = offered.as_mut() else {
                return Err(Exception::throw_message(&ctx, &format!("{name} is not available here")));
            };
            bridge(&name, arguments).map(|answer| answer.to_string()).map_err(|reason| Exception::throw_message(&ctx, &reason))
        })?,
    )?;
    ctx.globals().set("__host", host.clone())?;
    let install: Function = ctx.eval(NODE)?;
    install.call::<_, ()>((host.clone(),))?;
    Ok(host)
}

const ALLOC_ALIGN: usize = std::mem::align_of::<u64>();
const HEADER_SIZE: usize = if std::mem::size_of::<usize>() > ALLOC_ALIGN { std::mem::size_of::<usize>() } else { ALLOC_ALIGN };

fn round_size(size: usize) -> Option<usize> {
    size.checked_add(ALLOC_ALIGN - 1).map(|n| (n / ALLOC_ALIGN) * ALLOC_ALIGN)
}

fn accounted(usable: usize) -> usize {
    usable.saturating_add(HEADER_SIZE)
}

/// Rust global allocator wrapper that enforces a hard byte ceiling for QuickJS
/// (since `JS_SetMemoryLimit` is a no-op under `rquickjs`'s `rust-alloc` feature)
/// and records OOM in a Rust flag that JavaScript `try/catch` cannot hide.
struct CappedAllocator {
    limit: usize,
    used: usize,
    oom: Arc<AtomicBool>,
}

// SAFETY: Every allocation delegates to `RustAllocator` (which guarantees
// `ALLOC_ALIGN` alignment and `usable_size` tracking) and returns null on
// limit breach without corrupting previously allocated blocks.
unsafe impl Allocator for CappedAllocator {
    fn alloc(&mut self, size: usize) -> *mut u8 {
        let Some(needed) = round_size(size).and_then(|n| n.checked_add(HEADER_SIZE)) else {
            self.oom.store(true, Ordering::Relaxed);
            return std::ptr::null_mut();
        };
        if self.used.checked_add(needed).is_none_or(|total| total > self.limit) {
            self.oom.store(true, Ordering::Relaxed);
            return std::ptr::null_mut();
        }
        let ptr = RustAllocator.alloc(size);
        if ptr.is_null() {
            if size > 0 {
                self.oom.store(true, Ordering::Relaxed);
            }
            return std::ptr::null_mut();
        }
        // SAFETY: `ptr` was just returned by `RustAllocator::alloc`.
        self.used += accounted(unsafe { RustAllocator::usable_size(ptr) });
        ptr
    }

    fn calloc(&mut self, count: usize, size: usize) -> *mut u8 {
        if count == 0 || size == 0 {
            return std::ptr::null_mut();
        }
        let Some(needed) = count.checked_mul(size).and_then(round_size).and_then(|n| n.checked_add(HEADER_SIZE)) else {
            self.oom.store(true, Ordering::Relaxed);
            return std::ptr::null_mut();
        };
        if self.used.checked_add(needed).is_none_or(|total| total > self.limit) {
            self.oom.store(true, Ordering::Relaxed);
            return std::ptr::null_mut();
        }
        let ptr = RustAllocator.calloc(count, size);
        if ptr.is_null() {
            self.oom.store(true, Ordering::Relaxed);
            return std::ptr::null_mut();
        }
        // SAFETY: `ptr` was just returned by `RustAllocator::calloc`.
        self.used += accounted(unsafe { RustAllocator::usable_size(ptr) });
        ptr
    }

    unsafe fn dealloc(&mut self, ptr: *mut u8) {
        if ptr.is_null() {
            return;
        }
        // SAFETY: caller guarantees `ptr` came from this allocator (`RustAllocator`).
        let old = accounted(RustAllocator::usable_size(ptr));
        self.used = self.used.saturating_sub(old);
        RustAllocator.dealloc(ptr);
    }

    unsafe fn realloc(&mut self, ptr: *mut u8, new_size: usize) -> *mut u8 {
        if ptr.is_null() {
            return self.alloc(new_size);
        }
        if new_size == 0 {
            self.dealloc(ptr);
            return std::ptr::null_mut();
        }
        // SAFETY: caller guarantees `ptr` came from this allocator (`RustAllocator`).
        let old = accounted(RustAllocator::usable_size(ptr));
        let Some(needed) = round_size(new_size).and_then(|n| n.checked_add(HEADER_SIZE)) else {
            self.oom.store(true, Ordering::Relaxed);
            return std::ptr::null_mut();
        };
        if self.used.saturating_sub(old).checked_add(needed).is_none_or(|total| total > self.limit) {
            self.oom.store(true, Ordering::Relaxed);
            return std::ptr::null_mut();
        }
        let res = RustAllocator.realloc(ptr, new_size);
        if res.is_null() {
            self.oom.store(true, Ordering::Relaxed);
            return std::ptr::null_mut();
        }
        self.used = self.used.saturating_sub(old) + accounted(RustAllocator::usable_size(res));
        res
    }

    unsafe fn usable_size(ptr: *mut u8) -> usize {
        RustAllocator::usable_size(ptr)
    }
}

/// Allowlist-only ES module resolver for `package`: only bundled built-ins may be imported.
struct StrictResolver;

impl Resolver for StrictResolver {
    fn resolve<'js>(
        &mut self,
        ctx: &Ctx<'js>,
        _base: &str,
        name: &str,
        _attributes: Option<ImportAttributes<'js>>,
    ) -> rquickjs::Result<String> {
        let plain = name.strip_prefix("node:").unwrap_or(name);
        match plain {
            "cheerio" | "crypto" | "path" => Ok(plain.to_string()),
            _ => Err(Exception::throw_message(ctx, &format!("Cannot find module '{name}'"))),
        }
    }
}

fn export_builtin<'js>(ctx: &Ctx<'js>, exports: &Exports<'js>, name: &str, keys: &[&str]) -> rquickjs::Result<()> {
    let builtin: Function<'js> = {
        let guard = ctx
            .userdata::<Function<'js>>()
            .ok_or_else(|| Exception::throw_message(ctx, &format!("Cannot find module '{name}'")))?;
        guard.clone()
    };
    let module: Object<'js> = builtin.call((name,))?;
    for key in keys {
        let value: Value<'js> = module.get(*key)?;
        exports.export(*key, value)?;
    }
    exports.export("default", module)?;
    Ok(())
}

struct CheerioModule;
impl ModuleDef for CheerioModule {
    fn declare<'js>(decl: &Declarations<'js>) -> rquickjs::Result<()> {
        for key in ["default", "load", "contains", "merge"] {
            decl.declare(key)?;
        }
        Ok(())
    }

    fn evaluate<'js>(ctx: &Ctx<'js>, exports: &Exports<'js>) -> rquickjs::Result<()> {
        export_builtin(ctx, exports, "cheerio", &["load", "contains", "merge"])
    }
}

struct CryptoModule;
impl ModuleDef for CryptoModule {
    fn declare<'js>(decl: &Declarations<'js>) -> rquickjs::Result<()> {
        for key in ["default", "createHash"] {
            decl.declare(key)?;
        }
        Ok(())
    }

    fn evaluate<'js>(ctx: &Ctx<'js>, exports: &Exports<'js>) -> rquickjs::Result<()> {
        export_builtin(ctx, exports, "crypto", &["createHash"])
    }
}

struct PathModule;
impl ModuleDef for PathModule {
    fn declare<'js>(decl: &Declarations<'js>) -> rquickjs::Result<()> {
        for key in ["default", "sep", "isAbsolute", "normalize", "join", "resolve", "dirname", "basename", "relative"] {
            decl.declare(key)?;
        }
        Ok(())
    }

    fn evaluate<'js>(ctx: &Ctx<'js>, exports: &Exports<'js>) -> rquickjs::Result<()> {
        export_builtin(
            ctx,
            exports,
            "path",
            &["sep", "isAbsolute", "normalize", "join", "resolve", "dirname", "basename", "relative"],
        )
    }
}

struct StrictLoader;

impl Loader for StrictLoader {
    fn load<'js>(
        &mut self,
        ctx: &Ctx<'js>,
        name: &str,
        _attributes: Option<ImportAttributes<'js>>,
    ) -> rquickjs::Result<Module<'js, Declared>> {
        match name {
            "cheerio" => Module::declare_def::<CheerioModule, _>(ctx.clone(), "cheerio"),
            "crypto" => Module::declare_def::<CryptoModule, _>(ctx.clone(), "crypto"),
            "path" => Module::declare_def::<PathModule, _>(ctx.clone(), "path"),
            _ => Err(Exception::throw_message(ctx, &format!("Cannot find module '{name}'"))),
        }
    }
}

fn push_capped(target: &mut String, text: &str, cap: usize) {
    let remaining = cap.saturating_sub(target.len());
    if remaining == 0 {
        return;
    }
    let mut take = text.len().min(remaining);
    while take > 0 && !text.is_char_boundary(take) {
        take -= 1;
    }
    target.push_str(&text[..take]);
}

/// Install ONLY the safe host functions for `package` strict mode.
/// No `fs`, no `http`/`request`, and `globalThis.__host` is never set.
fn build_strict<'js>(
    ctx: &Ctx<'js>,
    sandbox: &StrictSandbox,
    started: Instant,
    out: &Rc<RefCell<Ran>>,
    exit: &Rc<Cell<Option<i32>>>,
    limit: &Rc<Cell<Instant>>,
    bridge: &Rc<RefCell<Option<Bridge<'static>>>>,
) -> rquickjs::Result<Object<'js>> {
    let host = Object::new(ctx.clone())?;
    host.set("strict", true)?;
    host.set("cwd", "/sandbox")?;
    host.set("entry", "handler.js")?;
    let clock = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs_f64() * 1000.0;
    host.set("now", Function::new(ctx.clone(), move || clock + started.elapsed().as_secs_f64() * 1000.0)?)?;
    host.set("cheerio", Function::new(ctx.clone(), || CHEERIO)?)?;
    let streams = out.clone();
    let cap = sandbox.output_cap;
    host.set(
        "print",
        Function::new(ctx.clone(), move |stream: i32, text: String| {
            let mut out = streams.borrow_mut();
            match stream {
                1 => push_capped(&mut out.stdout, &text, cap),
                _ => push_capped(&mut out.stderr, &text, cap),
            }
        })?,
    )?;
    let code = exit.clone();
    host.set("exit", Function::new(ctx.clone(), move |status: i32| code.set(Some(status)))?)?;
    let stop = limit.clone();
    let watchdog = sandbox.watchdog.clone();
    host.set(
        "limit",
        Function::new(ctx.clone(), move |milliseconds: f64| {
            if !milliseconds.is_finite() || milliseconds < 0.0 {
                return;
            }
            let Ok(delay) = Duration::try_from_secs_f64(milliseconds / 1000.0) else {
                return;
            };
            let Some(target) = started.checked_add(delay) else {
                return;
            };
            let clamped = stop.get().min(target);
            stop.set(clamped);
            if let Some(pair) = &watchdog {
                let (lock, cvar) = &**pair;
                if let Ok(mut state) = lock.lock() {
                    if clamped < state.at {
                        state.at = clamped;
                        state.timeout_ms = (milliseconds as u64).min(state.timeout_ms);
                        cvar.notify_all();
                    }
                }
            }
        })?,
    )?;
    host.set(
        "sha256",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, bytes: TypedArray<'js, u8>| {
            let digest = <sha2::Sha256 as sha2::Digest>::digest(bytes_of(&bytes));
            TypedArray::<u8>::new_copy(ctx, digest.as_slice())
        })?,
    )?;
    host.set(
        "compile",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, body: String, file: String| -> rquickjs::Result<Function<'js>> {
            let mut options = EvalOptions::default();
            options.strict = false;
            options.filename = Some(file);
            ctx.eval_with_options(body, options)
        })?,
    )?;
    host.set(
        "utf8Encode",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, text: String| TypedArray::<u8>::new_copy(ctx, text.as_bytes()))?,
    )?;
    host.set(
        "utf8Decode",
        Function::new(ctx.clone(), |bytes: TypedArray<'js, u8>| String::from_utf8_lossy(bytes_of(&bytes)).into_owned())?,
    )?;
    host.set(
        "url",
        Function::new(ctx.clone(), |text: String, base: Option<String>| -> Option<String> {
            let base = match base {
                Some(base) => Some(url::Url::parse(&base).ok()?),
                None => None,
            };
            let url = url::Url::options().base_url(base.as_ref()).parse(&text).ok()?;
            let query: Vec<(String, String)> = url.query_pairs().into_owned().collect();
            let text = url::form_urlencoded::Serializer::new(String::new()).extend_pairs(&query).finish();
            let parts = serde_json::json!({
                "href": url::quirks::href(&url),
                "origin": url::quirks::origin(&url),
                "protocol": url::quirks::protocol(&url),
                "username": url::quirks::username(&url),
                "password": url::quirks::password(&url),
                "host": url::quirks::host(&url),
                "hostname": url::quirks::hostname(&url),
                "port": url::quirks::port(&url),
                "pathname": url::quirks::pathname(&url),
                "search": url::quirks::search(&url),
                "hash": url::quirks::hash(&url),
                "query": query,
                "queryText": text,
            });
            Some(parts.to_string())
        })?,
    )?;
    let offered = bridge.clone();
    let call_arg_cap = sandbox.call_arg_cap;
    host.set(
        "call",
        Function::new(ctx.clone(), move |ctx: Ctx<'js>, name: String, arguments: String| -> rquickjs::Result<String> {
            if arguments.len() > call_arg_cap {
                return Err(Exception::throw_message(
                    &ctx,
                    &format!("Bridge call payload exceeds maximum size ({call_arg_cap} bytes)"),
                ));
            }
            let arguments = serde_json::from_str(&arguments)
                .map_err(|error| Exception::throw_message(&ctx, &format!("Invalid bridge call arguments: {error}")))?;
            let mut offered = offered.borrow_mut();
            let Some(bridge) = offered.as_mut() else {
                return Err(Exception::throw_message(&ctx, &format!("{name} is not available here")));
            };
            bridge(&name, arguments).map(|answer| answer.to_string()).map_err(|reason| Exception::throw_message(&ctx, &reason))
        })?,
    )?;
    // NOTE: `globalThis.__host` is deliberately NOT set in strict mode.
    let install: Function = ctx.eval(NODE)?;
    install.call::<_, ()>((host.clone(),))?;
    let builtin: Function<'js> = host.get("builtin")?;
    let _ = ctx.store_userdata(builtin);
    Ok(host)
}

const MAX_REJECTION_ENTRIES: usize = 32;
const MAX_REJECTION_BYTES: usize = 2048;

#[derive(Default)]
struct UnhandledRejections {
    /// Bounded retained `(promise_ptr, live_promise, truncated_reason)` entries; retaining the
    /// promise prevents QuickJS from recycling its address while tracked (eliminating ABA).
    entries: Vec<(usize, Persistent<Value<'static>>, String)>,
    overflow: usize,
}

impl UnhandledRejections {
    fn record<'js>(&mut self, ctx: &Ctx<'js>, promise: Value<'js>, id: usize, reason: String) {
        if self.entries.iter().any(|(known, _, _)| *known == id) {
            return;
        }
        if self.entries.len() < MAX_REJECTION_ENTRIES {
            let mut capped = String::new();
            push_capped(&mut capped, &reason, MAX_REJECTION_BYTES);
            let kept = Persistent::save(ctx, promise);
            self.entries.push((id, kept, capped));
        } else {
            self.overflow += 1;
        }
    }

    fn update(&mut self, id: usize, reason: String) {
        if let Some((_, _, slot)) = self.entries.iter_mut().find(|(known, _, _)| *known == id) {
            slot.clear();
            push_capped(slot, &reason, MAX_REJECTION_BYTES);
        }
    }

    fn resolve(&mut self, id: usize) {
        if let Some(pos) = self.entries.iter().position(|(known, _, _)| *known == id) {
            self.entries.remove(pos);
        } else if self.overflow > 0 {
            self.overflow -= 1;
        }
    }

    fn first(&self) -> Option<&str> {
        if let Some((_, _, reason)) = self.entries.first() {
            return Some(reason.as_str());
        }
        (self.overflow > 0).then_some("")
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.overflow = 0;
    }
}

/// Strip an optional ES2023 Hashbang (`#!...`) line once, stopping at any ECMAScript
/// LineTerminator (`\n`, `\r`, `\u{2028}`, `\u{2029}`), so syntax probing and CJS
/// compilation always see the exact same source string.
fn strip_shebang(source: &str) -> &str {
    if !source.starts_with("#!") {
        return source;
    }
    source.find(['\n', '\r', '\u{2028}', '\u{2029}']).map_or("", |at| &source[at..])
}

/// Compile `code` under QuickJS `JS_EVAL_TYPE_GLOBAL | JS_EVAL_FLAG_COMPILE_ONLY`
/// without executing a single instruction. Frees the compiled bytecode or clears any
/// pending exception before returning.
fn compiles_as_global(ctx: &Ctx<'_>, code: &str) -> bool {
    let Ok(c_code) = std::ffi::CString::new(code) else {
        return false;
    };
    let filename = c"handler.js";
    let flags = (rquickjs::qjs::JS_EVAL_TYPE_GLOBAL | rquickjs::qjs::JS_EVAL_FLAG_COMPILE_ONLY) as std::ffi::c_int;
    // SAFETY: `ctx.as_raw()` is a live JSContext; `c_code` and `filename` are NUL-terminated.
    // `JS_EVAL_FLAG_COMPILE_ONLY` compiles bytecode without executing any user statements.
    let val =
        unsafe { rquickjs::qjs::JS_Eval(ctx.as_raw().as_ptr(), c_code.as_ptr(), code.len() as _, filename.as_ptr(), flags) };
    let is_exc = unsafe { rquickjs::qjs::JS_IsException(val) };
    if is_exc {
        let _ = ctx.catch();
        return false;
    }
    // SAFETY: `val` is a newly created bytecode value owned by this call.
    unsafe { rquickjs::qjs::JS_FreeValue(ctx.as_raw().as_ptr(), val) };
    true
}

/// Syntax-only CommonJS function-body check: allows top-level `return;` while
/// rejecting `import`/`export` (ESM) and mathematically preventing any wrapper-escape
/// payload (`}); ...`, `} ...`, etc.) without executing a single instruction.
///
/// Any unmatched `}` escaping the body closes an ObjectLiteral MethodDefinition in
/// probe 2 (where ONLY `,` or `}` can legally follow) and closes a top-level
/// FunctionDeclaration in probe 1 (where neither `,` nor `}` can legally follow),
/// so no unbalanced payload can satisfy both compile-only checks.
fn is_valid_cjs_body(ctx: &Ctx<'_>, stripped: &str) -> bool {
    if stripped.as_bytes().contains(&0) {
        return false;
    }
    let fn_decl = format!("function __cjs(exports, require, module, __filename, __dirname) {{\n{stripped}\n}}");
    if !compiles_as_global(ctx, &fn_decl) {
        return false;
    }
    let obj_method = format!("({{ __cjs(exports, require, module, __filename, __dirname) {{\n{stripped}\n}} }})");
    compiles_as_global(ctx, &obj_method)
}

/// Format a non-Error promise rejection value deterministically without leaking QuickJS
/// internal pointer addresses (`Object(0x...)`).
fn describe_rejection_value(value: &Value<'_>) -> String {
    if value.is_undefined() {
        return "undefined".to_string();
    }
    if value.is_null() {
        return "null".to_string();
    }
    if let Some(text) = value.as_string().and_then(|s| s.to_string().ok()) {
        return text;
    }
    if let Some(flag) = value.as_bool() {
        return flag.to_string();
    }
    if let Some(num) = value.as_number() {
        return num.to_string();
    }
    "[object]".to_string()
}

/// Run a handler module in the strict `package` sandbox: no filesystem, no network,
/// no `globalThis.__host`, hard memory cap with Rust OOM tracking, hard timeout
/// applied before module load, and bounded console buffers.
pub fn run_strict(source: &str, entry: &str, sandbox: &StrictSandbox, bridge: Bridge<'_>) -> Result<Ran, Failed> {
    let out = Rc::new(RefCell::new(Ran::default()));
    let exit: Rc<Cell<Option<i32>>> = Rc::new(Cell::new(None));
    let unhandled: Rc<RefCell<UnhandledRejections>> = Rc::new(RefCell::new(UnhandledRejections::default()));
    let started = Instant::now();
    let initial_deadline = started.checked_add(sandbox.timeout).unwrap_or(started);
    let limit = Rc::new(Cell::new(initial_deadline));
    let oom = Arc::new(AtomicBool::new(false));
    let failed = |code: i32, timed_out: bool, out_of_memory: bool, text: String| {
        let mut out = out.borrow_mut();
        let error = (!text.is_empty()).then_some(text);
        Failed {
            code,
            timed_out,
            out_of_memory,
            error,
            stdout: std::mem::take(&mut out.stdout),
            stderr: std::mem::take(&mut out.stderr),
        }
    };
    let oom_failed = || failed(-1, false, true, format!("JavaScript memory limit exceeded ({} bytes)", sandbox.memory_limit));
    let broken = |error: rquickjs::Error| {
        if oom.load(Ordering::Relaxed) {
            return oom_failed();
        }
        failed(1, false, false, format!("JavaScript engine error: {error}"))
    };
    let allocator = CappedAllocator { limit: sandbox.memory_limit, used: 0, oom: oom.clone() };
    let runtime = Runtime::new_with_alloc(allocator).map_err(broken)?;
    // NOTE: Do NOT call `runtime.set_memory_limit`: QuickJS checks its own `malloc_limit`
    // before invoking our `CappedAllocator`, which would bypass the Rust `oom` flag on
    // single oversized allocations (e.g. `new ArrayBuffer(300 << 20)`). `CappedAllocator`
    // is the sole authoritative byte-cap enforcer.
    runtime.set_gc_threshold((sandbox.memory_limit / 4).clamp(64 * 1024, 16 * 1024 * 1024));
    // Keep JS call stack ceiling well below the 8 MiB OS main-thread stack while leaving
    // ample depth for real handlers; unbounded JS recursion throws RangeError instead of SIGABRT.
    runtime.set_max_stack_size(2 << 20);
    let stop = limit.clone();
    let oom_flag = oom.clone();
    runtime.set_interrupt_handler(Some(Box::new(move || oom_flag.load(Ordering::Relaxed) || Instant::now() >= stop.get())));
    runtime.set_loader(StrictResolver, StrictLoader);
    let rejections = unhandled.clone();
    let inspecting = Rc::new(Cell::new(false));
    runtime.set_host_promise_rejection_tracker(Some(Box::new(move |ctx, promise, reason, handled| {
        struct Reset<'a>(&'a Cell<bool>);
        impl Drop for Reset<'_> {
            fn drop(&mut self) {
                self.0.set(false);
            }
        }
        // SAFETY: `promise` is a live JS object passed by QuickJS; we only read its pointer address as an opaque identity key.
        let id = unsafe { rquickjs::qjs::JS_VALUE_GET_PTR(promise.as_raw()) } as usize;
        if handled {
            rejections.borrow_mut().resolve(id);
            return;
        }
        // Record the promise BEFORE inspecting user-defined getters on `reason`, so:
        // 1. A getter that attaches `.catch()` to this same promise removes it cleanly.
        // 2. `borrow_mut()` is released before user JS runs (preventing RefCell panics).
        rejections.borrow_mut().record(&ctx, promise, id, String::new());
        if inspecting.replace(true) {
            // Guard against a self-rejecting `cause`/`message`/`stack` getter recursing infinitely.
            return;
        }
        let _reset = Reset(&inspecting);
        let cause = reason
            .as_object()
            .and_then(|error| match error.get::<_, Value>("cause") {
                Ok(val) => Some(val),
                Err(_) => {
                    // Clear any exception thrown by a user-defined `cause` getter so QuickJS's
                    // current exception state stays clean when this void callback returns.
                    let _ = ctx.catch();
                    None
                }
            })
            .and_then(|cause| cause.as_exception().and_then(|cause| cause.message()))
            .map(|message| format!("  [cause]: {message}\n"))
            .unwrap_or_default();
        let described = reason
            .as_exception()
            .map(|error| format!("{}\n{}{cause}", error.message().unwrap_or_default(), error.stack().unwrap_or_default()))
            .unwrap_or_else(|| describe_rejection_value(&reason));
        let _ = ctx.catch();
        rejections.borrow_mut().update(id, described);
    })));
    let context = Context::full(&runtime).map_err(broken)?;
    // SAFETY: The bridge lives on this stack frame; JavaScript reaches it only while `run_strict` is on it,
    // and both `context` and `runtime` are dropped before `run_strict` returns.
    let bridge: Rc<RefCell<Option<Bridge<'_>>>> = Rc::new(RefCell::new(Some(bridge)));
    let bridge: Rc<RefCell<Option<Bridge<'static>>>> = unsafe { std::mem::transmute(bridge) };

    let outcome = context.with(|ctx| -> Result<(), Failed> {
        let fail = |described: String| -> Failed {
            if oom.load(Ordering::Relaxed) {
                return oom_failed();
            }
            if Instant::now() >= limit.get() {
                return failed(
                    -1,
                    true,
                    false,
                    format!("JavaScript execution timed out after {}ms", sandbox.timeout.as_millis()),
                );
            }
            match exit.get() {
                Some(code) => failed(code, false, false, format!("Handler exited with code {code}")),
                None => failed(1, false, false, described),
            }
        };
        let result = (|| -> Result<(), Failed> {
            let host = build_strict(&ctx, sandbox, started, &out, &exit, &limit, &bridge)
                .map_err(|error| fail(thrown(&ctx, None, &error)))?;
            // Pre-compile the trusted entry wrapper BEFORE any user module code runs
            // so user code cannot hijack `globalThis.eval`.
            let prepare_entry: Function = host.get("prepareEntry").map_err(|error| fail(thrown(&ctx, Some(&host), &error)))?;
            let runner: Function = prepare_entry.call((entry,)).map_err(|error| fail(thrown(&ctx, Some(&host), &error)))?;
            let timers: Function = host.get("timers").map_err(|error| fail(thrown(&ctx, Some(&host), &error)))?;
            let drive = |promise: &Promise<'_>, stop_on_settled: bool| -> Result<(), Failed> {
                loop {
                    while ctx.execute_pending_job() {
                        if oom.load(Ordering::Relaxed) {
                            return Err(oom_failed());
                        }
                        if Instant::now() >= limit.get() {
                            return Err(failed(
                                -1,
                                true,
                                false,
                                format!("JavaScript execution timed out after {}ms", sandbox.timeout.as_millis()),
                            ));
                        }
                        if let Some(code) = exit.get() {
                            return if code == 0 {
                                Ok(())
                            } else {
                                Err(failed(code, false, false, format!("Handler exited with code {code}")))
                            };
                        }
                    }
                    if oom.load(Ordering::Relaxed) {
                        return Err(oom_failed());
                    }
                    if let Some(code) = exit.get() {
                        return if code == 0 {
                            Ok(())
                        } else {
                            Err(failed(code, false, false, format!("Handler exited with code {code}")))
                        };
                    }
                    if stop_on_settled && !matches!(promise.state(), PromiseState::Pending) {
                        return Ok(());
                    }
                    let wait: f64 = timers.call(()).map_err(|error| fail(thrown(&ctx, Some(&host), &error)))?;
                    if ctx.execute_pending_job() {
                        continue;
                    }
                    if oom.load(Ordering::Relaxed) {
                        return Err(oom_failed());
                    }
                    if Instant::now() >= limit.get() {
                        return Err(failed(
                            -1,
                            true,
                            false,
                            format!("JavaScript execution timed out after {}ms", sandbox.timeout.as_millis()),
                        ));
                    }
                    if stop_on_settled && !matches!(promise.state(), PromiseState::Pending) {
                        return Ok(());
                    }
                    if wait < 0.0 {
                        return Ok(());
                    }
                    let remaining = limit.get().saturating_duration_since(Instant::now());
                    let nap = if wait.is_finite() {
                        Duration::try_from_secs_f64(wait / 1000.0).map_or(remaining, |delay| delay.min(remaining))
                    } else {
                        remaining
                    };
                    std::thread::sleep(nap);
                }
            };

            // Syntax-only CJS vs ESM detection using QuickJS's `JS_EVAL_FLAG_COMPILE_ONLY`
            // inside our capped context: strips any ES2023 shebang once and checks CJS
            // function-body syntax without executing a single instruction (allowing top-level
            // `return;` while rejecting `import`/`export` ESM and unbalanced wrapper escapes).
            let stripped = strip_shebang(source);
            let is_cjs_body = is_valid_cjs_body(&ctx, stripped);
            if oom.load(Ordering::Relaxed) {
                return Err(oom_failed());
            }
            if Instant::now() >= limit.get() {
                return Err(failed(
                    -1,
                    true,
                    false,
                    format!("JavaScript execution timed out after {}ms", sandbox.timeout.as_millis()),
                ));
            }
            let loaded: Value = if is_cjs_body {
                let run_cjs: Function = host.get("runCjsSource").map_err(|error| fail(thrown(&ctx, Some(&host), &error)))?;
                match run_cjs.call::<_, Value>(("handler.js", stripped)) {
                    Ok(value) => value,
                    Err(_) if exit.get() == Some(0) => return Ok(()),
                    Err(error) => return Err(fail(thrown(&ctx, Some(&host), &error))),
                }
            } else {
                let declared = Module::declare(ctx.clone(), "handler.js", source)
                    .map_err(|error| fail(thrown(&ctx, Some(&host), &error)))?;
                let (evaluated, eval_promise) = declared.eval().map_err(|error| fail(thrown(&ctx, Some(&host), &error)))?;
                drive(&eval_promise, true)?;
                if exit.get() == Some(0) {
                    return Ok(());
                }
                match eval_promise.state() {
                    PromiseState::Resolved => {}
                    PromiseState::Pending => {
                        return Err(failed(
                            1,
                            false,
                            false,
                            "The handler module stopped without finishing: a top-level promise never settles.".to_string(),
                        ));
                    }
                    PromiseState::Rejected => {
                        let error = eval_promise.result::<Value>().and_then(Result::err).unwrap_or(rquickjs::Error::Unknown);
                        return Err(fail(thrown(&ctx, Some(&host), &error)));
                    }
                }
                evaluated.namespace().map_err(|error| fail(thrown(&ctx, Some(&host), &error)))?.into_value()
            };

            let invoke: Function = host.get("invokeLoaded").map_err(|error| fail(thrown(&ctx, Some(&host), &error)))?;
            let promise: Promise = match invoke.call::<_, Promise>((loaded, runner)) {
                Ok(promise) => promise,
                Err(_) if exit.get() == Some(0) => return Ok(()),
                Err(error) => return Err(fail(thrown(&ctx, Some(&host), &error))),
            };
            drive(&promise, false)?;
            if exit.get() == Some(0) {
                return Ok(());
            }
            match promise.state() {
                PromiseState::Resolved => {}
                PromiseState::Pending => {
                    return Err(failed(
                        1,
                        false,
                        false,
                        "The handler stopped without finishing: a promise it awaits never settles.".to_string(),
                    ));
                }
                PromiseState::Rejected => {
                    let error = promise.result::<Value>().and_then(Result::err).unwrap_or(rquickjs::Error::Unknown);
                    return Err(fail(thrown(&ctx, Some(&host), &error)));
                }
            }
            if let Some(reason) = unhandled.borrow().first() {
                let detail = if reason.trim().is_empty() {
                    "Unhandled promise rejection".to_string()
                } else {
                    format!("Unhandled promise rejection: {reason}")
                };
                return Err(failed(1, false, false, detail));
            }
            Ok(())
        })();
        let _ = ctx.remove_userdata::<Function<'_>>();
        unhandled.borrow_mut().clear();
        result
    });
    drop(context);
    drop(runtime);
    // Catch OOM even if JS swallowed the exception in try/catch and returned normally.
    if oom.load(Ordering::Relaxed) {
        return Err(oom_failed());
    }
    outcome?;
    let ran = std::mem::take(&mut *out.borrow_mut());
    Ok(ran)
}
