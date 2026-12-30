//! Free disk space while a command writes large files: checked against an estimate before it
//! starts, and again as it writes, because other processes share the disk.

use crate::Fail;
use std::collections::BTreeMap;
use std::fmt;
use std::fs::File;
use std::io::{ErrorKind, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use tempfile::{NamedTempFile, TempPath};

/// Bytes written between two looks at the free space, and the most written at once.
const STEP: u64 = 4 << 20;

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
    /// Where the CAR goes, and the most bytes it can take when nothing of its base can stay in place.
    pub whole: Option<(PathBuf, u64)>,
    /// The first shortage met while writing.
    short: OnceLock<Shortage>,
}

impl Space {
    /// Refuse to start when an output does not fit. `outputs` pairs each path with the most bytes it
    /// can take, 0 where there is no estimate. Outputs on one filesystem add up.
    pub fn new(keep: u64, outputs: impl IntoIterator<Item = (PathBuf, u64)>) -> Result<Space, Fail> {
        let mut disks: BTreeMap<u64, (PathBuf, u64)> = BTreeMap::new();
        for (path, most) in outputs {
            let path = std::path::absolute(path)?;
            let dir = path.ancestors().find(|dir| dir.is_dir()).unwrap_or(Path::new("/"));
            let disk = disks.entry(dir.metadata()?.dev()).or_insert_with(|| (dir.to_path_buf(), 0));
            disk.1 = disk.1.saturating_add(most);
        }
        for (dir, most) in disks.values() {
            if let Some(shortage) = shortage(dir, *most, keep)? {
                return Err(shortage.into());
            }
        }
        let dirs = disks.into_values().map(|(dir, _)| dir).collect();
        Ok(Space { keep, dirs, written: AtomicU64::new(0), whole: None, short: OnceLock::new() })
    }

    /// Refuse to go on when a CAR that has to be written in full does not fit.
    pub fn whole(&self) -> Result<(), Fail> {
        let whole = self.whole.clone();
        whole.map_or(Ok(()), |whole| Space::new(self.keep, [whole]).map(drop))
    }

    /// Refuse to go on when `most` more bytes do not fit next to the file at `path`.
    pub fn room(&self, path: &Path, most: u64) -> Result<(), Fail> {
        Space::new(self.keep, [(path.to_path_buf(), most)]).map(drop)
    }

    /// Count bytes just written, and look at the free space every `STEP` of them. Fails for every writer
    /// once one of them has met a shortage.
    pub fn wrote(&self, bytes: u64) -> Result<(), String> {
        if let Some(shortage) = self.short.get() {
            return Err(shortage.to_string());
        }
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

    /// A file that counts what is written to it.
    pub fn checked(&self, file: File) -> Checked<'_> {
        Checked { space: self, file }
    }

    pub fn write(&self, path: &Path, bytes: &[u8]) -> std::io::Result<()> {
        self.checked(File::create(path)?).write_all(bytes)
    }

    /// Write an output that only has to be put in place.
    pub fn output(&self, path: &Path, bytes: &[u8]) -> Result<Output, String> {
        let (file, output) = Output::create(path)?;
        let failed = |error| format!("cannot write {}: {error}", path.display());
        self.checked(file).write_all(bytes).map_err(failed)?;
        Ok(output)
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

pub struct Checked<'a> {
    space: &'a Space,
    file: File,
}

impl Write for Checked<'_> {
    /// Writes at most `STEP` bytes, so that no buffer is too large for the check.
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.space.wrote(0).map_err(std::io::Error::other)?;
        let written = self.file.write(&bytes[..bytes.len().min(STEP as usize)])?;
        self.space.wrote(written as u64).map_err(std::io::Error::other)?;
        Ok(written)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.file.flush()
    }
}

/// A file on its way to replace the one at its path, which stays as it is until `commit`. Dropped before
/// that, it leaves nothing behind. A device or a pipe has nothing to keep and is written directly.
pub struct Output {
    path: PathBuf,
    staged: Option<TempPath>,
}

impl Output {
    pub fn create(path: &Path) -> Result<(File, Output), String> {
        let failed = |error: std::io::Error| format!("cannot write {}: {error}", path.display());
        if !replaceable(path) {
            return Ok((File::create(path).map_err(failed)?, Output { path: path.to_path_buf(), staged: None }));
        }
        let path = target(path).map_err(failed)?;
        writable(&path).map_err(failed)?;
        let (file, staged) = crate::temporary(&path).map_err(failed)?.into_parts();
        Ok((file, Output { path, staged: Some(staged) }))
    }

    pub fn commit(self) -> Result<(), String> {
        let Some(staged) = self.staged else {
            return Ok(());
        };
        staged.persist(&self.path).map_err(|error| format!("cannot write {}: {}", self.path.display(), error.error))
    }
}

/// A temporary file in `dir` with the content of `from`. The two share their blocks on the disk until one of them
/// changes, so it takes almost no space. Fails where the filesystem cannot do that, or `dir` is on another one.
#[cfg(target_os = "macos")]
pub fn clone(from: &File, dir: &Path) -> std::io::Result<NamedTempFile> {
    use std::os::{fd::AsRawFd, unix::ffi::OsStrExt, unix::fs::PermissionsExt};
    tempfile::Builder::new().make_in(dir, |path| {
        let name = std::ffi::CString::new(path.as_os_str().as_bytes())?;
        // SAFETY: `from` is open, and `name` ends with a zero and lives through the call.
        if unsafe { libc::fclonefileat(from.as_raw_fd(), libc::AT_FDCWD, name.as_ptr(), 0) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        // The clone has the permissions of the original, which can be read-only.
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .and_then(|()| File::options().read(true).write(true).open(path))
            .inspect_err(|_| drop(std::fs::remove_file(path)))
    })
}

#[cfg(not(target_os = "macos"))]
pub fn clone(from: &File, dir: &Path) -> std::io::Result<NamedTempFile> {
    use std::os::fd::AsRawFd;
    let to = NamedTempFile::new_in(dir)?;
    // SAFETY: both files are open, and the call takes no pointer.
    match unsafe { libc::ioctl(to.as_file().as_raw_fd(), libc::FICLONE, from.as_raw_fd()) } {
        0 => Ok(to),
        _ => Err(std::io::Error::last_os_error()),
    }
}

/// The size of the pieces in which `hollow` gives space back: a page of APFS, btrfs and XFS, or several.
pub const PAGE: usize = 1 << 12;

/// Give the disk space of a part of a file back. The file keeps its length and reads as zeros there. Only whole pages
/// go. Fails where the filesystem cannot do that.
pub fn hollow(file: &File, (from, to): (usize, usize)) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    let (from, to) = (from.next_multiple_of(PAGE), to / PAGE * PAGE);
    if from >= to {
        return Ok(());
    }
    let (at, length) = (from as libc::off_t, (to - from) as libc::off_t);
    #[cfg(target_os = "macos")]
    // SAFETY: `file` is open, and the call only reads the struct, which lives through it.
    let failed = unsafe {
        let hole = libc::fpunchhole_t { fp_flags: 0, reserved: 0, fp_offset: at, fp_length: length };
        libc::fcntl(file.as_raw_fd(), libc::F_PUNCHHOLE, &hole)
    };
    #[cfg(not(target_os = "macos"))]
    // SAFETY: `file` is open, and the call takes no pointer.
    let failed = unsafe { libc::fallocate(file.as_raw_fd(), libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE, at, length) };
    match failed {
        0 => Ok(()),
        _ => Err(std::io::Error::last_os_error()),
    }
}

/// The bytes of a file that are on the disk, without its holes.
pub fn stored(file: &std::fs::Metadata) -> u64 {
    file.len().min(file.blocks() * 512)
}

/// Not a device or a pipe.
pub fn replaceable(path: &Path) -> bool {
    path.is_file() || !path.exists()
}

/// Refuse to replace a file that could not be overwritten: a rename does not look at its permissions.
pub fn writable(path: &Path) -> std::io::Result<()> {
    if path.is_file() {
        File::options().write(true).open(path)?;
    }
    Ok(())
}

/// Behind a link the path it points to, whether or not there is a file yet.
pub fn target(path: &Path) -> std::io::Result<PathBuf> {
    match path.canonicalize() {
        // Links in a circle fail with another error, so this ends.
        Err(error) if error.kind() == ErrorKind::NotFound => match path.read_link() {
            Ok(next) => target(&path.parent().unwrap_or(Path::new("")).join(next)),
            Err(_) => Ok(path.to_path_buf()),
        },
        found => found,
    }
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
