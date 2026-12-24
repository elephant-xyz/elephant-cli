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
use rquickjs::{Context, Ctx, Exception, Function, Module, Object, Promise, Runtime, TypedArray, Value};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

const NODE: &str = include_str!("node.js");
/// cheerio 1.1.2 (MIT), its browser build bundled into one CommonJS file by `scripts/bundle-cheerio.sh`.
const CHEERIO: &str = include_str!("../../assets/cheerio.js");
/// Source units and their canonical paths (`docs/source-units.md`): one function expression, called with cheerio.
const UNITS: &str = include_str!("../../assets/units.js");

const MAX_MEMFS_BYTES: usize = 1 << 30;
const MAX_MEMFS_ENTRIES: usize = 131_072;
const MAX_PATH_BYTES: usize = 4096;
const MAX_PATH_DEPTH: usize = 64;

fn now_ms() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs_f64() * 1000.0
}

fn check_nul(rel: &str) -> std::io::Result<()> {
    if rel.as_bytes().contains(&0) {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "path contains NUL byte"));
    }
    Ok(())
}

fn check_path(rel: &str) -> std::io::Result<()> {
    check_nul(rel)?;
    if rel.len() > MAX_PATH_BYTES || (!rel.is_empty() && rel.split('/').count() > MAX_PATH_DEPTH) {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "in-memory path exceeds depth or length limit"));
    }
    Ok(())
}

/// Case-sensitive POSIX in-memory sandbox filesystem rooted at `Sandbox::root`,
/// keyed by normalized relative paths (`""` for root, `"data/property.json"` for files).
pub struct MemFs {
    dirs: BTreeMap<String, f64>,
    files: BTreeMap<String, (Vec<u8>, f64)>,
    bytes: usize,
}

impl MemFs {
    pub fn new() -> Self {
        Self { dirs: BTreeMap::from([(String::new(), now_ms())]), files: BTreeMap::new(), bytes: 0 }
    }

    /// Remaining file-byte capacity under `MAX_MEMFS_BYTES`.
    pub fn remaining_bytes(&self) -> u64 {
        MAX_MEMFS_BYTES.saturating_sub(self.bytes) as u64
    }

    fn has_file_ancestor(&self, rel: &str) -> bool {
        let mut end = rel.len();
        while let Some(slash) = rel[..end].rfind('/') {
            if self.files.contains_key(&rel[..slash]) {
                return true;
            }
            end = slash;
        }
        false
    }

    fn require_parent(&self, rel: &str) -> std::io::Result<()> {
        if self.has_file_ancestor(rel) {
            return Err(std::io::ErrorKind::NotADirectory.into());
        }
        let parent = rel.rsplit_once('/').map_or("", |(parent, _)| parent);
        if !self.dirs.contains_key(parent) {
            return Err(std::io::ErrorKind::NotFound.into());
        }
        Ok(())
    }

    fn touch_parent(&mut self, rel: &str, now: f64) {
        if !rel.is_empty() {
            let parent = rel.rsplit_once('/').map_or("", |(parent, _)| parent);
            if let Some(mtime) = self.dirs.get_mut(parent) {
                *mtime = now;
            }
        }
    }

    fn missing(&self, rel: &str) -> std::io::Error {
        let kind = if self.has_file_ancestor(rel) { std::io::ErrorKind::NotADirectory } else { std::io::ErrorKind::NotFound };
        kind.into()
    }

    pub fn exists(&self, rel: &str) -> bool {
        self.files.contains_key(rel) || self.dirs.contains_key(rel)
    }

    pub fn is_file(&self, rel: &str) -> bool {
        self.files.contains_key(rel)
    }

    pub fn stat(&self, rel: &str) -> std::io::Result<(bool, u64, f64)> {
        check_nul(rel)?;
        if let Some(&mtime) = self.dirs.get(rel) {
            return Ok((true, 0, mtime));
        }
        self.files.get(rel).map(|(bytes, mtime)| (false, bytes.len() as u64, *mtime)).ok_or_else(|| self.missing(rel))
    }

    pub fn read(&self, rel: &str) -> std::io::Result<&[u8]> {
        check_nul(rel)?;
        if let Some((bytes, _)) = self.files.get(rel) {
            return Ok(bytes.as_slice());
        }
        if self.dirs.contains_key(rel) {
            return Err(std::io::ErrorKind::IsADirectory.into());
        }
        Err(self.missing(rel))
    }

    pub fn write(&mut self, rel: &str, bytes: Vec<u8>) -> std::io::Result<()> {
        check_path(rel)?;
        if rel.is_empty() || self.dirs.contains_key(rel) {
            return Err(std::io::ErrorKind::IsADirectory.into());
        }
        self.require_parent(rel)?;
        let existed = self.files.contains_key(rel);
        let prev = self.files.get(rel).map_or(0, |(existing, _)| existing.len());
        let added = usize::from(!existed);
        let Some(next_bytes) = self.bytes.saturating_sub(prev).checked_add(bytes.len()).filter(|&n| n <= MAX_MEMFS_BYTES) else {
            return Err(std::io::Error::new(std::io::ErrorKind::OutOfMemory, "in-memory workspace byte limit exceeded"));
        };
        if self.files.len() + self.dirs.len() + added > MAX_MEMFS_ENTRIES {
            return Err(std::io::Error::new(std::io::ErrorKind::OutOfMemory, "in-memory workspace entry limit exceeded"));
        }
        let now = now_ms();
        self.bytes = next_bytes;
        self.files.insert(rel.to_string(), (bytes, now));
        if !existed {
            self.touch_parent(rel, now);
        }
        Ok(())
    }

    pub fn mkdir(&mut self, rel: &str, recursive: bool) -> std::io::Result<()> {
        check_path(rel)?;
        let now = now_ms();
        if rel.is_empty() {
            return if recursive {
                self.dirs.entry(String::new()).or_insert(now);
                Ok(())
            } else {
                Err(std::io::ErrorKind::AlreadyExists.into())
            };
        }
        if !recursive {
            if self.dirs.contains_key(rel) || self.files.contains_key(rel) {
                return Err(std::io::ErrorKind::AlreadyExists.into());
            }
            self.require_parent(rel)?;
            if self.files.len() + self.dirs.len() + 1 > MAX_MEMFS_ENTRIES {
                return Err(std::io::Error::new(std::io::ErrorKind::OutOfMemory, "in-memory workspace entry limit exceeded"));
            }
            self.dirs.insert(rel.to_string(), now);
            self.touch_parent(rel, now);
            return Ok(());
        }
        if !self.dirs.contains_key("") {
            return Err(std::io::ErrorKind::NotFound.into());
        }
        let mut cur = String::new();
        for part in rel.split('/') {
            if !cur.is_empty() {
                cur.push('/');
            }
            cur.push_str(part);
            if self.files.contains_key(&cur) {
                let kind = if cur == rel { std::io::ErrorKind::AlreadyExists } else { std::io::ErrorKind::NotADirectory };
                return Err(kind.into());
            }
            if !self.dirs.contains_key(&cur) {
                if self.files.len() + self.dirs.len() + 1 > MAX_MEMFS_ENTRIES {
                    return Err(std::io::Error::new(std::io::ErrorKind::OutOfMemory, "in-memory workspace entry limit exceeded"));
                }
                self.dirs.insert(cur.clone(), now);
                self.touch_parent(&cur, now);
            }
        }
        Ok(())
    }

    pub fn list(&self, rel: &str) -> std::io::Result<Vec<String>> {
        check_nul(rel)?;
        if self.files.contains_key(rel) || self.has_file_ancestor(rel) {
            return Err(std::io::ErrorKind::NotADirectory.into());
        }
        if !self.dirs.contains_key(rel) {
            return Err(std::io::ErrorKind::NotFound.into());
        }
        let prefix = if rel.is_empty() { String::new() } else { format!("{rel}/") };
        let mut names = BTreeSet::new();
        for key in self
            .dirs
            .range(prefix.clone()..)
            .take_while(|(k, _)| k.starts_with(&prefix))
            .map(|(k, _)| k)
            .chain(self.files.range(prefix.clone()..).take_while(|(k, _)| k.starts_with(&prefix)).map(|(k, _)| k))
        {
            let rest = &key[prefix.len()..];
            if !rest.is_empty() && !rest.contains('/') {
                names.insert(rest.to_string());
            }
        }
        Ok(names.into_iter().collect())
    }

    pub fn remove(&mut self, rel: &str, recursive: bool, force: bool) -> std::io::Result<()> {
        check_nul(rel)?;
        if let Some((bytes, _)) = self.files.remove(rel) {
            self.bytes = self.bytes.saturating_sub(bytes.len());
            self.touch_parent(rel, now_ms());
            return Ok(());
        }
        if self.dirs.contains_key(rel) {
            if !recursive {
                let empty = if rel.is_empty() {
                    self.files.is_empty() && self.dirs.len() <= 1
                } else {
                    let prefix = format!("{rel}/");
                    !self.files.range(prefix.clone()..).next().is_some_and(|(k, _)| k.starts_with(&prefix))
                        && !self.dirs.range(prefix.clone()..).next().is_some_and(|(k, _)| k.starts_with(&prefix))
                };
                if !empty {
                    return Err(std::io::ErrorKind::DirectoryNotEmpty.into());
                }
                self.dirs.remove(rel);
                self.touch_parent(rel, now_ms());
                return Ok(());
            }
            if rel.is_empty() {
                self.dirs.clear();
                self.files.clear();
                self.bytes = 0;
                return Ok(());
            }
            let prefix = format!("{rel}/");
            self.dirs.remove(rel);
            self.dirs.retain(|k, _| !k.starts_with(&prefix));
            let removed_bytes = &mut self.bytes;
            self.files.retain(|k, (bytes, _)| {
                if k.starts_with(&prefix) {
                    *removed_bytes = removed_bytes.saturating_sub(bytes.len());
                    false
                } else {
                    true
                }
            });
            self.touch_parent(rel, now_ms());
            return Ok(());
        }
        if self.has_file_ancestor(rel) {
            return Err(std::io::ErrorKind::NotADirectory.into());
        }
        if force {
            Ok(())
        } else {
            Err(std::io::ErrorKind::NotFound.into())
        }
    }

    /// Names of regular files directly in `dir/` (sorted by byte order).
    pub fn direct_file_names(&self, dir: &str) -> Vec<String> {
        let prefix = format!("{dir}/");
        self.files
            .range(prefix.clone()..)
            .take_while(|(k, _)| k.starts_with(&prefix))
            .filter_map(|(k, _)| {
                let rest = &k[prefix.len()..];
                (!rest.contains('/')).then(|| rest.to_string())
            })
            .collect()
    }

    /// Consume this filesystem and return regular files directly in `dir/` (sorted by name).
    pub fn into_direct_files(self, dir: &str) -> BTreeMap<String, Vec<u8>> {
        let prefix = format!("{dir}/");
        self.files
            .into_iter()
            .filter_map(|(k, (bytes, _))| {
                let rest = k.strip_prefix(&prefix)?;
                (!rest.contains('/')).then(|| (rest.to_string(), bytes))
            })
            .collect()
    }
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
    /// Optional in-memory filesystem backing `root` instead of the host disk.
    pub mem: Option<Rc<RefCell<MemFs>>>,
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
    in_memory: bool,
    out: Rc<RefCell<Ran>>,
}

impl Watch {
    fn note(watched: &Option<Self>, target: &Path, removing: bool) {
        let Some(watch) = watched else { return };
        let hit = if watch.in_memory {
            target.starts_with(&watch.dir) || (removing && watch.dir.starts_with(target))
        } else {
            // the deepest part that exists says where the call really lands
            target.ancestors().find_map(|part| Some((part, part.canonicalize().ok()?))).is_some_and(|(part, real)| {
                real.starts_with(&watch.dir) || (removing && part == target && watch.dir.starts_with(&real))
            })
        };
        watch.out.borrow_mut().mutated |= hit;
    }
}

/// Filesystem backend for a sandbox: either the host disk under `root`, or an in-memory `MemFs`.
#[derive(Clone)]
struct Fs {
    root: PathBuf,
    mem: Option<Rc<RefCell<MemFs>>>,
}

impl Fs {
    fn rel(&self, path: &Path) -> std::io::Result<String> {
        let stripped = path.strip_prefix(&self.root).map_err(|_| std::io::Error::from(std::io::ErrorKind::PermissionDenied))?;
        Ok(stripped.to_string_lossy().into_owned())
    }

    fn exists(&self, path: &Path) -> bool {
        match &self.mem {
            Some(mem) => self.rel(path).is_ok_and(|rel| mem.borrow().exists(&rel)),
            None => path.exists(),
        }
    }

    fn is_file(&self, path: &Path) -> bool {
        match &self.mem {
            Some(mem) => self.rel(path).is_ok_and(|rel| mem.borrow().is_file(&rel)),
            None => path.is_file(),
        }
    }

    fn stat(&self, path: &Path) -> std::io::Result<(bool, u64, f64)> {
        match &self.mem {
            Some(mem) => mem.borrow().stat(&self.rel(path)?),
            None => {
                let found = std::fs::metadata(path)?;
                let changed = found.modified().ok().and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok());
                Ok((found.is_dir(), found.len(), changed.unwrap_or_default().as_secs_f64() * 1000.0))
            }
        }
    }

    fn read(&self, path: &Path) -> std::io::Result<Vec<u8>> {
        match &self.mem {
            Some(mem) => Ok(mem.borrow().read(&self.rel(path)?)?.to_vec()),
            None => std::fs::read(path),
        }
    }

    fn read_string(&self, path: &Path) -> std::io::Result<String> {
        String::from_utf8(self.read(path)?).map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))
    }

    fn write(&self, path: &Path, bytes: Vec<u8>) -> std::io::Result<()> {
        match &self.mem {
            Some(mem) => mem.borrow_mut().write(&self.rel(path)?, bytes),
            None => std::fs::write(path, bytes),
        }
    }

    fn mkdir(&self, path: &Path, recursive: bool) -> std::io::Result<()> {
        match &self.mem {
            Some(mem) => mem.borrow_mut().mkdir(&self.rel(path)?, recursive),
            None if recursive => std::fs::create_dir_all(path),
            None => std::fs::create_dir(path),
        }
    }

    fn list(&self, path: &Path) -> std::io::Result<Vec<String>> {
        match &self.mem {
            Some(mem) => mem.borrow().list(&self.rel(path)?),
            None => {
                let mut names: Vec<String> =
                    std::fs::read_dir(path)?.flatten().map(|entry| entry.file_name().to_string_lossy().into_owned()).collect();
                names.sort();
                Ok(names)
            }
        }
    }

    fn remove(&self, path: &Path, recursive: bool, force: bool) -> std::io::Result<()> {
        match &self.mem {
            Some(mem) => mem.borrow_mut().remove(&self.rel(path)?, recursive, force),
            None => {
                let removed = match (path.is_dir(), recursive) {
                    (true, true) => std::fs::remove_dir_all(path),
                    (true, false) => std::fs::remove_dir(path),
                    _ => std::fs::remove_file(path),
                };
                match removed {
                    Err(error) if force && error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                    other => other,
                }
            }
        }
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
        Kind::InvalidInput => ("EINVAL", "invalid argument"),
        Kind::OutOfMemory => ("ENOMEM", "cannot allocate memory"),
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
impl Resolver for Fs {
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
            if let Some(file) = inside(&self.root, &candidate).filter(|file| self.is_file(file)) {
                return Ok(file.to_string_lossy().into_owned());
            }
        }
        Err(Exception::throw_message(ctx, &format!("Cannot find module '{name}' imported from {base}")))
    }
}

impl Loader for Fs {
    fn load<'js>(
        &mut self,
        ctx: &Ctx<'js>,
        name: &str,
        _attributes: Option<ImportAttributes<'js>>,
    ) -> rquickjs::Result<Module<'js, Declared>> {
        if name.starts_with('/') {
            let path = reach(ctx, &self.root, "open", name)?;
            let source = self.read_string(&path).map_err(|error| refuse(ctx, &error, "open", name))?;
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

/// The prelude that defines `cheerio` for `compute`.
fn with_cheerio() -> String {
    format!("const module = {{ exports: {{}} }}; (function (module, exports) {{ {CHEERIO}\n }})(module, module.exports); const cheerio = module.exports;")
}

/// Call one function of the source-unit API (`assets/units.js`) with these arguments.
/// The same code is what transform handlers get as `require('units')`.
pub fn units(name: &str, arguments: &serde_json::Value) -> Result<serde_json::Value, String> {
    let prelude = format!("{} const units = ({UNITS})(cheerio);", with_cheerio());
    compute(&prelude, &format!("(args) => units.{name}(...args)"), arguments)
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
    let runtime = Runtime::new().map_err(broken)?;
    runtime.set_memory_limit(2 << 30);
    runtime.set_max_stack_size(8 << 20);
    let stop = limit.clone();
    runtime.set_interrupt_handler(Some(Box::new(move || crate::signal::interrupted() || Instant::now() > stop.get())));
    let fs = Fs { root: sandbox.root.clone(), mem: sandbox.mem.clone() };
    runtime.set_loader(fs.clone(), fs.clone());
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
        let name = file.to_string_lossy();
        let host =
            build(&ctx, sandbox, &fs, &out, &exit, &limit, &bridge, &name).map_err(|error| fail(thrown(&ctx, None, &error)))?;
        let source = fs.read_string(file).map_err(|error| failed(1, false, format!("{name}: {error}")))?;
        let started = host
            .get::<_, Function>("invoke")
            .and_then(|invoke| invoke.call::<_, Promise>((name.as_ref(), entry, module(&source))));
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
#[allow(clippy::too_many_arguments)]
fn build<'js>(
    ctx: &Ctx<'js>,
    sandbox: &Sandbox,
    fs: &Fs,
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
    host.set("cheerio", Function::new(ctx.clone(), || CHEERIO)?)?;
    host.set("units", Function::new(ctx.clone(), || UNITS)?)?;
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
        let store = fs.clone();
        host.set(
            "exists",
            Function::new(ctx.clone(), move |path: String| inside(&store.root, &path).is_some_and(|path| store.exists(&path)))?,
        )?;
        let store = fs.clone();
        host.set(
            "isFile",
            Function::new(ctx.clone(), move |path: String| inside(&store.root, &path).is_some_and(|path| store.is_file(&path)))?,
        )?;
        let store = fs.clone();
        host.set(
            "stat",
            Function::new(ctx.clone(), move |ctx: Ctx<'js>, path: String| -> rquickjs::Result<Object<'js>> {
                let target = reach(&ctx, &store.root, "stat", &path)?;
                let (is_dir, size, mtime) = store.stat(&target).map_err(|error| refuse(&ctx, &error, "stat", &path))?;
                let info = Object::new(ctx.clone())?;
                info.set("kind", if is_dir { "dir" } else { "file" })?;
                info.set("size", size as f64)?;
                info.set("mtime", mtime)?;
                Ok(info)
            })?,
        )?;
        let store = fs.clone();
        host.set(
            "readText",
            Function::new(ctx.clone(), move |ctx: Ctx<'js>, path: String| -> rquickjs::Result<String> {
                let target = reach(&ctx, &store.root, "open", &path)?;
                let bytes = store.read(&target).map_err(|error| refuse(&ctx, &error, "open", &path))?;
                Ok(String::from_utf8_lossy(&bytes).into_owned())
            })?,
        )?;
        let store = fs.clone();
        host.set(
            "readBytes",
            Function::new(ctx.clone(), move |ctx: Ctx<'js>, path: String| -> rquickjs::Result<TypedArray<'js, u8>> {
                let target = reach(&ctx, &store.root, "open", &path)?;
                let bytes = store.read(&target).map_err(|error| refuse(&ctx, &error, "open", &path))?;
                TypedArray::<u8>::new(ctx, bytes)
            })?,
        )?;
        let in_memory = fs.mem.is_some();
        let watch = sandbox.watch.as_deref().map(|dir| Watch {
            dir: if in_memory { dir.to_path_buf() } else { dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf()) },
            in_memory,
            out: out.clone(),
        });
        let (store, watched) = (fs.clone(), watch.clone());
        host.set(
            "writeText",
            Function::new(ctx.clone(), move |ctx: Ctx<'js>, path: String, text: String| -> rquickjs::Result<()> {
                let file = reach(&ctx, &store.root, "open", &path)?;
                Watch::note(&watched, &file, false);
                store.write(&file, text.into_bytes()).map_err(|error| refuse(&ctx, &error, "open", &path))
            })?,
        )?;
        let (store, watched) = (fs.clone(), watch.clone());
        host.set(
            "writeBytes",
            Function::new(ctx.clone(), move |ctx: Ctx<'js>, path: String, bytes: TypedArray<'js, u8>| -> rquickjs::Result<()> {
                let file = reach(&ctx, &store.root, "open", &path)?;
                Watch::note(&watched, &file, false);
                store.write(&file, bytes_of(&bytes).to_vec()).map_err(|error| refuse(&ctx, &error, "open", &path))
            })?,
        )?;
        let (store, watched) = (fs.clone(), watch.clone());
        host.set(
            "mkdir",
            Function::new(ctx.clone(), move |ctx: Ctx<'js>, path: String, recursive: bool| -> rquickjs::Result<()> {
                let dir = reach(&ctx, &store.root, "mkdir", &path)?;
                Watch::note(&watched, &dir, false);
                store.mkdir(&dir, recursive).map_err(|error| refuse(&ctx, &error, "mkdir", &path))
            })?,
        )?;
        let store = fs.clone();
        host.set(
            "list",
            Function::new(ctx.clone(), move |ctx: Ctx<'js>, path: String| -> rquickjs::Result<Vec<String>> {
                let dir = reach(&ctx, &store.root, "scandir", &path)?;
                store.list(&dir).map_err(|error| refuse(&ctx, &error, "scandir", &path))
            })?,
        )?;
        let (store, watched) = (fs.clone(), watch);
        host.set(
            "remove",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>, path: String, recursive: bool, force: bool| -> rquickjs::Result<()> {
                    let target = reach(&ctx, &store.root, "unlink", &path)?;
                    Watch::note(&watched, &target, true);
                    store.remove(&target, recursive, force).map_err(|error| refuse(&ctx, &error, "unlink", &path))
                },
            )?,
        )?;
    } else {
        // Non-ambient mode (offline dataset assemblers): only the entry script itself may be read for CJS loading.
        let (store, allowed) = (fs.clone(), PathBuf::from(entry));
        host.set(
            "readEntry",
            Function::new(ctx.clone(), move |ctx: Ctx<'js>, path: String| -> rquickjs::Result<String> {
                if Path::new(&path) != allowed {
                    return Err(Exception::throw_message(&ctx, &format!("EACCES: permission denied, open '{path}'")));
                }
                let bytes = store.read(&allowed).map_err(|error| refuse(&ctx, &error, "open", &path))?;
                Ok(String::from_utf8_lossy(&bytes).into_owned())
            })?,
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
    let install: Function = ctx.eval(NODE)?;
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
mod tests {
    use super::*;

    #[test]
    fn memfs_tracks_bytes_across_overwrites_removals_and_enforces_path_boundaries() {
        let mut fs = MemFs::new();
        assert_eq!(fs.remaining_bytes(), MAX_MEMFS_BYTES as u64);

        fs.mkdir("d", false).unwrap();
        fs.write("d/a", vec![1; 100]).unwrap();
        assert_eq!(fs.remaining_bytes(), (MAX_MEMFS_BYTES - 100) as u64);

        // Overwrite shrinks/grows byte accounting accurately
        fs.write("d/a", vec![2; 40]).unwrap();
        assert_eq!(fs.remaining_bytes(), (MAX_MEMFS_BYTES - 40) as u64);
        fs.write("d/b", vec![3; 60]).unwrap();
        assert_eq!(fs.remaining_bytes(), (MAX_MEMFS_BYTES - 100) as u64);

        // Single-file remove and recursive directory remove both reclaim bytes
        fs.remove("d/a", false, false).unwrap();
        assert_eq!(fs.remaining_bytes(), (MAX_MEMFS_BYTES - 60) as u64);
        fs.remove("d", true, false).unwrap();
        assert_eq!(fs.remaining_bytes(), MAX_MEMFS_BYTES as u64);

        // Exact 4,096-byte path passes; 4,097-byte path fails with InvalidInput
        let exact_len = "a".repeat(MAX_PATH_BYTES);
        fs.write(&exact_len, vec![1]).unwrap();
        let too_long = "a".repeat(MAX_PATH_BYTES + 1);
        assert_eq!(fs.write(&too_long, vec![1]).unwrap_err().kind(), std::io::ErrorKind::InvalidInput);

        // Exact 64-component path passes; 65-component path fails with InvalidInput
        let exact_depth = (0..MAX_PATH_DEPTH).map(|i| format!("d{i}")).collect::<Vec<_>>().join("/");
        fs.mkdir(&exact_depth, true).unwrap();
        let too_deep = (0..=MAX_PATH_DEPTH).map(|i| format!("e{i}")).collect::<Vec<_>>().join("/");
        assert_eq!(fs.mkdir(&too_deep, true).unwrap_err().kind(), std::io::ErrorKind::InvalidInput);
    }
}
