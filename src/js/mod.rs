//! County JavaScript on QuickJS (through rquickjs, the binding AWS LLRT uses).
//!
//! A handler runs as a CommonJS or ES module with
//! the built-ins in `node.js` (`fs`, `path`, `process`, `console`, `Buffer`,
//! timers, `http`, `https`), `cheerio` and `units` (source-unit paths). Unlike under Node, it can
//! only read and write inside the directory it is given, reaches the network
//! only through HTTP requests the sandbox allows, and is stopped at its
//! deadline.

use rquickjs::context::EvalOptions;
use rquickjs::loader::{ImportAttributes, Loader, Resolver};
use rquickjs::module::Declared;
use rquickjs::promise::PromiseState;
use rquickjs::{qjs, Context, Ctx, Exception, FromJs, Function, Module, Object, Promise, Runtime, TypedArray, Value};
use sha2::Digest;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ffi::CString;
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

const NODE: &str = include_str!("node.js");
/// cheerio 1.1.2 (MIT), its browser build bundled into one CommonJS file by `scripts/bundle-cheerio.sh`.
const CHEERIO_WRAPPED: &str = concat!("(function (module, exports) {\n", include_str!("../../assets/cheerio.js"), "\n})");
/// Source units and their canonical paths (`docs/source-units.md`): one function expression, called with cheerio.
const UNITS: &str = include_str!("../../assets/units.js");

const BYTECODE_CACHE_LIMIT: usize = 256;
const BYTECODE_CACHE_MAX_BYTES: usize = 32 * 1024 * 1024;
/// QuickJS `JS_ReadObject` rejects bytecode headers with more than 1,000,000 atoms.
const MAX_BYTECODE_ATOMS: u64 = 1_000_000;
const UNITS_CALL: &str = "(function (api, name, raw) { return JSON.stringify(api[name](...JSON.parse(raw))); })";

static NODE_BYTECODE: OnceLock<Arc<[u8]>> = OnceLock::new();
static CHEERIO_BYTECODE: OnceLock<Arc<[u8]>> = OnceLock::new();
static UNITS_BYTECODE: OnceLock<Arc<[u8]>> = OnceLock::new();
static UNITS_CALL_BYTECODE: OnceLock<Arc<[u8]>> = OnceLock::new();
static BYTECODE_CACHE: LazyLock<Mutex<BytecodeCache>> = LazyLock::new(|| Mutex::new(BytecodeCache::default()));

#[derive(Clone, PartialEq, Eq, Hash)]
struct CacheKey {
    name: String,
    hash: [u8; 32],
}

#[derive(Default)]
struct BytecodeCache {
    entries: HashMap<CacheKey, (Arc<[u8]>, u64)>,
    total_bytes: usize,
    tick: u64,
}

impl BytecodeCache {
    fn get(&mut self, key: &CacheKey) -> Option<Arc<[u8]>> {
        let (bytes, seen) = self.entries.get_mut(key)?;
        self.tick = self.tick.wrapping_add(1);
        *seen = self.tick;
        Some(Arc::clone(bytes))
    }

    fn insert(&mut self, key: CacheKey, bytes: Arc<[u8]>) {
        if bytes.len() > BYTECODE_CACHE_MAX_BYTES || self.entries.contains_key(&key) {
            return;
        }
        while self.entries.len() >= BYTECODE_CACHE_LIMIT || self.total_bytes + bytes.len() > BYTECODE_CACHE_MAX_BYTES {
            let Some(oldest) = self.entries.iter().min_by_key(|(_, (_, seen))| *seen).map(|(k, _)| k.clone()) else {
                break;
            };
            if let Some((removed, _)) = self.entries.remove(&oldest) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.len());
            }
        }
        self.tick = self.tick.wrapping_add(1);
        self.total_bytes += bytes.len();
        self.entries.insert(key, (bytes, self.tick));
    }
}

fn source_hash(source: &str) -> [u8; 32] {
    sha2::Sha256::digest(source.as_bytes()).into()
}

fn cache() -> MutexGuard<'static, BytecodeCache> {
    BYTECODE_CACHE.lock().unwrap_or_else(|e| e.into_inner())
}

fn eval_direct<'js, T: FromJs<'js>>(ctx: &Ctx<'js>, source: &str, filename: &str) -> rquickjs::Result<T> {
    let mut options = EvalOptions::default();
    options.strict = false;
    options.filename = Some(filename.to_string());
    ctx.eval_with_options(source, options)
}

fn eval_script_bytecode<'js, T: FromJs<'js>>(ctx: &Ctx<'js>, bytes: &[u8]) -> rquickjs::Result<T> {
    let raw = ctx.as_raw().as_ptr();
    // SAFETY: `bytes` was produced by `JS_WriteObject` with `JS_WRITE_OBJ_BYTECODE` in this process
    // and is valid for the duration of `JS_ReadObject`, which copies its contents (JS_READ_OBJ_ROM_DATA is 0).
    // `JS_EvalFunction` always consumes `obj` on both success and error.
    let val = unsafe {
        let obj = qjs::JS_ReadObject(raw, bytes.as_ptr(), bytes.len() as _, qjs::JS_READ_OBJ_BYTECODE as i32);
        if qjs::JS_IsException(obj) {
            return Err(if qjs::JS_HasException(raw) { rquickjs::Error::Exception } else { rquickjs::Error::Allocation });
        }
        let val = qjs::JS_EvalFunction(raw, obj);
        if qjs::JS_IsException(val) {
            return Err(rquickjs::Error::Exception);
        }
        Value::from_raw(ctx.clone(), val)
    };
    T::from_js(ctx, val)
}

fn bytecode_readable(bytes: &[u8]) -> bool {
    // QuickJS bytecode header: BC_VERSION (u8), checksum (u32), then unsigned LEB128 atom count.
    let Some(rest) = bytes.get(5..) else { return false };
    let mut atoms = 0u64;
    for (shift, &byte) in rest.iter().take(5).enumerate() {
        atoms |= u64::from(byte & 0x7f) << (shift * 7);
        if byte & 0x80 == 0 {
            return atoms <= MAX_BYTECODE_ATOMS;
        }
    }
    false
}

fn compile_and_eval_script<'js, T: FromJs<'js>>(
    ctx: &Ctx<'js>,
    source: &str,
    filename: &str,
) -> rquickjs::Result<(Option<Arc<[u8]>>, T)> {
    let c_src = CString::new(source).map_err(|_| Exception::throw_message(ctx, "Script contains interior NUL byte"))?;
    let c_file = CString::new(filename).map_err(|_| Exception::throw_message(ctx, "Filename contains interior NUL byte"))?;
    let raw = ctx.as_raw().as_ptr();
    let flags = (qjs::JS_EVAL_TYPE_GLOBAL | qjs::JS_EVAL_FLAG_COMPILE_ONLY) as i32;
    // SAFETY: `c_src` and `c_file` are NUL-terminated C strings valid across `JS_Eval`; `obj` is owned
    // by this frame until consumed by `JS_EvalFunction`; `buf` is copied before `js_free`; any pending
    // exception from optional serialization is consumed and freed before evaluating `obj`.
    let (bytecode, val) = unsafe {
        let obj = qjs::JS_Eval(raw, c_src.as_ptr(), source.len() as _, c_file.as_ptr(), flags);
        if qjs::JS_IsException(obj) {
            return Err(rquickjs::Error::Exception);
        }
        let mut len = 0;
        let buf = qjs::JS_WriteObject(raw, &mut len, obj, qjs::JS_WRITE_OBJ_BYTECODE as i32);
        let bytecode = if buf.is_null() || qjs::JS_HasException(raw) {
            drop(ctx.catch());
            None
        } else {
            let slice = std::slice::from_raw_parts(buf, len as usize);
            (slice.len() <= BYTECODE_CACHE_MAX_BYTES && bytecode_readable(slice)).then(|| Arc::<[u8]>::from(slice))
        };
        qjs::js_free(raw, buf.cast());
        let val = qjs::JS_EvalFunction(raw, obj);
        if qjs::JS_IsException(val) {
            return Err(rquickjs::Error::Exception);
        }
        (bytecode, Value::from_raw(ctx.clone(), val))
    };
    Ok((bytecode, T::from_js(ctx, val)?))
}

fn eval_static<'js, T: FromJs<'js>>(
    ctx: &Ctx<'js>,
    slot: &OnceLock<Arc<[u8]>>,
    source: &str,
    filename: &str,
) -> rquickjs::Result<T> {
    if let Some(bytes) = slot.get() {
        #[cfg(test)]
        BYTECODE_HITS.with(|hits| hits.borrow_mut().push(filename.to_string()));
        return eval_script_bytecode(ctx, bytes);
    }
    let (bytes, value) = compile_and_eval_script(ctx, source, filename)?;
    if let Some(bytes) = bytes {
        let _ = slot.set(bytes);
    }
    Ok(value)
}

fn eval_cheerio<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<Function<'js>> {
    #[cfg(test)]
    CHEERIO_LOADS.with(|n| n.set(n.get() + 1));
    eval_static(ctx, &CHEERIO_BYTECODE, CHEERIO_WRAPPED, "cheerio.js")
}

fn eval_cached<'js, T: FromJs<'js>>(ctx: &Ctx<'js>, source: &str, name: &str) -> rquickjs::Result<T> {
    if source.len() > BYTECODE_CACHE_MAX_BYTES {
        return eval_direct(ctx, source, name);
    }
    let key = CacheKey { name: name.to_string(), hash: source_hash(source) };
    let cached = cache().get(&key);
    if let Some(bytes) = cached {
        #[cfg(test)]
        BYTECODE_HITS.with(|hits| hits.borrow_mut().push(name.to_string()));
        return eval_script_bytecode(ctx, &bytes);
    }
    let (bytes, value) = compile_and_eval_script(ctx, source, name)?;
    if let Some(bytes) = bytes {
        cache().insert(key, bytes);
    }
    Ok(value)
}

/// Stable `sandbox:/<relative-path>` identifier for a file inside `root` so compiled CJS bytecode
/// is reusable across per-request temporary workspaces and relative dynamic `import()` resolves back into `root`.
fn sandbox_module_id(root: &Path, path: &Path) -> Option<String> {
    let rel = path.strip_prefix(root).ok()?;
    let rel = rel.to_string_lossy();
    (!rel.is_empty()).then(|| format!("sandbox:/{rel}"))
}

/// Where a script may read and write, and for how long it may run.
pub struct Sandbox {
    /// Nothing outside this directory is visible to the script.
    pub root: PathBuf,
    /// What `process.cwd()` returns and relative paths resolve against; inside `root`.
    pub cwd: PathBuf,
    pub timeout: Duration,
    /// Whether `http` and `https` may send requests.
    pub network: bool,
    /// Whether ambient Node shims (`fs`, `http`, `https`, `vm`, `ocr`, `units`) are exposed.
    /// Offline dataset assemblers set this to `false`.
    pub ambient: bool,
    /// Optional directory under `root` whose filesystem mutations are tracked in `Ran::mutated`.
    pub watch: Option<PathBuf>,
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

#[derive(Default, Debug)]
pub struct Ran {
    pub stdout: String,
    pub stderr: String,
    /// Whether any ambient filesystem mutation targeted `Sandbox::watch` (or removed an ancestor of it).
    pub mutated: bool,
}

#[derive(Clone)]
struct Watch {
    dir: PathBuf,
    out: Rc<RefCell<Ran>>,
}

impl Watch {
    fn note(watched: &Option<Self>, target: &Path, removing: bool) {
        let Some(watch) = watched else { return };
        // the deepest part that exists says where the call really lands
        let hit = target.ancestors().find_map(|part| Some((part, part.canonicalize().ok()?))).is_some_and(|(part, real)| {
            real.starts_with(&watch.dir) || (removing && part == target && watch.dir.starts_with(&real))
        });
        watch.out.borrow_mut().mutated |= hit;
    }
}

#[derive(Debug)]
pub struct Failed {
    /// The exit code: 1 for an uncaught error, -1 when stopped at the deadline or interrupted by a signal.
    pub code: i32,
    pub timed_out: bool,
    /// Byte boundary between script diagnostics and the exception appended to stderr.
    pub log_bytes: usize,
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

/// ES module names: built-ins by name, sandbox files by their physical path inside `root`.
/// Cached CJS wrappers compile with `sandbox:/<relative-path>` so relative dynamic `import()` resolves back into `root`.
struct FilesResolver {
    root: PathBuf,
}

struct FilesLoader {
    root: PathBuf,
    entry: Option<(String, String)>,
}

impl Resolver for FilesResolver {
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
        let real_base = match base.strip_prefix("sandbox:/") {
            Some(rel) => self.root.join(rel),
            None => PathBuf::from(base),
        };
        let from = real_base.parent().unwrap_or(&self.root);
        let wanted = from.join(name).to_string_lossy().into_owned();
        for candidate in [wanted.clone(), format!("{wanted}.js"), format!("{wanted}.mjs"), format!("{wanted}/index.js")] {
            if let Some(file) = inside(&self.root, &candidate).filter(|file| file.is_file()) {
                return Ok(file.to_string_lossy().into_owned());
            }
        }
        Err(Exception::throw_message(ctx, &format!("Cannot find module '{name}' imported from {base}")))
    }
}

impl Loader for FilesLoader {
    fn load<'js>(
        &mut self,
        ctx: &Ctx<'js>,
        name: &str,
        _attributes: Option<ImportAttributes<'js>>,
    ) -> rquickjs::Result<Module<'js, Declared>> {
        // ESM modules use `Module::declare` directly rather than `Module::load`: pinned QuickJS-ng
        // (`rquickjs-sys 0.14`) has a null-dereference on OOM in `JS_ReadModule` -> `js_free_module_def`
        // and resolves imported modules mid-deserialization, which breaks mixed circular graphs.
        if name.starts_with('/') {
            if let Some((entry_path, source)) = &self.entry {
                if entry_path == name {
                    return Module::declare(ctx.clone(), name, source.as_str());
                }
            }
            let path = reach(ctx, &self.root, "open", name)?;
            let source = std::fs::read_to_string(&path).map_err(|error| refuse(ctx, &error, "open", name))?;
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

/// Call one function of the source-unit API (`assets/units.js`) with these arguments.
/// The same code is what transform handlers get as `require('units')`.
pub fn units(name: &str, arguments: &serde_json::Value) -> Result<serde_json::Value, String> {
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
        fn load_cheerio<'js>(ctx: Ctx<'js>) -> rquickjs::Result<Object<'js>> {
            let runner = eval_cheerio(&ctx)?;
            let module = Object::new(ctx.clone())?;
            let exports = Object::new(ctx.clone())?;
            module.set("exports", exports.clone())?;
            runner.call::<_, ()>((module.clone(), exports))?;
            module.get("exports")
        }
        let load_cheerio = Function::new(ctx.clone(), load_cheerio).map_err(explain)?;
        let factory: Function = eval_static(&ctx, &UNITS_BYTECODE, UNITS, "units.js").map_err(explain)?;
        let api: Object = factory.call((load_cheerio,)).map_err(explain)?;
        let invoke: Function = eval_static(&ctx, &UNITS_CALL_BYTECODE, UNITS_CALL, "units_call.js").map_err(explain)?;
        let answer: String = invoke.call((api, name, arguments.to_string())).map_err(explain)?;
        serde_json::from_str(&answer).map_err(|error| error.to_string())
    })
}

/// Functions a caller offers to JavaScript: called with a name and JSON arguments, answering with JSON.
pub type Bridge<'a> = &'a mut dyn FnMut(&str, serde_json::Value) -> Result<serde_json::Value, String>;

/// Load the module at `file` and pass its exports and the bridge to the JavaScript function in `entry`.
pub fn run(file: &Path, entry: &str, sandbox: &Sandbox, bridge: Bridge<'_>) -> Result<Ran, Failed> {
    let out = Rc::new(RefCell::new(Ran::default()));
    let exit: Rc<Cell<Option<i32>>> = Rc::new(Cell::new(None));
    let unhandled: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
    let limit = Rc::new(Cell::new(Instant::now() + sandbox.timeout));
    let failed = |code: i32, timed_out: bool, text: String| {
        let mut out = out.borrow_mut();
        let log_bytes = out.stderr.len();
        if !text.is_empty() {
            out.stderr.push_str(&text);
            out.stderr.push('\n');
        }
        Failed { code, timed_out, log_bytes, stdout: std::mem::take(&mut out.stdout), stderr: std::mem::take(&mut out.stderr) }
    };
    let broken = |error: rquickjs::Error| failed(1, false, format!("JavaScript engine error: {error}"));
    let name = file.to_string_lossy().into_owned();
    let source = std::fs::read_to_string(file).map_err(|error| failed(1, false, format!("{name}: {error}")))?;
    let esm = module(&source);
    let (loader_entry, cjs_source) = if esm { (Some((name.clone(), source)), None) } else { (None, Some(source)) };
    let runtime = Runtime::new().map_err(broken)?;
    runtime.set_memory_limit(2 << 30);
    runtime.set_max_stack_size(8 << 20);
    let stop = limit.clone();
    runtime.set_interrupt_handler(Some(Box::new(move || crate::signal::interrupted() || Instant::now() > stop.get())));
    runtime.set_loader(
        FilesResolver { root: sandbox.root.clone() },
        FilesLoader { root: sandbox.root.clone(), entry: loader_entry },
    );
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
    let bridge: Rc<RefCell<Bridge<'_>>> = Rc::new(RefCell::new(bridge));
    let bridge: Rc<RefCell<Bridge<'static>>> = unsafe { std::mem::transmute(bridge) };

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
        let host = build(&ctx, sandbox, &out, &exit, &limit, &bridge, &name).map_err(|error| fail(thrown(&ctx, None, &error)))?;
        let entry_fn: Function = eval_cached(&ctx, entry, "entry.js").map_err(|error| fail(thrown(&ctx, Some(&host), &error)))?;
        let started = host
            .get::<_, Function>("invoke")
            .and_then(|invoke| invoke.call::<_, Promise>((name.as_str(), entry_fn, esm, cjs_source.as_deref())));
        let promise = match started {
            Ok(promise) => promise,
            Err(_) if exit.get() == Some(0) => return Ok(()),
            Err(error) => return Err(fail(thrown(&ctx, Some(&host), &error))),
        };
        // The event loop: promise jobs, then timers, until nothing is left to run.
        let timers: Function = host.get("timers").map_err(|error| fail(thrown(&ctx, Some(&host), &error)))?;
        loop {
            while ctx.execute_pending_job() {}
            if crate::signal::interrupted() {
                return Err(failed(-1, false, String::new()));
            }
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
            let nap = Duration::try_from_secs_f64(wait / 1000.0)
                .map_or(remaining, |delay| delay.min(remaining))
                .min(Duration::from_millis(20));
            std::thread::sleep(nap);
        }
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
    bridge: &Rc<RefCell<Bridge<'static>>>,
    entry: &str,
) -> rquickjs::Result<Object<'js>> {
    let host = Object::new(ctx.clone())?;
    host.set("cwd", sandbox.cwd.to_string_lossy().into_owned())?;
    host.set("entry", entry)?;
    host.set("ambient", sandbox.ambient)?;
    let started = Instant::now();
    let clock = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs_f64() * 1000.0;
    host.set("now", Function::new(ctx.clone(), move || clock + started.elapsed().as_secs_f64() * 1000.0)?)?;
    host.set("cheerio", Function::new(ctx.clone(), |ctx: Ctx<'js>| -> rquickjs::Result<Function<'js>> { eval_cheerio(&ctx) })?)?;
    host.set(
        "units",
        Function::new(ctx.clone(), |ctx: Ctx<'js>| -> rquickjs::Result<Function<'js>> {
            eval_static(&ctx, &UNITS_BYTECODE, UNITS, "units.js")
        })?,
    )?;
    host.set(
        "sha256",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, bytes: TypedArray<'js, u8>| {
            let digest = sha2::Sha256::digest(bytes_of(&bytes));
            TypedArray::<u8>::new_copy(ctx, digest.as_slice())
        })?,
    )?;
    let compile_root = sandbox.root.clone();
    host.set(
        "compile",
        Function::new(ctx.clone(), move |ctx: Ctx<'js>, body: String, file: String| -> rquickjs::Result<Function<'js>> {
            let logical = sandbox_module_id(&compile_root, Path::new(&file)).unwrap_or(file);
            // Pinned QuickJS-ng `JS_WriteArray`/`JS_ReadArray` reads `Array.prototype.raw` on tagged-template
            // arrays and omits non-writable `length` on reload. Skip caching user CJS scripts containing backticks.
            if body.contains('`') {
                return eval_direct(&ctx, &body, &logical);
            }
            eval_cached(&ctx, &body, &logical)
        })?,
    )?;
    host.set(
        "utf8Encode",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, text: String| TypedArray::<u8>::new_copy(ctx, text.as_bytes()))?,
    )?;
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    if sandbox.ambient {
        // Read the requested pages within the handler's current time limit.
        let stop = limit.clone();
        host.set(
            "ocr",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>, bytes: TypedArray<'js, u8>, first: Option<usize>| -> rquickjs::Result<String> {
                    let pages = crate::ocr::pages(bytes_of(&bytes), first, stop.get())
                        .map_err(|reason| Exception::throw_message(&ctx, &reason))?;
                    Ok(serde_json::Value::from(pages.into_iter().map(serde_json::Value::Object).collect::<Vec<_>>()).to_string())
                },
            )?,
        )?;
    }
    host.set(
        "base64Decode",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, text: String| -> rquickjs::Result<TypedArray<'js, u8>> {
            let bytes = cid::multibase::Base::Base64Pad
                .decode(&text)
                .map_err(|error| Exception::throw_message(&ctx, &format!("Invalid base64: {error}")))?;
            TypedArray::<u8>::new(ctx, bytes)
        })?,
    )?;
    host.set(
        "base64Encode",
        Function::new(ctx.clone(), |bytes: TypedArray<'js, u8>| cid::multibase::Base::Base64Pad.encode(bytes_of(&bytes)))?,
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
    if sandbox.ambient {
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
        host.set(
            "exists",
            Function::new(ctx.clone(), move |path: String| inside(&root, &path).is_some_and(|path| path.exists()))?,
        )?;
        let root = sandbox.root.clone();
        host.set(
            "isFile",
            Function::new(ctx.clone(), move |path: String| inside(&root, &path).is_some_and(|path| path.is_file()))?,
        )?;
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
                let bytes =
                    std::fs::read(reach(&ctx, &root, "open", &path)?).map_err(|error| refuse(&ctx, &error, "open", &path))?;
                Ok(String::from_utf8_lossy(&bytes).into_owned())
            })?,
        )?;
        let root = sandbox.root.clone();
        host.set(
            "readBytes",
            Function::new(ctx.clone(), move |ctx: Ctx<'js>, path: String| -> rquickjs::Result<TypedArray<'js, u8>> {
                let bytes =
                    std::fs::read(reach(&ctx, &root, "open", &path)?).map_err(|error| refuse(&ctx, &error, "open", &path))?;
                TypedArray::<u8>::new(ctx, bytes)
            })?,
        )?;
        let watch = sandbox
            .watch
            .as_deref()
            .map(|dir| Watch { dir: dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf()), out: out.clone() });
        let (root, watched) = (sandbox.root.clone(), watch.clone());
        host.set(
            "writeText",
            Function::new(ctx.clone(), move |ctx: Ctx<'js>, path: String, text: String| -> rquickjs::Result<()> {
                let file = reach(&ctx, &root, "open", &path)?;
                Watch::note(&watched, &file, false);
                std::fs::write(file, text).map_err(|error| refuse(&ctx, &error, "open", &path))
            })?,
        )?;
        let (root, watched) = (sandbox.root.clone(), watch.clone());
        host.set(
            "writeBytes",
            Function::new(ctx.clone(), move |ctx: Ctx<'js>, path: String, bytes: TypedArray<'js, u8>| -> rquickjs::Result<()> {
                let file = reach(&ctx, &root, "open", &path)?;
                Watch::note(&watched, &file, false);
                std::fs::write(file, bytes_of(&bytes)).map_err(|error| refuse(&ctx, &error, "open", &path))
            })?,
        )?;
        let (root, watched) = (sandbox.root.clone(), watch.clone());
        host.set(
            "mkdir",
            Function::new(ctx.clone(), move |ctx: Ctx<'js>, path: String, recursive: bool| -> rquickjs::Result<()> {
                let dir = reach(&ctx, &root, "mkdir", &path)?;
                Watch::note(&watched, &dir, false);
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
        let (root, watched) = (sandbox.root.clone(), watch);
        host.set(
            "remove",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>, path: String, recursive: bool, force: bool| -> rquickjs::Result<()> {
                    let target = reach(&ctx, &root, "unlink", &path)?;
                    Watch::note(&watched, &target, true);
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
                },
            )?,
        )?;
    }
    let offered = bridge.clone();
    host.set(
        "call",
        Function::new(ctx.clone(), move |ctx: Ctx<'js>, name: String, arguments: String| -> rquickjs::Result<String> {
            let arguments = serde_json::from_str(&arguments)
                .map_err(|error| Exception::throw_message(&ctx, &format!("Invalid bridge call arguments: {error}")))?;
            let mut bridge = offered.borrow_mut();
            bridge(&name, arguments).map(|answer| answer.to_string()).map_err(|reason| Exception::throw_message(&ctx, &reason))
        })?,
    )?;
    ctx.globals().set("__host", host.clone())?;
    let install: Function = eval_static(ctx, &NODE_BYTECODE, NODE, "node.js")?;
    install.call::<_, ()>((host.clone(),))?;
    Ok(host)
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

#[cfg(test)]
thread_local! {
    static CHEERIO_LOADS: Cell<usize> = const { Cell::new(0) };
    static BYTECODE_HITS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_files(files: &[(&str, &str)], entry: &str) -> Result<serde_json::Value, Failed> {
        let dir = tempfile::tempdir().unwrap();
        let hdir = dir.path().join("handler");
        std::fs::create_dir_all(&hdir).unwrap();
        for (name, body) in files {
            std::fs::write(hdir.join(name), body).unwrap();
        }
        let sandbox = Sandbox {
            root: dir.path().to_path_buf(),
            cwd: hdir.clone(),
            timeout: Duration::from_secs(10),
            network: false,
            ambient: true,
            watch: None,
        };
        let mut got = serde_json::Value::Null;
        let mut bridge = |_name: &str, args: serde_json::Value| {
            got = args[0].clone();
            Ok(serde_json::Value::Null)
        };
        run(&hdir.join("handler.js"), entry, &sandbox, &mut bridge)?;
        Ok(got)
    }

    #[test]
    fn pure_json_handler_and_units_never_load_cheerio_and_html_learns_once() {
        let before = CHEERIO_LOADS.with(Cell::get);
        let entry = "(async (mod) => mod.handler())";
        let json_source = r#"
import * as cheerio from 'cheerio';
import units from 'units';
export async function handler() {
  const page = units.page('{"zoning":"R-1","lot":{"sqft":5000}}');
  if (page.kind !== 'json' || page.units.length !== 2) throw new Error('bad json units');
  const paths = units.withinJson({ zoning: 'R-1' }, ['zoning']);
  if (paths[0] !== '$.zoning') throw new Error('bad withinJson');
  const esm = Object.getOwnPropertyDescriptor(cheerio.default, '__esModule');
  if (!esm || esm.value !== true || esm.enumerable || esm.writable || esm.configurable) {
    throw new Error('bad __esModule descriptor');
  }
  for (const key of ['contains', 'load', 'merge']) {
    const desc = Object.getOwnPropertyDescriptor(cheerio.default, key);
    if (!desc || !desc.get || desc.set || !desc.enumerable || desc.configurable) {
      throw new Error(`bad cheerio.${key} descriptor`);
    }
    if (typeof cheerio[key] !== 'function' || cheerio[key].length !== 2) {
      throw new Error(`bad cheerio.${key} arity`);
    }
  }
  let threw = false;
  try { cheerio.default.load = () => 'hijacked'; } catch { threw = true; }
  if (!threw) throw new Error('cheerio.load must not be writable');
}
"#;
        run_files(&[("handler.js", json_source)], entry).unwrap();
        let stripped = units("strip", &serde_json::json!([r#"{"zoning":"R-1"}"#, []])).unwrap();
        assert_eq!(stripped["kind"], "json");
        assert_eq!(CHEERIO_LOADS.with(Cell::get) - before, 0, "pure JSON handler and units must never load cheerio.js");

        // HTML handler loads cheerio once even when both units.page and cheerio.load run,
        // and returned Cheerio APIs preserve function identity with the module exports.
        let html_source = r#"
import * as cheerio from 'cheerio';
import units from 'units';
export async function handler() {
  const page = units.page('<div id="x">hello</div>');
  if (page.kind !== 'html' || page.units[0].value !== 'hello') throw new Error('bad html units');
  const $ = cheerio.load('<p id="a">ok</p>');
  if ($('#a').text() !== 'ok') throw new Error('bad cheerio.load');
  if ($.load !== cheerio.load || $.contains !== cheerio.contains || $.merge !== cheerio.merge) {
    throw new Error('cheerio API function identity mismatch');
  }
  const $ctor = new cheerio.load('<p id="n">ctor</p>');
  if ($ctor('#n').text() !== 'ctor') throw new Error('cheerio.load must stay constructible');
}
"#;
        run_files(&[("handler.js", html_source)], entry).unwrap();
        assert_eq!(CHEERIO_LOADS.with(Cell::get) - before, 1, "HTML handler should load cheerio.js once");

        // Standalone js::units('learn', ...) across multiple HTML samples must also initialize cheerio only once.
        let before_learn = CHEERIO_LOADS.with(Cell::get);
        let learned = units(
            "learn",
            &serde_json::json!([["<p>shared</p><b>1</b>", "<p>shared</p><b>2</b>", "<p>shared</p><b>3</b>"], null]),
        )
        .unwrap();
        assert_eq!(learned["kind"], "html");
        assert_eq!(CHEERIO_LOADS.with(Cell::get) - before_learn, 1, "units.learn across 3 HTML samples must load cheerio once");
    }

    #[test]
    fn repeated_runs_reuse_script_bytecode_support_cjs_dynamic_import_and_circular_esm() {
        let entry =
            "(async (mod, call) => { const fn = mod.handler || (mod.default && mod.default.handler); call('out', await fn()); })";
        let take_hits = || BYTECODE_HITS.with(|h| std::mem::take(&mut *h.borrow_mut()));

        // CJS handler with sibling require + relative dynamic ESM import across separate temp workspaces.
        let cjs_files = &[
            ("helper.js", "exports.tag = (v) => 'cjs:' + v;"),
            ("sibling.mjs", "export const suffix = (v) => v + '!';"),
            (
                "handler.js",
                "const { tag } = require('./helper');\n\
                 const cheerio = require('cheerio');\n\
                 exports.handler = async () => {\n\
                   const { suffix } = await import('./sibling.mjs');\n\
                   const $ = cheerio.load('<b>ok</b>');\n\
                   return suffix(tag($('b').text()));\n\
                 };",
            ),
        ];
        assert_eq!(run_files(cjs_files, entry).unwrap(), serde_json::json!("cjs:ok!"));
        take_hits();
        assert_eq!(run_files(cjs_files, entry).unwrap(), serde_json::json!("cjs:ok!"));
        let hits = take_hits();
        for expected in ["node.js", "entry.js", "sandbox:/handler/handler.js", "sandbox:/handler/helper.js", "cheerio.js"] {
            assert!(hits.iter().any(|name| name == expected), "expected cache hit for {expected}, got {hits:?}");
        }

        // Edited CJS content in a fresh workspace must NOT serve stale bytecode.
        let cjs_v2 = &[
            ("helper.js", "exports.tag = (v) => 'cjs-v2:' + v;"),
            ("sibling.mjs", "export const suffix = (v) => v + '?';"),
            (
                "handler.js",
                "const { tag } = require('./helper');\n\
                 exports.handler = async () => (await import('./sibling.mjs')).suffix(tag('yes'));",
            ),
        ];
        assert_eq!(run_files(cjs_v2, entry).unwrap(), serde_json::json!("cjs-v2:yes?"));

        // Circular ESM graph: entry imports h1 and h2, h1 imports entry; editing h1 independently still works.
        let circular_v1 = &[
            ("h1.js", "import { base } from './handler.js'; export const f1 = () => base + ':h1-v1';"),
            ("h2.js", "export const f2 = () => 'h2';"),
            (
                "handler.js",
                "import { f1 } from './h1.js';\nimport { f2 } from './h2.js';\nexport const base = 'root';\nexport async function handler() { return f1() + '+' + f2(); }",
            ),
        ];
        assert_eq!(run_files(circular_v1, entry).unwrap(), serde_json::json!("root:h1-v1+h2"));
        let circular_v2 = &[
            ("h1.js", "import { base } from './handler.js'; export const f1 = () => base + ':h1-v2';"),
            circular_v1[1],
            circular_v1[2],
        ];
        assert_eq!(run_files(circular_v2, entry).unwrap(), serde_json::json!("root:h1-v2+h2"));
    }

    #[test]
    fn bytecode_cache_bounds_entries_and_bytes_with_lru_eviction() {
        let mut cache = BytecodeCache::default();
        let make_key = |i: usize| CacheKey { name: format!("s{i}.js"), hash: source_hash(&format!("src-{i}")) };
        let hot = make_key(0);
        cache.insert(hot.clone(), Arc::from(vec![1u8; 64]));
        for i in 1..BYTECODE_CACHE_LIMIT {
            cache.insert(make_key(i), Arc::from(vec![1u8; 64]));
        }
        // Touch `hot` so key 1 becomes the least recently used.
        assert!(cache.get(&hot).is_some());
        cache.insert(make_key(BYTECODE_CACHE_LIMIT), Arc::from(vec![1u8; 64]));
        assert_eq!(cache.entries.len(), BYTECODE_CACHE_LIMIT);
        assert!(cache.get(&hot).is_some(), "hot entry should survive LRU eviction");
        assert!(cache.get(&make_key(1)).is_none(), "coldest entry should be evicted");

        // Oversized entry is never cached and does not wipe existing entries.
        let before = cache.entries.len();
        cache.insert(make_key(9999), Arc::from(vec![0u8; BYTECODE_CACHE_MAX_BYTES + 1]));
        assert_eq!(cache.entries.len(), before);
        assert!(cache.total_bytes <= BYTECODE_CACHE_MAX_BYTES);

        // Cumulative byte-limit eviction: inserting three ~12 MiB entries evicts the oldest so total <= 32 MiB.
        let mut byte_cache = BytecodeCache::default();
        let chunk = BYTECODE_CACHE_MAX_BYTES / 3 + 1024;
        for i in 0..3 {
            byte_cache.insert(make_key(10_000 + i), Arc::from(vec![i as u8; chunk]));
        }
        assert!(byte_cache.total_bytes <= BYTECODE_CACHE_MAX_BYTES);
        assert_eq!(byte_cache.entries.len(), 2);
        assert!(byte_cache.get(&make_key(10_000)).is_none(), "oldest entry evicted by byte cap");
        assert!(byte_cache.get(&make_key(10_001)).is_some());
        assert!(byte_cache.get(&make_key(10_002)).is_some());
    }

    #[test]
    fn bytecode_header_check_rejects_unreasonable_atom_counts() {
        let header = |atoms: u32| {
            let mut buf = vec![0u8; 5];
            crate::car::leb(u64::from(atoms), &mut buf);
            buf
        };
        assert!(!bytecode_readable(&[0; 4]));
        assert!(bytecode_readable(&header(0)));
        assert!(bytecode_readable(&header(MAX_BYTECODE_ATOMS as u32)));
        assert!(!bytecode_readable(&header(MAX_BYTECODE_ATOMS as u32 + 1)));
        assert!(!bytecode_readable(&[0, 0, 0, 0, 0, 0x80, 0x80, 0x80, 0x80, 0x80]));

        // Verify the header layout matches real QuickJS-serialized bytecode.
        let rt = Runtime::new().unwrap();
        let ctx = Context::full(&rt).unwrap();
        ctx.with(|ctx| {
            let (bytes, _): (Option<Arc<[u8]>>, Object) = compile_and_eval_script(&ctx, "({ a: 1, b: 2 })", "t.js").unwrap();
            let bytes = bytes.expect("small script should serialize");
            assert!(bytecode_readable(&bytes));
            assert!(bytes[5] >= 2 && bytes[5] < 0x80, "expected small atom count at byte 5, got {}", bytes[5]);
        });
    }

    #[test]
    fn serialization_oom_still_evaluates_script_and_deserialization_oom_returns_error() {
        // Build a script whose nested function source makes serialized bytecode significantly larger than compile headroom.
        let body: String =
            (0..256).map(|i| format!("function f{i}() {{ return '{pad}_{i}'; }}\n", pad = "x".repeat(256))).collect();
        let script = format!("(function () {{ {body} return f0().length; }})()");

        // First measure serialized bytecode size and baseline memory usage.
        let (baseline_bytes, serialized) = {
            let rt = Runtime::new().unwrap();
            let ctx = Context::full(&rt).unwrap();
            let before = rt.memory_usage().malloc_size as usize;
            let bytes = ctx.with(|ctx| {
                let (bytes, n): (Option<Arc<[u8]>>, i32) = compile_and_eval_script(&ctx, &script, "big.js").unwrap();
                assert_eq!(n, 258);
                bytes.expect("unconstrained script should serialize")
            });
            (before, bytes)
        };

        // Sweep tight memory limits until we hit the window where compilation succeeds, serialization fails (returns None),
        // and evaluation STILL succeeds without error or pending exception!
        let mut observed_fallback = false;
        let mut limit = baseline_bytes + 64 * 1024;
        while limit < baseline_bytes + serialized.len() * 6 {
            let rt = Runtime::new().unwrap();
            let ctx = Context::full(&rt).unwrap();
            rt.set_memory_limit(limit);
            let res: rquickjs::Result<(Option<Arc<[u8]>>, i32)> = ctx.with(|ctx| {
                let out = compile_and_eval_script(&ctx, &script, "big.js");
                if matches!(out, Ok((None, 258))) {
                    // SAFETY: `ctx.as_raw()` is valid for the duration of `ctx.with`.
                    assert!(
                        unsafe { !qjs::JS_HasException(ctx.as_raw().as_ptr()) },
                        "serialization fallback must clear pending exception"
                    );
                }
                out
            });
            if let Ok((None, 258)) = res {
                observed_fallback = true;
                break;
            }
            limit += 16 * 1024;
        }
        assert!(observed_fallback, "expected serialization OOM fallback to evaluate compiled script without caching");

        // Deserialization under an impossibly tight memory limit must return Err cleanly (never panic or leave UB).
        let rt = Runtime::new().unwrap();
        let ctx = Context::full(&rt).unwrap();
        let used = rt.memory_usage().malloc_size as usize;
        rt.set_memory_limit(used + 256);
        let err = ctx.with(|ctx| eval_script_bytecode::<i32>(&ctx, &serialized)).unwrap_err();
        assert!(matches!(err, rquickjs::Error::Exception | rquickjs::Error::Allocation), "unexpected error: {err:?}");
    }
}
