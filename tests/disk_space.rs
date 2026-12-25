//! The disk space `hash` and `export-tables` need: refused before anything is written, given up
//! while writing, and in both cases without a trace in the files that were there before.

mod support;

use serde_json::Value;
use std::collections::BTreeMap;
use std::path::Path;
use support::{zip_dir, Ran, Scratch};

/// Every file below a directory with its bytes, and every directory and broken link with none.
fn tree(dir: &Path) -> BTreeMap<String, Option<Vec<u8>>> {
    let mut found = BTreeMap::new();
    let mut open = vec![dir.to_path_buf()];
    while let Some(next) = open.pop() {
        for entry in std::fs::read_dir(next).unwrap() {
            let path = entry.unwrap().path();
            let name = path.strip_prefix(dir).unwrap().to_string_lossy().into_owned();
            if path.is_dir() {
                found.insert(name, None);
                open.push(path);
                continue;
            }
            found.insert(name, std::fs::read(&path).ok());
        }
    }
    found
}

/// The refusal of a run that lacks space, on stdout and by exit code.
fn refused(ran: &Ran) -> Value {
    assert_eq!(ran.code, 2, "stdout={} stderr={}", ran.stdout, ran.stderr);
    let report = ran.json();
    assert_eq!(report["error_kind"], "insufficient_disk_space", "{report}");
    assert!(report["available_bytes"].is_u64(), "{report}");
    assert!(ran.stderr.contains(report["error"].as_str().unwrap()), "{}", ran.stderr);
    report
}

const TB: u64 = 1_000_000_000_000;
/// More than any disk has: 1,000,000 TB.
const HUGE: u64 = 1_000_000 * TB;

#[test]
fn hash_refuses_before_writing_and_names_both_numbers() {
    let scratch = Scratch::new();
    scratch.lexicon();
    scratch.copy("hash/batch/county", "county");
    let first = ["--output-csv", "base.csv", "--output-car", "base.car", "--identity-field", "parcel_identifier"];
    let base = scratch.run(&[&["--json", "hash", "county"][..], &first].concat());
    assert_eq!(base.code, 0, "{}", base.stderr);
    let root = base.json()["car"]["root"].as_str().unwrap().to_owned();
    for (name, bytes) in [("next.car", "an earlier CAR"), ("next.csv", "an earlier CSV")] {
        std::fs::write(scratch.path(name), bytes).unwrap();
    }
    let before = tree(&scratch.0);
    let huge = HUGE.to_string();
    let plain =
        ["county", "--output-csv", "next.csv", "--output-car", "next.car", "--output-zip", "new/zips", "--keep-free", &huge];
    let merge = [&plain[..], &["--identity-field", "parcel_identifier", "--base-car", "base.car", "--base-cid", &root]].concat();

    let mut estimates = Vec::new();
    for args in [&plain[..], &merge] {
        let ran = scratch.run(&[&["--json", "hash"][..], args].concat());
        let report = refused(&ran);
        assert!(report["available_bytes"].as_u64().unwrap() < HUGE, "{report}");
        estimates.push(report["needed_bytes"].as_u64().unwrap() - HUGE);
        assert_eq!(tree(&scratch.0), before, "a refused run writes nothing");
    }
    // The base CAR is copied into the new one, so it counts in full.
    let car = std::fs::metadata(scratch.path("base.car")).unwrap().len();
    assert_eq!(estimates[1], estimates[0] + car);

    // The CAR replaces a link to a device, so it takes space next to it.
    std::os::unix::fs::symlink("/dev/null", scratch.path("null.car")).unwrap();
    refused(&scratch.run(&["--json", "hash", "county", "--output-car", "null.car", "--keep-free", &huge]));
    assert!(scratch.path("null.car").is_symlink());

    let text = scratch.run(&[&["hash"][..], &plain].concat());
    assert_eq!((text.code, text.stdout.as_str()), (2, ""));
    assert!(text.stderr.starts_with("error: insufficient disk space"), "{}", text.stderr);
    assert!(text.stderr.contains("1000000.0 TB") && text.stderr.contains("B available"), "{}", text.stderr);
}

#[test]
fn the_estimate_of_hash_covers_what_it_writes() {
    let scratch = Scratch::new();
    scratch.lexicon();
    scratch.copy("hash/batch/county", "county");
    // A ZIP packs this text to a small part of what it takes in the CAR.
    let property = scratch.path("county/prop-a/property.json");
    let mut value: Value = serde_json::from_slice(&std::fs::read(&property).unwrap()).unwrap();
    value["property_legal_description_text"] = "LOT 1 BLOCK A ".repeat(20_000).into();
    std::fs::write(&property, value.to_string()).unwrap();
    std::fs::create_dir(scratch.path("long")).unwrap();
    zip_dir(&scratch.path("county/prop-a"), &scratch.path("long/one.zip"));
    let size = |name: &str| std::fs::metadata(scratch.path(name)).unwrap().len();
    for (keys, name) in [(&[][..], "plain"), (&["--identity-field", "parcel_identifier"][..], "keyed")] {
        let (car, csv, zips) = (format!("{name}.car"), format!("{name}.csv"), format!("{name}-zips"));
        let args =
            [&["--json", "hash", "long", "--output-car", &car, "--output-csv", &csv, "--output-zip", &zips][..], keys].concat();
        let huge = HUGE.to_string();
        let estimate =
            refused(&scratch.run(&[&args[..], &["--keep-free", &huge]].concat()))["needed_bytes"].as_u64().unwrap() - HUGE;
        let ran = scratch.run(&args);
        assert_eq!(ran.code, 0, "{}", ran.stderr);
        let written = size(&car) + size(&format!("{zips}/one.zip"));
        assert!(size(&car) > 10 * size("long/one.zip"), "the record must be compressible");
        assert!((written..written * 5 / 4).contains(&estimate), "{estimate} estimated, {written} written");
    }
}

#[test]
fn export_tables_refuses_before_writing_when_less_is_free_than_to_keep() {
    let scratch = Scratch::new();
    scratch.lexicon();
    scratch.copy("export-tables", "in");
    let before = tree(&scratch.0);
    let huge = HUGE.to_string();
    let args = ["export-tables", "in/county.car", "--output", "tables", "--keep-free", &huge];
    let ran = scratch.run(&[&["--json"][..], &args].concat());
    let report = refused(&ran);
    assert!(report.get("needed_bytes").is_none(), "the size of the tables is not known: {report}");
    let text = scratch.run(&args);
    assert_eq!((text.code, text.stdout.as_str()), (2, ""));
    assert!(text.stderr.contains("1000000.0 TB to keep free") && text.stderr.contains("B available"), "{}", text.stderr);
    assert_eq!(tree(&scratch.0), before);
}

#[test]
fn the_estimate_leaves_out_files_that_no_output_holds() {
    let scratch = Scratch::new();
    scratch.lexicon();
    scratch.copy("hash/batch/county", "county");
    scratch.copy("hash/batch/county/prop-a", "zipped");
    zip_dir(&scratch.path("zipped"), &scratch.path("county/zipped.zip"));
    let huge = HUGE.to_string();
    let args = ["--json", "hash", "county", "--output-car", "a.car", "--output-zip", "zips", "--keep-free", &huge];
    let before = refused(&scratch.run(&args))["needed_bytes"].clone();
    // A file of another kind, and what macOS puts next to a source in a ZIP.
    let megabyte = "x".repeat(1 << 20);
    support::write_file(&scratch.path("county/prop-a"), "old.car", &megabyte);
    support::write_file(&scratch.path("zipped"), "old.car", &megabyte);
    support::write_file(&scratch.path("zipped"), "__MACOSX/._capture.tar.gz", &megabyte);
    zip_dir(&scratch.path("zipped"), &scratch.path("county/zipped.zip"));
    assert_eq!(refused(&scratch.run(&args))["needed_bytes"], before);
}

#[test]
fn hashed_zips_replace_the_inputs_of_a_batch_only_when_the_run_succeeds() {
    let scratch = Scratch::new();
    scratch.lexicon();
    scratch.copy("hash/batch/county/prop-a", "one");
    std::fs::create_dir(scratch.path("zips")).unwrap();
    zip_dir(&scratch.path("one"), &scratch.path("zips/one.zip"));
    std::fs::write(scratch.path("zips/two.zip"), "not a ZIP").unwrap();
    let before = tree(&scratch.path("zips"));
    let args = ["hash", "zips", "--output-zip", "zips", "--output-car", "a.car", "--identity-field", "parcel_identifier"];
    assert_eq!(scratch.run(&args).code, 2);
    assert_eq!(tree(&scratch.path("zips")), before);

    std::fs::remove_file(scratch.path("zips/two.zip")).unwrap();
    let ran = scratch.run(&args);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert_ne!(tree(&scratch.path("zips"))["one.zip"], before["one.zip"]);
}

#[test]
fn a_hashed_zip_goes_to_the_file_behind_a_link_even_before_it_exists() {
    let scratch = Scratch::new();
    scratch.lexicon();
    scratch.copy("hash/single/property", "property");
    std::fs::create_dir(scratch.path("real")).unwrap();
    std::os::unix::fs::symlink("real/hashed.zip", scratch.path("link.zip")).unwrap();
    let ran = scratch.run(&["hash", "property", "--output-zip", "link.zip"]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert!(scratch.path("link.zip").is_symlink());
    assert!(scratch.path("real/hashed.zip").is_file());
}

#[test]
fn export_tables_replaces_all_of_the_earlier_files_or_none() {
    let scratch = Scratch::new();
    scratch.lexicon();
    scratch.copy("export-tables", "in");
    let args = ["export-tables", "in/county.car", "--output", "tables", "--output-json", "summary.json"];
    assert_eq!(scratch.run(&args).code, 0);
    let written = tree(&scratch.path("tables"));
    let files: Vec<_> =
        written.iter().filter(|(_, bytes)| bytes.is_some()).map(|(name, _)| scratch.path("tables").join(name)).collect();
    std::fs::write(scratch.path("summary.json"), "earlier").unwrap();
    // A directory where the last of the parts belongs.
    let part = files.iter().rfind(|file| file.extension().is_some_and(|kind| kind == "parquet")).unwrap();
    std::fs::remove_file(part).unwrap();
    std::fs::create_dir(part).unwrap();
    // The rest are links to nothing, and then files.
    for linked in [true, false] {
        for file in files.iter().filter(|file| *file != part) {
            std::fs::remove_file(file).unwrap();
            match linked {
                true => std::os::unix::fs::symlink("nowhere", file).unwrap(),
                false => std::fs::write(file, "earlier").unwrap(),
            }
        }
        let before = tree(&scratch.0);
        let ran = scratch.run(&args);
        assert_eq!(ran.code, 2, "{}", ran.stdout);
        assert_eq!(tree(&scratch.0), before);
    }

    std::fs::remove_dir(part).unwrap();
    assert_eq!(scratch.run(&args).code, 0);
    assert_eq!(tree(&scratch.path("tables")), written);
}

#[test]
fn a_repeated_export_keeps_permissions_links_and_an_unreadable_page() {
    use std::os::unix::fs::PermissionsExt;
    let scratch = Scratch::new();
    scratch.lexicon();
    scratch.copy("export-tables", "in");
    let mode = |name: &str, mode| std::fs::set_permissions(scratch.path(name), PermissionsExt::from_mode(mode)).unwrap();
    let args = ["export-tables", "in/county.car", "--output", "tables"];
    assert_eq!(scratch.run(&args).code, 0);
    mode("tables/tables.json", 0o600);
    assert_eq!(scratch.run(&args).code, 0);
    let kept = std::fs::metadata(scratch.path("tables/tables.json")).unwrap().permissions().mode();
    assert_eq!(kept & 0o777, 0o600);

    std::fs::remove_file(scratch.path("tables/tables.json")).unwrap();
    std::fs::write(scratch.path("manifest.json"), "earlier").unwrap();
    std::os::unix::fs::symlink("../manifest.json", scratch.path("tables/tables.json")).unwrap();
    assert_eq!(scratch.run(&args).code, 0);
    assert!(scratch.path("tables/tables.json").is_symlink());
    assert_ne!(scratch.text("manifest.json"), "earlier");

    std::fs::write(scratch.path("manifest.json"), "read only").unwrap();
    mode("manifest.json", 0o444);
    assert_eq!(scratch.run(&args).code, 2);
    assert_eq!(scratch.text("manifest.json"), "read only");
    mode("manifest.json", 0o600);

    std::fs::write(scratch.path("page.json"), r#"{"groups": {"earlier": {}}}"#).unwrap();
    mode("page.json", 0);
    scratch.run(&[&args[..], &["--atlas-page", "page.json", "--county", "lee", "--state", "FL", "--fips", "12071"]].concat());
    mode("page.json", 0o600);
    assert!(scratch.text("page.json").contains("earlier"), "{}", scratch.text("page.json"));
}

#[test]
fn hash_writes_a_csv_to_a_pipe() {
    let scratch = Scratch::new();
    scratch.lexicon();
    scratch.copy("hash/single/property", "property");
    let ran = scratch.run(&["hash", "property", "--output-csv", "/dev/stdout"]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert!(ran.stdout.starts_with("propertyCid,"), "{}", ran.stdout);
}

#[test]
fn hash_refuses_one_path_for_two_outputs_and_a_link_it_cannot_follow() {
    use std::os::unix::fs::PermissionsExt;
    let scratch = Scratch::new();
    scratch.lexicon();
    scratch.copy("hash/single/property", "property");
    std::fs::write(scratch.path("same.car"), "earlier").unwrap();
    for (car, zip) in [("./same.car", "a.zip"), ("a.car", "same.car")] {
        let ran = scratch.run(&["hash", "property", "--output-csv", "same.car", "--output-car", car, "--output-zip", zip]);
        assert_eq!(ran.code, 2, "{}", ran.stdout);
        assert_eq!(scratch.text("same.car"), "earlier");
    }

    support::write_file(&scratch.path("locked"), "a.csv", "earlier");
    std::os::unix::fs::symlink("locked/a.csv", scratch.path("a.csv")).unwrap();
    let mode = |mode| std::fs::set_permissions(scratch.path("locked"), PermissionsExt::from_mode(mode)).unwrap();
    mode(0);
    scratch.run(&["hash", "property", "--output-csv", "a.csv"]);
    mode(0o700);
    assert!(scratch.path("a.csv").is_symlink());
}

#[test]
fn hash_does_not_replace_a_read_only_zip() {
    use std::os::unix::fs::PermissionsExt;
    let scratch = Scratch::new();
    scratch.lexicon();
    scratch.copy("hash/single/property", "property");
    std::fs::write(scratch.path("hashed.zip"), "read only").unwrap();
    std::fs::set_permissions(scratch.path("hashed.zip"), PermissionsExt::from_mode(0o444)).unwrap();
    assert_eq!(scratch.run(&["hash", "property", "--output-zip", "hashed.zip"]).code, 2);
    assert_eq!(scratch.text("hashed.zip"), "read only");
}

/// Runs on a small disk of its own, which other builds fill at a chosen moment.
#[cfg(target_os = "linux")]
mod filling {
    use super::*;
    use std::process::Command;
    use support::{incompressible_pdf, make_pdf_tar_gz, write_record_with_source};

    const MIB: u64 = 1 << 20;

    /// Whether this user can mount a filesystem in a namespace; some containers forbid it. CI has to allow it.
    fn isolated() -> bool {
        let made = Command::new("unshare").args(["-Urm", "true"]).status().is_ok_and(|status| status.success());
        assert!(made || std::env::var_os("CI").is_none(), "CI cannot mount the small disk of these tests");
        made
    }

    /// A record in `in/deed`, and its CAR. The source holds `len` bytes that do not compress and comes
    /// through a pipe.
    fn record(scratch: &Scratch, len: usize) {
        scratch.lexicon_source_document();
        let source = make_pdf_tar_gz(&incompressible_pdf(7, len));
        write_record_with_source(scratch, "in/deed", "P-1", "LOT 1", &source);
        let hashed = scratch.run(&["hash", "in/deed", "--output-csv", "county.csv", "--output-car", "county.car"]);
        assert_eq!(hashed.code, 0, "{}", hashed.stderr);
        let pipe = scratch.path("in/deed/capture.tar.gz");
        std::fs::rename(&pipe, scratch.path("source.tar.gz")).unwrap();
        assert!(Command::new("mkfifo").arg(pipe).status().unwrap().success());
        std::fs::create_dir(scratch.path("before")).unwrap();
    }

    /// Run the CLI with `disk/` a filesystem of `size` bytes that starts as a copy of `before/`, and check
    /// that it ends as one. The source of the record is a pipe: the CLI, past its check before writing,
    /// waits for it while another build takes `other` bytes of the disk.
    fn run(scratch: &Scratch, size: u64, other: u64, args: &[&str]) -> Ran {
        let script = r#"
            mount -t tmpfs -o "size=$1" tmpfs disk && cp -r before/. disk/ || exit 99
            pipe=in/deed/capture.tar.gz other=$2; shift 2
            "$@" & cli=$!
            if [ "$other" != 0 ]; then
                exec 3> "$pipe"
                head -c "$other" /dev/zero > disk/other-build
                cat source.tar.gz >&3
                mv source.tar.gz "$pipe"
                exec 3>&-
            fi
            wait $cli; code=$?
            rm -f disk/other-build; mkdir after; cp -r disk/. after/
            exit $code"#;
        std::fs::create_dir(scratch.path("disk")).unwrap();
        let cli = scratch.command(args, &[]);
        let ran = Command::new("timeout")
            .args(["60", "unshare", "-Urm", "sh", "-c", script, "sh", &size.to_string(), &other.to_string()])
            .arg(cli.get_program())
            .args(cli.get_args())
            .envs(cli.get_envs().filter_map(|(name, value)| Some((name, value?))))
            .current_dir(&scratch.0)
            .output()
            .unwrap();
        let ran = Ran::from(ran);
        assert_ne!(ran.code, 99, "no private filesystem: {}", ran.stderr);
        ran
    }

    /// One run of `hash` that loses its space, with earlier outputs and a base CAR on the same disk.
    /// Sizes are in MiB. Returns the bytes that were left.
    fn lost(source: usize, size: u64, other: f64, keep: u64, extra: &[&str]) -> u64 {
        let scratch = Scratch::new();
        record(&scratch, source * MIB as usize);
        scratch.copy("hash/batch/county", "county");
        let key = ["--identity-field", "parcel_identifier"];
        let first = ["--json", "hash", "county", "--output-car", "before/base.car", "--output-csv", "before/next.csv"];
        let base = scratch.run(&[&first[..], &key].concat());
        assert_eq!(base.code, 0, "{}", base.stderr);
        std::fs::create_dir(scratch.path("before/zips")).unwrap();
        for name in ["next.car", "zips/deed.zip"] {
            std::fs::write(scratch.path("before").join(name), name).unwrap();
        }
        let keep = (keep * MIB).to_string();
        let root = base.json()["car"]["root"].as_str().unwrap().to_owned();
        let merge = ["--identity-field", "parcel_identifier", "--base-car", "disk/base.car", "--base-cid", &root];
        let fixed = ["--json", "hash", "--output-csv", "disk/next.csv", "--output-car", "disk/next.car", "--keep-free", &keep];
        let merge = if extra.contains(&"merge") { &merge[..] } else { &[] };
        let extra: Vec<&str> = extra.iter().copied().filter(|word| *word != "merge").collect();
        let ran = run(&scratch, size * MIB, (other * MIB as f64) as u64, &[&fixed, merge, &extra].concat());
        let report = refused(&ran);
        assert!(report.get("needed_bytes").is_none(), "{report}");
        assert_eq!(tree(&scratch.path("after")), tree(&scratch.path("before")));
        report["available_bytes"].as_u64().unwrap()
    }

    #[test]
    fn hash_gives_up_when_another_build_takes_the_space() {
        if !isolated() {
            return;
        }
        for extra in [&["in"][..], &["in", "merge"], &["in", "--compress-car"]] {
            // 1 MiB of the 2.5 MiB left, then only 0.5 MiB, for a CAR of 1 MiB.
            let left = lost(1, 8, 5.5, 2, extra);
            assert!((MIB..2 * MIB).contains(&left), "{left}");
            assert_eq!(lost(1, 8, 7.5, 0, extra), 0);
        }
        // The hashed ZIP fits and the CAR does not, and then the ZIP does not fit either. An earlier ZIP stays.
        assert_eq!(lost(1, 8, 6.5, 0, &["in/deed", "--output-zip", "disk/zips/deed.zip"]), 0);
        assert_eq!(lost(1, 8, 6.5, 0, &["in", "--output-zip", "disk/zips"]), 0);
        assert_eq!(lost(1, 8, 7.5, 0, &["in/deed", "--output-zip", "disk/zips/deed.zip"]), 0);
        assert_eq!(lost(1, 8, 7.5, 0, &["in", "--output-zip", "disk/zips"]), 0);
    }

    #[test]
    fn hash_checks_the_space_as_it_writes_and_not_only_at_the_end() {
        if !isolated() {
            return;
        }
        // 40 MiB do not fit in the 36 MiB left, and 32 of them already leave less than 10.
        let left = lost(40, 48, 12.0, 10, &["in"]);
        assert!((2 * MIB..10 * MIB).contains(&left), "{left}");
        // A hashed ZIP of 40 MiB, with 41 left and 24 to keep, stops half way.
        let left = lost(40, 120, 79.0, 24, &["in/deed", "--output-zip", "disk/zips/deed.zip"]);
        assert!((16 * MIB..24 * MIB).contains(&left), "{left}");
    }

    #[test]
    fn hash_checks_the_disk_of_a_small_hashed_zip() {
        if !isolated() {
            return;
        }
        // More than the disk has, and then as much as the estimate leaves and the files, which take whole
        // pages, do not: the ZIP alone, or the ZIP and the CSV.
        for (keep, args) in [
            ("1000000", ["property", "--output-zip", "link.zip", "--output-csv", "a.csv"]),
            ("1000000", ["county", "--output-zip", "zips", "--output-csv", "a.csv"]),
            ("58000", ["property", "--output-zip", "disk/hashed.zip", "--output-csv", "a.csv"]),
            ("54000", ["property", "--output-zip", "disk/hashed.zip", "--output-csv", "disk/a.csv"]),
        ] {
            let scratch = Scratch::new();
            scratch.lexicon();
            scratch.copy("hash/single/property", "property");
            scratch.copy("hash/batch/county", "county");
            support::write_file(&scratch.path("before"), "hashed.zip", "earlier");
            std::fs::create_dir(scratch.path("zips")).unwrap();
            std::os::unix::fs::symlink("disk/hashed.zip", scratch.path("link.zip")).unwrap();
            std::os::unix::fs::symlink("../disk/hashed.zip", scratch.path("zips/prop-a.zip")).unwrap();
            refused(&run(&scratch, 64 << 10, 0, &[&["--json", "hash", "--keep-free", keep][..], &args].concat()));
            assert_eq!(tree(&scratch.path("after")), tree(&scratch.path("before")));
        }
    }

    #[test]
    fn export_tables_checks_the_space_within_a_large_file() {
        if !isolated() {
            return;
        }
        let scratch = Scratch::new();
        record(&scratch, 40 * MIB as usize);
        let args = ["--json", "export-tables", "county.car", "--output", "disk/tables", "--decode-source-documents"];
        let ran = run(&scratch, 41 * MIB, 0, &[&args[..], &["--keep-free", &(24 * MIB).to_string()]].concat());
        let left = refused(&ran)["available_bytes"].as_u64().unwrap();
        assert!((16 * MIB..24 * MIB).contains(&left), "{left}");
    }

    #[test]
    fn export_tables_writes_the_summary_before_it_replaces_the_tables() {
        if !isolated() {
            return;
        }
        let scratch = Scratch::new();
        scratch.lexicon();
        scratch.copy("export-tables", "in");
        support::write_file(&scratch.path("before"), "summary.json", "earlier");
        support::write_file(&scratch.0, "tables/tables.json", "earlier");
        let args = ["--json", "export-tables", "in/county.car", "--output", "tables", "--output-json", "disk/summary.json"];
        refused(&run(&scratch, 4096, 0, &args));
        assert_eq!(tree(&scratch.path("after")), tree(&scratch.path("before")));
        assert_eq!(tree(&scratch.path("tables")).len(), 1);
        assert_eq!(scratch.text("tables/tables.json"), "earlier");
    }

    #[test]
    fn export_tables_gives_up_and_keeps_the_earlier_tables() {
        if !isolated() {
            return;
        }
        const PAGE: u64 = 4096;
        let decode = ["--decode-source-documents"];
        // The PDF of 1 MiB leaves less than 7 MiB, or does not fit at all. The tables alone do not fit in 40 KiB.
        for (size, keep, extra) in [(8 * MIB, 7 * MIB, &decode[..]), (MIB, 0, &decode), (10 * PAGE, 0, &[])] {
            let scratch = Scratch::new();
            record(&scratch, MIB as usize);
            for name in ["tables/tables.json", "tables/property/part-00000.parquet", "tables/property/part-00001.parquet"] {
                support::write_file(&scratch.path("before"), name, "earlier");
            }
            let page = r#"{"county": "lee", "state": "FL", "fips": "12071", "groups": {}}"#;
            support::write_file(&scratch.path("before"), "page.json", page);
            let keep = keep.to_string();
            let args = ["--json", "export-tables", "county.car", "--output", "disk/tables", "--atlas-page", "disk/page.json"];
            let ran = run(&scratch, size, 0, &[&args[..], &["--keep-free", &keep], extra].concat());
            let report = refused(&ran);
            assert_eq!(report["available_bytes"].as_u64().unwrap() > 0, keep != "0", "{report}");
            assert_eq!(tree(&scratch.path("after")), tree(&scratch.path("before")));
        }
    }
}
