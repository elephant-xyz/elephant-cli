//! CARs that zstd compressed in frames: `hash` writes them and merges into them, and `validate`,
//! `export-tables` and `upload` read them like the uncompressed CAR.

mod support;

use cid::Cid;
use serde_json::json;
use std::collections::BTreeMap;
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
/// holds the length of the next. Each frame names its size, at most 1 MiB, and has a checksum. The length can also
/// cover one more frame that zstd skips, over what an update left out.
fn unpack(mut file: &[u8]) -> Vec<u8> {
    let mut car = Vec::new();
    while !file.is_empty() {
        let (head, rest) = file.split_at(12);
        assert_eq!(head[..8], [0x50, 0x2a, 0x4d, 0x18, 4, 0, 0, 0]);
        let (frame, rest) = rest.split_at(u32::from_le_bytes(head[8..].try_into().unwrap()) as usize);
        assert_eq!(frame[4] & 0x24, 0x24, "a frame without a checksum or with a window of its own");
        let (frame, rest_of_it) = frame.split_at(zstd::zstd_safe::find_frame_compressed_size(frame).unwrap());
        if !rest_of_it.is_empty() {
            assert_eq!(rest_of_it[..4], [0x50, 0x2a, 0x4d, 0x18]);
            assert_eq!(u32::from_le_bytes(rest_of_it[4..8].try_into().unwrap()) as usize, rest_of_it.len() - 8);
        }
        let size = zstd::zstd_safe::get_frame_content_size(frame).unwrap().unwrap() as usize;
        assert!(size <= 1 << 20, "{size}");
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

/// Whether a copy in this directory can share its blocks with the original until one of them changes.
fn clones(scratch: &Scratch) -> bool {
    std::fs::write(scratch.path("one"), "clone").unwrap();
    let flag = if cfg!(target_os = "macos") { "-c" } else { "--reflink=always" };
    let copied = std::process::Command::new("cp").args([flag, "one", "two"]).current_dir(&scratch.0).output().unwrap();
    copied.status.success()
}

/// A compressed base with two large sources and a small record between them, and a batch that changes the small one
/// and adds a record before all others, so that every record gets another place in the shard.
fn large_base() -> (Scratch, String) {
    let scratch = Scratch::new();
    scratch.lexicon_source_document();
    for (id, seed) in [("P-2", 7), ("P-4", 9)] {
        let large = make_pdf_tar_gz(&incompressible_pdf(seed, 20_000_000));
        write_record_with_source(&scratch, &format!("old/{id}"), id, "LOT", &large);
    }
    write_record_with_source(&scratch, "old/P-3", "P-3", "LOT 3", &make_pdf_tar_gz(b"%PDF-1.4\nsmall\n"));
    write_record_with_source(&scratch, "new/P-3", "P-3", "LOT 3 UPDATED", &make_pdf_tar_gz(b"%PDF-1.4\nlater\n"));
    write_record_with_source(&scratch, "new/P-1", "P-1", "LOT 1", &make_pdf_tar_gz(b"%PDF-1.4\nfirst\n"));
    let hash = ["--json", "hash", "old", "--output-car", "base.car", "--compress-car", "--identity-field", "parcel_identifier"];
    let base = scratch.run(&hash);
    assert_eq!(base.code, 0, "{}", base.stderr);
    let root = base.json()["car"]["root"].as_str().unwrap().to_owned();
    let read_only = std::os::unix::fs::PermissionsExt::from_mode(0o444);
    std::fs::set_permissions(scratch.path("base.car"), read_only).unwrap();
    (scratch, root)
}

/// Merge `new` into a base with and without compression, and compare the two and what `validate` finds.
fn update(scratch: &Scratch, base: &str, root: &str, out: &str) -> String {
    let before = std::fs::read(scratch.path(base)).unwrap();
    let whole = build(scratch, base, root, "whole.car", &[]);
    let next = build(scratch, base, root, out, &["--compress-car"]);
    assert_eq!((whole.code, next.code), (0, 0), "{} {}", whole.stderr, next.stderr);
    assert_eq!(next.json()["records"], whole.json()["records"]);
    assert!(blocks(scratch, out) == blocks(scratch, "whole.car"));
    let root = whole.json()["car"]["root"].as_str().unwrap().to_owned();
    let checked = scratch.run(&["--json", "validate", out, "--output-csv", "errors.csv", "--expected-root", &root]);
    assert_eq!(checked.code, 0, "{}", checked.stdout);
    assert_eq!(checked.json()["blocks"], next.json()["car"]["blocks"]);
    assert!(std::fs::read(scratch.path(base)).unwrap() == before);
    root
}

/// The root and the blocks of a CAR, compressed by the CLI or not.
fn blocks(scratch: &Scratch, name: &str) -> (Cid, BTreeMap<String, Vec<u8>>) {
    let mut car = std::fs::read(scratch.path(name)).unwrap();
    if car.starts_with(&[0x50, 0x2a, 0x4d, 0x18]) {
        car = unpack(&car);
    }
    std::fs::write(scratch.path("unpacked.car"), car).unwrap();
    let (root, blocks) = support::read_car_blocks(&scratch.path("unpacked.car"));
    (root, blocks.into_iter().map(|(cid, block)| (cid, block.bytes)).collect())
}

#[test]
fn an_update_leaves_most_of_a_compressed_base_where_it_is() {
    let (scratch, root) = large_base();
    update(&scratch, "base.car", &root, "next.car");
    if clones(&scratch) {
        let (base, next) = (std::fs::read(scratch.path("base.car")).unwrap(), std::fs::read(scratch.path("next.car")).unwrap());
        assert!(next[1_000_000..19_000_000] == base[1_000_000..19_000_000]);
        assert!(next[21_500_000..39_000_000] == base[21_500_000..39_000_000]);
    }
}

#[test]
fn updates_of_updates_write_the_car_in_full_once_too_much_of_it_is_dead() {
    let (scratch, mut root) = large_base();
    let size = |name: &str| scratch.path(name).metadata().unwrap().len();
    // Each round replaces a source of 1.5 MB that lies between the old records and those of a later round.
    let mut sizes = Vec::new();
    let mut base = "base.car".to_owned();
    for round in 0..8 {
        std::fs::remove_dir_all(scratch.path("new")).unwrap();
        for (id, seed) in [("P-3".to_owned(), 100 + round), (format!("P-9{round}"), 200 + round)] {
            let source = make_pdf_tar_gz(&incompressible_pdf(seed, 1_500_000));
            write_record_with_source(&scratch, &format!("new/{id}"), &id, &format!("LOT {round}"), &source);
        }
        let next = format!("next{round}.car");
        root = update(&scratch, &base, &root, &next);
        sizes.push(size(&next) - size("whole.car"));
        base = next;
    }
    // `whole.car` is not compressed, but the sources are not compressible.
    match clones(&scratch) {
        true => {
            assert!(sizes.iter().any(|dead| *dead > 1_000_000), "{sizes:?}");
            assert!(sizes.windows(2).any(|pair| pair[1] + 1_000_000 < pair[0]), "{sizes:?}");
            assert!(sizes.iter().all(|dead| *dead < 7_000_000), "{sizes:?}");
        }
        false => assert!(sizes.iter().all(|dead| *dead < 100_000), "{sizes:?}"),
    }
}

/// A CAR can hold a block twice, and only the first copy is what readers use.
#[test]
fn a_damaged_second_copy_and_unreachable_blocks_do_not_stay() {
    let (scratch, root) = large_base();
    let (_, held) = blocks(&scratch, "base.car");
    let chunks: Vec<_> = held.iter().filter(|(_, bytes)| bytes.len() == 1 << 18).take(2).collect();
    let mut damaged = chunks[0].1.clone();
    damaged[1000] ^= 1;
    let unreachable = support::text("nobody links here");
    let mut sections = Vec::new();
    let too_long = vec![0; (64 << 20) + 1];
    for (cid, bytes) in [
        (Cid::try_from(chunks[0].0.as_str()).unwrap(), &damaged),
        (Cid::try_from(chunks[0].0.as_str()).unwrap(), &too_long),
        (unreachable.cid, &unreachable.bytes),
        (Cid::try_from(chunks[1].0.as_str()).unwrap(), chunks[1].1),
    ] {
        sections.extend(support::section(&cid, bytes));
    }
    let base = [std::fs::read(scratch.path("base.car")).unwrap(), frames(&sections, 1 << 20, true)].concat();
    std::fs::write(scratch.path("copies.car"), base).unwrap();
    let whole = build(&scratch, "copies.car", &root, "whole.car", &[]);
    let next = build(&scratch, "copies.car", &root, "next.car", &["--compress-car"]);
    assert_eq!(next.code, 0, "{}", next.stderr);
    assert!(blocks(&scratch, "next.car") == blocks(&scratch, "whole.car"));
    let new_root = whole.json()["car"]["root"].as_str().unwrap().to_owned();
    let checked = scratch.run(&["--json", "validate", "next.car", "--output-csv", "errors.csv", "--expected-root", &new_root]);
    assert_eq!(checked.code, 0, "{}", checked.stdout);
    assert_eq!(checked.json()["blocks"], next.json()["car"]["blocks"]);
}

/// `frames` can give a CAR that is like those of `--compress-car`, but that mining-node cannot read.
#[test]
fn a_base_in_other_frames_is_written_in_full() {
    let (scratch, root) = large_base();
    let base = std::fs::read(scratch.path("base.car")).unwrap();
    let head = |at: usize| u32::from_le_bytes(base[at + 8..at + 12].try_into().unwrap()) as usize + 12;
    let (first, second) = (head(0), head(head(0)));
    let mut two_in_one = base.clone();
    let both = (second + head(first + second) - 12) as u32;
    two_in_one[first + 8..first + 12].copy_from_slice(&both.to_le_bytes());
    let car = unpack(&base);
    let header = car.len() - unpack(&base[first..]).len();
    let mut unchecked = zstd::bulk::Compressor::new(3).unwrap();
    let plain = unchecked.compress(&car[header..header + (1 << 20)]).unwrap();
    let headed = |frame: &[u8]| [&base[first..first + 8], &(frame.len() as u32).to_le_bytes(), frame].concat();
    let no_checksum = [&base[..first], &headed(&plain), &base[first + second..]].concat();
    // Node refuses to unpack a frame that asks for so much memory.
    let mut wide = zstd::bulk::Compressor::new(3).unwrap();
    wide.set_parameter(zstd::zstd_safe::CParameter::ChecksumFlag(true)).unwrap();
    let mut window = wide.compress(&car[header..header + (1 << 20)]).unwrap();
    assert_eq!(window[4] & 0x20, 0x20);
    window[4] &= !0x20;
    window.insert(5, 18 << 3);
    let window = [&base[..first], &headed(&window), &base[first + second..]].concat();
    let too_large = [&base[..first], &frames(&car[header..], 3 << 20, true)].concat();
    for (name, bytes) in
        [("two.car", two_in_one), ("unchecked.car", no_checksum), ("window.car", window), ("large.car", too_large)]
    {
        std::fs::write(scratch.path(name), bytes).unwrap();
        update(&scratch, name, &root, "next.car");
    }
}

/// These paths lead to the base only once `hash` has made the folders of its outputs.
#[test]
fn no_output_path_can_replace_the_base_or_another_output() {
    let (scratch, root) = large_base();
    let before = std::fs::read(scratch.path("base.car")).unwrap();
    std::os::unix::fs::symlink("later", scratch.path("broken")).unwrap();
    std::os::unix::fs::symlink("absent/../base.car", scratch.path("link.csv")).unwrap();
    for (car, csv) in [
        ("missing/../base.car", "hash.csv"),
        ("broken/../base.car", "later/hash.csv"),
        ("absent/next.car", "link.csv"),
        ("out.car", "other/../out.car"),
    ] {
        let ran = build(&scratch, "base.car", &root, car, &["--compress-car", "--output-csv", csv]);
        assert_eq!(ran.code, 2, "{car} {csv}: {}", ran.stdout);
        assert!(std::fs::read(scratch.path("base.car")).unwrap() == before, "{car} {csv}");
        assert!(!scratch.path("out.car").exists());
    }
}

#[test]
fn a_killed_update_leaves_the_base_as_it_was() {
    let (scratch, root) = large_base();
    let before = std::fs::read(scratch.path("base.car")).unwrap();
    let merge = ["--identity-field", "parcel_identifier", "--base-car", "base.car", "--base-cid", &root];
    for wait in (0..200).step_by(20) {
        let args = [&["hash", "new", "--output-car", "next.car", "--compress-car"][..], &merge].concat();
        let mut run = scratch.command(&args, &[]).stdout(std::process::Stdio::null()).spawn().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(wait));
        run.kill().unwrap();
        run.wait().unwrap();
        assert!(std::fs::read(scratch.path("base.car")).unwrap() == before, "{wait}");
    }
    update(&scratch, "base.car", &root, "next.car");
}

/// The bytes that `hash` asks for beside `--keep-free`.
fn estimate(scratch: &Scratch, base: &str, root: &str, extra: &[&str]) -> u64 {
    let ran = build(scratch, base, root, "next.car", &[&["--keep-free", "1000000000000000000"], extra].concat());
    assert_eq!(ran.code, 2, "{}", ran.stdout);
    ran.json()["needed_bytes"].as_u64().unwrap() - 1_000_000_000_000_000_000
}

#[test]
fn the_estimate_counts_a_tenth_of_a_base_that_can_stay_in_place() {
    let (scratch, root) = large_base();
    let car = unpack(&std::fs::read(scratch.path("base.car")).unwrap());
    // The same bytes, but the header is not alone in its frame.
    std::fs::write(scratch.path("other.car"), frames(&car, 1 << 20, true)).unwrap();
    let size = |name: &str| scratch.path(name).metadata().unwrap().len();
    let inputs = estimate(&scratch, "other.car", &root, &["--compress-car"]) - size("other.car");
    let base = size("base.car") / if clones(&scratch) { 10 } else { 1 };
    assert_eq!(estimate(&scratch, "base.car", &root, &["--compress-car"]), inputs + base);
}
