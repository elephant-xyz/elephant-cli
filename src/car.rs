//! CAR files: read one through a memory map, write one block by block.
//!
//! Reading never copies block bytes: a block is a range of the mapped file,
//! and the operating system decides how much of the file stays in memory.

use crate::Fail;
use cid::Cid;
use memmap2::{Advice, Mmap};
use std::fs::File;
use std::io::Write;
use std::path::Path;

/// Where a block's bytes sit in the file.
pub type Place = (usize, usize);

pub struct Car {
    map: Mmap,
    file: File,
    /// On macOS, and the file is on the disk in full: `done` may drop its pages.
    synced: bool,
    pub roots: Vec<Cid>,
    /// The first block section and the end of the last one.
    span: Place,
}

fn varint(bytes: &[u8], at: &mut usize) -> Result<u64, Fail> {
    let mut value = 0u64;
    for shift in (0..64).step_by(7) {
        let byte = *bytes.get(*at).ok_or("car ends inside a length")?;
        *at += 1;
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Ok(value);
        }
    }
    Err("length does not fit in 64 bits".into())
}

/// `length` bytes of `bytes` from `at`, when it holds that many; a length no file could hold is none.
fn take(bytes: &[u8], at: usize, length: u64) -> Option<&[u8]> {
    bytes.get(at..at.checked_add(usize::try_from(length).ok()?)?)
}

/// The head of a dag-cbor item: its major type and argument.
fn head(bytes: &[u8], at: &mut usize) -> Result<(u8, u64), Fail> {
    let first = *bytes.get(*at).ok_or("car header is cut short")?;
    *at += 1;
    let extra = match first & 0x1f {
        short @ 0..=23 => return Ok((first >> 5, u64::from(short))),
        24 => 1,
        25 => 2,
        26 => 4,
        27 => 8,
        _ => return Err("car header is not dag-cbor".into()),
    };
    let field = take(bytes, *at, extra).ok_or("car header is cut short")?;
    *at += field.len();
    Ok((first >> 5, field.iter().fold(0, |sum, byte| sum << 8 | u64::from(*byte))))
}

/// The roots of a CARv1 header, which is exactly `{"roots": [links], "version": 1}`:
/// other readers refuse anything else, so an archive with another header cannot be published.
fn roots(header: &[u8]) -> Result<Vec<Cid>, Fail> {
    let mut at = 0;
    let (5, fields) = head(header, &mut at)? else {
        return Err("car header is not a map".into());
    };
    let (mut roots, mut version) = (None, None);
    for _ in 0..fields {
        let (3, length) = head(header, &mut at)? else {
            return Err("car header key is not text".into());
        };
        let key = take(header, at, length).ok_or("car header is cut short")?;
        at += key.len();
        match key {
            b"version" => {
                let (0, number) = head(header, &mut at)? else {
                    return Err("car header version is not a number".into());
                };
                version = Some(number);
            }
            b"roots" => {
                let (4, count) = head(header, &mut at)? else {
                    return Err("car header roots is not a list".into());
                };
                let mut listed = Vec::new();
                for _ in 0..count {
                    let ((6, 42), (2, size)) = (head(header, &mut at)?, head(header, &mut at)?) else {
                        return Err("car header root is not a link".into());
                    };
                    // one zero byte (the identity multibase), then the CID
                    let Some([0, cid @ ..]) = take(header, at, size) else {
                        return Err("car header root is not a link".into());
                    };
                    listed.push(Cid::try_from(cid).map_err(|error| format!("car header root is not a CID: {error}"))?);
                    at += cid.len() + 1;
                }
                roots = Some(listed);
            }
            other => return Err(format!("car header has an unknown field `{}`", String::from_utf8_lossy(other)).into()),
        }
    }
    if at != header.len() {
        return Err("car header has bytes after its end".into());
    }
    match version {
        Some(1) => roots.ok_or_else(|| "car header has no roots".into()),
        Some(other) => Err(format!("car header version is {other}, not 1").into()),
        None => Err("car header has no version".into()),
    }
}

const V2_PRAGMA: [u8; 11] = [0x0a, 0xa1, 0x67, b'v', b'e', b'r', b's', b'i', b'o', b'n', 0x02];

/// The roots of a CAR of `size` bytes, and where its first block starts and its last one ends. `data` is the CAR or
/// its first part.
pub fn front(data: &[u8], size: usize) -> Result<(Vec<Cid>, Place), Fail> {
    let mut span = (0, size);
    if data.starts_with(&V2_PRAGMA) {
        // CARv2: 16 bytes of characteristics, then where the CARv1 inside starts and how long it is.
        let field = |at: usize| -> Result<usize, Fail> {
            let bytes = data.get(at..at + 8).ok_or("carv2 header is cut short")?;
            Ok(usize::try_from(u64::from_le_bytes(bytes.try_into()?))?)
        };
        span = (field(27)?, field(27)?.checked_add(field(35)?).ok_or("car is shorter than its header says")?);
    }
    if span.1 > size || span.0 > span.1 {
        return Err("car is shorter than its header says".into());
    }
    let data = &data[..span.1.min(data.len())];
    let mut at = span.0;
    let length = varint(data, &mut at)?;
    let header = take(data, at, length).filter(|header| !header.is_empty()).ok_or("car header is cut short")?;
    Ok((roots(header)?, (at + header.len(), span.1)))
}

/// The block at `at` of a CAR whose blocks end at `end`. `data` starts at `at` and holds at least the length and CID.
pub fn section(data: &[u8], at: usize, end: usize) -> Result<(Cid, Place), Fail> {
    let mut head = 0;
    let length = varint(data, &mut head)? as usize;
    let next = (at + head).checked_add(length).filter(|next| *next <= end).ok_or("car ends inside a block")?;
    let mut rest = &data[head..data.len().min(next - at)];
    let held = rest.len();
    let cid = Cid::read_bytes(&mut rest)?;
    Ok((cid, (at + head + held - rest.len(), next)))
}

impl Car {
    pub fn open(path: &Path) -> Result<Car, Fail> {
        let file = File::open(path)?;
        // SAFETY: the map is read-only and the archive is not written while it
        // is checked; a file truncated underneath would fault, as with any map.
        let map = unsafe { Mmap::map(&file)? };
        let (roots, span) = front(&map, map.len())?;
        Ok(Car { map, file, synced: false, roots, span })
    }

    pub fn size(&self) -> u64 {
        self.map.len() as u64
    }

    pub fn bytes(&self, place: Place) -> &[u8] {
        &self.map[place.0..place.1]
    }

    /// Write the file to the disk in full, so that `done` works on macOS.
    pub fn sync(&mut self) {
        self.synced = cfg!(target_os = "macos") && self.file.sync_all().is_ok();
    }

    /// Fetch these bytes of the file in one go. Without this macOS reads page by page, several times slower.
    pub fn ahead(&self, bytes: &[u8]) {
        let _ = self.map.advise_range(Advice::WillNeed, self.offset(bytes), bytes.len());
    }

    /// Take these bytes of the file out of memory. Otherwise a large archive pushes out what other programs still use.
    pub fn done(&self, bytes: &[u8]) {
        let at = self.offset(bytes);
        // From the start of a page: they have at most 16 KiB here. Larger ones get no hint.
        let start = at & !0x3fff;
        let (pages, length) = (self.map[start..].as_ptr() as *mut libc::c_void, at + bytes.len() - start);
        // SAFETY: the range is inside the map, which is shared and read-only over a file that does not change: the next
        // read of any slice gets the same bytes from the file again. `synced` says none of them exist in memory alone.
        unsafe {
            if self.synced {
                // On macOS DONTNEED is a weak hint.
                libc::msync(pages, length, libc::MS_SYNC | libc::MS_INVALIDATE);
            } else {
                libc::madvise(pages, length, libc::MADV_DONTNEED);
            }
        }
    }

    /// Where a part of the map starts.
    fn offset(&self, bytes: &[u8]) -> usize {
        let at = (bytes.as_ptr() as usize).wrapping_sub(self.map.as_ptr() as usize);
        assert!(at <= self.map.len() && bytes.len() <= self.map.len() - at, "bytes of another file");
        at
    }

    /// Every block in file order: its CID and where its bytes sit.
    pub fn blocks(&self) -> Blocks<'_> {
        Blocks { data: &self.map[..self.span.1], at: self.span.0 }
    }
}

pub struct Blocks<'a> {
    data: &'a [u8],
    at: usize,
}

impl Iterator for Blocks<'_> {
    type Item = Result<(Cid, Place), Fail>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.at >= self.data.len() {
            return None;
        }
        let block = section(&self.data[self.at..], self.at, self.data.len());
        self.at = block.as_ref().map_or(self.data.len(), |(_, place)| place.1);
        Some(block)
    }
}

/// Append an unsigned LEB128 number.
pub fn leb(mut value: u64, into: &mut Vec<u8>) {
    while value >= 0x80 {
        into.push((value as u8 & 0x7f) | 0x80);
        value >>= 7;
    }
    into.push(value as u8);
}

/// The bytes of a CARv1 header naming `roots`.
pub fn header(roots: &[Cid]) -> Vec<u8> {
    let mut body = vec![0xa2, 0x65];
    body.extend(b"roots");
    // ponytail: up to 23 roots, the short dag-cbor list form; every archive here has one
    body.push(0x80 + roots.len() as u8);
    for root in roots {
        let bytes = root.to_bytes();
        body.extend([0xd8, 0x2a, 0x58, bytes.len() as u8 + 1, 0x00]);
        body.extend(bytes);
    }
    body.push(0x67);
    body.extend(b"version");
    body.push(0x01);
    let mut out = Vec::new();
    leb(body.len() as u64, &mut out);
    out.extend(body);
    out
}

/// Append one block section to a CAR being written.
pub fn put(out: &mut impl Write, cid: &Cid, bytes: &[u8]) -> Result<(), Fail> {
    let id = cid.to_bytes();
    let mut length = Vec::new();
    leb((id.len() + bytes.len()) as u64, &mut length);
    out.write_all(&length)?;
    out.write_all(&id)?;
    out.write_all(bytes)?;
    Ok(())
}

/// DataGroupIndex v2 has a single schema for all shards. Its schema CID is
/// metadata, not a link to another block in the archive.
pub struct Index {
    pub schema: String,
    pub count: u64,
    pub shards: Vec<Cid>,
}

fn pointers(value: &serde_json::Value) -> Option<Vec<Cid>> {
    let items = value.as_array().filter(|items| !items.is_empty())?;
    items
        .iter()
        .map(|item| {
            let fields = item.as_object().filter(|fields| fields.len() == 1)?;
            Cid::try_from(fields.get("/")?.as_str()?).ok().filter(|cid| cid.codec() == crate::cids::DAG_JSON)
        })
        .collect()
}

impl Index {
    pub fn read(root: &serde_json::Value) -> Result<Self, &'static str> {
        if root["version"] != 2 || root.as_object().is_none_or(|fields| fields.len() != 5) {
            return Err("expected a DataGroupIndex with version 2 and only label, version, schema, count and shards");
        }
        let schema = root["schema"].as_str().filter(|text| crate::cids::parses(text)).ok_or("schema must be a CID string")?;
        let count = root["count"].as_u64().filter(|count| *count > 0).ok_or("count must be a positive integer")?;
        let shards = pointers(&root["shards"]).ok_or("shards must be a nonempty array of DAG-JSON links")?;
        Ok(Self { schema: schema.to_owned(), count, shards })
    }

    pub fn groups(shard: &serde_json::Value) -> Result<Vec<Cid>, &'static str> {
        shard
            .as_object()
            .filter(|fields| fields.len() == 1)
            .and_then(|fields| pointers(fields.get("groups")?))
            .ok_or("a shard must contain only groups, a nonempty array of DAG-JSON links")
    }
}
