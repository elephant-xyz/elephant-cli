//! `elephant-cli hash` incremental CAR building: `--no-output-zip`,
//! `--identity-field`, and `--base-car` / `--base-cid`.

mod support;

use serde_json::{json, Value};
use support::{incompressible_pdf, make_pdf_tar_gz, read_car, read_car_blocks, write_record_with_source, Ran, Scratch};

/// Run `elephant-cli --json hash <input> --no-output-zip --output-csv <out>.csv --output-car <out>.car <extra...>`.
fn id_hash(scratch: &Scratch, input: &str, out: &str, extra: &[&str]) -> Ran {
    let csv = format!("{out}.csv");
    let car = format!("{out}.car");
    let mut args = vec!["--json", "hash", input, "--no-output-zip", "--output-csv", &csv, "--output-car", &car];
    args.extend_from_slice(extra);
    scratch.run(&args)
}

fn validate_car(scratch: &Scratch, car: &str, expected_root: &str, csv: &str) -> Ran {
    scratch.run(&["--json", "validate", car, "--expected-root", expected_root, "--output-csv", csv])
}

#[test]
fn skips_writing_zips_when_no_output_zip_is_set() {
    let scratch = Scratch::new();
    scratch.lexicon();
    scratch.copy("hash/batch/county", "county");
    // Even if a file named hashed-data.zip already sits in cwd, --no-output-zip must not fail or touch it.
    std::fs::write(scratch.path("hashed-data.zip"), b"keep-me").unwrap();

    let ran = id_hash(&scratch, "county", "out/county", &[]);
    assert_eq!(ran.code, 0, "stderr={} stdout={}", ran.stderr, ran.stdout);
    let summary = ran.json();
    assert_eq!(summary["ok"], json!(true));
    assert_eq!(summary["output_zip"], Value::Null);
    assert!(scratch.path("out/county.car").is_file());
    assert!(scratch.path("out/county.csv").is_file());
    assert_eq!(std::fs::read(scratch.path("hashed-data.zip")).unwrap(), b"keep-me");

    // Single property also omits Output ZIP line and writes no default hashed-data.zip.
    scratch.copy("hash/single/property", "property");
    std::fs::remove_file(scratch.path("hashed-data.zip")).unwrap();
    let single =
        scratch.run(&["hash", "property", "--no-output-zip", "--output-csv", "single.csv", "--output-car", "single.car"]);
    assert_eq!(single.code, 0, "stderr={} stdout={}", single.stderr, single.stdout);
    assert!(!scratch.path("hashed-data.zip").exists());
    assert!(!single.stdout.contains("Output ZIP:"), "{}", single.stdout);

    // Combining --no-output-zip with --output-zip fails with exit 2.
    let conflict = scratch.run(&["hash", "property", "--no-output-zip", "--output-zip", "nope.zip", "--output-car", "nope.car"]);
    assert_eq!(conflict.code, 2, "stdout={}", conflict.stdout);
    assert!(!scratch.path("nope.car").exists());
}

/// The same records in a folder and, all with one file name, in folders of their own with a list that names them.
fn listed(scratch: &Scratch, records: &[(&str, &[u32])], folder: &str, list: &str) {
    std::fs::create_dir_all(scratch.path(folder)).unwrap();
    let mut lines = String::new();
    for (at, (name, years)) in records.iter().enumerate() {
        let made = format!("{folder}-store/{at}");
        write_tax_history(scratch, &format!("{made}/record"), years);
        support::zip_dir(&scratch.path(&format!("{made}/record")), &scratch.path(&format!("{made}/output.zip")));
        std::fs::copy(scratch.path(&format!("{made}/output.zip")), scratch.path(folder).join(name)).unwrap();
        lines += &format!("{name}\t{made}/output.zip\n");
    }
    std::fs::write(scratch.path(list), lines).unwrap();
}

#[test]
fn a_list_of_inputs_gives_the_files_of_the_same_folder() {
    let scratch = Scratch::new();
    scratch.lexicon();
    // Not in order, and `b-1.zip` sorts before `b.zip` although `b` sorts before `b-1`.
    let records: &[(&str, &[u32])] = &[("c.zip", &[2021]), ("b.zip", &[2022]), ("b-1.zip", &[2023]), ("A.ZIP", &[2024])];
    listed(&scratch, records, "batch", "batch.tsv");
    let run = |input: &[&str], out: &str, extra: &[&str]| {
        let (csv, car) = (format!("{out}.csv"), format!("{out}.car"));
        let zips = format!("{out}-hashed");
        let output = ["--output-zip", zips.as_str(), "--output-csv", csv.as_str(), "--output-car", car.as_str()];
        let ran = scratch.run(&[&["--json", "hash"], input, &output, extra].concat());
        assert_eq!(ran.code, 0, "{} {}", ran.stderr, ran.stdout);
        let hashed = std::fs::read_dir(scratch.path(&zips)).unwrap().map(|entry| entry.unwrap());
        let mut hashed: Vec<_> = hashed.map(|zip| (zip.file_name(), std::fs::read(zip.path()).unwrap())).collect();
        hashed.sort();
        let files = ([csv, car].map(|file| std::fs::read(scratch.path(&file)).unwrap()), hashed);
        (files, ran.json())
    };
    let same = |folder: &str, list: &str, extra: &[&str]| {
        let (files, mut report) = run(&[folder], "folder", extra);
        let (from_list, mut other) = run(&["--input-list", list], "list", extra);
        assert!(files == from_list);
        assert_eq!((&report["input"], &other["input"]), (&json!(folder), &json!(list)));
        for report in [&mut report, &mut other] {
            for field in ["input", "output_csv", "output_zip"] {
                report[field] = Value::Null;
            }
            report["car"]["path"] = Value::Null;
        }
        assert_eq!(report, other);
        report
    };
    let report = same("batch", "batch.tsv", &[]);
    assert_eq!((&report["properties"], &report["kind"]), (&json!(4), &json!("batch")));

    // One record is a batch too, and both passes of an update read the listed files.
    listed(&scratch, &[("one.zip", &[2020])], "one", "one.tsv");
    let identity = ["--identity-field", "parcel_identifier"];
    let base = same("one", "one.tsv", &identity)["car"]["root"].as_str().unwrap().to_owned();
    std::fs::rename(scratch.path("list.car"), scratch.path("base.car")).unwrap();
    listed(&scratch, &[("two.zip", &[2020, 2021])], "two", "two.tsv");
    let update = [&identity[..], &["--base-car", "base.car", "--base-cid", &base]].concat();
    assert_eq!(same("two", "two.tsv", &update)["records"]["updated"], json!(1));
}

#[test]
fn a_list_of_inputs_that_cannot_be_read_as_told_writes_nothing() {
    let scratch = Scratch::new();
    scratch.lexicon();
    listed(&scratch, &[("a.zip", &[2020])], "batch", "good.tsv");
    let good = scratch.text("good.tsv");
    let identity = ["--identity-field", "parcel_identifier"];
    for (list, reason) in [
        ("", "names no input"),
        ("a.zip", "line 1"),
        ("dir/a.zip\tbatch-store/0/output.zip", "line 1"),
        (".a.zip\tbatch-store/0/output.zip", "line 1"),
        ("a.txt\tbatch-store/0/output.zip", "line 1"),
        (&*format!("{good}\n"), "line 2"),
        (&*format!("{good}{}", good.to_uppercase().replace("BATCH-STORE/0/OUTPUT", "batch-store/0/output")), "Duplicate"),
        (&*format!("{good}gone.zip\tbatch-store/gone.zip\n"), "batch-store/gone.zip"),
    ] {
        std::fs::write(scratch.path("bad.tsv"), list).unwrap();
        let ran = scratch.run(&[&["hash", "--input-list", "bad.tsv", "--output-car", "bad.car"][..], &identity].concat());
        assert_eq!(ran.code, 2, "{list:?}: {}", ran.stdout);
        assert!(ran.stderr.contains(reason), "{list:?}: {}", ran.stderr);
        assert!(!scratch.path("bad.car").exists());
    }
    for args in
        [&["hash", "--output-car", "bad.car"][..], &["hash", "batch", "--input-list", "good.tsv", "--output-car", "bad.car"]]
    {
        assert_eq!(scratch.run(args).code, 2);
        assert!(!scratch.path("bad.car").exists());
    }
}

fn write_tax_history(scratch: &Scratch, dir: &str, years: &[u32]) {
    let base = scratch.path(dir);
    std::fs::create_dir_all(&base).unwrap();
    let write = |name: &str, value: Value| std::fs::write(base.join(name), serde_json::to_vec(&value).unwrap()).unwrap();
    let source = json!({"method":"GET","url":"https://example.com/t"});
    write(
        "property.json",
        json!({
            "parcel_identifier": "P-900", "property_type": "SingleFamily",
            "property_legal_description_text": "LOT 9",
            "source_http_request": source, "request_identifier": "RT-9"
        }),
    );
    let mut links = Vec::new();
    for year in years {
        write(
            &format!("tax_{year}.json"),
            json!({
                "tax_year": year, "property_assessed_value_amount": 100000,
                "source_http_request": source, "request_identifier": "RT-9"
            }),
        );
        write(&format!("rel_{year}.json"), json!({"from":{"/":"./property.json"},"to":{"/":format!("./tax_{year}.json")}}));
        links.push(json!({"/":format!("./rel_{year}.json")}));
    }
    write("tax_group.json", json!({"label":"Tax","relationships":{"property_has_tax":links}}));
}

#[test]
fn matching_identity_replaces_the_whole_record_regardless_of_which_years_are_present() {
    let scratch = Scratch::new();
    scratch.lexicon();
    write_tax_history(&scratch, "old/parcel", &[2024, 2025]);
    let by_year = id_hash(&scratch, "old", "wrong", &["--identity-field", "parcel_identifier", "--identity-field", "tax_year"]);
    assert_eq!(by_year.code, 2);
    assert!(by_year.stderr.contains("ambiguous identity field 'tax_year'"));
    let base = id_hash(&scratch, "old", "base", &["--identity-field", "parcel_identifier"]);
    assert_eq!(base.code, 0, "{}", base.stderr);
    let root = base.json()["car"]["root"].as_str().unwrap().to_owned();
    for (name, years) in [("longer", &[2024, 2025, 2026][..]), ("shorter", &[2025][..])] {
        write_tax_history(&scratch, &format!("{name}/parcel"), years);
        let result = id_hash(
            &scratch,
            name,
            name,
            &["--identity-field", "parcel_identifier", "--base-car", "base.car", "--base-cid", &root],
        );
        assert_eq!(result.code, 0, "{}", result.stderr);
        assert_eq!(result.json()["records"], json!({"total":1,"updated":1,"added":0,"unchanged":0,"preserved":0,"duplicates":0}));
        let clean = id_hash(&scratch, name, &format!("{name}-clean"), &["--identity-field", "parcel_identifier"]);
        assert_eq!(clean.code, 0, "{}", clean.stderr);
        assert_eq!(result.json()["car"]["root"], clean.json()["car"]["root"]);
    }
}

/// Write one standalone County data group (no Seed) into `dir` under `scratch`.
fn write_county_record(
    scratch: &Scratch,
    dir: &str,
    parcel_id: &str,
    req_id_prop: Value,
    req_id_addr: Value,
    built_year: i64,
    address_text: &str,
) {
    let base = scratch.path(dir);
    std::fs::create_dir_all(&base).unwrap();
    let property = json!({
        "parcel_identifier": parcel_id,
        "property_type": "SingleFamily",
        "property_legal_description_text": "LOT 1 BLOCK A",
        "property_structure_built_year": built_year,
        "livable_floor_area": "1,234 sqft",
        "number_of_units": 1,
        "historic_designation": false,
        "subdivision": null,
        "source_http_request": { "url": "https://example.com/parcel", "method": "GET" },
        "request_identifier": req_id_prop,
    });
    let address = json!({
        "unnormalized_address": address_text,
        "county_name": "Lee",
        "longitude": -81.87231,
        "latitude": 26.6406,
        "source_http_request": {
            "url": "https://example.com/parcel",
            "method": "GET",
            "multiValueQueryString": { "folio": ["10203040"] }
        },
        "request_identifier": req_id_addr,
    });
    std::fs::write(base.join("property.json"), serde_json::to_vec(&property).unwrap()).unwrap();
    std::fs::write(base.join("address.json"), serde_json::to_vec(&address).unwrap()).unwrap();
    std::fs::write(
        base.join("relationship_property_has_address.json"),
        r#"{"from":{"/":"./property.json"},"to":{"/":"./address.json"}}"#,
    )
    .unwrap();
    std::fs::write(
        base.join("county.json"),
        r#"{"label":"County","relationships":{"property_has_address":{"/":"./relationship_property_has_address.json"}}}"#,
    )
    .unwrap();
}

#[test]
fn bootstraps_identity_mode_deterministically_for_single_and_composite_fields() {
    let scratch = Scratch::new();
    scratch.lexicon();

    // Same 3 records placed in two completely different folder orders.
    write_county_record(&scratch, "batch_a/z_one", "P-100", json!("R-1"), json!("R-1"), 1990, "100 Main St");
    write_county_record(&scratch, "batch_a/a_two", "P-200", json!("R-2"), json!("R-2"), 2000, "200 Oak Ave");
    write_county_record(&scratch, "batch_a/m_three", "P-300", json!("R-3"), json!("R-3"), 2010, "300 Pine Rd");

    write_county_record(&scratch, "batch_b/1_three", "P-300", json!("R-3"), json!("R-3"), 2010, "300 Pine Rd");
    write_county_record(&scratch, "batch_b/2_one", "P-100", json!("R-1"), json!("R-1"), 1990, "100 Main St");
    write_county_record(&scratch, "batch_b/3_two", "P-200", json!("R-2"), json!("R-2"), 2000, "200 Oak Ave");

    let run_a = id_hash(&scratch, "batch_a", "a", &["--identity-field", "parcel_identifier"]);
    assert_eq!(run_a.code, 0, "stderr={} stdout={}", run_a.stderr, run_a.stdout);
    let doc_a = run_a.json();
    assert_eq!(doc_a["identity_fields"], json!(["parcel_identifier"]));
    assert_eq!(doc_a["base_cid"], Value::Null);
    assert_eq!(
        doc_a["records"],
        json!({ "total": 3, "added": 3, "updated": 0, "unchanged": 0, "preserved": 0, "duplicates": 0 })
    );

    let run_b = id_hash(&scratch, "batch_b", "b", &["--identity-field", "parcel_identifier"]);
    assert_eq!(run_b.code, 0, "stderr={} stdout={}", run_b.stderr, run_b.stdout);
    assert_eq!(doc_a["car"]["root"], run_b.json()["car"]["root"]);
    assert_eq!(std::fs::read(scratch.path("a.car")).unwrap(), std::fs::read(scratch.path("b.car")).unwrap());

    // Validate the resulting CAR with --expected-root.
    let root = doc_a["car"]["root"].as_str().unwrap();
    let checked = validate_car(&scratch, "a.car", root, "val.csv");
    assert_eq!(checked.code, 0, "stderr={} csv={}", checked.stderr, scratch.text("val.csv"));
    assert_eq!(checked.json()["lookups"], json!(0));
    assert_eq!(checked.json()["data_groups"], json!(3));

    // Shared field across multiple entities (request_identifier appears identically on property & address) succeeds.
    let shared_field = id_hash(&scratch, "batch_a", "shared", &["--identity-field", "request_identifier"]);
    assert_eq!(shared_field.code, 0, "stderr={} stdout={}", shared_field.stderr, shared_field.stdout);

    // Composite identity (string + integer): two records with the same parcel_identifier but different built years are distinct.
    write_county_record(&scratch, "comp/r1", "P-SAME", json!("RC-1"), json!("RC-1"), 1985, "10 Elm St");
    write_county_record(&scratch, "comp/r2", "P-SAME", json!("RC-2"), json!("RC-2"), 2020, "10 Elm St");
    let comp = id_hash(
        &scratch,
        "comp",
        "comp",
        &["--identity-field", "parcel_identifier", "--identity-field", "property_structure_built_year"],
    );
    assert_eq!(comp.code, 0, "stderr={} stdout={}", comp.stderr, comp.stdout);
    assert_eq!(comp.json()["identity_fields"], json!(["parcel_identifier", "property_structure_built_year"]));
    assert_eq!(comp.json()["records"]["total"], json!(2));
    let comp_root = comp.json()["car"]["root"].as_str().unwrap().to_string();
    let comp_val = validate_car(&scratch, "comp.car", &comp_root, "comp-val.csv");
    assert_eq!(comp_val.code, 0, "{}", scratch.text("comp-val.csv"));
}

#[test]
fn rejects_invalid_ambiguous_missing_and_duplicate_identities_without_writing_car() {
    let scratch = Scratch::new();
    scratch.lexicon();

    // 1. Duplicate identity in the same batch: different records fail, an identical one is left out.
    write_county_record(&scratch, "dup/a", "P-DUP", json!("R-1"), json!("R-1"), 1990, "100 Main St");
    write_county_record(&scratch, "dup/b", "P-DUP", json!("R-2"), json!("R-2"), 1995, "200 Oak Ave");
    let dup = id_hash(&scratch, "dup", "dup", &["--identity-field", "parcel_identifier"]);
    assert_eq!(dup.code, 2, "stdout={}", dup.stdout);
    assert!(dup.stderr.to_lowercase().contains("duplicate"), "{}", dup.stderr);
    assert!(!scratch.path("dup.car").exists() && !scratch.path("dup.csv").exists());

    write_county_record(&scratch, "dup_same/a", "P-1", json!("R-1"), json!("R-1"), 1990, "100 Main St");
    write_county_record(&scratch, "dup_same/b", "P-1", json!("R-1"), json!("R-1"), 1990, "100 Main St");
    let same = merge(&scratch, "dup_same", None, "dup_same");
    assert_eq!((&same["records"]["total"], &same["records"]["duplicates"]), (&json!(1), &json!(1)));

    // 2. Missing, null-only, blank, and non-string/non-integer fields.
    write_county_record(&scratch, "one/p", "P-1", json!("R-1"), json!("R-1"), 1990, "100 Main St");
    for field in ["no_such_field", "subdivision", "latitude", "historic_designation", "source_http_request"] {
        let ran = id_hash(&scratch, "one", "bad_field", &["--identity-field", field]);
        assert_eq!(ran.code, 2, "field={field} stdout={}", ran.stdout);
        assert!(!scratch.path("bad_field.car").exists());
    }

    write_county_record(&scratch, "blank/p", "   ", json!("R-1"), json!("R-1"), 1990, "100 Main St");
    assert_eq!(id_hash(&scratch, "blank", "blank", &["--identity-field", "parcel_identifier"]).code, 2);
    assert!(!scratch.path("blank.car").exists());

    // 3. Ambiguous across entities in the same record: case-sensitive ("Abc" vs "abc") and type-sensitive ("42" vs 42).
    write_county_record(&scratch, "ambig_case/p", "P-1", json!("Abc"), json!("abc"), 1990, "100 Main St");
    assert_eq!(id_hash(&scratch, "ambig_case", "ambig_case", &["--identity-field", "request_identifier"]).code, 2);
    assert!(!scratch.path("ambig_case.car").exists());

    write_county_record(&scratch, "ambig_type/p", "P-1", json!("42"), json!(42), 1990, "100 Main St");
    assert_eq!(id_hash(&scratch, "ambig_type", "ambig_type", &["--identity-field", "request_identifier"]).code, 2);
    assert!(!scratch.path("ambig_type.car").exists());

    // 4. Invalid CLI flag usage: empty field, duplicate field, missing --output-car.
    for args in [
        vec!["hash", "one", "--no-output-zip", "--output-car", "x.car", "--identity-field", "  "],
        vec![
            "hash",
            "one",
            "--no-output-zip",
            "--output-car",
            "x.car",
            "--identity-field",
            "parcel_identifier",
            "--identity-field",
            "parcel_identifier",
        ],
        vec!["hash", "one", "--no-output-zip", "--identity-field", "parcel_identifier"],
    ] {
        let ran = scratch.run(&args);
        assert_eq!(ran.code, 2, "args={args:?} stdout={}", ran.stdout);
        assert!(!scratch.path("x.car").exists());
    }
}

#[test]
fn incrementally_merges_add_update_unchanged_and_preserved_records_deterministically() {
    let scratch = Scratch::new();
    scratch.lexicon();

    // Bootstrap baseline with P-100 and P-300.
    write_county_record(&scratch, "v1/p1", "P-100", json!("R-1"), json!("R-1"), 1990, "100 Main St");
    write_county_record(&scratch, "v1/p3", "P-300", json!("R-3"), json!("R-3"), 2010, "300 Pine Rd");
    let boot = id_hash(&scratch, "v1", "base", &["--identity-field", "parcel_identifier"]);
    assert_eq!(boot.code, 0, "stderr={} stdout={}", boot.stderr, boot.stdout);
    let base_cid = boot.json()["car"]["root"].as_str().unwrap().to_string();
    let base_bytes_before = std::fs::read(scratch.path("base.car")).unwrap();
    let (_, base_blocks) = read_car(&scratch.path("base.car"));
    let old_p100_cid = base_blocks
        .iter()
        .find(|(_, v)| {
            v.get("entities").and_then(Value::as_object).is_some_and(|e| e.values().any(|x| x["parcel_identifier"] == "P-100"))
        })
        .map(|(k, _)| k.clone())
        .unwrap();

    // Incremental batch: P-100 unchanged, P-200 added (sorts between P-100 and P-300), P-300 preserved untouched.
    write_county_record(&scratch, "v2_in/p1_same", "P-100", json!("R-1"), json!("R-1"), 1990, "100 Main St");
    write_county_record(&scratch, "v2_in/p2_new", "P-200", json!("R-2"), json!("R-2"), 2000, "200 Oak Ave");
    let v2 = id_hash(
        &scratch,
        "v2_in",
        "v2",
        &["--identity-field", "parcel_identifier", "--base-car", "base.car", "--base-cid", &base_cid],
    );
    assert_eq!(v2.code, 0, "stderr={} stdout={}", v2.stderr, v2.stdout);
    let v2_doc = v2.json();
    assert_eq!(v2_doc["base_cid"], json!(base_cid));
    assert_eq!(
        v2_doc["records"],
        json!({ "total": 3, "added": 1, "updated": 0, "unchanged": 1, "preserved": 1, "duplicates": 0 })
    );
    let v2_root = v2_doc["car"]["root"].as_str().unwrap().to_string();

    let v2_val = validate_car(&scratch, "v2.car", &v2_root, "v2-val.csv");
    assert_eq!(v2_val.code, 0, "{}", scratch.text("v2-val.csv"));
    assert_eq!((&v2_val.json()["data_groups"], &v2_val.json()["lookups"]), (&json!(3), &json!(0)));

    // Must be byte-for-byte identical to a fresh bootstrap of {P-100, P-200, P-300}.
    write_county_record(&scratch, "fresh_v2/a", "P-300", json!("R-3"), json!("R-3"), 2010, "300 Pine Rd");
    write_county_record(&scratch, "fresh_v2/b", "P-200", json!("R-2"), json!("R-2"), 2000, "200 Oak Ave");
    write_county_record(&scratch, "fresh_v2/c", "P-100", json!("R-1"), json!("R-1"), 1990, "100 Main St");
    let fresh_v2 = id_hash(&scratch, "fresh_v2", "fresh_v2", &["--identity-field", "parcel_identifier"]);
    assert_eq!(fresh_v2.code, 0, "{}", fresh_v2.stderr);
    assert_eq!(fresh_v2.json()["car"]["root"], json!(v2_root));
    assert_eq!(std::fs::read(scratch.path("v2.car")).unwrap(), std::fs::read(scratch.path("fresh_v2.car")).unwrap());

    // Incremental update replacing P-100 with a new address; P-200 and P-300 preserved.
    write_county_record(&scratch, "v3_upd/p1_new", "P-100", json!("R-1"), json!("R-1"), 1990, "100 Updated Blvd");
    let v3 = id_hash(
        &scratch,
        "v3_upd",
        "v3",
        &["--identity-field", "parcel_identifier", "--base-car", "v2.car", "--base-cid", &v2_root],
    );
    assert_eq!(v3.code, 0, "stderr={} stdout={}", v3.stderr, v3.stdout);
    assert_eq!(
        v3.json()["records"],
        json!({ "total": 3, "added": 0, "updated": 1, "unchanged": 0, "preserved": 2, "duplicates": 0 })
    );
    let v3_root = v3.json()["car"]["root"].as_str().unwrap().to_string();
    assert_ne!(v3_root, v2_root);

    // Old P-100 block must NOT be retained in v3.car (no unreachable data), and validate passes cleanly.
    let (_, v3_blocks) = read_car(&scratch.path("v3.car"));
    assert!(!v3_blocks.contains_key(&old_p100_cid), "old replaced block was retained in output CAR");
    let v3_val = validate_car(&scratch, "v3.car", &v3_root, "v3-val.csv");
    assert_eq!(v3_val.code, 0, "{}", scratch.text("v3-val.csv"));
    assert_eq!(v3_val.json()["errors"]["orphans"], json!(0));

    // No-op incremental run (only unchanged record) produces the exact same root CID.
    let noop = id_hash(
        &scratch,
        "v3_upd",
        "v4",
        &["--identity-field", "parcel_identifier", "--base-car", "v3.car", "--base-cid", &v3_root],
    );
    assert_eq!(noop.code, 0, "stderr={} stdout={}", noop.stderr, noop.stdout);
    assert_eq!(
        noop.json()["records"],
        json!({ "total": 3, "added": 0, "updated": 0, "unchanged": 1, "preserved": 2, "duplicates": 0 })
    );
    assert_eq!(noop.json()["car"]["root"], json!(v3_root));
    assert_eq!(std::fs::read(scratch.path("base.car")).unwrap(), base_bytes_before);

    // Invalid flag combinations fail safe with exit 2 and never touch baseline.
    for args in [
        vec![
            "hash",
            "v3_upd",
            "--no-output-zip",
            "--output-car",
            "bad.car",
            "--identity-field",
            "parcel_identifier",
            "--base-car",
            "base.car",
        ],
        vec![
            "hash",
            "v3_upd",
            "--no-output-zip",
            "--output-car",
            "bad.car",
            "--identity-field",
            "parcel_identifier",
            "--base-cid",
            &base_cid,
        ],
        vec!["hash", "v3_upd", "--no-output-zip", "--output-car", "bad.car", "--base-car", "base.car", "--base-cid", &base_cid],
        vec![
            "hash",
            "v3_upd",
            "--no-output-zip",
            "--output-car",
            "base.car",
            "--identity-field",
            "parcel_identifier",
            "--base-car",
            "base.car",
            "--base-cid",
            &base_cid,
        ],
    ] {
        let ran = scratch.run(&args);
        assert_eq!(ran.code, 2, "args={args:?} stdout={}", ran.stdout);
    }
    assert_eq!(std::fs::read(scratch.path("base.car")).unwrap(), base_bytes_before);
}

#[test]
fn rejects_corrupt_incomplete_wrong_cid_wrong_schema_and_duplicate_base_cars() {
    let scratch = Scratch::new();
    scratch.lexicon();

    write_county_record(&scratch, "v1/p1", "P-100", json!("R-1"), json!("R-1"), 1990, "100 Main St");
    write_county_record(&scratch, "v1/p2", "P-200", json!("R-2"), json!("R-2"), 2000, "200 Oak Ave");
    let boot = id_hash(&scratch, "v1", "base", &["--identity-field", "parcel_identifier"]);
    assert_eq!(boot.code, 0, "{}", boot.stderr);
    let base_cid = boot.json()["car"]["root"].as_str().unwrap().to_string();

    write_county_record(&scratch, "upd/p3", "P-300", json!("R-3"), json!("R-3"), 2010, "300 Pine Rd");

    // 1. Wrong --base-cid.
    let (root_val, all_blocks) = read_car(&scratch.path("base.car"));
    let shard_cid = root_val["shards"][0]["/"].as_str().unwrap().to_string();
    let wrong_cid = id_hash(
        &scratch,
        "upd",
        "wrong",
        &["--identity-field", "parcel_identifier", "--base-car", "base.car", "--base-cid", &shard_cid],
    );
    assert_eq!(wrong_cid.code, 2, "stdout={}", wrong_cid.stdout);
    assert!(!scratch.path("wrong.car").exists());

    // 2. Corrupted packed record block in base CAR.
    let mut tampered = std::fs::read(scratch.path("base.car")).unwrap();
    let pos = tampered.windows(5).position(|w| w == b"P-100").unwrap();
    tampered[pos + 4] = b'9';
    std::fs::write(scratch.path("corrupt_record.car"), &tampered).unwrap();
    let corrupt_rec = id_hash(
        &scratch,
        "upd",
        "corrupt",
        &["--identity-field", "parcel_identifier", "--base-car", "corrupt_record.car", "--base-cid", &base_cid],
    );
    assert_eq!(corrupt_rec.code, 2, "stdout={}", corrupt_rec.stdout);
    assert!(corrupt_rec.stderr.contains("do not hash"), "{}", corrupt_rec.stderr);
    assert!(!scratch.path("corrupt.car").exists());

    // 3. Missing referenced packed record block in base CAR.
    let (root_cid, raw_blocks) = read_car_blocks(&scratch.path("base.car"));
    let p1_cid = all_blocks
        .iter()
        .find(|(_, v)| {
            v.get("entities").and_then(Value::as_object).is_some_and(|e| e.values().any(|x| x["parcel_identifier"] == "P-100"))
        })
        .map(|(k, _)| k.clone())
        .unwrap();
    let without_p1: Vec<support::Block> =
        raw_blocks.iter().filter(|(k, _)| **k != p1_cid).map(|(_, block)| block.clone()).collect();
    support::write_car(&scratch.path("missing_rec.car"), &root_cid, &without_p1);
    let missing_rec = id_hash(
        &scratch,
        "upd",
        "missing",
        &["--identity-field", "parcel_identifier", "--base-car", "missing_rec.car", "--base-cid", &base_cid],
    );
    assert_eq!(missing_rec.code, 2, "stdout={}", missing_rec.stdout);
    assert!(missing_rec.stderr.contains("missing packed record"), "{}", missing_rec.stderr);
    assert!(!scratch.path("missing.car").exists());

    // 4. Legacy CountyIndex v1 CAR rejected as base.
    let ids = support::county::schemas(&scratch);
    let legacy = support::county::build(&scratch.path("legacy_v1.car"), &ids, support::county::Tweaks::default());
    let legacy_res = id_hash(
        &scratch,
        "upd",
        "legacy_out",
        &["--identity-field", "parcel_identifier", "--base-car", "legacy_v1.car", "--base-cid", &legacy.root.to_string()],
    );
    assert_eq!(legacy_res.code, 2, "stdout={}", legacy_res.stdout);
    assert!(legacy_res.stderr.contains("DataGroupIndex v2"), "{}", legacy_res.stderr);
    assert!(!scratch.path("legacy_out.car").exists());

    // 5. Duplicate identity inside base CAR (built with legacy hash which allows duplicate parcel_identifier).
    write_county_record(&scratch, "dup_base_in/a", "P-SAME", json!("R-1"), json!("R-1"), 1990, "100 Main St");
    write_county_record(&scratch, "dup_base_in/b", "P-SAME", json!("R-2"), json!("R-2"), 2000, "200 Oak Ave");
    let dup_base = id_hash(&scratch, "dup_base_in", "dup_base", &[]);
    assert_eq!(dup_base.code, 0, "{}", dup_base.stderr);
    let dup_base_cid = dup_base.json()["car"]["root"].as_str().unwrap().to_string();
    let dup_res = id_hash(
        &scratch,
        "upd",
        "dup_out",
        &["--identity-field", "parcel_identifier", "--base-car", "dup_base.car", "--base-cid", &dup_base_cid],
    );
    assert_eq!(dup_res.code, 2, "stdout={}", dup_res.stdout);
    assert!(dup_res.stderr.contains("duplicate identity"), "{}", dup_res.stderr);
    assert!(!scratch.path("dup_out.car").exists());

    // 6. Schema mismatch: base CAR is County, batch is Tax.
    write_tax_history(&scratch, "tax_batch/t1", &[2024]);
    let wrong_schema = id_hash(
        &scratch,
        "tax_batch",
        "schema",
        &["--identity-field", "parcel_identifier", "--base-car", "base.car", "--base-cid", &base_cid],
    );
    assert_eq!(wrong_schema.code, 2, "stdout={}", wrong_schema.stdout);
    assert!(wrong_schema.stderr.contains("one data-group schema"), "{}", wrong_schema.stderr);
    assert!(!scratch.path("schema.car").exists());

    // 7. Base CAR containing an unreferenced orphan block: accepted, and orphan is NOT retained in output CAR.
    let orphan = support::node(&json!({"unused": "orphan-data"}));
    let mut with_orphan: Vec<support::Block> = raw_blocks.values().cloned().collect();
    with_orphan.push(orphan.clone());
    support::write_car(&scratch.path("orphan_base.car"), &root_cid, &with_orphan);
    let cleaned = id_hash(
        &scratch,
        "upd",
        "cleaned",
        &["--identity-field", "parcel_identifier", "--base-car", "orphan_base.car", "--base-cid", &base_cid],
    );
    assert_eq!(cleaned.code, 0, "stderr={} stdout={}", cleaned.stderr, cleaned.stdout);
    let cleaned_root = cleaned.json()["car"]["root"].as_str().unwrap().to_string();
    let (_, cleaned_blocks) = read_car_blocks(&scratch.path("cleaned.car"));
    assert!(!cleaned_blocks.contains_key(&orphan.cid.to_string()));
    let checked = validate_car(&scratch, "cleaned.car", &cleaned_root, "cval.csv");
    assert_eq!(checked.code, 0, "{}", scratch.text("cval.csv"));
    assert_eq!(checked.json()["errors"]["orphans"], json!(0));
}

#[test]
fn reuses_individual_source_unixfs_blocks_drops_replaced_and_compacts_shards() {
    let scratch = Scratch::new();
    scratch.lexicon_source_document();

    // Large incompressible PDF -> tar.gz > 300 KiB -> multi-chunk DAG-PB + RAW leaves.
    let pdf_large_a = make_pdf_tar_gz(&incompressible_pdf(111, 320_000));
    assert!(pdf_large_a.len() > 262_144, "expected multi-chunk archive, got {} bytes", pdf_large_a.len());
    let pdf_small_b = make_pdf_tar_gz(b"%PDF-1.4\nsmall-b\n");
    let pdf_large_c = make_pdf_tar_gz(&incompressible_pdf(222, 320_000));
    let pdf_small_d = make_pdf_tar_gz(b"%PDF-1.4\nsmall-d\n");

    // Bootstrap with P-1 (large multi-chunk A) and P-2 (small B).
    write_record_with_source(&scratch, "s1/p1", "P-1", "LOT 1", &pdf_large_a);
    write_record_with_source(&scratch, "s1/p2", "P-2", "LOT 2", &pdf_small_b);
    let boot = id_hash(&scratch, "s1", "s1", &["--identity-field", "parcel_identifier"]);
    assert_eq!(boot.code, 0, "stderr={} stdout={}", boot.stderr, boot.stdout);
    let s1_root = boot.json()["car"]["root"].as_str().unwrap().to_string();
    let s1_val = validate_car(&scratch, "s1.car", &s1_root, "s1-val.csv");
    assert_eq!(s1_val.code, 0, "{}", scratch.text("s1-val.csv"));
    assert_eq!(s1_val.json()["lookups"], json!(0));

    // Confirm multi-chunk DAG-PB (0x70) and RAW (0x55) blocks exist in s1.car.
    let (s1_root_cid, s1_blocks) = read_car_blocks(&scratch.path("s1.car"));
    assert!(s1_blocks.values().any(|block| block.cid.codec() == 0x70), "expected a DAG-PB UnixFS node");
    assert!(s1_blocks.values().filter(|block| block.cid.codec() == 0x55).count() >= 3);

    // Incremental update: P-1 preserved, P-2 updated with same small B, P-3 added with same large A, P-4 added with large C.
    write_record_with_source(&scratch, "s2/p2", "P-2", "LOT 2 UPDATED", &pdf_small_b);
    write_record_with_source(&scratch, "s2/p3", "P-3", "LOT 3", &pdf_large_a);
    write_record_with_source(&scratch, "s2/p4", "P-4", "LOT 4", &pdf_large_c);
    let s2 =
        id_hash(&scratch, "s2", "s2", &["--identity-field", "parcel_identifier", "--base-car", "s1.car", "--base-cid", &s1_root]);
    assert_eq!(s2.code, 0, "stderr={} stdout={}", s2.stderr, s2.stdout);
    assert_eq!(
        s2.json()["records"],
        json!({ "total": 4, "added": 2, "updated": 1, "unchanged": 0, "preserved": 1, "duplicates": 0 })
    );
    let s2_root = s2.json()["car"]["root"].as_str().unwrap().to_string();

    // Must be byte-for-byte identical to a fresh bootstrap of {P-1, P-2 updated, P-3, P-4}.
    write_record_with_source(&scratch, "fresh_s2/p4", "P-4", "LOT 4", &pdf_large_c);
    write_record_with_source(&scratch, "fresh_s2/p3", "P-3", "LOT 3", &pdf_large_a);
    write_record_with_source(&scratch, "fresh_s2/p2", "P-2", "LOT 2 UPDATED", &pdf_small_b);
    write_record_with_source(&scratch, "fresh_s2/p1", "P-1", "LOT 1", &pdf_large_a);
    let fresh_s2 = id_hash(&scratch, "fresh_s2", "fresh_s2", &["--identity-field", "parcel_identifier"]);
    assert_eq!(fresh_s2.code, 0, "{}", fresh_s2.stderr);
    assert_eq!(fresh_s2.json()["car"]["root"], json!(s2_root));
    assert_eq!(std::fs::read(scratch.path("s2.car")).unwrap(), std::fs::read(scratch.path("fresh_s2.car")).unwrap());

    // Validate and export-tables on s2.car.
    let s2_val = validate_car(&scratch, "s2.car", &s2_root, "s2-val.csv");
    assert_eq!(s2_val.code, 0, "{}", scratch.text("s2-val.csv"));
    assert_eq!(s2_val.json()["lookups"], json!(0));
    let exported = scratch.run(&["--json", "export-tables", "s2.car", "--output", "tables_out"]);
    assert_eq!(exported.code, 0, "stderr={} stdout={}", exported.stderr, exported.stdout);
    assert_eq!(exported.json()["tables"]["property"]["rows"], json!(4));
    assert_eq!(exported.json()["tables"]["source_document"]["rows"], json!(3));

    // Replace P-4's large archive C with small archive D: C's UnixFS blocks must NOT remain in s3.car.
    let (_, s2_blocks) = read_car_blocks(&scratch.path("s2.car"));
    let c_only_cids: Vec<String> = s2_blocks
        .iter()
        .filter(|(k, block)| matches!(block.cid.codec(), 0x55 | 0x70) && !s1_blocks.contains_key(*k))
        .map(|(k, _)| k.clone())
        .collect();
    assert!(c_only_cids.len() >= 3, "expected C's DAG-PB + RAW chunks");

    write_record_with_source(&scratch, "s3/p4", "P-4", "LOT 4 NEW DOC", &pdf_small_d);
    let s3 =
        id_hash(&scratch, "s3", "s3", &["--identity-field", "parcel_identifier", "--base-car", "s2.car", "--base-cid", &s2_root]);
    assert_eq!(s3.code, 0, "stderr={} stdout={}", s3.stderr, s3.stdout);
    let s3_root = s3.json()["car"]["root"].as_str().unwrap().to_string();
    let (_, s3_blocks) = read_car_blocks(&scratch.path("s3.car"));
    for dropped in &c_only_cids {
        assert!(!s3_blocks.contains_key(dropped), "unreachable replaced source block {dropped} was retained");
    }
    let s3_val = validate_car(&scratch, "s3.car", &s3_root, "s3-val.csv");
    assert_eq!(s3_val.code, 0, "{}", scratch.text("s3-val.csv"));
    assert_eq!(s3_val.json()["errors"]["orphans"], json!(0));

    // Missing or corrupted referenced UnixFS chunk in --base-car must fail safe (exit 2).
    let raw_leaf_cid = s1_blocks.iter().find(|(_, block)| block.cid.codec() == 0x55).map(|(k, _)| k.clone()).unwrap();
    let missing_chunk: Vec<support::Block> =
        s1_blocks.iter().filter(|(k, _)| **k != raw_leaf_cid).map(|(_, block)| block.clone()).collect();
    support::write_car(&scratch.path("missing_chunk.car"), &s1_root_cid, &missing_chunk);
    let bad_chunk = id_hash(
        &scratch,
        "s3",
        "mc",
        &["--identity-field", "parcel_identifier", "--base-car", "missing_chunk.car", "--base-cid", &s1_root],
    );
    assert_eq!(bad_chunk.code, 2, "stdout={}", bad_chunk.stdout);
    assert!(bad_chunk.stderr.contains("missing referenced source block"), "{}", bad_chunk.stderr);
    assert!(!scratch.path("mc.car").exists());

    let corrupt_chunk: Vec<support::Block> = s1_blocks
        .iter()
        .map(|(k, block)| {
            let mut block = block.clone();
            if *k == raw_leaf_cid {
                block.bytes[0] ^= 0xff;
            }
            block
        })
        .collect();
    support::write_car(&scratch.path("corrupt_chunk.car"), &s1_root_cid, &corrupt_chunk);
    let bad_hash = id_hash(
        &scratch,
        "s3",
        "cc",
        &["--identity-field", "parcel_identifier", "--base-car", "corrupt_chunk.car", "--base-cid", &s1_root],
    );
    assert_eq!(bad_hash.code, 2, "stdout={}", bad_hash.stdout);
    assert!(bad_hash.stderr.contains("do not hash"), "{}", bad_hash.stderr);
    assert!(!scratch.path("cc.car").exists());

    // Compact shards: merge a valid sparse 2-shard base CAR (1 record per shard) + 1 new record -> 1 compact shard.
    let (s1_index, s1_json_blocks) = read_car(&scratch.path("s1.car"));
    let schema = s1_index["schema"].as_str().unwrap();
    let orig_shard_cid = s1_index["shards"][0]["/"].as_str().unwrap();
    let rec_cids: Vec<cid::Cid> = s1_json_blocks[orig_shard_cid]["groups"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| cid::Cid::try_from(v["/"].as_str().unwrap()).unwrap())
        .collect();
    let shard_a = support::node(&json!({"groups": [support::link(&rec_cids[0])]}));
    let shard_b = support::node(&json!({"groups": [support::link(&rec_cids[1])]}));
    let sparse_root = support::node(&json!({
        "count": 2,
        "label": "DataGroupIndex",
        "schema": schema,
        "shards": [support::link(&shard_a.cid), support::link(&shard_b.cid)],
        "version": 2
    }));
    let mut sparse_blocks: Vec<support::Block> =
        s1_blocks.iter().filter(|(k, _)| **k != s1_root && **k != orig_shard_cid).map(|(_, block)| block.clone()).collect();
    sparse_blocks.extend([shard_a, shard_b, sparse_root.clone()]);
    support::write_car(&scratch.path("sparse.car"), &sparse_root.cid, &sparse_blocks);

    let compacted = id_hash(
        &scratch,
        "s3",
        "compact",
        &["--identity-field", "parcel_identifier", "--base-car", "sparse.car", "--base-cid", &sparse_root.cid.to_string()],
    );
    assert_eq!(compacted.code, 0, "stderr={} stdout={}", compacted.stderr, compacted.stdout);
    let (compact_index, _) = read_car(&scratch.path("compact.car"));
    assert_eq!(compact_index["count"], json!(3));
    assert_eq!(compact_index["shards"].as_array().unwrap().len(), 1, "sparse shards must compact into 1 shard");
    let compact_root = compacted.json()["car"]["root"].as_str().unwrap().to_string();
    let compact_val = validate_car(&scratch, "compact.car", &compact_root, "cmp.csv");
    assert_eq!(compact_val.code, 0, "{}", scratch.text("cmp.csv"));
    assert_eq!(compact_val.json()["lookups"], json!(0));
}

#[test]
fn guards_baseline_from_all_outputs_hostile_count_and_bad_tmpdir() {
    let scratch = Scratch::new();
    scratch.lexicon();
    write_county_record(&scratch, "v1/p1", "P-100", json!("R-1"), json!("R-1"), 1990, "100 Main St");
    write_county_record(&scratch, "v2/p2", "P-200", json!("R-2"), json!("R-2"), 2000, "200 Oak Ave");

    // 1. Identity mode must stage alongside --output-car, never depending on $TMPDIR.
    let boot = scratch.run_with(
        &[
            "--json",
            "hash",
            "v1",
            "--no-output-zip",
            "--output-csv",
            "v1.csv",
            "--output-car",
            "base.car",
            "--identity-field",
            "parcel_identifier",
        ],
        &[("TMPDIR", "/nonexistent-elephant-tmpdir")],
    );
    assert_eq!(boot.code, 0, "stderr={} stdout={}", boot.stderr, boot.stdout);
    let base_cid = boot.json()["car"]["root"].as_str().unwrap().to_string();
    let base_bytes = std::fs::read(scratch.path("base.car")).unwrap();

    // 2. --output-csv and --output-zip must never overwrite --base-car (single or batch).
    let csv_clash = scratch.run(&[
        "hash",
        "v2",
        "--no-output-zip",
        "--output-csv",
        "base.car",
        "--output-car",
        "out.car",
        "--identity-field",
        "parcel_identifier",
        "--base-car",
        "base.car",
        "--base-cid",
        &base_cid,
    ]);
    assert_eq!(csv_clash.code, 2, "stdout={}", csv_clash.stdout);
    assert_eq!(std::fs::read(scratch.path("base.car")).unwrap(), base_bytes);
    assert!(!scratch.path("out.car").exists());

    let zip_clash = scratch.run(&[
        "hash",
        "v2/p2",
        "--output-zip",
        "base.car",
        "--output-csv",
        "out.csv",
        "--output-car",
        "out.car",
        "--identity-field",
        "parcel_identifier",
        "--base-car",
        "base.car",
        "--base-cid",
        &base_cid,
    ]);
    assert_eq!(zip_clash.code, 2, "stdout={}", zip_clash.stdout);
    assert_eq!(std::fs::read(scratch.path("base.car")).unwrap(), base_bytes);
    assert!(!scratch.path("out.car").exists());

    std::fs::create_dir_all(scratch.path("out_zips")).unwrap();
    std::fs::copy(scratch.path("base.car"), scratch.path("out_zips/p2.zip")).unwrap();
    let batch_zip_clash = scratch.run(&[
        "hash",
        "v2",
        "--output-zip",
        "out_zips",
        "--output-csv",
        "out.csv",
        "--output-car",
        "out.car",
        "--identity-field",
        "parcel_identifier",
        "--base-car",
        "out_zips/p2.zip",
        "--base-cid",
        &base_cid,
    ]);
    assert_eq!(batch_zip_clash.code, 2, "stdout={}", batch_zip_clash.stdout);
    assert_eq!(std::fs::read(scratch.path("out_zips/p2.zip")).unwrap(), base_bytes);
    assert!(!scratch.path("out.car").exists());

    // 3. Hostile index.count (2^62) must fail cleanly with exit 2 instead of panicking on allocation.
    let (index, _) = read_car(&scratch.path("base.car"));
    let (_, raw_blocks) = read_car_blocks(&scratch.path("base.car"));
    let hostile_root = support::node(&json!({
        "count": 1u64 << 62,
        "label": "DataGroupIndex",
        "schema": index["schema"],
        "shards": index["shards"],
        "version": 2
    }));
    let mut hostile_blocks: Vec<support::Block> =
        raw_blocks.iter().filter(|(k, _)| **k != base_cid).map(|(_, block)| block.clone()).collect();
    hostile_blocks.push(hostile_root.clone());
    support::write_car(&scratch.path("hostile.car"), &hostile_root.cid, &hostile_blocks);
    let hostile = id_hash(
        &scratch,
        "v2",
        "hostile_out",
        &["--identity-field", "parcel_identifier", "--base-car", "hostile.car", "--base-cid", &hostile_root.cid.to_string()],
    );
    assert_eq!(hostile.code, 2, "stderr={} stdout={}", hostile.stderr, hostile.stdout);
    assert!(!hostile.stderr.contains("panicked"), "{}", hostile.stderr);
    assert!(!scratch.path("hostile_out.car").exists());
}

/// Transform one downloaded parcel into `<batch>/<name>.zip`: the page and the PDF are individual sources with work
/// ledgers, `legal` is the fact read from the page, and `download` changes both files but none of the facts.
fn download(scratch: &Scratch, batch: &str, name: &str, parcel: &str, legal: &str, download: u8) {
    let request = json!({"url":"https://county.example.com/detail","method":"GET","multiValueQueryString":{"parcel":[parcel]}});
    download_from(scratch, batch, name, parcel, legal, download, &request);
}

/// As `download`, but from another request, or from a list of them: the first gave both files.
fn download_from(scratch: &Scratch, batch: &str, name: &str, parcel: &str, legal: &str, download: u8, request: &Value) {
    let input = scratch.path("prepared");
    let _ = std::fs::remove_dir_all(&input);
    scratch.copy("transform/v2/input", "prepared");
    let write = |file: &str, bytes: &[u8]| std::fs::write(input.join(file), bytes).unwrap();
    write("parcel.json", json!({ "parcel_identifier": parcel }).to_string().as_bytes());
    let (request, more) = match request.as_array() {
        Some(requests) => (&requests[0], &requests[1..]),
        None => (request, &[][..]),
    };
    write("source_http_request.json", request.to_string().as_bytes());
    let printed = "<p>printed again</p>".repeat(download.into());
    write(
        "captures/property-detail.html",
        format!("<html><body><div id=\"legal\">{legal}</div>{printed}</body></html>").as_bytes(),
    );
    // The scan is the same in every download, so only the last chunk of its archive differs.
    let mut pdf = incompressible_pdf(7, 320_000);
    pdf.push(download);
    write("captures/deed.pdf", &pdf);
    let captures = json!({"version": 2, "sourceUrl": "https://county.example.com/detail", "captures": [
        { "name": "property-detail", "path": "captures/property-detail.html", "type": "html" },
        { "name": "deed", "path": "captures/deed.pdf" }
    ]});
    write("captures.json", captures.to_string().as_bytes());
    let handler = r#"export async function handler({ input, map, writeJson, writeRelationship }) {
        const legal = map('property-detail', '#legal', { entity: 'property', field: 'property_legal_description_text' });
        await writeJson('property', { ...input.parcel, property_type: 'SingleFamily', property_legal_description_text: legal });
        await writeJson('source_http_request', input.source_http_request);
        await writeRelationship({ type: 'property_has_source_http_request', name: 'rel_request',
                                  from: 'property', to: 'source_http_request' });
        for (const [at, request] of MORE.entries()) {
            await writeJson('source_http_request_' + at, request);
            await writeRelationship({ type: 'property_has_source_http_request', name: 'rel_request_' + at,
                                      from: 'property', to: 'source_http_request_' + at });
        }
    }"#
    .replace("MORE", &json!(more).to_string());
    support::zip_dir(&input, &scratch.path("prepared.zip"));
    support::zip_of(&[("handler.js", &handler)], &scratch.path("handler.zip"));
    std::fs::create_dir_all(scratch.path(batch)).unwrap();
    let out = format!("{batch}/{name}.zip");
    let args =
        ["transform", "--input-zip", "prepared.zip", "--transform-zip", "handler.zip", "--embed-captures", "--output-zip", &out];
    let ran = scratch.run(&args);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
}

/// Publish a batch the way full builds do, which keeps every copy, and return the root.
fn publish(scratch: &Scratch, batch: &str) -> String {
    let ran = id_hash(scratch, batch, batch, &[]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    ran.json()["car"]["root"].as_str().unwrap().to_owned()
}

/// Hash `batch` by parcel over the published `base`, and check that the CAR passes `validate` with `total` groups.
fn merge(scratch: &Scratch, batch: &str, base: Option<(&str, &str)>, out: &str) -> Value {
    let base_car = base.map(|(name, _)| format!("{name}.car"));
    let mut extra = vec!["--identity-field", "parcel_identifier"];
    if let (Some(car), Some((_, root))) = (&base_car, base) {
        extra.extend(["--base-car", car, "--base-cid", root]);
    }
    let ran = id_hash(scratch, batch, out, &extra);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    let summary = ran.json();
    let checked = validate_car(scratch, &format!("{out}.car"), summary["car"]["root"].as_str().unwrap(), "validated.csv");
    assert_eq!(checked.code, 0, "{}", scratch.text("validated.csv"));
    assert_eq!(checked.json()["data_groups"], summary["records"]["total"]);
    assert_eq!(checked.json()["errors"]["orphans"], json!(0));
    summary
}

/// Build `<out>.car` afresh from records that hold no copies.
fn clean(scratch: &Scratch, records: &[&str], out: &str) -> Vec<u8> {
    std::fs::create_dir_all(scratch.path(out)).unwrap();
    for record in records {
        std::fs::copy(scratch.path(record), scratch.path(out).join(record.replace('/', "-"))).unwrap();
    }
    assert_eq!(merge(scratch, out, None, out)["records"]["duplicates"], json!(0));
    std::fs::read(scratch.path(&format!("{out}.car"))).unwrap()
}

#[test]
fn keeps_one_of_the_same_facts_copies_in_the_base() {
    let scratch = Scratch::new();
    scratch.lexicon_source_document();
    download(&scratch, "base", "a", "P-1", "LOT 1", 1);
    download(&scratch, "base", "b", "P-1", "LOT 1", 2);
    download(&scratch, "base", "c", "P-2", "LOT 2", 1);
    let root = publish(&scratch, "base");
    download(&scratch, "new", "d", "P-3", "LOT 3", 1);

    let merged = merge(&scratch, "new", Some(("base", &root)), "merged");
    assert_eq!(merged["records"], json!({"total": 3, "added": 1, "updated": 0, "unchanged": 0, "preserved": 2, "duplicates": 1}));

    // The text report names them only when there are any.
    let text = |base: &str, root: &str| {
        let args = ["hash", "new", "--no-output-zip", "--output-csv", "text.csv", "--output-car", "text.car"];
        let base = ["--identity-field", "parcel_identifier", "--base-car", base, "--base-cid", root];
        scratch.run(&[&args[..], &base[..]].concat()).stdout
    };
    assert!(text("base.car", &root).contains("(1 added, 0 updated, 0 unchanged, 2 preserved)\nDuplicate copies left out: 1\n"));
    assert!(!text("merged.car", merged["car"]["root"].as_str().unwrap()).contains("Duplicate"));

    // The blocks are those of a build that never saw the dropped copy: its own are gone, the shared ones are there.
    let bytes = std::fs::read(scratch.path("merged.car")).unwrap();
    let without_b = clean(&scratch, &["base/a.zip", "base/c.zip", "new/d.zip"], "without_b");
    let without_a = clean(&scratch, &["base/b.zip", "base/c.zip", "new/d.zip"], "without_a");
    assert!((bytes == without_a) != (bytes == without_b));

    // The order of the base does not matter.
    download(&scratch, "turned", "a", "P-1", "LOT 1", 2);
    download(&scratch, "turned", "b", "P-1", "LOT 1", 1);
    download(&scratch, "turned", "c", "P-2", "LOT 2", 1);
    let turned = publish(&scratch, "turned");
    assert_ne!(turned, root);
    merge(&scratch, "new", Some(("turned", &turned)), "turned-out");
    assert!(std::fs::read(scratch.path("turned-out.car")).unwrap() == bytes);

    // The source of a dropped copy is still verified.
    let (kept_blocks, (base_root, base_blocks)) =
        (read_car_blocks(&scratch.path("merged.car")).1, read_car_blocks(&scratch.path("base.car")));
    let dropped = base_blocks.iter().find(|(cid, block)| block.cid.codec() == 0x55 && !kept_blocks.contains_key(*cid)).unwrap().0;
    let damaged: Vec<support::Block> = base_blocks.iter().filter(|(cid, _)| *cid != dropped).map(|(_, b)| b.clone()).collect();
    support::write_car(&scratch.path("damaged.car"), &base_root, &damaged);
    let args = ["--identity-field", "parcel_identifier", "--base-car", "damaged.car", "--base-cid", &root];
    let ran = id_hash(&scratch, "new", "refused", &args);
    assert_eq!(ran.code, 2, "{}", ran.stdout);
    assert!(ran.stderr.contains("missing referenced source block"), "{}", ran.stderr);
}

#[test]
fn keeps_the_same_copy_of_a_batch_in_any_order() {
    let scratch = Scratch::new();
    scratch.lexicon_source_document();
    let mut built = Vec::new();
    for (batch, order) in [("one", [1, 2, 3]), ("two", [3, 2, 1]), ("three", [2, 3, 1])] {
        for (at, copy) in order.into_iter().enumerate() {
            download(&scratch, batch, &format!("a{at}"), "P-1", "LOT 1", copy);
        }
        download(&scratch, batch, "b", "P-2", "LOT 2", 1);
        let merged = merge(&scratch, batch, None, batch);
        assert_eq!(
            merged["records"],
            json!({"total": 2, "added": 2, "updated": 0, "unchanged": 0, "preserved": 0, "duplicates": 2})
        );
        built.push(std::fs::read(scratch.path(&format!("{batch}.car"))).unwrap());
    }
    assert!(built[0] == built[1] && built[1] == built[2]);
    let kept = ["one/a0.zip", "one/a1.zip", "one/a2.zip"].map(|copy| clean(&scratch, &[copy, "one/b.zip"], &copy[4..6]));
    assert_eq!(kept.iter().filter(|only| **only == built[0]).count(), 1);
}

#[test]
fn replaces_every_copy_in_the_base_with_the_one_the_batch_keeps() {
    let scratch = Scratch::new();
    scratch.lexicon_source_document();
    for (name, copy) in [("a", 1), ("b", 2), ("c", 3)] {
        download(&scratch, "base", name, "P-1", "LOT 1", copy);
    }
    download(&scratch, "base", "d", "P-2", "LOT 2", 1);
    let root = publish(&scratch, "base");
    // Only the sources of this batch are new, and they still replace the published ones.
    for (name, copy) in [("a", 4), ("b", 5)] {
        download(&scratch, "new", name, "P-1", "LOT 1", copy);
    }
    let merged = merge(&scratch, "new", Some(("base", &root)), "merged");
    assert_eq!(merged["records"], json!({"total": 2, "added": 0, "updated": 1, "unchanged": 0, "preserved": 1, "duplicates": 3}));
    let bytes = std::fs::read(scratch.path("merged.car")).unwrap();
    let kept = ["new/a.zip", "new/b.zip"].map(|copy| clean(&scratch, &[copy, "base/d.zip"], &copy[4..5]));
    assert_eq!(kept.iter().filter(|only| **only == bytes).count(), 1);

    // The published record is unchanged when it is the copy the batch keeps, and updated when it is not. Either way
    // the order of the batch does not matter.
    let root = merged["car"]["root"].as_str().unwrap();
    for batch in ["again", "reversed"] {
        for (name, copy) in [("a", 4), ("b", 5)] {
            let name = if batch == "again" { name } else { ["b", "a"][usize::from(name == "b")] };
            download(&scratch, batch, name, "P-1", "LOT 1", copy);
        }
        let again = merge(&scratch, batch, Some(("merged", root)), &format!("{batch}-out"));
        assert_eq!(
            again["records"],
            json!({"total": 2, "added": 0, "updated": 0, "unchanged": 1, "preserved": 1, "duplicates": 1})
        );
        assert_eq!(again["car"]["root"], root);
    }
    let mut changes = [4, 5].map(|copy| {
        let batch = format!("only{copy}");
        download(&scratch, &batch, "a", "P-1", "LOT 1", copy);
        let records = merge(&scratch, &batch, Some(("merged", root)), &format!("{batch}-out"))["records"].clone();
        (records["updated"].as_u64().unwrap(), records["unchanged"].as_u64().unwrap())
    });
    changes.sort_unstable();
    assert_eq!(changes, [(0, 1), (1, 0)]);
}

#[test]
fn keeps_the_later_capture_of_one_record_in_the_base_and_warns() {
    let scratch = Scratch::new();
    scratch.lexicon_source_document();
    download(&scratch, "base", "a", "P-1", "OLD LOT", 1);
    download(&scratch, "base", "b", "P-1", "NEW LOT", 2);
    download(&scratch, "base", "c", "P-2", "LOT 2", 1);
    let root = publish(&scratch, "base");
    download(&scratch, "new", "d", "P-3", "LOT 3", 1);
    let merged = merge(&scratch, "new", Some(("base", &root)), "merged");
    assert_eq!(
        merged["records"],
        json!({"total": 3, "added": 1, "updated": 0, "unchanged": 0, "preserved": 2, "duplicates": 1, "superseded": 1})
    );
    let expected = clean(&scratch, &["base/b.zip", "base/c.zip", "new/d.zip"], "expected");
    assert!(std::fs::read(scratch.path("merged.car")).unwrap() == expected);

    // The warning names the identity and both records, and no other value.
    let args = ["--identity-field", "parcel_identifier", "--base-car", "base.car", "--base-cid", &root];
    let ran = id_hash(&scratch, "new", "again", &args);
    let cids: Vec<String> = scratch.rows("base.csv").iter().map(|row| row[2].clone()).collect();
    let line = format!("(\"P-1\"): {} replaced by {}", cids[0], cids[1]);
    assert!(ran.stderr.contains("warning: ") && ran.stderr.contains(&line), "{}", ran.stderr);
    assert!(!ran.stderr.contains("LOT"), "{}", ran.stderr);
    assert_eq!(ran.json()["superseded_first"], json!([line]));

    // Only the place in the base tells which is later, not the content.
    download(&scratch, "turned", "a", "P-1", "NEW LOT", 2);
    download(&scratch, "turned", "b", "P-1", "OLD LOT", 1);
    let root = publish(&scratch, "turned");
    merge(&scratch, "new", Some(("turned", &root)), "turned-out");
    let expected = clean(&scratch, &["turned/b.zip", "new/d.zip"], "expected-turned");
    assert!(std::fs::read(scratch.path("turned-out.car")).unwrap() == expected);
}

#[test]
fn refuses_different_facts_under_one_identity_and_names_what_differs_without_values() {
    let scratch = Scratch::new();
    scratch.lexicon_source_document();
    download(&scratch, "new", "d", "P-1", "LOT 1", 3);
    let url = "https://county.example.com/detail";
    let page = json!({"method": "GET", "url": url, "multiValueQueryString": {"parcel": ["P-1"]}});
    let other = json!({"method": "GET", "url": url, "multiValueQueryString": {"parcel": ["P-1"], "permit": ["2"]}});
    let file = json!({"method": "GET", "url": "https://county.example.com/roll.csv"});
    let similar = json!({"method": "GET", "url": "https://county.example.com/P-12.csv"});
    let spot = json!({"method": "GET", "url": "https://county.example.com/spot", "multiValueQueryString": {"x": ["26.P-1"]}});
    let encoded = json!({"method": "GET", "url": "https://county.example.com/P-1%32.csv"});
    // Neither records of two requests nor two of a file that holds many are captures of one record.
    for (copies, one, two) in [
        ("pages", &page, &other),
        ("files", &file, &file),
        ("similar", &similar, &similar),
        ("encoded", &encoded, &encoded),
        ("spot", &spot, &spot),
    ] {
        download_from(&scratch, copies, "a", "P-1", "LOT 1", 1, one);
        download_from(&scratch, copies, "b", "P-1", "LOT 1", 2, one);
        download_from(&scratch, copies, "c", "P-1", "SECRET LOT", 1, two);
        let root = publish(&scratch, copies);
        let car = format!("{copies}.car");
        let base = ["--identity-field", "parcel_identifier", "--base-car", &car, "--base-cid", &root];
        let records: Vec<String> = scratch.rows(&format!("{copies}.csv")).iter().map(|row| row[2].clone()).collect();
        for (batch, extra, wher) in [(copies, &base[..2], "in input batch"), ("new", &base[..], "in base CAR")] {
            let ran = id_hash(&scratch, batch, "refused", extra);
            assert_eq!(ran.code, 2, "{}", ran.stdout);
            assert!(ran.stderr.contains(r#"duplicate identity ("P-1")"#) && ran.stderr.contains(wher), "{}", ran.stderr);
            assert!(ran.stderr.contains("different facts in property\n"), "{}", ran.stderr);
            assert_eq!(records.iter().filter(|cid| ran.stderr.contains(*cid)).count(), 2, "{}", ran.stderr);
            assert!(!ran.stderr.contains("LOT"), "{}", ran.stderr);
            assert!(!scratch.path("refused.car").exists() && !scratch.path("refused.csv").exists());
        }
    }
    // A file can have the identity in its name by chance. It also holds records of other identities.
    let dated = json!({"method": "GET", "url": "https://county.example.com/roll-2025-12-22.csv"});
    for (name, parcel, legal) in [("a", "12", "LOT 1"), ("b", "12", "SECRET LOT"), ("c", "13", "LOT 3")] {
        download_from(&scratch, "dated", name, parcel, legal, 1, &dated);
    }
    let root = publish(&scratch, "dated");
    let args = ["--identity-field", "parcel_identifier", "--base-car", "dated.car", "--base-cid", &root];
    let ran = id_hash(&scratch, "new", "refused", &args);
    assert!(ran.code == 2 && ran.stderr.contains("comes from the same requests"), "{}{}", ran.stdout, ran.stderr);

    // Two copies from different requests can be two records that look the same, so a later change belongs to one of them.
    for (at, [one, two]) in [[&page, &other], [&other, &page]].into_iter().enumerate() {
        let copies = format!("mixed{at}");
        download_from(&scratch, &copies, "a", "P-1", "LOT 1", 1, one);
        download_from(&scratch, &copies, "b", "P-1", "LOT 1", 1, two);
        download_from(&scratch, &copies, "c", "P-1", "SECRET LOT", 1, two);
        let root = publish(&scratch, &copies);
        let car = format!("{copies}.car");
        let args = ["--identity-field", "parcel_identifier", "--base-car", &car, "--base-cid", &root];
        let ran = id_hash(&scratch, "new", "refused", &args);
        assert!(ran.code == 2 && ran.stderr.contains("in base CAR"), "{}{}", ran.stdout, ran.stderr);
    }

    // Two records taken from one response are not two captures.
    for (name, legal) in [("a", "LOT 1"), ("b", "SECRET LOT")] {
        write_record_with_source(&scratch, &format!("response/{name}"), "P-1", legal, &make_pdf_tar_gz(&[1]));
    }
    let root = publish(&scratch, "response");
    let args = ["--identity-field", "parcel_identifier", "--base-car", "response.car", "--base-cid", &root];
    let ran = id_hash(&scratch, "new", "refused", &args);
    assert!(ran.code == 2 && ran.stderr.contains("in base CAR"), "{}{}", ran.stdout, ran.stderr);

    // Nor do captures of one record in the input tell which is newer.
    download(&scratch, "captures", "a", "P-1", "LOT 1", 1);
    download(&scratch, "captures", "b", "P-1", "LOT 2", 2);
    let ran = id_hash(&scratch, "captures", "refused", &["--identity-field", "parcel_identifier"]);
    assert!(ran.code == 2 && ran.stderr.contains("in input batch"), "{}", ran.stderr);
}

#[test]
fn replaces_base_records_of_one_document_that_contradict_each_other_only_with_the_input() {
    let scratch = Scratch::new();
    scratch.lexicon_source_document();
    let get = |path: &str| json!({"method": "GET", "url": format!("https://county.example.com/{path}")});
    let pdf = get("pdf/77001.pdf");
    // One deed, found by a search and by its number, and another one.
    let (searched, looked_up) = (json!([pdf, get("documents/search")]), json!([pdf, get("documents/77001")]));
    download_from(&scratch, "base", "a", "12071:77001", "SEARCHED LOT", 1, &searched);
    download_from(&scratch, "base", "b", "12071:77001", "LOOKED UP LOT", 2, &looked_up);
    download_from(&scratch, "base", "c", "12071:77002", "LOT 2", 1, &json!([get("pdf/77002.pdf"), get("documents/search")]));
    let root = publish(&scratch, "base");
    let args = ["--identity-field", "parcel_identifier", "--base-car", "base.car", "--base-cid", &root];

    // Nothing tells which of the two is right.
    download_from(&scratch, "other", "d", "12071:77003", "LOT 3", 1, &get("pdf/77003.pdf"));
    let ran = id_hash(&scratch, "other", "refused", &args);
    assert!(ran.code == 2 && ran.stderr.contains("different facts in property\n"), "{}{}", ran.stdout, ran.stderr);
    assert!(ran.stderr.contains(r#"duplicate identity ("12071:77001") in base CAR"#), "{}", ran.stderr);
    assert!(!scratch.path("refused.car").exists() && !scratch.path("refused.csv").exists());

    // The input settles it, also when it agrees with one of them.
    download_from(&scratch, "new", "d", "12071:77001", "NEW LOT", 3, &looked_up);
    download_from(&scratch, "first", "d", "12071:77001", "SEARCHED LOT", 1, &searched);
    download_from(&scratch, "second", "d", "12071:77001", "LOOKED UP LOT", 2, &looked_up);
    for (batch, updated) in [("new", 1), ("first", 0), ("second", 1)] {
        let out = format!("{batch}-out");
        let records = merge(&scratch, batch, Some(("base", &root)), &out)["records"].clone();
        let counted = ["total", "updated", "unchanged", "duplicates"].map(|name| records[name].as_u64().unwrap());
        assert_eq!(counted, [2, updated, 1 - updated, 1], "{batch}: {records}");
        let expected = clean(&scratch, &["base/c.zip", &format!("{batch}/d.zip")], &format!("{batch}-expected"));
        assert!(std::fs::read(scratch.path(&format!("{out}.car"))).unwrap() == expected, "{batch}");
    }
    let ran = id_hash(&scratch, "new", "again", &args);
    let copy = &scratch.rows("base.csv")[1][2];
    assert!(ran.stderr.contains("warning: ") && ran.stderr.contains(&format!("{copy} replaced by")), "{}", ran.stderr);
    assert!(!ran.stderr.contains("LOT"), "{}", ran.stderr);

    // A document that also gave another record does not tell that the two are one.
    std::fs::create_dir_all(scratch.path("bulk")).unwrap();
    for name in ["a", "b"] {
        std::fs::copy(scratch.path(&format!("base/{name}.zip")), scratch.path(&format!("bulk/{name}.zip"))).unwrap();
    }
    download_from(&scratch, "bulk", "c", "12071:77002", "LOT 2", 1, &pdf);
    let root = publish(&scratch, "bulk");
    let args = ["--identity-field", "parcel_identifier", "--base-car", "bulk.car", "--base-cid", &root];
    let ran = id_hash(&scratch, "new", "refused", &args);
    assert!(ran.code == 2 && ran.stderr.contains("comes from the same document"), "{}{}", ran.stdout, ran.stderr);
}

#[test]
fn keeps_one_of_the_records_that_differ_only_in_their_request() {
    let scratch = Scratch::new();
    scratch.lexicon_source_document();
    // A site that names a document by a new token in every search.
    for (name, token) in [("a", "x1"), ("b", "x2")] {
        let request = json!({
            "method": "POST", "url": "https://county.example.com/pdf",
            "headers": {"content-type": "application/json"}, "json": {"ID": token}
        });
        download_from(&scratch, "base", name, "P-1", "LOT 1", 1, &request);
        let turned = if name == "a" { "b" } else { "a" };
        std::fs::create_dir_all(scratch.path("turned")).unwrap();
        std::fs::copy(scratch.path(&format!("base/{name}.zip")), scratch.path(&format!("turned/{turned}.zip"))).unwrap();
    }
    let batch = merge(&scratch, "base", None, "batch");
    assert_eq!((&batch["records"]["total"], &batch["records"]["duplicates"]), (&json!(1), &json!(1)));
    merge(&scratch, "turned", None, "turned");
    assert!(std::fs::read(scratch.path("batch.car")).unwrap() == std::fs::read(scratch.path("turned.car")).unwrap());

    let root = publish(&scratch, "base");
    download(&scratch, "new", "c", "P-2", "LOT 2", 1);
    let merged = merge(&scratch, "new", Some(("base", &root)), "merged");
    assert_eq!(merged["records"], json!({"total": 2, "added": 1, "updated": 0, "unchanged": 0, "preserved": 1, "duplicates": 1}));
}

#[test]
fn keeps_the_copy_with_the_most_sources() {
    let scratch = Scratch::new();
    scratch.lexicon_source_document();
    // Several documents, so that the lowest CID alone would not always pick the copy that has one.
    for at in 0..6u8 {
        let (with, without) = (format!("batch{at}/with"), format!("batch{at}/without"));
        for dir in [&with, &without] {
            write_record_with_source(&scratch, dir, "P-1", &format!("LOT {at}"), &make_pdf_tar_gz(&[at + 1]));
        }
        let root = scratch.path(&without).join("county.json");
        let mut county: Value = serde_json::from_slice(&std::fs::read(&root).unwrap()).unwrap();
        county["relationships"]["source_http_request_has_source_document"].take();
        std::fs::write(&root, county.to_string()).unwrap();
        let batch = format!("batch{at}");
        let args = ["--identity-field", "parcel_identifier"];
        let ran = id_hash(&scratch, &batch, &batch, &args);
        assert_eq!(ran.code, 0, "{}", ran.stderr);
        assert_eq!(ran.json()["records"]["duplicates"], json!(1));
        let (_, blocks) = read_car_blocks(&scratch.path(&format!("{batch}.car")));
        assert!(blocks.values().any(|block| block.cid.codec() == 0x55), "the only source was dropped");
    }
}

#[test]
fn treats_what_it_cannot_recognise_as_a_source_or_its_ledger_as_a_fact() {
    let scratch = Scratch::new();
    scratch.lexicon_source_document();
    let refused = |batch: &str, kind: &str| {
        let ran = id_hash(&scratch, batch, "refused", &["--identity-field", "parcel_identifier"]);
        assert_eq!(ran.code, 2, "{batch}: {}", ran.stdout);
        assert!(ran.stderr.contains("duplicate identity") && ran.stderr.contains(kind), "{batch}: {}", ran.stderr);
    };

    // A ledger that says more than the ledgers this CLI writes, has another version, or names no source of the record.
    for (batch, member, value) in
        [("note", "note", json!("x")), ("version", "version", json!(2)), ("other", "source_document", json!("elsewhere"))]
    {
        download(&scratch, batch, "a", "P-1", "LOT 1", 1);
        let mut files = support::entries(&scratch.path(&format!("{batch}/a.zip")));
        let ledger = files.get_mut("data/work_ledger_1.json").unwrap();
        let mut work: Value = serde_json::from_slice(ledger).unwrap();
        work[member] = value;
        *ledger = work.to_string().into_bytes();
        let files: Vec<(&str, &[u8])> = files.iter().map(|(name, bytes)| (name.as_str(), bytes.as_slice())).collect();
        support::zip_bytes(&files, &scratch.path(&format!("{batch}/b.zip")));
        refused(batch, "different facts in work\n");
    }

    // A source document under a key that does not name it as one.
    for (name, pdf) in [("a", 1), ("b", 2)] {
        write_record_with_source(&scratch, &format!("key/{name}"), "P-1", "LOT 1", &make_pdf_tar_gz(&[pdf]));
        let root = scratch.path(&format!("key/{name}/county.json"));
        let county = std::fs::read_to_string(&root).unwrap().replace("request_has_source_document", "request_has_deed");
        std::fs::write(&root, county).unwrap();
    }
    refused("key", "different facts in source_http_request_has_deed\n");

    // A packed record that holds an entity no relationship names.
    write_county_record(&scratch, "packed/a", "P-1", json!("R-1"), json!("R-1"), 1990, "100 Main St");
    publish(&scratch, "packed");
    let (index, blocks) = read_car(&scratch.path("packed.car"));
    let shard = &blocks[index["shards"][0]["/"].as_str().unwrap()];
    let mut packed = blocks[shard["groups"][0]["/"].as_str().unwrap()].clone();
    let extra = support::node(&json!({"unused": true}));
    packed["entities"][extra.cid.to_string()] = json!({"unused": true});
    support::write_file(&scratch.path("packed/b"), "county.json", &packed.to_string());
    refused("packed", &extra.cid.to_string());
}

#[test]
fn hashes_multi_group_property_zips_and_shared_sources_identically_to_single_group_inputs() {
    let scratch = Scratch::new();
    scratch.lexicon_source_document();
    let shared_tar = make_pdf_tar_gz(&incompressible_pdf(555, 320_000));

    // Single-group ZIPs for P-1, P-2, P-3, P-4.
    for (name, parcel, legal) in [("p1", "P-1", "LOT 1"), ("p2", "P-2", "LOT 2"), ("p3", "P-3", "LOT 3"), ("p4", "P-4", "LOT 4")]
    {
        write_record_with_source(&scratch, &format!("single_dirs/{name}"), parcel, legal, &shared_tar);
        std::fs::create_dir_all(scratch.path("single_zips")).unwrap();
        support::zip_dir(&scratch.path(&format!("single_dirs/{name}")), &scratch.path(&format!("single_zips/{name}.zip")));
    }
    let expected = merge(&scratch, "single_zips", None, "expected");
    let expected_bytes = std::fs::read(scratch.path("expected.car")).unwrap();

    // Base with P-1 and P-3 as ZIPs.
    std::fs::create_dir_all(scratch.path("base_zips")).unwrap();
    std::fs::copy(scratch.path("single_zips/p1.zip"), scratch.path("base_zips/p1.zip")).unwrap();
    std::fs::copy(scratch.path("single_zips/p3.zip"), scratch.path("base_zips/p3.zip")).unwrap();
    let base = merge(&scratch, "base_zips", None, "base");
    let base_root = base["car"]["root"].as_str().unwrap().to_owned();

    // Multi-group ZIP combining P-2 and P-4 inside one ZIP, plus an identical-CID duplicate of P-2 in another ZIP.
    let multi_dir = scratch.path("multi_stage");
    std::fs::create_dir_all(&multi_dir).unwrap();
    let address_json = std::fs::read_to_string(support::fixtures().join("transform/v2/input/address.json")).unwrap();
    std::fs::write(multi_dir.join("address.json"), &address_json).unwrap();
    std::fs::write(multi_dir.join("capture.tar.gz"), &shared_tar).unwrap();
    std::fs::write(
        multi_dir.join("source_doc.json"),
        serde_json::to_vec(&json!({
            "name": "deed",
            "scope": "individual",
            "content_type": "application/pdf",
            "content_encoding": "tar.gz",
            "content": { "/": "./capture.tar.gz" }
        }))
        .unwrap(),
    )
    .unwrap();
    for (tag, parcel, legal) in [("2", "P-2", "LOT 2"), ("4", "P-4", "LOT 4")] {
        std::fs::write(
            multi_dir.join(format!("property_{tag}.json")),
            serde_json::to_vec(&json!({
                "parcel_identifier": parcel,
                "property_legal_description_text": legal,
                "property_type": "SingleFamily"
            }))
            .unwrap(),
        )
        .unwrap();
        std::fs::write(
            multi_dir.join(format!("source_req_{tag}.json")),
            serde_json::to_vec(&json!({ "method": "GET", "url": format!("https://county.example.com/p/{parcel}") })).unwrap(),
        )
        .unwrap();
        std::fs::write(
            multi_dir.join(format!("rel_pa_{tag}.json")),
            format!(r#"{{"from":{{"/":"./property_{tag}.json"}},"to":{{"/":"./address.json"}}}}"#),
        )
        .unwrap();
        std::fs::write(
            multi_dir.join(format!("rel_ps_{tag}.json")),
            format!(r#"{{"from":{{"/":"./property_{tag}.json"}},"to":{{"/":"./source_req_{tag}.json"}}}}"#),
        )
        .unwrap();
        std::fs::write(
            multi_dir.join(format!("rel_sd_{tag}.json")),
            format!(r#"{{"from":{{"/":"./source_req_{tag}.json"}},"to":{{"/":"./source_doc.json"}}}}"#),
        )
        .unwrap();
        std::fs::write(
            multi_dir.join(format!("county_{tag}.json")),
            format!(
                r#"{{"label":"County","relationships":{{"property_has_address":{{"/":"./rel_pa_{tag}.json"}},"property_has_source_http_request":[{{"/":"./rel_ps_{tag}.json"}}],"source_http_request_has_source_document":[{{"/":"./rel_sd_{tag}.json"}}]}}}}"#
            ),
        )
        .unwrap();
    }
    std::fs::create_dir_all(scratch.path("delta_zips")).unwrap();
    support::zip_dir(&multi_dir, &scratch.path("delta_zips/multi.zip"));
    std::fs::copy(scratch.path("single_zips/p2.zip"), scratch.path("delta_zips/p2_dup.zip")).unwrap();

    let merged = merge(&scratch, "delta_zips", Some(("base", &base_root)), "merged");
    assert_eq!(merged["records"], json!({"total": 4, "added": 2, "updated": 0, "unchanged": 0, "preserved": 2, "duplicates": 1}));
    assert_eq!(merged["car"]["root"], expected["car"]["root"]);
    assert_eq!(std::fs::read(scratch.path("merged.car")).unwrap(), expected_bytes);
}

#[test]
fn allows_output_zip_to_overwrite_input_in_identity_mode_and_checks_output_car_dir_first() {
    let scratch = Scratch::new();
    scratch.lexicon_source_document();
    let tar = make_pdf_tar_gz(&incompressible_pdf(777, 300_000));

    write_record_with_source(&scratch, "src/p1", "P-1", "LOT 1", &tar);
    write_record_with_source(&scratch, "src/p2", "P-2", "LOT 2", &tar);
    std::fs::create_dir_all(scratch.path("batch")).unwrap();
    support::zip_dir(&scratch.path("src/p1"), &scratch.path("batch/p1.zip"));
    support::zip_dir(&scratch.path("src/p2"), &scratch.path("batch/p2.zip"));

    let ref_batch = id_hash(&scratch, "batch", "ref_batch", &["--identity-field", "parcel_identifier"]);
    assert_eq!(ref_batch.code, 0, "{}", ref_batch.stderr);
    let ref_single = id_hash(&scratch, "batch/p1.zip", "ref_single", &["--identity-field", "parcel_identifier"]);
    assert_eq!(ref_single.code, 0, "{}", ref_single.stderr);

    // 1. Batch: --output-zip points to the input directory itself (overwrites input ZIPs in Pass 1).
    let in_place_batch = scratch.run(&[
        "--json",
        "hash",
        "batch",
        "--output-zip",
        "batch",
        "--output-csv",
        "in_place_batch.csv",
        "--output-car",
        "in_place_batch.car",
        "--identity-field",
        "parcel_identifier",
    ]);
    assert_eq!(in_place_batch.code, 0, "stderr={} stdout={}", in_place_batch.stderr, in_place_batch.stdout);
    assert_eq!(std::fs::read(scratch.path("in_place_batch.car")).unwrap(), std::fs::read(scratch.path("ref_batch.car")).unwrap());

    // 2. Single ZIP: --output-zip points to the input ZIP itself.
    support::zip_dir(&scratch.path("src/p1"), &scratch.path("single.zip"));
    let in_place_single = scratch.run(&[
        "--json",
        "hash",
        "single.zip",
        "--output-zip",
        "single.zip",
        "--output-csv",
        "in_place_single.csv",
        "--output-car",
        "in_place_single.car",
        "--identity-field",
        "parcel_identifier",
    ]);
    assert_eq!(in_place_single.code, 0, "stderr={} stdout={}", in_place_single.stderr, in_place_single.stdout);
    assert_eq!(
        std::fs::read(scratch.path("in_place_single.car")).unwrap(),
        std::fs::read(scratch.path("ref_single.car")).unwrap()
    );

    // 3. Unwritable --output-car path fails before Pass 1 writes any --output-zip.
    std::fs::write(scratch.path("not_a_dir"), b"blocker").unwrap();
    let bad_dir = scratch.run(&[
        "hash",
        "src/p1",
        "--output-zip",
        "should_not_exist.zip",
        "--output-csv",
        "bad.csv",
        "--output-car",
        "not_a_dir/out.car",
        "--identity-field",
        "parcel_identifier",
    ]);
    assert_eq!(bad_dir.code, 2, "stdout={}", bad_dir.stdout);
    assert!(!scratch.path("should_not_exist.zip").exists(), "--output-zip was written despite unwritable --output-car dir");
}

/// Publish a new version of the County schema in the schema cache. `property` edits the property class it links.
/// Returns its CID.
fn publish_county_schema(scratch: &Scratch, property: impl Fn(&mut Value)) -> String {
    let load = |cid: &Value| -> Value {
        serde_json::from_str(&scratch.text(&format!("schemas/{}.json", cid.as_str().unwrap()))).unwrap()
    };
    let store = |schema: &Value| -> Value {
        let block = support::text(&schema.to_string());
        std::fs::write(scratch.path(&format!("schemas/{}.json", block.cid)), &block.bytes).unwrap();
        json!(block.cid.to_string())
    };
    let mut manifest: Value = serde_json::from_str(&scratch.text("schemas/manifest.json")).unwrap();
    let mut group = load(&manifest["County"]["ipfsCid"]);
    let link = &mut group["properties"]["relationships"]["properties"]["property_has_address"]["cid"];
    let mut relation = load(link);
    let mut class = load(&relation["properties"]["from"]["cid"]);
    property(&mut class);
    relation["properties"]["from"]["cid"] = store(&class);
    *link = store(&relation);
    manifest["County"]["ipfsCid"] = store(&group);
    std::fs::write(scratch.path("schemas/manifest.json"), manifest.to_string()).unwrap();
    manifest["County"]["ipfsCid"].as_str().unwrap().to_string()
}

#[test]
fn a_base_with_an_earlier_schema_becomes_a_car_with_the_current_one() {
    let scratch = Scratch::new();
    scratch.lexicon();
    write_county_record(&scratch, "old/p1", "P-100", json!("R-1"), json!("R-1"), 1990, "100 Main St");
    write_county_record(&scratch, "old/p3", "P-300", json!("R-3"), json!("R-3"), 2010, "300 Pine Rd");
    let base_cid = publish(&scratch, "old");

    let current = publish_county_schema(&scratch, |class| {
        class["properties"]["property_structure_built_year"]["minimum"] = json!(0);
    });
    write_county_record(&scratch, "new/p2", "P-200", json!("R-2"), json!("R-2"), 2000, "200 Oak Ave");
    let merged = merge(&scratch, "new", Some(("old", &base_cid)), "merged");
    assert_eq!(
        merged["records"],
        json!({ "total": 3, "added": 1, "updated": 0, "unchanged": 0, "preserved": 2, "duplicates": 0 })
    );
    assert_eq!(read_car(&scratch.path("merged.car")).0["schema"], json!(current));

    // The same file as when all records are hashed with the current schema.
    std::fs::rename(scratch.path("new/p2"), scratch.path("old/p2")).unwrap();
    merge(&scratch, "old", None, "all");
    assert_eq!(std::fs::read(scratch.path("merged.car")).unwrap(), std::fs::read(scratch.path("all.car")).unwrap());
}

#[test]
fn refuses_to_keep_a_base_record_that_fails_the_current_schema() {
    let scratch = Scratch::new();
    scratch.lexicon();
    write_county_record(&scratch, "old/p1", "P-100", json!("R-1"), json!("R-1"), 1990, "100 Main St");
    write_county_record(&scratch, "old/p3", "P-300", json!("R-3"), json!("R-3"), 2010, "300 Pine Rd");
    let base_cid = publish(&scratch, "old");
    let flags = ["--identity-field", "parcel_identifier", "--base-car", "old.car", "--base-cid", &base_cid];

    let current = publish_county_schema(&scratch, |class| {
        class["properties"]["property_structure_built_year"]["minimum"] = json!(2000);
    });
    write_county_record(&scratch, "new/p2", "P-200", json!("R-2"), json!("R-2"), 2000, "200 Oak Ave");
    let refused = id_hash(&scratch, "new", "refused", &flags);
    assert_eq!(refused.code, 2, "stdout={}", refused.stdout);
    for part in [&current, "Count: 1.", "\"P-100\"", "property_structure_built_year: must be >= 2000", "--base-car"] {
        assert!(refused.stderr.contains(part), "{part} is not in {}", refused.stderr);
    }
    assert!(!refused.stderr.contains("P-300"), "{}", refused.stderr);
    assert!(!scratch.path("refused.car").exists() && !scratch.path("refused.csv").exists());

    // The input replaces the record that fails, so nothing in the new CAR does.
    write_county_record(&scratch, "new/p1", "P-100", json!("R-1"), json!("R-1"), 2005, "100 Main St");
    merge(&scratch, "new", Some(("old", &base_cid)), "merged");

    // Without the current schema nobody can tell whether the kept records pass.
    std::fs::remove_file(scratch.path(&format!("schemas/{current}.json"))).unwrap();
    let unknown = id_hash(&scratch, "new", "unknown", &flags);
    assert_eq!((unknown.code, &unknown.json()["error_kind"]), (2, &json!("dependency_unavailable")), "{}", unknown.stderr);
    assert!(!scratch.path("unknown.car").exists());
}
