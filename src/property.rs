//! Property inputs: one property's files, from a directory or a ZIP, the
//! children of a batch directory, and the scratch directory a ZIP is unpacked into.

use crate::js::MemFs;
use crate::Fail;
use memmap2::Mmap;
use serde_json::Value;
use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io::{Cursor, Read};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, LazyLock, Mutex};

/// The extension of an archive that `transform` wrote for many records, see `batch`.
pub const BATCH: &str = "batch";

fn batched(path: &Path) -> bool {
    path.extension().is_some_and(|kind| kind == BATCH)
}

/// A batch archive in memory-mapped form: where the bytes of each stored output ZIP are.
struct Archive {
    map: Mmap,
    places: BTreeMap<String, Range<usize>>,
}

// ponytail: an archive stays mapped until the process ends. Drop the oldest if one run reads very many.
static ARCHIVES: LazyLock<Mutex<HashMap<PathBuf, Arc<Archive>>>> = LazyLock::new(Mutex::default);

fn archive(path: &Path) -> Result<Arc<Archive>, Fail> {
    let mut opened = ARCHIVES.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(known) = opened.get(path) {
        return Ok(Arc::clone(known));
    }
    // SAFETY: the map is read-only, and `transform` replaces an archive as a whole, never in place.
    let map = unsafe { Mmap::map(&File::open(path)?)? };
    let mut index = zip::ZipArchive::new(Cursor::new(&map[..]))?;
    let mut places = BTreeMap::new();
    for at in 0..index.len() {
        let entry = index.by_index_raw(at)?;
        let name = entry.name()?.into_owned();
        let start = entry.data_start().ok_or("a batch archive entry has no data")? as usize;
        let place = start..start + entry.size() as usize;
        if entry.compression() != zip::CompressionMethod::Stored || map.get(place.clone()).is_none() {
            return Err(format!("{name} is not stored in the batch archive").into());
        }
        if name.ends_with(".zip") {
            places.insert(name, place);
        }
    }
    let found = Arc::new(Archive { map, places });
    opened.insert(path.to_path_buf(), Arc::clone(&found));
    Ok(found)
}

/// The bytes of an input file, which can be `<archive>.batch/<record>.zip`.
pub fn bytes(path: &Path) -> Result<Vec<u8>, Fail> {
    let Some(from) = path.parent().filter(|parent| batched(parent)) else {
        return Ok(std::fs::read(path)?);
    };
    let archive = archive(from)?;
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let place = archive.places.get(name.as_ref()).ok_or("no such record in the batch archive")?;
    Ok(archive.map[place.clone()].to_vec())
}

/// The records of a batch archive; an archive that cannot be read stands for itself, so that opening it says why.
fn records(path: PathBuf) -> Vec<PathBuf> {
    match archive(&path) {
        Ok(archive) => archive.places.keys().map(|name| path.join(name)).collect(),
        Err(_) => vec![path],
    }
}

enum Files {
    Dir(PathBuf),
    Zip(BTreeMap<String, Vec<u8>>),
    Mem { fs: Rc<RefCell<MemFs>>, dir: String },
    Staged { data: Rc<BTreeMap<String, Vec<u8>>>, index: BTreeMap<String, String> },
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

/// Whether a ZIP entry is in a hidden folder or hidden itself, and left out of the property.
pub fn ignored(entry: &str) -> bool {
    entry.split(['/', '\\']).any(hidden)
}

/// The properties of a batch directory: its visible subdirectories and ZIPs,
/// sorted by name. Empty when `dir` is a single property or not a directory.
pub fn children(dir: &Path) -> Vec<PathBuf> {
    if batched(dir) {
        return records(dir.to_path_buf());
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut found: Vec<PathBuf> = entries
        .flatten()
        .filter(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            let kind = entry.file_type();
            let zipped = kind.as_ref().is_ok_and(|kind| kind.is_file())
                && (name.to_lowercase().ends_with(".zip") || batched(&entry.path()));
            !hidden(&name) && (kind.is_ok_and(|kind| kind.is_dir()) || zipped)
        })
        .flat_map(|entry| match batched(&entry.path()) {
            true => records(entry.path()),
            false => vec![entry.path()],
        })
        .collect();
    // ponytail: byte order; elephant-cli 1.x used locale collation, which only
    // differs for names that mix case or punctuation
    found.sort();
    found
}

/// The name a batch child is reported under.
pub fn stem(path: &Path) -> String {
    let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
    match !path.is_dir() && name.to_lowercase().ends_with(".zip") {
        true => name[..name.len() - 4].to_string(),
        false => name,
    }
}

/// The names of a batch's children; two that differ only by case or by `.zip` are refused.
pub fn stems(children: &[PathBuf], input: &Path) -> Result<Vec<String>, String> {
    unique(children.iter().map(|child| stem(child)).collect(), input)
}

/// The names of the inputs of a batch; two that differ only by case are refused.
pub fn unique(names: Vec<String>, input: &Path) -> Result<Vec<String>, String> {
    let mut seen = std::collections::HashSet::new();
    let repeated: Vec<&str> = names.iter().filter(|name| !seen.insert(name.to_lowercase())).map(String::as_str).collect();
    if !repeated.is_empty() {
        return Err(format!("Duplicate property names in {}: {}", input.display(), repeated.join(", ")));
    }
    Ok(names)
}

impl Property {
    /// A live view of files stored under `dir/` inside an in-memory workspace.
    pub fn in_memory(name: impl Into<String>, base: PathBuf, fs: Rc<RefCell<MemFs>>, dir: impl Into<String>) -> Property {
        Property { name: name.into(), base, files: Files::Mem { fs, dir: dir.into() } }
    }

    /// A live view of staged files that `transform` will pack into a ZIP,
    /// applying the same path normalization and hidden-entry filtering as `Property::open`.
    pub fn staged_zip(name: impl Into<String>, base: PathBuf, data: Rc<BTreeMap<String, Vec<u8>>>) -> Property {
        let index = data
            .keys()
            .filter_map(|raw| {
                let norm = raw.replace('\\', "/");
                if norm.ends_with('/') || norm.split('/').any(hidden) {
                    return None;
                }
                Some((norm, raw.clone()))
            })
            .collect();
        Property { name: name.into(), base, files: Files::Staged { data, index } }
    }

    pub fn open(path: &Path) -> Result<Property, String> {
        let base = std::path::absolute(path).map_err(|error| format!("{}: {error}", path.display()))?;
        let base = base.canonicalize().unwrap_or(base);
        if base.is_dir() {
            return Ok(Property { name: stem(&base), files: Files::Dir(base.clone()), base });
        }
        let bytes = bytes(&base).map_err(|error| format!("cannot read {}: {error}", path.display()))?;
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
            if entry.is_dir() || ignored(&name) {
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
            Files::Mem { fs, dir } => fs.borrow().direct_file_names(dir),
            Files::Staged { index, .. } => index.keys().filter(|name| !name.contains('/')).cloned().collect(),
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
            Files::Mem { fs, dir } => fs.borrow().read(&format!("{dir}/{name}")).ok().map(|bytes| Cow::Owned(bytes.to_vec())),
            Files::Staged { data, index } => {
                index.get(name).and_then(|raw| data.get(raw)).map(|bytes| Cow::Borrowed(bytes.as_slice()))
            }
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
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos();
        let dir = std::env::temp_dir().join(format!("elephant-{purpose}-{}-{stamp:x}-{seq}", std::process::id()));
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
