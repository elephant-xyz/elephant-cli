//! CARs compressed with zstd in small frames: read by `Car`, written by `hash --compress-car`.
//!
//! A reader unpacks only the frames that a block lies in, in memory, so neither side needs the uncompressed file.

use crate::car::Place;
use crate::Fail;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use zstd::zstd_safe;

/// The bytes one frame holds when `pack` writes it.
pub const PIECE: usize = 1 << 20;
/// The most bytes one frame may hold, because any of its blocks needs the whole frame.
pub const LIMIT: usize = 4 << 20;
/// More than any block of a CAR holds: records end at 2 MiB, source chunks at 256 KiB.
const BLOCK: usize = 64 << 20;
/// Unpacked frames kept for the next blocks: more than there are threads, and 128 MB with frames of 1 MB.
const KEPT: usize = 128;

/// Whether a file starts with a zstd frame or with one that zstd skips. No CAR starts like this.
pub fn detect(file: &[u8]) -> bool {
    matches!(file.get(..4), Some([0x28, 0xb5, 0x2f, 0xfd] | [0x50..=0x5f, 0x2a, 0x4d, 0x18]))
}

/// The zstd frame that a reader skips, before its length.
const SKIPPED: [u8; 4] = 0x184d_2a50u32.to_le_bytes();
/// The bytes `append` puts before a frame.
const HEAD: usize = 12;

/// Append `frame`, after a frame that zstd skips and that holds its length, so that a reader can skip it unread.
fn append(frame: &[u8], into: &mut Vec<u8>) {
    into.extend(SKIPPED);
    into.extend(4u32.to_le_bytes());
    into.extend((frame.len() as u32).to_le_bytes());
    into.extend(frame);
}

fn squeeze(bytes: &[u8]) -> std::io::Result<Vec<u8>> {
    let mut packer = zstd::bulk::Compressor::new(zstd::DEFAULT_COMPRESSION_LEVEL)?;
    packer.include_checksum(true)?;
    packer.compress(bytes)
}

/// Part of a CAR in frames of `PIECE` bytes.
pub fn pack(bytes: &[u8], threads: usize) -> std::io::Result<Vec<u8>> {
    let mut out = Vec::new();
    for frame in crate::spread(&bytes.chunks(PIECE).collect::<Vec<_>>(), threads, |piece| squeeze(piece)) {
        append(&frame?, &mut out);
    }
    Ok(out)
}

/// The header of a CAR, under 256 bytes, as a frame that holds it as it is. All headers of one length take the same
/// space, so the final one can replace the placeholder.
pub fn front(header: &[u8]) -> std::io::Result<Vec<u8>> {
    // The magic number, a one-byte size and a checksum, and one last block of raw bytes.
    let mut frame = vec![0x28, 0xb5, 0x2f, 0xfd, 0x24, header.len() as u8];
    frame.extend(&(header.len() as u32 * 8 + 1).to_le_bytes()[..3]);
    frame.extend(header);
    // The checksum is over the content, so it is the one zstd gives.
    let packed = squeeze(header)?;
    frame.extend(&packed[packed.len() - 4..]);
    let mut out = Vec::new();
    append(&frame, &mut out);
    Ok(out)
}

/// One frame of a compressed CAR with the head before it. The head can also cover a frame after it that zstd skips:
/// what an update left out.
pub struct Slot {
    /// Where it sits in the file.
    pub place: Place,
    /// The bytes of the uncompressed CAR in it.
    pub holds: usize,
    /// The bytes of the file that hold nothing.
    pub dead: usize,
}

/// All of a CAR that `pack` and `patch` wrote. `None` for another file, and for one that mining-node could not read.
pub fn slots(map: &[u8]) -> Option<Vec<Slot>> {
    let (mut slots, mut at) = (Vec::new(), 0);
    while at < map.len() {
        let length = map.get(at..at + HEAD)?.strip_prefix(&SKIPPED)?.strip_prefix(&4u32.to_le_bytes())?;
        let end = at + HEAD + u32::from_le_bytes(length.try_into().ok()?) as usize;
        let inside = map.get(at + HEAD..end)?;
        let (frame, dead) = inside.split_at(zstd_safe::find_frame_compressed_size(inside).ok()?);
        let holds = usize::try_from(zstd_safe::get_frame_content_size(frame).ok()??).ok()?;
        // A frame with a checksum and no window of its own, which can be larger than Node takes.
        let checked = frame.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]) && frame[4] & 0x24 == 0x24;
        let skipped =
            dead.is_empty() || dead.starts_with(&SKIPPED) && zstd_safe::find_frame_compressed_size(dead).ok() == Some(dead.len());
        if !checked || !skipped || holds > PIECE || inside.len() > 2 * PIECE {
            return None;
        }
        slots.push(Slot { place: (at, end), holds, dead: dead.len() });
        at = end;
    }
    Some(slots)
}

/// The start of a slot that holds `bytes` now and stays `size` bytes long: what comes after it is skipped.
/// `None` when that does not fit.
pub fn patch(bytes: &[u8], size: usize) -> std::io::Result<Option<Vec<u8>>> {
    let frame = squeeze(bytes)?;
    let mut out = [&SKIPPED[..], &4u32.to_le_bytes(), &((size - HEAD) as u32).to_le_bytes(), &frame].concat();
    match size.checked_sub(out.len()) {
        Some(0) => {}
        Some(rest @ 8..) => {
            out.extend(SKIPPED);
            out.extend((rest as u32 - 8).to_le_bytes());
        }
        _ => return Ok(None),
    }
    Ok(Some(out))
}

/// Where the frames of a compressed CAR are, and those unpacked last. `map` is the file in all calls.
pub struct Frames {
    /// Where each frame starts in the uncompressed CAR, and where it sits in the file.
    table: Vec<(usize, Place)>,
    /// The bytes of the uncompressed CAR.
    pub size: usize,
    /// The frames unpacked last, the newest at the end.
    ready: Mutex<VecDeque<(usize, Arc<Vec<u8>>)>>,
}

impl Frames {
    pub fn new(map: &[u8]) -> Result<Frames, Fail> {
        let (mut table, mut size, mut at) = (Vec::new(), 0, 0);
        while at < map.len() {
            let rest = &map[at..];
            let length =
                zstd_safe::find_frame_compressed_size(rest).map_err(|code| damaged(at, zstd_safe::get_error_name(code)))?;
            // 0 for a frame that zstd skips, and for a real one that holds nothing, which Node's zlib can add.
            let holds = zstd_safe::get_frame_content_size(rest)
                .ok()
                .flatten()
                .and_then(|bytes| usize::try_from(bytes).ok())
                .filter(|bytes| *bytes <= LIMIT)
                .ok_or_else(|| {
                    format!(
                        "it is compressed, but not in zstd frames that name their size and hold at most {LIMIT} bytes; \
                         unpack it first"
                    )
                })?;
            if holds > 0 {
                table.push((size, (at, at + length)));
            } else {
                // Nothing reads it later, so its checksum counts now.
                zstd::bulk::decompress(&rest[..length], 0).map_err(|error| damaged(at, error))?;
            }
            size += holds;
            at += length;
        }
        Ok(Frames { table, size, ready: Mutex::default() })
    }

    /// The frame that holds this byte of the uncompressed CAR.
    fn index(&self, at: usize) -> usize {
        self.table.partition_point(|(start, _)| *start <= at) - 1
    }

    /// Where the frames of a part of the uncompressed CAR sit in the file.
    pub fn held(&self, (at, end): Place) -> Place {
        match at < end {
            true => (self.table[self.index(at)].1 .0, self.table[self.index(end - 1)].1 .1),
            false => (0, 0),
        }
    }

    pub fn bytes(&self, map: &[u8], (mut at, end): Place) -> Result<Vec<u8>, Fail> {
        if end - at > BLOCK {
            return Err(format!("block of {} bytes in a compressed CAR, more than {BLOCK}", end - at).into());
        }
        let mut out = Vec::with_capacity(end - at);
        while at < end {
            let index = self.index(at);
            let frame = self.frame(map, index)?;
            let from = at - self.table[index].0;
            let piece = &frame[from..frame.len().min(from + end - at)];
            out.extend_from_slice(piece);
            at += piece.len();
        }
        Ok(out)
    }

    fn frame(&self, map: &[u8], index: usize) -> Result<Arc<Vec<u8>>, Fail> {
        if let Some((_, frame)) = self.ready.lock().expect("unpacked frames").iter().rev().find(|(at, _)| *at == index) {
            return Ok(frame.clone());
        }
        let (start, (from, to)) = self.table[index];
        let holds = self.table.get(index + 1).map_or(self.size, |next| next.0) - start;
        // Outside the lock: two threads can unpack one frame, but none waits for another.
        let frame = zstd::bulk::decompress(&map[from..to], holds).map_err(|error| damaged(from, error))?;
        if frame.len() != holds {
            return Err(damaged(from, format!("it does not hold the {holds} bytes it names")));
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

/// Worded like the errors of a CAR that is cut short, by which mining-node knows a file it has to replace.
fn damaged(at: usize, reason: impl std::fmt::Display) -> Fail {
    format!("car ends inside a damaged zstd frame at byte {at}: {reason}").into()
}
