//! Free disk space while a command writes large files: checked against an estimate before it
//! starts, and again as it writes, because other processes share the disk.

use crate::Fail;
use std::collections::BTreeMap;
use std::fmt;
use std::io::{ErrorKind, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;

/// Bytes written between two looks at the free space.
const STEP: u64 = 16 << 20;

/// The run needs more disk space than there is.
#[derive(Clone, Debug)]
pub struct Shortage {
    message: String,
    /// The estimate and the bytes to keep free, where there is an estimate.
    pub needed: Option<u64>,
    pub available: u64,
}

impl fmt::Display for Shortage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "insufficient disk space {}", self.message)
    }
}

impl std::error::Error for Shortage {}

/// `90.1 GB`: decimal units, as disks are sold and as `--keep-free` is usually chosen.
fn readable(bytes: u64) -> String {
    let units = [(1e12, "TB"), (1e9, "GB"), (1e6, "MB"), (1e3, "kB")];
    match units.into_iter().find(|(unit, _)| bytes as f64 >= *unit) {
        Some((unit, name)) => format!("{:.1} {name}", bytes as f64 / unit),
        None => format!("{bytes} B"),
    }
}

/// The filesystems a run writes to, each by a directory on it.
pub struct Space {
    keep: u64,
    dirs: Vec<PathBuf>,
    written: AtomicU64,
    /// The first shortage met while writing.
    short: OnceLock<Shortage>,
}

impl Space {
    /// Refuse to start when an output does not fit. `outputs` pairs each path with the most bytes it
    /// can take, 0 where there is no estimate. Outputs on one filesystem add up.
    pub fn new(keep: u64, outputs: &[(&Path, u64)]) -> Result<Space, Fail> {
        let mut disks: BTreeMap<u64, (PathBuf, u64)> = BTreeMap::new();
        for (path, most) in outputs {
            let path = std::path::absolute(path)?;
            let dir = path.ancestors().find(|dir| dir.is_dir()).unwrap_or(Path::new("/"));
            let disk = disks.entry(dir.metadata()?.dev()).or_insert_with(|| (dir.to_path_buf(), 0));
            disk.1 = disk.1.saturating_add(*most);
        }
        for (dir, most) in disks.values() {
            if let Some(shortage) = shortage(dir, *most, keep)? {
                return Err(shortage.into());
            }
        }
        let dirs = disks.into_values().map(|(dir, _)| dir).collect();
        Ok(Space { keep, dirs, written: AtomicU64::new(0), short: OnceLock::new() })
    }

    /// Count bytes just written, and look at the free space every `STEP` of them.
    pub fn wrote(&self, bytes: u64) -> Result<(), String> {
        let before = self.written.fetch_add(bytes, Ordering::Relaxed);
        match before / STEP == (before + bytes) / STEP {
            true => Ok(()),
            false => self.look(),
        }
    }

    /// Fail when less than `--keep-free` is left.
    pub fn look(&self) -> Result<(), String> {
        for dir in &self.dirs {
            if let Some(shortage) = shortage(dir, 0, self.keep)? {
                return Err(self.short.get_or_init(|| shortage).to_string());
            }
        }
        Ok(())
    }

    /// Write a whole file in one step: what `path` held before stays until every byte is written.
    pub fn write(&self, path: &Path, bytes: &[u8]) -> Result<(), Fail> {
        let failed = |error: std::io::Error| format!("cannot write {}: {error}", path.display());
        let Some(target) = replaceable(path) else {
            return Ok(std::fs::write(path, bytes).map_err(failed)?);
        };
        let mut staged = crate::temporary(&target).map_err(failed)?;
        staged.write_all(bytes).map_err(failed)?;
        self.wrote(bytes.len() as u64)?;
        staged.persist(&target).map_err(|error| failed(error.error))?;
        Ok(())
    }

    /// Whether an error means the run is out of space, so that it cannot go on with the next input.
    pub fn ended(&self, error: &str) -> bool {
        self.short.get().is_some() || full(error)
    }

    /// The shortage behind an error of this run, or the error itself.
    pub fn explain(&self, error: Fail) -> Fail {
        let text = error.to_string();
        if !self.ended(&text) {
            return error;
        }
        let full = || Shortage { message: format!("while writing: {text}"), needed: None, available: 0 };
        self.short.get().cloned().unwrap_or_else(full).into()
    }
}

/// The file to replace when `path` is written: behind a link, the file it points to. `None` for a device
/// or a pipe, which can only be written as it is.
pub fn replaceable(path: &Path) -> Option<PathBuf> {
    let target = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    (target.is_file() || !target.exists()).then_some(target)
}

/// What `most` more bytes lack on the filesystem of `dir` when `keep` have to stay free. 0 is no estimate.
fn shortage(dir: &Path, most: u64, keep: u64) -> Result<Option<Shortage>, String> {
    let failed = |error| format!("cannot read the free space of {}: {error}", dir.display());
    let (available, needed) = (fs4::available_space(dir).map_err(failed)?, most.saturating_add(keep));
    if available >= needed {
        return Ok(None);
    }
    let (left, kept) = (readable(available), readable(keep));
    let numbers = match most {
        0 => format!("{left} available, {kept} to keep free"),
        _ => format!("{} needed ({} estimated, {kept} to keep free), {left} available", readable(needed), readable(most)),
    };
    let message = format!("in {}: {numbers}", dir.display());
    Ok(Some(Shortage { message, needed: (most > 0).then_some(needed), available }))
}

/// Whether an error is a full disk or a used-up quota, by the code in its text: errors cross threads and
/// libraries as text here.
fn full(text: &str) -> bool {
    let code = text.rsplit_once("(os error ").and_then(|(_, rest)| rest.split_once(')')?.0.parse().ok());
    code.map(std::io::Error::from_raw_os_error)
        .is_some_and(|error| matches!(error.kind(), ErrorKind::StorageFull | ErrorKind::QuotaExceeded))
}
