//! `elephant-cli hash --base-car` with a base that zstd compressed in frames.

mod support;

use serde_json::json;
use support::{incompressible_pdf, make_pdf_tar_gz, write_record_with_source, Ran, Scratch};

/// One frame with its size and a checksum.
fn frame(bytes: &[u8]) -> Vec<u8> {
    let mut packer = zstd::bulk::Compressor::new(3).unwrap();
    packer.include_checksum(true).unwrap();
    packer.compress(bytes).unwrap()
}

/// Compress each `size` bytes of a CAR on their own. With `heads`, a frame that zstd skips comes before each.
fn frames(car: &[u8], size: usize, heads: bool) -> Vec<u8> {
    let mut out = Vec::new();
    for piece in car.chunks(size) {
        let frame = frame(piece);
        if heads {
            out.extend(0x184d_2a50u32.to_le_bytes());
            out.extend(4u32.to_le_bytes());
            out.extend((frame.len() as u32).to_le_bytes());
        }
        out.extend(frame);
    }
    out
}

/// A base of two records, one with a source of 5 MB, and a batch that changes one record and adds one.
fn base_and_batch() -> (Scratch, String, Vec<u8>) {
    let scratch = Scratch::new();
    scratch.lexicon_source_document();
    let large = make_pdf_tar_gz(&incompressible_pdf(111, 5_000_000));
    write_record_with_source(&scratch, "old/p1", "P-1", "LOT 1", &large);
    write_record_with_source(&scratch, "old/p2", "P-2", "LOT 2", &make_pdf_tar_gz(b"%PDF-1.4\nsmall\n"));
    write_record_with_source(&scratch, "new/p2", "P-2", "LOT 2 UPDATED", &large);
    write_record_with_source(&scratch, "new/p3", "P-3", "LOT 3", &make_pdf_tar_gz(b"%PDF-1.4\nother\n"));
    let base = scratch.run(&["--json", "hash", "old", "--output-car", "base.car", "--identity-field", "parcel_identifier"]);
    assert_eq!(base.code, 0, "{}", base.stderr);
    let root = base.json()["car"]["root"].as_str().unwrap().to_owned();
    let car = std::fs::read(scratch.path("base.car")).unwrap();
    (scratch, root, car)
}

/// The same frames, but the last byte is wrong.
fn broken(frames: &[u8]) -> Vec<u8> {
    let (last, rest) = frames.split_last().unwrap();
    [rest, &[!last]].concat()
}

fn build(scratch: &Scratch, base: &str, root: &str, out: &str, extra: &[&str]) -> Ran {
    let merge = ["--identity-field", "parcel_identifier", "--base-car", base, "--base-cid", root];
    scratch.run(&[&["--json", "hash", "new", "--output-car", out][..], &merge, extra].concat())
}

#[test]
fn a_base_in_frames_gives_the_same_car_as_the_uncompressed_one() {
    let (scratch, root, car) = base_and_batch();
    let plain = build(&scratch, "base.car", &root, "plain.car", &[]);
    assert_eq!(plain.code, 0, "{}", plain.stderr);
    assert_eq!(plain.json()["records"]["preserved"], json!(1));
    // Most blocks lie across several of the small frames.
    for (size, heads) in [(1000, false), (100_000, true), (1 << 20, true)] {
        let packed = frames(&car, size, heads);
        std::fs::write(scratch.path("base.car.zst"), &packed).unwrap();
        let ran = build(&scratch, "base.car.zst", &root, "next.car", &[]);
        assert_eq!(ran.code, 0, "{size}: {}", ran.stderr);
        assert_eq!(ran.json()["records"], plain.json()["records"]);
        assert_eq!(ran.json()["car"]["root"], plain.json()["car"]["root"]);
        assert_eq!(std::fs::read(scratch.path("next.car")).unwrap(), std::fs::read(scratch.path("plain.car")).unwrap());
        assert_eq!(std::fs::read(scratch.path("base.car.zst")).unwrap(), packed);
    }
}

#[test]
fn a_base_compressed_without_small_frames_is_refused_with_the_reason() {
    let (scratch, root, car) = base_and_batch();
    // What `zstd base.car` writes for a CAR above the limit, and what it writes when it does not know the size.
    let whole = zstd::bulk::compress(&[&car[..], &vec![0; 4 << 20]].concat(), 3).unwrap();
    let unsized_frame = zstd::stream::encode_all(&car[..], 3).unwrap();
    for bytes in [whole, unsized_frame] {
        std::fs::write(scratch.path("base.car.zst"), bytes).unwrap();
        let ran = build(&scratch, "base.car.zst", &root, "next.car", &[]);
        assert_eq!(ran.code, 2, "{}", ran.stdout);
        assert!(ran.stderr.contains("base CAR base.car.zst: it is compressed, but not in"), "{}", ran.stderr);
        assert!(ran.stderr.contains("unpack it first"), "{}", ran.stderr);
        assert!(!scratch.path("next.car").exists());
    }
}

#[test]
fn damage_to_what_is_read_of_a_compressed_base_never_gives_a_car() {
    let (scratch, root, car) = base_and_batch();
    let packed = frames(&car, 100_000, true);
    let first = 12 + u32::from_le_bytes(packed[8..12].try_into().unwrap()) as usize;
    let mut damaged = vec![
        packed[..packed.len() - 10].to_vec(),
        packed[..first].to_vec(),
        packed[first..].to_vec(),
        [&packed[first..], &packed[..first]].concat(),
        [&packed[..], b"more"].concat(),
        [&packed[..], &broken(&frame(b""))].concat(),
        broken(&packed),
    ];
    for at in (0..packed.len()).step_by(packed.len() / 20) {
        let mut flipped = packed.clone();
        flipped[at] ^= 0xff;
        damaged.push(flipped);
    }
    for (case, bytes) in damaged.iter().enumerate() {
        std::fs::write(scratch.path("base.car.zst"), bytes).unwrap();
        let ran = build(&scratch, "base.car.zst", &root, "next.car", &[]);
        assert_eq!(ran.code, 2, "case {case}: {}", ran.stdout);
        assert!(ran.stderr.contains("base CAR"), "case {case}: {}", ran.stderr);
        assert!(!scratch.path("next.car").exists());
    }
}

#[test]
fn the_estimate_counts_what_a_compressed_base_holds() {
    let (scratch, root, car) = base_and_batch();
    std::fs::write(scratch.path("base.car.zst"), frames(&car, 100_000, true)).unwrap();
    let needed = |base: &str| {
        let ran = build(&scratch, base, &root, "next.car", &["--keep-free", "1000000000000000000"]);
        assert_eq!(ran.code, 2, "{}", ran.stdout);
        assert_eq!(ran.json()["error_kind"], "insufficient_disk_space");
        ran.json()["needed_bytes"].as_u64().unwrap()
    };
    assert_eq!(needed("base.car.zst"), needed("base.car"));
}
