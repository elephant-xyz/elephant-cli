//! Property inputs: one property's files, from a directory or a ZIP, the
//! children of a batch directory, and the scratch directory a ZIP is unpacked into.

use crate::Fail;
use serde_json::Value;
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};

enum Files {
    Dir(PathBuf),
    Zip(BTreeMap<String, Vec<u8>>),
}

/// The files of one property. Names are relative to the property, with `/` separators.
pub struct Property {
    /// The directory name, or the ZIP name without `.zip`.
    pub name: String,
    /// Where the input is, for the paths written to reports.
    base: PathBuf,
    files: Files,
}

fn hidden(name: &str) -> bool {
    name.starts_with('.') || name.starts_with("__")
}

/// The properties of a batch directory: its visible subdirectories and ZIPs,
/// sorted by name. Empty when `dir` is a single property or not a directory.
pub fn children(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut found: Vec<PathBuf> = entries
        .flatten()
        .filter(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            let kind = entry.file_type();
            let zipped = kind.as_ref().is_ok_and(|kind| kind.is_file()) && name.to_lowercase().ends_with(".zip");
            !hidden(&name) && (kind.is_ok_and(|kind| kind.is_dir()) || zipped)
        })
        .map(|entry| entry.path())
        .collect();
    // ponytail: byte order; elephant-cli 1.x used locale collation, which only
    // differs for names that mix case or punctuation
    found.sort();
    found
}

/// The name a batch child is reported under.
pub fn stem(path: &Path) -> String {
    let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
    match path.is_file() && name.to_lowercase().ends_with(".zip") {
        true => name[..name.len() - 4].to_string(),
        false => name,
    }
}

/// The names of a batch's children; two that differ only by case or by `.zip` are refused.
pub fn stems(children: &[PathBuf], input: &Path) -> Result<Vec<String>, String> {
    let names: Vec<String> = children.iter().map(|child| stem(child)).collect();
    let mut seen = std::collections::HashSet::new();
    let repeated: Vec<&str> = names.iter().filter(|name| !seen.insert(name.to_lowercase())).map(String::as_str).collect();
    if !repeated.is_empty() {
        return Err(format!("Duplicate property names in {}: {}", input.display(), repeated.join(", ")));
    }
    Ok(names)
}

impl Property {
    pub fn open(path: &Path) -> Result<Property, String> {
        let base = std::path::absolute(path).map_err(|error| format!("{}: {error}", path.display()))?;
        let base = base.canonicalize().unwrap_or(base);
        if base.is_dir() {
            return Ok(Property { name: stem(&base), files: Files::Dir(base.clone()), base });
        }
        let bytes = std::fs::read(&base).map_err(|error| format!("cannot read {}: {error}", path.display()))?;
        let zipped = base.to_string_lossy().to_lowercase().ends_with(".zip") || bytes.starts_with(b"PK");
        if !zipped {
            return Err(format!("{} is not a directory or a ZIP file", path.display()));
        }
        let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes))
            .map_err(|error| format!("Failed to extract ZIP file {}: {error}", path.display()))?;
        let mut entries = BTreeMap::new();
        for at in 0..archive.len() {
            let mut entry = archive.by_index(at).map_err(|error| format!("{}: {error}", path.display()))?;
            let name = entry.name().map_err(|error| format!("{}: {error}", path.display()))?.replace('\\', "/");
            if entry.is_dir() || name.split('/').any(hidden) {
                continue;
            }
            let mut content = Vec::new();
            entry.read_to_end(&mut content).map_err(|error| format!("{}: {name}: {error}", path.display()))?;
            entries.insert(name, content);
        }
        // Files may sit at the root or inside one wrapping folder.
        let top = |name: &str| name.split_once('/').map(|(folder, _)| folder.to_string());
        let wrapper = entries.keys().next().and_then(|name| top(name));
        if let Some(folder) = wrapper.filter(|folder| entries.keys().all(|name| top(name).as_ref() == Some(folder))) {
            entries = entries.into_iter().map(|(name, content)| (name[folder.len() + 1..].to_string(), content)).collect();
        }
        Ok(Property { name: stem(&base), base, files: Files::Zip(entries) })
    }

    /// The files directly in the property, by name in byte order.
    pub fn names(&self) -> Vec<String> {
        match &self.files {
            Files::Zip(entries) => entries.keys().filter(|name| !name.contains('/')).cloned().collect(),
            Files::Dir(dir) => names(dir),
        }
    }

    /// A file of the property by its name or `./relative/path`; nothing outside the property is read.
    pub fn read(&self, name: &str) -> Option<Cow<'_, [u8]>> {
        let name = name.strip_prefix("./").unwrap_or(name);
        if name.starts_with('/') || name.split('/').any(|part| part == ".." || part.is_empty()) {
            return None;
        }
        match &self.files {
            Files::Zip(entries) => entries.get(name).map(|bytes| Cow::Borrowed(bytes.as_slice())),
            Files::Dir(dir) => std::fs::read(dir.join(name)).ok().map(Cow::Owned),
        }
    }

    /// The path a file is reported under.
    pub fn path(&self, name: &str) -> String {
        self.base.join(name).to_string_lossy().into_owned()
    }
}

/// A scratch directory, removed when dropped.
pub struct Work(pub PathBuf);

impl Work {
    /// `purpose` is part of the directory's name, so one left behind says what made it.
    pub fn new(purpose: &str) -> Result<Work, Fail> {
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos();
        let dir = std::env::temp_dir().join(format!("elephant-{purpose}-{}-{stamp:x}", std::process::id()));
        std::fs::create_dir_all(&dir)?;
        Ok(Work(dir.canonicalize()?))
    }
}

impl Drop for Work {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Unpack a ZIP into a directory. An entry that would land outside the directory
/// is left out, and a link is written as a file: what runs on the result is
/// confined to that directory.
pub fn unzip(file: &Path, into: &Path) -> Result<(), Fail> {
    let opened = std::fs::File::open(file).map_err(|error| format!("cannot read {}: {error}", file.display()))?;
    let mut archive = zip::ZipArchive::new(opened).map_err(|error| format!("{} is not a ZIP file: {error}", file.display()))?;
    for at in 0..archive.len() {
        let mut entry = archive.by_index(at)?;
        let Some(name) = entry.enclosed_name() else {
            continue;
        };
        let target = into.join(name);
        if entry.is_dir() {
            std::fs::create_dir_all(&target)?;
            continue;
        }
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut bytes = Vec::new();
        entry.read_to_end(&mut bytes)?;
        std::fs::write(target, bytes)?;
    }
    Ok(())
}

/// The names of the regular files directly in a directory, in byte order.
pub fn names(dir: &Path) -> Vec<String> {
    let mut found: Vec<String> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    found.sort();
    found
}

/// Read a JSON file.
pub fn load(file: &Path) -> Result<Value, Fail> {
    let bytes = std::fs::read(file).map_err(|error| format!("cannot read {}: {error}", file.display()))?;
    Ok(serde_json::from_slice(&bytes).map_err(|error| format!("{}: {error}", file.display()))?)
}

pub const MAX_INPUT_ENTRIES: usize = 256;
pub const MAX_INPUT_ENTRY_BYTES: u64 = 64 * 1024 * 1024;
pub const MAX_INPUT_TOTAL_BYTES: u64 = 64 * 1024 * 1024;
pub const MAX_INPUT_ZIP_FILE_BYTES: u64 = 64 * 1024 * 1024;

/// Validate a relative entry path: rejects NUL bytes, Windows drive prefixes,
/// absolute paths, and `..` traversal segments; normalizes `/` and `\` into `/`-separated paths.
pub(crate) fn validate_entry_path(raw_bytes: &[u8]) -> Result<String, String> {
    if raw_bytes.contains(&0) {
        return Err("Input contains a path with a NUL byte".to_string());
    }
    let raw = std::str::from_utf8(raw_bytes).map_err(|_| "Input contains a non-UTF-8 entry path".to_string())?;
    if raw.starts_with('/') || raw.starts_with('\\') {
        return Err(format!("Input contains an absolute path: {raw}"));
    }
    // Reject Windows drive prefixes such as `C:...`.
    if raw.as_bytes().get(1) == Some(&b':') && raw.as_bytes()[0].is_ascii_alphabetic() {
        return Err(format!("Input contains a drive-prefixed path: {raw}"));
    }
    let mut parts = Vec::new();
    for segment in raw.split(['/', '\\']) {
        if segment.is_empty() || segment == "." {
            continue;
        }
        if segment == ".." {
            return Err(format!("Input contains path traversal: {raw}"));
        }
        parts.push(segment);
    }
    if parts.is_empty() {
        return Err(format!("Input contains an empty entry path: {raw}"));
    }
    Ok(parts.join("/"))
}

/// Platform `O_NOFOLLOW` flag so opening a path refuses symlinks atomically in the kernel.
#[cfg(unix)]
fn nofollow_flag() -> Option<i32> {
    #[cfg(any(target_os = "macos", target_os = "freebsd", target_os = "openbsd", target_os = "netbsd"))]
    {
        Some(0x0100)
    }
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        Some(0x20000)
    }
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    {
        Some(0x8000)
    }
    #[cfg(not(any(
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_os = "linux", target_arch = "aarch64"),
    )))]
    {
        None
    }
}

#[cfg(unix)]
fn is_eloop(error: &std::io::Error) -> bool {
    #[cfg(any(target_os = "macos", target_os = "freebsd", target_os = "openbsd", target_os = "netbsd"))]
    {
        error.raw_os_error() == Some(62)
    }
    #[cfg(target_os = "linux")]
    {
        error.raw_os_error() == Some(40)
    }
    #[cfg(not(any(
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "linux"
    )))]
    {
        let _ = error;
        false
    }
}

#[cfg(not(unix))]
fn is_eloop(_error: &std::io::Error) -> bool {
    false
}

/// Open a path without following a trailing symlink (`O_NOFOLLOW` on Unix).
fn open_nofollow(path: &Path) -> std::io::Result<std::fs::File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    if let Some(flag) = nofollow_flag() {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(flag);
    }
    opts.open(path)
}

#[cfg(unix)]
fn same_inode(a: &std::fs::Metadata, b: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    a.dev() == b.dev() && a.ino() == b.ino()
}

#[cfg(not(unix))]
fn same_inode(_a: &std::fs::Metadata, _b: &std::fs::Metadata) -> bool {
    true
}

/// Read up to `limit` bytes from `reader`; fails if the stream produces more than `limit` bytes.
fn read_bounded(reader: &mut dyn Read, limit: u64, label: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut limited = reader.take(limit.saturating_add(1));
    limited.read_to_end(&mut out).map_err(|error| format!("Failed reading {label}: {error}"))?;
    if (out.len() as u64) > limit {
        return Err(format!("{label} exceeds maximum allowed size ({limit} bytes)"));
    }
    Ok(out)
}

/// Safely read a prepared input ZIP into memory with strict entry-count, size, path, and symlink checks.
/// Outer `Err` means the file could not be opened on disk (I/O error);
/// inner `Err` means the ZIP content is corrupt or violates safety constraints (`invalid_input`).
pub fn read_input_zip(file: &Path) -> Result<Result<BTreeMap<String, Vec<u8>>, String>, Fail> {
    let lstat = std::fs::symlink_metadata(file).map_err(|error| format!("cannot read {}: {error}", file.display()))?;
    if lstat.file_type().is_symlink() {
        return Ok(Err("Input ZIP must not be a symbolic link".to_string()));
    }
    if !lstat.is_file() {
        return Ok(Err("Input ZIP path is not a regular file".to_string()));
    }
    let opened = match open_nofollow(file) {
        Ok(opened) => opened,
        Err(error) if is_eloop(&error) => return Ok(Err("Input ZIP must not be a symbolic link".to_string())),
        Err(error) => return Err(format!("cannot read {}: {error}", file.display()).into()),
    };
    let fstat = opened.metadata().map_err(|error| format!("cannot inspect {}: {error}", file.display()))?;
    if !fstat.is_file() || !same_inode(&lstat, &fstat) {
        return Ok(Err("Input ZIP changed or is not a regular file".to_string()));
    }
    if fstat.len() > MAX_INPUT_ZIP_FILE_BYTES {
        return Ok(Err(format!("Input ZIP exceeds maximum archive size ({MAX_INPUT_ZIP_FILE_BYTES} bytes)")));
    }
    let mut archive = match zip::ZipArchive::new(opened) {
        Ok(archive) => archive,
        Err(error) => return Ok(Err(format!("Invalid ZIP archive: {error}"))),
    };
    if archive.has_duplicate_names() {
        return Ok(Err("ZIP archive contains duplicate entry names".to_string()));
    }
    if archive.len() > MAX_INPUT_ENTRIES {
        return Ok(Err(format!("ZIP archive exceeds maximum entry count ({MAX_INPUT_ENTRIES})")));
    }
    let mut files = BTreeMap::new();
    let mut total_bytes: u64 = 0;
    for at in 0..archive.len() {
        let mut entry = match archive.by_index(at) {
            Ok(entry) => entry,
            Err(error) => return Ok(Err(format!("Corrupt ZIP entry: {error}"))),
        };
        let raw_name = entry.name_raw().to_vec();
        // Reject symlinks and Unix special files (FIFOs, devices, sockets).
        if entry.is_symlink() {
            return Ok(Err("ZIP archive contains a symbolic link".to_string()));
        }
        if let Some(mode) = entry.unix_mode() {
            let file_type = mode & 0o170000;
            if file_type == 0o120000 {
                return Ok(Err("ZIP archive contains a symbolic link".to_string()));
            }
            if file_type != 0 && file_type != 0o100000 && file_type != 0o040000 {
                return Ok(Err("ZIP archive contains a special file".to_string()));
            }
        }
        let normalized = match validate_entry_path(&raw_name) {
            Ok(name) => name,
            Err(reason) => return Ok(Err(reason)),
        };
        if entry.enclosed_name().is_none() {
            return Ok(Err(format!("ZIP entry path is unsafe: {normalized}")));
        }
        if entry.is_dir() {
            continue;
        }
        if entry.size() > MAX_INPUT_ENTRY_BYTES {
            return Ok(Err(format!("ZIP entry {normalized} exceeds maximum entry size ({MAX_INPUT_ENTRY_BYTES} bytes)")));
        }
        let remaining = MAX_INPUT_TOTAL_BYTES.saturating_sub(total_bytes);
        let cap = MAX_INPUT_ENTRY_BYTES.min(remaining);
        let bytes = match read_bounded(&mut entry, cap, &format!("ZIP entry {normalized}")) {
            Ok(bytes) => bytes,
            Err(reason) => return Ok(Err(reason)),
        };
        total_bytes = total_bytes.saturating_add(bytes.len() as u64);
        if total_bytes > MAX_INPUT_TOTAL_BYTES {
            return Ok(Err(format!("ZIP archive exceeds maximum total decompressed size ({MAX_INPUT_TOTAL_BYTES} bytes)")));
        }
        if files.insert(normalized.clone(), bytes).is_some() {
            return Ok(Err(format!("ZIP archive contains duplicate entry: {normalized}")));
        }
    }
    Ok(Ok(files))
}

/// Strip trailing `/` and `/.` components while preserving raw `OsStr` bytes on Unix,
/// so `symlink_metadata("symlink/")` or `"symlink/."` cannot follow a trailing symlink.
fn normalize_dir_root(path: &Path) -> PathBuf {
    #[cfg(unix)]
    {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        let mut bytes = path.as_os_str().as_bytes();
        loop {
            while bytes.len() > 1 && bytes.last() == Some(&b'/') {
                bytes = &bytes[..bytes.len() - 1];
            }
            if bytes.len() > 2 && bytes.ends_with(b"/.") {
                bytes = &bytes[..bytes.len() - 2];
                continue;
            }
            break;
        }
        PathBuf::from(OsStr::from_bytes(bytes))
    }
    #[cfg(not(unix))]
    {
        path.to_path_buf()
    }
}

/// Safely read a prepared input directory into memory with strict entry-count, size, path, and symlink checks.
/// Outer `Err` means the directory could not be opened on disk (I/O error);
/// inner `Err` means the directory violates safety constraints (`invalid_input`).
pub fn read_input_dir(dir: &Path) -> Result<Result<BTreeMap<String, Vec<u8>>, String>, Fail> {
    let dir = normalize_dir_root(dir);
    let root_lstat = std::fs::symlink_metadata(&dir).map_err(|error| format!("cannot read {}: {error}", dir.display()))?;
    if root_lstat.file_type().is_symlink() {
        return Ok(Err("Input directory must not be a symbolic link".to_string()));
    }
    if !root_lstat.is_dir() {
        return Ok(Err("Input directory path is not a directory".to_string()));
    }
    let open_verified_dir = |path: &Path, expected: &std::fs::Metadata| -> Result<Result<Option<std::fs::File>, String>, Fail> {
        #[cfg(unix)]
        {
            let opened = match open_nofollow(path) {
                Ok(opened) => opened,
                Err(error) if is_eloop(&error) => return Ok(Err("Input directory contains a symbolic link".to_string())),
                Err(error) => return Err(format!("cannot read {}: {error}", path.display()).into()),
            };
            let fstat = opened.metadata().map_err(|error| format!("cannot inspect {}: {error}", path.display()))?;
            if !fstat.is_dir() || !same_inode(expected, &fstat) {
                return Ok(Err("Input directory changed or is not a directory".to_string()));
            }
            Ok(Ok(Some(opened)))
        }
        #[cfg(not(unix))]
        {
            let _ = (path, expected);
            Ok(Ok(None))
        }
    };

    let mut files = BTreeMap::new();
    let mut entries_seen: usize = 0;
    let mut total_bytes: u64 = 0;
    // Queue `(path, relative_prefix, expected_lstat)` without holding FDs open for queued
    // sibling directories (prevents exhausting soft RLIMIT_NOFILE=256 on macOS).
    let mut stack = vec![(dir, String::new(), root_lstat)];
    while let Some((current, prefix, expected_dir_stat)) = stack.pop() {
        let _dir_handle = match open_verified_dir(&current, &expected_dir_stat)? {
            Ok(handle) => handle,
            Err(reason) => return Ok(Err(reason)),
        };
        let current_lstat =
            std::fs::symlink_metadata(&current).map_err(|error| format!("cannot read {}: {error}", current.display()))?;
        if current_lstat.file_type().is_symlink() || !current_lstat.is_dir() || !same_inode(&current_lstat, &expected_dir_stat) {
            return Ok(Err("Input directory contains a symbolic link or changed during reading".to_string()));
        }
        let mut children = Vec::new();
        for entry in std::fs::read_dir(&current).map_err(|error| format!("cannot read {}: {error}", current.display()))? {
            let child = entry.map_err(|error| format!("cannot read {}: {error}", current.display()))?;
            entries_seen += 1;
            if entries_seen > MAX_INPUT_ENTRIES {
                return Ok(Err(format!("Input directory exceeds maximum entry count ({MAX_INPUT_ENTRIES})")));
            }
            children.push(child);
        }
        children.sort_by_key(|entry| entry.file_name());
        for child in children {
            let file_type = child.file_type().map_err(|error| format!("cannot inspect entry: {error}"))?;
            if file_type.is_symlink() {
                return Ok(Err("Input directory contains a symbolic link".to_string()));
            }
            let name_os = child.file_name();
            let Some(name_str) = name_os.to_str() else {
                return Ok(Err("Input directory contains a non-UTF-8 entry name".to_string()));
            };
            if name_str.contains('\\') || name_str.contains('/') || name_str.contains('\0') {
                return Ok(Err(format!("Input directory contains an invalid entry name: {name_str}")));
            }
            let rel = if prefix.is_empty() { name_str.to_string() } else { format!("{prefix}/{name_str}") };
            let normalized = match validate_entry_path(rel.as_bytes()) {
                Ok(name) => name,
                Err(reason) => return Ok(Err(reason)),
            };
            let child_path = child.path();
            let child_lstat = std::fs::symlink_metadata(&child_path)
                .map_err(|error| format!("cannot inspect {}: {error}", child_path.display()))?;
            if child_lstat.file_type().is_symlink() {
                return Ok(Err("Input directory contains a symbolic link".to_string()));
            }
            if file_type.is_dir() {
                if !child_lstat.is_dir() {
                    return Ok(Err("Input directory entry changed during reading".to_string()));
                }
                stack.push((child_path, normalized, child_lstat));
                continue;
            }
            if !file_type.is_file() || !child_lstat.is_file() {
                return Ok(Err("Input directory contains a special file".to_string()));
            }
            if child_lstat.len() > MAX_INPUT_ENTRY_BYTES {
                return Ok(Err(format!("Input file {normalized} exceeds maximum entry size ({MAX_INPUT_ENTRY_BYTES} bytes)")));
            }
            let mut opened = match open_nofollow(&child_path) {
                Ok(opened) => opened,
                Err(error) if is_eloop(&error) => return Ok(Err("Input directory contains a symbolic link".to_string())),
                Err(error) => return Err(format!("cannot read {}: {error}", child_path.display()).into()),
            };
            let fstat = opened.metadata().map_err(|error| format!("cannot inspect {}: {error}", child_path.display()))?;
            let parent_check =
                std::fs::symlink_metadata(&current).map_err(|error| format!("cannot inspect {}: {error}", current.display()))?;
            if !fstat.is_file() || !same_inode(&child_lstat, &fstat) || !same_inode(&parent_check, &expected_dir_stat) {
                return Ok(Err("Input file changed or is not a regular file".to_string()));
            }
            if fstat.len() > MAX_INPUT_ENTRY_BYTES {
                return Ok(Err(format!("Input file {normalized} exceeds maximum entry size ({MAX_INPUT_ENTRY_BYTES} bytes)")));
            }
            let remaining = MAX_INPUT_TOTAL_BYTES.saturating_sub(total_bytes);
            let cap = MAX_INPUT_ENTRY_BYTES.min(remaining);
            let bytes = match read_bounded(&mut opened, cap, &format!("Input file {normalized}")) {
                Ok(bytes) => bytes,
                Err(reason) => return Ok(Err(reason)),
            };
            total_bytes = total_bytes.saturating_add(bytes.len() as u64);
            if total_bytes > MAX_INPUT_TOTAL_BYTES {
                return Ok(Err(format!("Input directory exceeds maximum total size ({MAX_INPUT_TOTAL_BYTES} bytes)")));
            }
            if files.insert(normalized.clone(), bytes).is_some() {
                return Ok(Err(format!("Input directory contains duplicate entry: {normalized}")));
            }
        }
    }
    Ok(Ok(files))
}
