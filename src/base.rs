//! The base CAR of an incremental build: a plain file, or one compressed with zstd in small frames.
//!
//! Only the frames that a block lies in are unpacked, in memory, so a compressed base needs no disk space.

use crate::car::{self, Car, Place};
use crate::Fail;
use cid::Cid;
use memmap2::{Advice, Mmap, UncheckedAdvice};
use std::borrow::Cow;
use std::collections::VecDeque;
use std::fs::File;
use std::path::Path;
use std::sync::{Arc, Mutex};
use zstd::zstd_safe;

/// The most bytes one frame may hold, because any of its blocks needs the whole frame.
const LIMIT: usize = 4 << 20;
/// More than any block of a base holds: records end at 2 MiB, source chunks at 256 KiB.
const BLOCK: usize = 64 << 20;
/// Unpacked frames kept for the next blocks: more than there are threads, and 128 MB with frames of 1 MB.
const KEPT: usize = 128;
/// Enough bytes for the length and the CID of a block, whose digest has at most 64 bytes.
const HEAD: usize = 128;

pub enum Base {
    Plain(Car),
    Packed { frames: Frames, roots: Vec<Cid>, span: Place },
}

impl Base {
    pub fn open(path: &Path) -> Result<Base, Fail> {
        let Some(map) = compressed(path)? else {
            return Ok(Base::Plain(Car::open(path)?));
        };
        let frames = Frames::new(map)?;
        let (roots, span) = car::front(&frames.bytes((0, frames.size.min(LIMIT)))?, frames.size)?;
        Ok(Base::Packed { frames, roots, span })
    }

    pub fn roots(&self) -> &[Cid] {
        match self {
            Base::Plain(car) => &car.roots,
            Base::Packed { roots, .. } => roots,
        }
    }

    pub fn bytes(&self, place: Place) -> Result<Cow<'_, [u8]>, Fail> {
        match self {
            Base::Plain(car) => Ok(Cow::Borrowed(car.bytes(place))),
            Base::Packed { frames, .. } => Ok(Cow::Owned(frames.bytes(place)?)),
        }
    }

    /// Every block in file order: its CID and where its bytes sit in the uncompressed CAR.
    pub fn blocks(&self) -> Box<dyn Iterator<Item = Result<(Cid, Place), Fail>> + '_> {
        let (frames, (mut at, end)) = match self {
            Base::Plain(car) => return Box::new(car.blocks()),
            Base::Packed { frames, span, .. } => (frames, *span),
        };
        Box::new(std::iter::from_fn(move || {
            let block = (at < end).then(|| car::section(&frames.bytes((at, end.min(at + HEAD)))?, at, end))?;
            at = block.as_ref().map_or(end, |(_, place)| place.1);
            Some(block)
        }))
    }
}

/// The bytes a base takes when it is not compressed.
pub fn size(path: &Path) -> Result<u64, Fail> {
    Ok(match compressed(path)? {
        Some(map) => Frames::new(map)?.size as u64,
        None => path.metadata()?.len(),
    })
}

/// The file, if it starts with a zstd frame or with one that zstd skips. No CAR starts like this.
fn compressed(path: &Path) -> Result<Option<Mmap>, Fail> {
    // SAFETY: as in `Car::open`: read-only, and not written while it is used.
    let map = unsafe { Mmap::map(&File::open(path)?)? };
    let packed = matches!(map.get(..4), Some([0x28, 0xb5, 0x2f, 0xfd] | [0x50..=0x5f, 0x2a, 0x4d, 0x18]));
    Ok(packed.then_some(map))
}

pub struct Frames {
    map: Mmap,
    /// Where each frame starts in the uncompressed CAR, and where it sits in the file.
    table: Vec<(usize, Place)>,
    /// The bytes of the uncompressed CAR.
    size: usize,
    /// The frames unpacked last, the newest at the end.
    ready: Mutex<VecDeque<(usize, Arc<Vec<u8>>)>>,
}

impl Frames {
    fn new(map: Mmap) -> Result<Frames, Fail> {
        let (mut table, mut size, mut at) = (Vec::new(), 0, 0);
        while at < map.len() {
            let rest = &map[at..];
            let length = zstd_safe::find_frame_compressed_size(rest)
                .map_err(|code| format!("damaged zstd frame at byte {at}: {}", zstd_safe::get_error_name(code)))?;
            // 0 for a frame that zstd skips. A real frame (it starts with 0x28) that holds nothing would never be read.
            let holds = zstd_safe::get_frame_content_size(rest)
                .ok()
                .flatten()
                .and_then(|bytes| usize::try_from(bytes).ok())
                .filter(|bytes| *bytes <= LIMIT && (*bytes > 0 || rest[0] != 0x28))
                .ok_or_else(|| {
                    format!(
                        "it is compressed, but not in zstd frames that name their size and hold 1 to {LIMIT} bytes; \
                         unpack it first"
                    )
                })?;
            if holds > 0 {
                table.push((size, (at, at + length)));
            }
            size += holds;
            at += length;
        }
        Ok(Frames { map, table, size, ready: Mutex::default() })
    }

    fn bytes(&self, (mut at, end): Place) -> Result<Vec<u8>, Fail> {
        if end - at > BLOCK {
            return Err(format!("block of {} bytes in the base CAR, more than {BLOCK}", end - at).into());
        }
        let mut out = Vec::with_capacity(end - at);
        while at < end {
            let index = self.table.partition_point(|(start, _)| *start <= at) - 1;
            let frame = self.frame(index)?;
            let from = at - self.table[index].0;
            let piece = &frame[from..frame.len().min(from + end - at)];
            out.extend_from_slice(piece);
            at += piece.len();
        }
        Ok(out)
    }

    fn frame(&self, index: usize) -> Result<Arc<Vec<u8>>, Fail> {
        if let Some((_, frame)) = self.ready.lock().expect("unpacked frames").iter().rev().find(|(at, _)| *at == index) {
            return Ok(frame.clone());
        }
        let (start, (from, to)) = self.table[index];
        let holds = self.table.get(index + 1).map_or(self.size, |next| next.0) - start;
        // Outside the lock: two threads can unpack one frame, but none waits for another.
        // The file is read in one go, because macOS otherwise reads it page by page. Its pages are the first to leave
        // memory afterwards, or a large base pushes out what other programs still use.
        let _ = self.map.advise_range(Advice::WillNeed, from, to - from);
        let frame = zstd::bulk::decompress(&self.map[from..to], holds)
            .map_err(|error| format!("damaged zstd frame at byte {from} of the base CAR: {error}"))?;
        // SAFETY: the map is shared and read-only, so a later read gets the same bytes from the file again.
        let _ = unsafe { self.map.unchecked_advise_range(UncheckedAdvice::DontNeed, from, to - from) };
        if frame.len() != holds {
            return Err(format!("zstd frame at byte {from} of the base CAR does not hold the {holds} bytes it names").into());
        }
        let frame = Arc::new(frame);
        let mut ready = self.ready.lock().expect("unpacked frames");
        if ready.len() == KEPT {
            ready.pop_front();
        }
        ready.push_back((index, frame.clone()));
        Ok(frame)
    }
}
