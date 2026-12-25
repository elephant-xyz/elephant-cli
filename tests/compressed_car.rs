//! CARs that zstd compressed in frames: `hash` writes them and merges into them, and `validate`,
//! `export-tables` and `upload` read them like the uncompressed CAR.

mod support;

use serde_json::json;
use std::path::Path;
use support::{frame, frames, incompressible_pdf, make_pdf_tar_gz, write_record_with_source, zip_dir, Ran, Scratch};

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

/// Node's zlib adds a frame that holds nothing when a frame ends exactly at the end of its output buffer. mining-node
/// has published CARs with such frames.
#[test]
fn frames_that_hold_nothing_are_skipped() {
    let (scratch, root, car) = base_and_batch();
    let packed: Vec<u8> = car.chunks(100_000).flat_map(|piece| [frame(piece), frame(b"")].concat()).collect();
    std::fs::write(scratch.path("packed.car"), packed).unwrap();
    let checked = scratch.run(&["validate", "packed.car", "--output-csv", "errors.csv", "--expected-root", &root]);
    assert_eq!(checked.code, 0, "{}", checked.stderr);
    let ran = build(&scratch, "packed.car", &root, "next.car", &[]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    let plain = build(&scratch, "base.car", &root, "plain.car", &[]);
    assert_eq!(plain.code, 0, "{}", plain.stderr);
    assert_eq!(std::fs::read(scratch.path("next.car")).unwrap(), std::fs::read(scratch.path("plain.car")).unwrap());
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
        assert!(ran.stderr.contains("base CAR") || ran.stderr.contains("damaged zstd frame"), "case {case}: {}", ran.stderr);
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

/// Unpack what `--compress-car` wrote as mining-node does: before each frame, one that zstd skips and that
/// holds the length of the next. Each frame names its size, at most 1 MiB, and has a checksum.
fn unpack(mut file: &[u8]) -> Vec<u8> {
    let mut car = Vec::new();
    while !file.is_empty() {
        let (head, rest) = file.split_at(12);
        assert_eq!(head[..8], [0x50, 0x2a, 0x4d, 0x18, 4, 0, 0, 0]);
        let (frame, rest) = rest.split_at(u32::from_le_bytes(head[8..].try_into().unwrap()) as usize);
        assert_eq!(frame[4] & 4, 4, "a frame without a checksum");
        let size = zstd::zstd_safe::get_frame_content_size(frame).unwrap().unwrap() as usize;
        assert!((1..=1 << 20).contains(&size), "{size}");
        car.extend(zstd::bulk::decompress(frame, size).unwrap());
        file = rest;
    }
    car
}

#[test]
fn compress_car_writes_the_same_car_in_frames() {
    let (scratch, root, car) = base_and_batch();
    let read = |name: &str| std::fs::read(scratch.path(name)).unwrap();
    // Without identities, without a base, and with one.
    for extra in [&[][..], &["--identity-field", "parcel_identifier"]] {
        let hash = |out, more: &[&str]| scratch.run(&[&["--json", "hash", "old", "--output-car", out][..], extra, more].concat());
        let (plain, small) = (hash("plain.car", &[]), hash("small.car", &["--compress-car"]));
        assert_eq!((small.code, &small.json()["car"]["root"]), (0, &plain.json()["car"]["root"]), "{}", small.stderr);
        assert_eq!(unpack(&read("small.car")), read("plain.car"));
    }
    assert_eq!(unpack(&read("small.car")), car);
    let plain = build(&scratch, "base.car", &root, "plain.car", &[]);
    let small = build(&scratch, "small.car", &root, "next.car", &["--compress-car"]);
    assert_eq!(small.code, 0, "{}", small.stderr);
    assert_eq!(small.json()["records"], plain.json()["records"]);
    assert_eq!(small.json()["car"]["root"], plain.json()["car"]["root"]);
    assert_eq!(unpack(&read("next.car")), read("plain.car"));
}

/// Every file of a directory with its bytes.
fn tree(dir: &Path) -> Vec<(String, Vec<u8>)> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        match path.is_dir() {
            true => found.extend(tree(&path)),
            false => found.push((path.to_string_lossy().into_owned(), std::fs::read(&path).unwrap())),
        }
    }
    found.sort();
    found
}

#[test]
fn a_compressed_car_validates_and_exports_like_the_uncompressed_one() {
    let (scratch, _, car) = base_and_batch();
    // The same file name, so that every output has to be the same but for the time.
    let validate = |bytes: &[u8]| {
        std::fs::write(scratch.path("county.car"), bytes).unwrap();
        let ran = scratch.run(&["--json", "validate", "county.car", "--output-csv", "errors.csv"]);
        let rows: Vec<_> = scratch.rows("errors.csv").into_iter().map(|row| row[..6].to_vec()).collect();
        (ran.code, ran.json(), rows)
    };
    let export = || {
        let _ = std::fs::remove_dir_all(scratch.path("tables"));
        let ran = scratch.run(&["--json", "export-tables", "county.car", "--output", "tables", "--decode-source-documents"]);
        assert_eq!(ran.code, 0, "{}", ran.stderr);
        (ran.json()["root"].clone(), tree(&scratch.path("tables")))
    };
    let (valid, tables) = (validate(&car), export());
    assert_eq!(valid.0, 0);
    // A source chunk that does not hash to its CID.
    let mut altered = car.clone();
    altered[3_000_000] ^= 1;
    let invalid = validate(&altered);
    assert_eq!((invalid.0, &invalid.1["errors"]["integrity"]), (1, &json!(1)));
    for (size, heads) in [(1000, false), (100_000, true), (1 << 20, true)] {
        assert_eq!(validate(&frames(&altered, size, heads)), invalid, "{size}");
        assert_eq!(validate(&frames(&car, size, heads)), valid, "{size}");
        assert!(export() == tables, "{size}");
    }
}

#[test]
fn damage_to_a_compressed_car_is_found_before_it_is_used() {
    let (scratch, root, car) = base_and_batch();
    let good = frames(&car, 100_000, true);
    let mut flipped = good.clone();
    flipped[good.len() / 2] ^= 0xff;
    for damaged in [&flipped[..], &good[..good.len() - 10], &broken(&good)] {
        std::fs::write(scratch.path("county.car"), damaged).unwrap();
        let checked = scratch.run(&["validate", "county.car", "--output-csv", "errors.csv"]);
        assert_eq!(checked.code, 2, "{}", checked.stdout);
        assert!(checked.stderr.contains("zstd frame"), "{}", checked.stderr);
        // With the root, a finding: the caller fetches the CAR again.
        let checked = scratch.run(&["--json", "validate", "county.car", "--output-csv", "errors.csv", "--expected-root", &root]);
        assert_eq!(checked.code, 1, "{}", checked.stderr);
        assert_eq!(checked.json()["errors"]["integrity"], json!(1), "{}", checked.stdout);
        for args in [
            &["export-tables", "county.car", "--output", "tables", "--decode-source-documents"][..],
            &["upload", "county.car", "--api", "http://127.0.0.1:9", "--gateway", "http://127.0.0.1:9"],
        ] {
            let ran = scratch.run(args);
            assert_eq!(ran.code, 2, "{}", ran.stdout);
            assert!(ran.stderr.contains("zstd frame"), "{}", ran.stderr);
        }
        assert!(!scratch.path("tables/property").exists());
    }
}

#[test]
fn the_estimate_with_compress_car_counts_compressed_bytes() {
    let (scratch, root, car) = base_and_batch();
    std::fs::write(scratch.path("small.car"), frames(&car, 1 << 20, true)).unwrap();
    // An image stays out of the CAR.
    std::fs::write(scratch.path("new/p3/photo.png"), incompressible_pdf(5, 1_000_000)).unwrap();
    std::fs::write(scratch.path("new/p2/text.json"), format!("{{\"text\":\"{}\"}}", "a".repeat(3_000_000))).unwrap();
    std::fs::create_dir(scratch.path("zips")).unwrap();
    for name in ["p2", "p3"] {
        zip_dir(&scratch.path(&format!("new/{name}")), &scratch.path(&format!("zips/{name}.zip")));
    }
    let needed = |base: &str, extra: &[&str]| {
        let merge = ["--identity-field", "parcel_identifier", "--base-car", base, "--base-cid", &root];
        let hash = ["--json", "hash", "zips", "--output-car", "next.car", "--keep-free", "1000000000000000000"];
        let ran = scratch.run(&[&hash[..], &merge, extra].concat());
        assert_eq!(ran.code, 2, "{}", ran.stdout);
        ran.json()["needed_bytes"].as_u64().unwrap() - 1_000_000_000_000_000_000
    };
    let size = |name: &str| scratch.path(name).metadata().unwrap().len();
    let (plain, small) = (needed("small.car", &[]), needed("small.car", &["--compress-car"]));
    assert!(plain > small + 2_900_000, "{plain} {small}");
    let inputs = size("small.car") + size("zips/p2.zip") + size("zips/p3.zip");
    assert!((inputs - 1_000_000..inputs).contains(&small), "{small} {inputs}");
    assert_eq!(needed("base.car", &["--compress-car"]) + size("small.car"), small + size("base.car"));
}
