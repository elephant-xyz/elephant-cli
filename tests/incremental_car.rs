//! `elephant-cli hash` incremental CAR building: `--no-output-zip`,
//! `--identity-field`, and `--base-car` / `--base-cid`.

mod support;

use serde_json::{json, Value};
use support::Scratch;

#[test]
fn skips_writing_zips_when_no_output_zip_is_set() {
    let scratch = Scratch::new();
    scratch.lexicon();
    scratch.copy("hash/batch/county", "county");
    // Even if a file named hashed-data.zip already sits in cwd, --no-output-zip must not fail or touch it.
    std::fs::write(scratch.path("hashed-data.zip"), b"keep-me").unwrap();

    let ran = scratch.run(&[
        "--json",
        "hash",
        "county",
        "--no-output-zip",
        "--output-csv",
        "out/hash.csv",
        "--output-car",
        "out/county.car",
    ]);
    assert_eq!(ran.code, 0, "stderr={} stdout={}", ran.stderr, ran.stdout);
    let summary = ran.json();
    assert_eq!(summary["ok"], json!(true));
    assert_eq!(summary["output_zip"], Value::Null);
    assert!(scratch.path("out/county.car").is_file());
    assert!(scratch.path("out/hash.csv").is_file());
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
        "source_http_request": {
            "url": "https://example.com/parcel",
            "method": "GET"
        },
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

    let run_a = scratch.run(&[
        "--json",
        "hash",
        "batch_a",
        "--no-output-zip",
        "--output-csv",
        "a.csv",
        "--output-car",
        "a.car",
        "--identity-field",
        "parcel_identifier",
    ]);
    assert_eq!(run_a.code, 0, "stderr={} stdout={}", run_a.stderr, run_a.stdout);
    let doc_a = run_a.json();
    assert_eq!(doc_a["identity_fields"], json!(["parcel_identifier"]));
    assert_eq!(doc_a["base_cid"], Value::Null);
    assert_eq!(doc_a["records"], json!({ "total": 3, "added": 3, "updated": 0, "unchanged": 0, "preserved": 0 }));

    let run_b = scratch.run(&[
        "--json",
        "hash",
        "batch_b",
        "--no-output-zip",
        "--output-csv",
        "b.csv",
        "--output-car",
        "b.car",
        "--identity-field",
        "parcel_identifier",
    ]);
    assert_eq!(run_b.code, 0, "stderr={} stdout={}", run_b.stderr, run_b.stdout);
    assert_eq!(doc_a["car"]["root"], run_b.json()["car"]["root"]);
    assert_eq!(std::fs::read(scratch.path("a.car")).unwrap(), std::fs::read(scratch.path("b.car")).unwrap());

    // Validate the resulting CAR with --expected-root.
    let root = doc_a["car"]["root"].as_str().unwrap();
    let checked = scratch.run(&["--json", "validate", "a.car", "--expected-root", root, "--output-csv", "val.csv"]);
    assert_eq!(checked.code, 0, "stderr={} csv={}", checked.stderr, scratch.text("val.csv"));
    assert_eq!(checked.json()["lookups"], json!(0));
    assert_eq!(checked.json()["data_groups"], json!(3));

    // Shared field across multiple entities (request_identifier appears identically on property & address) succeeds.
    let shared_field = scratch.run(&[
        "--json",
        "hash",
        "batch_a",
        "--no-output-zip",
        "--output-csv",
        "shared.csv",
        "--output-car",
        "shared.car",
        "--identity-field",
        "request_identifier",
    ]);
    assert_eq!(shared_field.code, 0, "stderr={} stdout={}", shared_field.stderr, shared_field.stdout);

    // Composite identity (string + integer): two records with the same parcel_identifier but different built years are distinct.
    write_county_record(&scratch, "comp/r1", "P-SAME", json!("RC-1"), json!("RC-1"), 1985, "10 Elm St");
    write_county_record(&scratch, "comp/r2", "P-SAME", json!("RC-2"), json!("RC-2"), 2020, "10 Elm St");
    let comp = scratch.run(&[
        "--json",
        "hash",
        "comp",
        "--no-output-zip",
        "--output-csv",
        "comp.csv",
        "--output-car",
        "comp.car",
        "--identity-field",
        "parcel_identifier",
        "--identity-field",
        "property_structure_built_year",
    ]);
    assert_eq!(comp.code, 0, "stderr={} stdout={}", comp.stderr, comp.stdout);
    assert_eq!(comp.json()["identity_fields"], json!(["parcel_identifier", "property_structure_built_year"]));
    assert_eq!(comp.json()["records"]["total"], json!(2));
    let comp_root = comp.json()["car"]["root"].as_str().unwrap().to_string();
    let comp_val = scratch.run(&["validate", "comp.car", "--expected-root", &comp_root, "--output-csv", "comp-val.csv"]);
    assert_eq!(comp_val.code, 0, "{}", scratch.text("comp-val.csv"));
}

#[test]
fn rejects_invalid_ambiguous_missing_and_duplicate_identities_without_writing_car() {
    let scratch = Scratch::new();
    scratch.lexicon();

    // 1. Duplicate identity in the same batch (even if records differ or are identical).
    write_county_record(&scratch, "dup/a", "P-DUP", json!("R-1"), json!("R-1"), 1990, "100 Main St");
    write_county_record(&scratch, "dup/b", "P-DUP", json!("R-2"), json!("R-2"), 1995, "200 Oak Ave");
    let dup = scratch.run(&[
        "hash",
        "dup",
        "--no-output-zip",
        "--output-csv",
        "dup.csv",
        "--output-car",
        "dup.car",
        "--identity-field",
        "parcel_identifier",
    ]);
    assert_eq!(dup.code, 2, "stdout={}", dup.stdout);
    assert!(dup.stderr.to_lowercase().contains("duplicate"), "{}", dup.stderr);
    assert!(!scratch.path("dup.car").exists());
    assert!(!scratch.path("dup.csv").exists());

    // 2. Identical duplicate in the same batch is also rejected.
    write_county_record(&scratch, "dup_same/a", "P-1", json!("R-1"), json!("R-1"), 1990, "100 Main St");
    write_county_record(&scratch, "dup_same/b", "P-1", json!("R-1"), json!("R-1"), 1990, "100 Main St");
    let dup_same = scratch.run(&[
        "hash",
        "dup_same",
        "--no-output-zip",
        "--output-csv",
        "dup_same.csv",
        "--output-car",
        "dup_same.car",
        "--identity-field",
        "parcel_identifier",
    ]);
    assert_eq!(dup_same.code, 2, "stdout={}", dup_same.stdout);
    assert!(!scratch.path("dup_same.car").exists());

    // 3. Missing field and null-only field.
    write_county_record(&scratch, "one/p", "P-1", json!("R-1"), json!("R-1"), 1990, "100 Main St");
    for field in ["no_such_field", "subdivision"] {
        let ran = scratch.run(&[
            "hash",
            "one",
            "--no-output-zip",
            "--output-csv",
            "miss.csv",
            "--output-car",
            "miss.car",
            "--identity-field",
            field,
        ]);
        assert_eq!(ran.code, 2, "field={field} stdout={}", ran.stdout);
        assert!(!scratch.path("miss.car").exists());
    }

    // 4. Blank string identity value ("" or whitespace-only).
    write_county_record(&scratch, "blank/p", "   ", json!("R-1"), json!("R-1"), 1990, "100 Main St");
    let blank = scratch.run(&[
        "hash",
        "blank",
        "--no-output-zip",
        "--output-csv",
        "blank.csv",
        "--output-car",
        "blank.car",
        "--identity-field",
        "parcel_identifier",
    ]);
    assert_eq!(blank.code, 2, "stdout={}", blank.stdout);
    assert!(!scratch.path("blank.car").exists());

    // 5. Unsupported value types (float, boolean, object).
    for field in ["latitude", "historic_designation", "source_http_request"] {
        let ran = scratch.run(&[
            "hash",
            "one",
            "--no-output-zip",
            "--output-csv",
            "type.csv",
            "--output-car",
            "type.car",
            "--identity-field",
            field,
        ]);
        assert_eq!(ran.code, 2, "field={field} stdout={}", ran.stdout);
        assert!(!scratch.path("type.car").exists());
    }

    // 6. Ambiguous across entities in the same record: case-sensitive ("Abc" vs "abc") and type-sensitive ("42" vs 42).
    write_county_record(&scratch, "ambig_case/p", "P-1", json!("Abc"), json!("abc"), 1990, "100 Main St");
    let ambig_case = scratch.run(&[
        "hash",
        "ambig_case",
        "--no-output-zip",
        "--output-csv",
        "ambig_case.csv",
        "--output-car",
        "ambig_case.car",
        "--identity-field",
        "request_identifier",
    ]);
    assert_eq!(ambig_case.code, 2, "stdout={}", ambig_case.stdout);
    assert!(!scratch.path("ambig_case.car").exists());

    write_county_record(&scratch, "ambig_type/p", "P-1", json!("42"), json!(42), 1990, "100 Main St");
    let ambig_type = scratch.run(&[
        "hash",
        "ambig_type",
        "--no-output-zip",
        "--output-csv",
        "ambig_type.csv",
        "--output-car",
        "ambig_type.car",
        "--identity-field",
        "request_identifier",
    ]);
    assert_eq!(ambig_type.code, 2, "stdout={}", ambig_type.stdout);
    assert!(!scratch.path("ambig_type.car").exists());

    // 7. Invalid CLI flag usage: empty field, duplicate field, missing --output-car.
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
    let boot = scratch.run(&[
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
    ]);
    assert_eq!(boot.code, 0, "stderr={} stdout={}", boot.stderr, boot.stdout);
    let base_cid = boot.json()["car"]["root"].as_str().unwrap().to_string();
    let base_bytes_before = std::fs::read(scratch.path("base.car")).unwrap();
    let (_, base_blocks) = support::read_car(&scratch.path("base.car"));
    let old_p100_cid = base_blocks
        .iter()
        .find(|(_, v)| {
            v.get("entities").and_then(Value::as_object).is_some_and(|e| e.values().any(|x| x["parcel_identifier"] == "P-100"))
        })
        .map(|(k, _)| k.clone())
        .unwrap();

    // Incremental batch:
    // - P-100 updated (new address)
    // - P-200 added (sorts between P-100 and P-300)
    // - P-300 unchanged (identical)
    // Wait: first test with P-300 untouched (preserved) + P-200 added + P-100 unchanged!
    write_county_record(&scratch, "v2_add_skip/p1_same", "P-100", json!("R-1"), json!("R-1"), 1990, "100 Main St");
    write_county_record(&scratch, "v2_add_skip/p2_new", "P-200", json!("R-2"), json!("R-2"), 2000, "200 Oak Ave");
    let v2 = scratch.run(&[
        "--json",
        "hash",
        "v2_add_skip",
        "--no-output-zip",
        "--output-csv",
        "v2.csv",
        "--output-car",
        "v2.car",
        "--identity-field",
        "parcel_identifier",
        "--base-car",
        "base.car",
        "--base-cid",
        &base_cid,
    ]);
    assert_eq!(v2.code, 0, "stderr={} stdout={}", v2.stderr, v2.stdout);
    let v2_doc = v2.json();
    assert_eq!(v2_doc["base_cid"], json!(base_cid));
    assert_eq!(v2_doc["records"], json!({ "total": 3, "added": 1, "updated": 0, "unchanged": 1, "preserved": 1 }));
    let v2_root = v2_doc["car"]["root"].as_str().unwrap().to_string();

    // Validate v2.car with --expected-root.
    let v2_val = scratch.run(&["--json", "validate", "v2.car", "--expected-root", &v2_root, "--output-csv", "v2-val.csv"]);
    assert_eq!(v2_val.code, 0, "{}", scratch.text("v2-val.csv"));
    assert_eq!(v2_val.json()["data_groups"], json!(3));
    assert_eq!(v2_val.json()["lookups"], json!(0));

    // Must be byte-for-byte identical to a fresh bootstrap of {P-100, P-200, P-300}.
    write_county_record(&scratch, "fresh_v2/a", "P-300", json!("R-3"), json!("R-3"), 2010, "300 Pine Rd");
    write_county_record(&scratch, "fresh_v2/b", "P-200", json!("R-2"), json!("R-2"), 2000, "200 Oak Ave");
    write_county_record(&scratch, "fresh_v2/c", "P-100", json!("R-1"), json!("R-1"), 1990, "100 Main St");
    let fresh_v2 = scratch.run(&[
        "--json",
        "hash",
        "fresh_v2",
        "--no-output-zip",
        "--output-csv",
        "fresh_v2.csv",
        "--output-car",
        "fresh_v2.car",
        "--identity-field",
        "parcel_identifier",
    ]);
    assert_eq!(fresh_v2.code, 0, "{}", fresh_v2.stderr);
    assert_eq!(fresh_v2.json()["car"]["root"], json!(v2_root));
    assert_eq!(std::fs::read(scratch.path("v2.car")).unwrap(), std::fs::read(scratch.path("fresh_v2.car")).unwrap());

    // Incremental update replacing P-100 with a new address; P-200 and P-300 preserved.
    write_county_record(&scratch, "v3_upd/p1_new", "P-100", json!("R-1"), json!("R-1"), 1990, "100 Updated Blvd");
    let v3 = scratch.run(&[
        "--json",
        "hash",
        "v3_upd",
        "--no-output-zip",
        "--output-csv",
        "v3.csv",
        "--output-car",
        "v3.car",
        "--identity-field",
        "parcel_identifier",
        "--base-car",
        "v2.car",
        "--base-cid",
        &v2_root,
    ]);
    assert_eq!(v3.code, 0, "stderr={} stdout={}", v3.stderr, v3.stdout);
    assert_eq!(v3.json()["records"], json!({ "total": 3, "added": 0, "updated": 1, "unchanged": 0, "preserved": 2 }));
    let v3_root = v3.json()["car"]["root"].as_str().unwrap().to_string();
    assert_ne!(v3_root, v2_root);

    // Old P-100 block must NOT be retained in v3.car (no unreachable data), and validate passes cleanly.
    let (_, v3_blocks) = support::read_car(&scratch.path("v3.car"));
    assert!(!v3_blocks.contains_key(&old_p100_cid), "old replaced block was retained in output CAR");
    let v3_val = scratch.run(&["--json", "validate", "v3.car", "--expected-root", &v3_root, "--output-csv", "v3-val.csv"]);
    assert_eq!(v3_val.code, 0, "{}", scratch.text("v3-val.csv"));
    assert_eq!(v3_val.json()["errors"]["orphans"], json!(0));

    // No-op incremental run (only unchanged record) produces the exact same root CID.
    let noop = scratch.run(&[
        "--json",
        "hash",
        "v3_upd",
        "--no-output-zip",
        "--output-csv",
        "v4.csv",
        "--output-car",
        "v4.car",
        "--identity-field",
        "parcel_identifier",
        "--base-car",
        "v3.car",
        "--base-cid",
        &v3_root,
    ]);
    assert_eq!(noop.code, 0, "stderr={} stdout={}", noop.stderr, noop.stdout);
    assert_eq!(noop.json()["records"], json!({ "total": 3, "added": 0, "updated": 0, "unchanged": 1, "preserved": 2 }));
    assert_eq!(noop.json()["car"]["root"], json!(v3_root));

    // Baseline file was never touched.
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

/// Read every block (any codec) of a CARv1 file into a map of CID string -> raw bytes.
fn read_all_blocks(file: &std::path::Path) -> (cid::Cid, std::collections::BTreeMap<String, (cid::Cid, Vec<u8>)>) {
    let bytes = std::fs::read(file).unwrap();
    let mut at = 0;
    let header = support::unvarint(&bytes, &mut at);
    let head = &bytes[at..at + header];
    let tag = head.windows(2).position(|pair| pair == [0xd8, 0x2a]).unwrap();
    let len = usize::from(head[tag + 3]);
    let root = cid::Cid::try_from(&head[tag + 5..tag + 4 + len]).unwrap();
    at += header;
    let mut blocks = std::collections::BTreeMap::new();
    while at < bytes.len() {
        let len = support::unvarint(&bytes, &mut at);
        let mut cursor = std::io::Cursor::new(&bytes[at..at + len]);
        let cid = cid::Cid::read_bytes(&mut cursor).unwrap();
        let body = bytes[at + cursor.position() as usize..at + len].to_vec();
        blocks.insert(cid.to_string(), (cid, body));
        at += len;
    }
    (root, blocks)
}

#[test]
fn rejects_corrupt_incomplete_wrong_cid_wrong_schema_and_duplicate_base_cars() {
    let scratch = Scratch::new();
    scratch.lexicon();

    // Create a clean baseline CAR with P-100 and P-200.
    write_county_record(&scratch, "v1/p1", "P-100", json!("R-1"), json!("R-1"), 1990, "100 Main St");
    write_county_record(&scratch, "v1/p2", "P-200", json!("R-2"), json!("R-2"), 2000, "200 Oak Ave");
    let boot = scratch.run(&[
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
    ]);
    assert_eq!(boot.code, 0, "{}", boot.stderr);
    let base_cid = boot.json()["car"]["root"].as_str().unwrap().to_string();

    write_county_record(&scratch, "upd/p3", "P-300", json!("R-3"), json!("R-3"), 2010, "300 Pine Rd");

    // 1. Wrong --base-cid.
    let (root_val, all_blocks) = support::read_car(&scratch.path("base.car"));
    let shard_cid = root_val["shards"][0]["/"].as_str().unwrap().to_string();
    let wrong_cid = scratch.run(&[
        "hash",
        "upd",
        "--no-output-zip",
        "--output-csv",
        "wrong.csv",
        "--output-car",
        "wrong.car",
        "--identity-field",
        "parcel_identifier",
        "--base-car",
        "base.car",
        "--base-cid",
        &shard_cid,
    ]);
    assert_eq!(wrong_cid.code, 2, "stdout={}", wrong_cid.stdout);
    assert!(!scratch.path("wrong.car").exists());

    // 2. Corrupted packed record block in base CAR.
    let mut tampered = std::fs::read(scratch.path("base.car")).unwrap();
    let pos = tampered.windows(5).position(|w| w == b"P-100").unwrap();
    tampered[pos + 4] = b'9';
    std::fs::write(scratch.path("corrupt_record.car"), &tampered).unwrap();
    let corrupt_rec = scratch.run(&[
        "hash",
        "upd",
        "--no-output-zip",
        "--output-csv",
        "corrupt.csv",
        "--output-car",
        "corrupt.car",
        "--identity-field",
        "parcel_identifier",
        "--base-car",
        "corrupt_record.car",
        "--base-cid",
        &base_cid,
    ]);
    assert_eq!(corrupt_rec.code, 2, "stdout={}", corrupt_rec.stdout);
    assert!(corrupt_rec.stderr.contains("do not hash"), "{}", corrupt_rec.stderr);
    assert!(!scratch.path("corrupt.car").exists());

    // 3. Missing referenced packed record block in base CAR.
    let (root_cid, raw_blocks) = read_all_blocks(&scratch.path("base.car"));
    let p1_cid = all_blocks
        .iter()
        .find(|(_, v)| {
            v.get("entities").and_then(Value::as_object).is_some_and(|e| e.values().any(|x| x["parcel_identifier"] == "P-100"))
        })
        .map(|(k, _)| k.clone())
        .unwrap();
    let without_p1: Vec<support::Block> = raw_blocks
        .iter()
        .filter(|(k, _)| **k != p1_cid)
        .map(|(_, (cid, bytes))| support::Block { cid: *cid, bytes: bytes.clone() })
        .collect();
    support::write_car(&scratch.path("missing_rec.car"), &root_cid, &without_p1);
    let missing_rec = scratch.run(&[
        "hash",
        "upd",
        "--no-output-zip",
        "--output-csv",
        "missing.csv",
        "--output-car",
        "missing.car",
        "--identity-field",
        "parcel_identifier",
        "--base-car",
        "missing_rec.car",
        "--base-cid",
        &base_cid,
    ]);
    assert_eq!(missing_rec.code, 2, "stdout={}", missing_rec.stdout);
    assert!(missing_rec.stderr.contains("missing packed record"), "{}", missing_rec.stderr);
    assert!(!scratch.path("missing.car").exists());

    // 4. Legacy CountyIndex v1 CAR rejected as base.
    let ids = support::county::schemas(&scratch);
    let legacy = support::county::build(&scratch.path("legacy_v1.car"), &ids, support::county::Tweaks::default());
    let legacy_res = scratch.run(&[
        "hash",
        "upd",
        "--no-output-zip",
        "--output-csv",
        "legacy.csv",
        "--output-car",
        "legacy_out.car",
        "--identity-field",
        "parcel_identifier",
        "--base-car",
        "legacy_v1.car",
        "--base-cid",
        &legacy.root.to_string(),
    ]);
    assert_eq!(legacy_res.code, 2, "stdout={}", legacy_res.stdout);
    assert!(legacy_res.stderr.contains("DataGroupIndex v2"), "{}", legacy_res.stderr);
    assert!(!scratch.path("legacy_out.car").exists());

    // 5. Duplicate identity inside base CAR (built with legacy hash which allows duplicate parcel_identifier).
    write_county_record(&scratch, "dup_base_in/a", "P-SAME", json!("R-1"), json!("R-1"), 1990, "100 Main St");
    write_county_record(&scratch, "dup_base_in/b", "P-SAME", json!("R-2"), json!("R-2"), 2000, "200 Oak Ave");
    let dup_base = scratch.run(&[
        "--json",
        "hash",
        "dup_base_in",
        "--no-output-zip",
        "--output-csv",
        "dup_base.csv",
        "--output-car",
        "dup_base.car",
    ]);
    assert_eq!(dup_base.code, 0, "{}", dup_base.stderr);
    let dup_base_cid = dup_base.json()["car"]["root"].as_str().unwrap().to_string();
    let dup_res = scratch.run(&[
        "hash",
        "upd",
        "--no-output-zip",
        "--output-csv",
        "dup_out.csv",
        "--output-car",
        "dup_out.car",
        "--identity-field",
        "parcel_identifier",
        "--base-car",
        "dup_base.car",
        "--base-cid",
        &dup_base_cid,
    ]);
    assert_eq!(dup_res.code, 2, "stdout={}", dup_res.stdout);
    assert!(dup_res.stderr.contains("duplicate identity"), "{}", dup_res.stderr);
    assert!(!scratch.path("dup_out.car").exists());

    // 6. Schema mismatch: base CAR is County, batch is Tax.
    let tax_dir = scratch.path("tax_batch/t1");
    std::fs::create_dir_all(&tax_dir).unwrap();
    std::fs::write(
        tax_dir.join("property.json"),
        r#"{"parcel_identifier":"P-900","property_type":"SingleFamily","property_legal_description_text":"LOT 9","source_http_request":{"method":"GET","url":"https://example.com/t"},"request_identifier":"RT-9"}"#,
    )
    .unwrap();
    std::fs::write(
        tax_dir.join("tax.json"),
        r#"{"tax_year":2024,"property_assessed_value_amount":100000,"source_http_request":{"method":"GET","url":"https://example.com/t"},"request_identifier":"RT-9"}"#,
    )
    .unwrap();
    std::fs::write(tax_dir.join("rel.json"), r#"{"from":{"/":"./property.json"},"to":{"/":"./tax.json"}}"#).unwrap();
    std::fs::write(tax_dir.join("tax_group.json"), r#"{"label":"Tax","relationships":{"property_has_tax":{"/":"./rel.json"}}}"#)
        .unwrap();
    let wrong_schema = scratch.run(&[
        "hash",
        "tax_batch",
        "--no-output-zip",
        "--output-csv",
        "schema.csv",
        "--output-car",
        "schema.car",
        "--identity-field",
        "parcel_identifier",
        "--base-car",
        "base.car",
        "--base-cid",
        &base_cid,
    ]);
    assert_eq!(wrong_schema.code, 2, "stdout={}", wrong_schema.stdout);
    assert!(wrong_schema.stderr.contains("one data-group schema"), "{}", wrong_schema.stderr);
    assert!(!scratch.path("schema.car").exists());

    // 7. Base CAR containing an unreferenced orphan block: accepted, and orphan is NOT retained in output CAR.
    let orphan = support::node(&json!({"unused": "orphan-data"}));
    let mut with_orphan: Vec<support::Block> =
        raw_blocks.values().map(|(cid, bytes)| support::Block { cid: *cid, bytes: bytes.clone() }).collect();
    with_orphan.push(orphan.clone());
    support::write_car(&scratch.path("orphan_base.car"), &root_cid, &with_orphan);
    let cleaned = scratch.run(&[
        "--json",
        "hash",
        "upd",
        "--no-output-zip",
        "--output-csv",
        "cleaned.csv",
        "--output-car",
        "cleaned.car",
        "--identity-field",
        "parcel_identifier",
        "--base-car",
        "orphan_base.car",
        "--base-cid",
        &base_cid,
    ]);
    assert_eq!(cleaned.code, 0, "stderr={} stdout={}", cleaned.stderr, cleaned.stdout);
    let cleaned_root = cleaned.json()["car"]["root"].as_str().unwrap().to_string();
    let (_, cleaned_blocks) = read_all_blocks(&scratch.path("cleaned.car"));
    assert!(!cleaned_blocks.contains_key(&orphan.cid.to_string()));
    let checked =
        scratch.run(&["--json", "validate", "cleaned.car", "--expected-root", &cleaned_root, "--output-csv", "cval.csv"]);
    assert_eq!(checked.code, 0, "{}", scratch.text("cval.csv"));
    assert_eq!(checked.json()["errors"]["orphans"], json!(0));
}

/// Build a deterministic tar.gz holding a single member `document.pdf` with `bytes`.
fn make_pdf_tar_gz(bytes: &[u8]) -> Vec<u8> {
    let mut header = tar::Header::new_ustar();
    header.set_size(bytes.len() as u64);
    header.set_mode(0o644);
    header.set_mtime(0);
    header.set_uid(0);
    header.set_gid(0);
    let gzip = flate2::GzBuilder::new().mtime(0).operating_system(255).write(Vec::new(), flate2::Compression::new(6));
    let mut archive = tar::Builder::new(gzip);
    archive.append_data(&mut header, "document.pdf", bytes).unwrap();
    archive.into_inner().unwrap().finish().unwrap()
}

/// Generate pseudo-random incompressible bytes of length `len` so gzip output exceeds 256 KiB (multi-chunk UnixFS).
fn incompressible_pdf(seed: u64, len: usize) -> Vec<u8> {
    let mut state = seed | 1;
    let mut out = Vec::with_capacity(len);
    out.extend_from_slice(b"%PDF-1.4\n");
    while out.len() < len {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        out.push((state >> 33) as u8);
    }
    out
}

/// Write a valid standalone County record with an embedded individual PDF source_document (.tar.gz).
fn write_record_with_source(scratch: &Scratch, dir: &str, parcel_id: &str, legal_desc: &str, tar_gz: &[u8]) {
    let base = scratch.path(dir);
    std::fs::create_dir_all(&base).unwrap();
    let address_json = std::fs::read_to_string(support::fixtures().join("transform/v2/input/address.json")).unwrap();
    std::fs::write(base.join("address.json"), &address_json).unwrap();
    std::fs::write(
        base.join("property.json"),
        serde_json::to_vec(&json!({
            "parcel_identifier": parcel_id,
            "property_legal_description_text": legal_desc,
            "property_type": "SingleFamily"
        }))
        .unwrap(),
    )
    .unwrap();
    std::fs::write(
        base.join("source_req.json"),
        serde_json::to_vec(&json!({
            "method": "GET",
            "url": format!("https://county.example.com/p/{parcel_id}")
        }))
        .unwrap(),
    )
    .unwrap();
    std::fs::write(base.join("capture.tar.gz"), tar_gz).unwrap();
    std::fs::write(
        base.join("source_doc.json"),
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
    std::fs::write(base.join("rel_pa.json"), r#"{"from":{"/":"./property.json"},"to":{"/":"./address.json"}}"#).unwrap();
    std::fs::write(base.join("rel_ps.json"), r#"{"from":{"/":"./property.json"},"to":{"/":"./source_req.json"}}"#).unwrap();
    std::fs::write(base.join("rel_sd.json"), r#"{"from":{"/":"./source_req.json"},"to":{"/":"./source_doc.json"}}"#).unwrap();
    std::fs::write(
        base.join("county.json"),
        r#"{"label":"County","relationships":{"property_has_address":{"/":"./rel_pa.json"},"property_has_source_http_request":[{"/":"./rel_ps.json"}],"source_http_request_has_source_document":[{"/":"./rel_sd.json"}]}}"#,
    )
    .unwrap();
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
    let boot = scratch.run(&[
        "--json",
        "hash",
        "s1",
        "--no-output-zip",
        "--output-csv",
        "s1.csv",
        "--output-car",
        "s1.car",
        "--identity-field",
        "parcel_identifier",
    ]);
    assert_eq!(boot.code, 0, "stderr={} stdout={}", boot.stderr, boot.stdout);
    let s1_root = boot.json()["car"]["root"].as_str().unwrap().to_string();
    let s1_val = scratch.run(&["--json", "validate", "s1.car", "--expected-root", &s1_root, "--output-csv", "s1-val.csv"]);
    assert_eq!(s1_val.code, 0, "{}", scratch.text("s1-val.csv"));
    assert_eq!(s1_val.json()["lookups"], json!(0));

    // Confirm multi-chunk DAG-PB (0x70) and RAW (0x55) blocks exist in s1.car.
    let (_, s1_blocks) = read_all_blocks(&scratch.path("s1.car"));
    assert!(s1_blocks.values().any(|(cid, _)| cid.codec() == 0x70), "expected a DAG-PB UnixFS node");
    assert!(s1_blocks.values().filter(|(cid, _)| cid.codec() == 0x55).count() >= 3);

    // Incremental update:
    // - P-1 preserved untouched (large multi-chunk A reused from base)
    // - P-2 updated legal_desc with SAME small B (source block reused from base)
    // - P-3 added with SAME large multi-chunk A (source blocks reused from base)
    // - P-4 added with new large multi-chunk C
    write_record_with_source(&scratch, "s2/p2", "P-2", "LOT 2 UPDATED", &pdf_small_b);
    write_record_with_source(&scratch, "s2/p3", "P-3", "LOT 3", &pdf_large_a);
    write_record_with_source(&scratch, "s2/p4", "P-4", "LOT 4", &pdf_large_c);
    let s2 = scratch.run(&[
        "--json",
        "hash",
        "s2",
        "--no-output-zip",
        "--output-csv",
        "s2.csv",
        "--output-car",
        "s2.car",
        "--identity-field",
        "parcel_identifier",
        "--base-car",
        "s1.car",
        "--base-cid",
        &s1_root,
    ]);
    assert_eq!(s2.code, 0, "stderr={} stdout={}", s2.stderr, s2.stdout);
    assert_eq!(s2.json()["records"], json!({ "total": 4, "added": 2, "updated": 1, "unchanged": 0, "preserved": 1 }));
    let s2_root = s2.json()["car"]["root"].as_str().unwrap().to_string();

    // Must be byte-for-byte identical to a fresh bootstrap of {P-1, P-2 updated, P-3, P-4}.
    write_record_with_source(&scratch, "fresh_s2/p4", "P-4", "LOT 4", &pdf_large_c);
    write_record_with_source(&scratch, "fresh_s2/p3", "P-3", "LOT 3", &pdf_large_a);
    write_record_with_source(&scratch, "fresh_s2/p2", "P-2", "LOT 2 UPDATED", &pdf_small_b);
    write_record_with_source(&scratch, "fresh_s2/p1", "P-1", "LOT 1", &pdf_large_a);
    let fresh_s2 = scratch.run(&[
        "--json",
        "hash",
        "fresh_s2",
        "--no-output-zip",
        "--output-csv",
        "fresh_s2.csv",
        "--output-car",
        "fresh_s2.car",
        "--identity-field",
        "parcel_identifier",
    ]);
    assert_eq!(fresh_s2.code, 0, "{}", fresh_s2.stderr);
    assert_eq!(fresh_s2.json()["car"]["root"], json!(s2_root));
    assert_eq!(std::fs::read(scratch.path("s2.car")).unwrap(), std::fs::read(scratch.path("fresh_s2.car")).unwrap());

    // Validate and export-tables on s2.car.
    let s2_val = scratch.run(&["--json", "validate", "s2.car", "--expected-root", &s2_root, "--output-csv", "s2-val.csv"]);
    assert_eq!(s2_val.code, 0, "{}", scratch.text("s2-val.csv"));
    assert_eq!(s2_val.json()["lookups"], json!(0));
    let exported = scratch.run(&["--json", "export-tables", "s2.car", "--output", "tables_out"]);
    assert_eq!(exported.code, 0, "stderr={} stdout={}", exported.stderr, exported.stdout);
    assert_eq!(exported.json()["tables"]["property"]["rows"], json!(4));
    // P-1 and P-3 share the identical source_document entity CID for pdf_large_a (3 distinct source_documents).
    assert_eq!(exported.json()["tables"]["source_document"]["rows"], json!(3));

    // Replace P-4's large archive C with small archive D: C's UnixFS blocks must NOT remain in s3.car.
    let (_, s2_blocks) = read_all_blocks(&scratch.path("s2.car"));
    let c_only_cids: Vec<String> = s2_blocks
        .iter()
        .filter(|(k, (cid, _))| matches!(cid.codec(), 0x55 | 0x70) && !s1_blocks.contains_key(*k))
        .map(|(k, _)| k.clone())
        .collect();
    assert!(c_only_cids.len() >= 3, "expected C's DAG-PB + RAW chunks");

    write_record_with_source(&scratch, "s3/p4", "P-4", "LOT 4 NEW DOC", &pdf_small_d);
    let s3 = scratch.run(&[
        "--json",
        "hash",
        "s3",
        "--no-output-zip",
        "--output-csv",
        "s3.csv",
        "--output-car",
        "s3.car",
        "--identity-field",
        "parcel_identifier",
        "--base-car",
        "s2.car",
        "--base-cid",
        &s2_root,
    ]);
    assert_eq!(s3.code, 0, "stderr={} stdout={}", s3.stderr, s3.stdout);
    let s3_root = s3.json()["car"]["root"].as_str().unwrap().to_string();
    let (_, s3_blocks) = read_all_blocks(&scratch.path("s3.car"));
    for dropped in &c_only_cids {
        assert!(!s3_blocks.contains_key(dropped), "unreachable replaced source block {dropped} was retained");
    }
    let s3_val = scratch.run(&["--json", "validate", "s3.car", "--expected-root", &s3_root, "--output-csv", "s3-val.csv"]);
    assert_eq!(s3_val.code, 0, "{}", scratch.text("s3-val.csv"));
    assert_eq!(s3_val.json()["errors"]["orphans"], json!(0));

    // Missing or corrupted referenced UnixFS chunk in --base-car must fail safe (exit 2).
    let raw_leaf_cid = s1_blocks.iter().find(|(_, (cid, _))| cid.codec() == 0x55).map(|(k, _)| k.clone()).unwrap();
    let (s1_root_cid, _) = read_all_blocks(&scratch.path("s1.car"));
    let missing_chunk: Vec<support::Block> = s1_blocks
        .iter()
        .filter(|(k, _)| **k != raw_leaf_cid)
        .map(|(_, (cid, bytes))| support::Block { cid: *cid, bytes: bytes.clone() })
        .collect();
    support::write_car(&scratch.path("missing_chunk.car"), &s1_root_cid, &missing_chunk);
    let bad_chunk = scratch.run(&[
        "hash",
        "s3",
        "--no-output-zip",
        "--output-csv",
        "mc.csv",
        "--output-car",
        "mc.car",
        "--identity-field",
        "parcel_identifier",
        "--base-car",
        "missing_chunk.car",
        "--base-cid",
        &s1_root,
    ]);
    assert_eq!(bad_chunk.code, 2, "stdout={}", bad_chunk.stdout);
    assert!(bad_chunk.stderr.contains("missing referenced source block"), "{}", bad_chunk.stderr);
    assert!(!scratch.path("mc.car").exists());

    let corrupt_chunk: Vec<support::Block> = s1_blocks
        .iter()
        .map(|(k, (cid, bytes))| {
            let mut body = bytes.clone();
            if *k == raw_leaf_cid {
                body[0] ^= 0xff;
            }
            support::Block { cid: *cid, bytes: body }
        })
        .collect();
    support::write_car(&scratch.path("corrupt_chunk.car"), &s1_root_cid, &corrupt_chunk);
    let bad_hash = scratch.run(&[
        "hash",
        "s3",
        "--no-output-zip",
        "--output-csv",
        "cc.csv",
        "--output-car",
        "cc.car",
        "--identity-field",
        "parcel_identifier",
        "--base-car",
        "corrupt_chunk.car",
        "--base-cid",
        &s1_root,
    ]);
    assert_eq!(bad_hash.code, 2, "stdout={}", bad_hash.stdout);
    assert!(bad_hash.stderr.contains("do not hash"), "{}", bad_hash.stderr);
    assert!(!scratch.path("cc.car").exists());

    // Compact shards: merge a valid sparse 2-shard base CAR (1 record per shard) + 1 new record -> 1 compact shard.
    let (s1_index, s1_json_blocks) = support::read_car(&scratch.path("s1.car"));
    let schema = s1_index["schema"].as_str().unwrap();
    let orig_shard_cid = s1_index["shards"][0]["/"].as_str().unwrap();
    let rec_cids: Vec<cid::Cid> = s1_json_blocks[orig_shard_cid]["groups"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| cid::Cid::try_from(v["/"].as_str().unwrap()).unwrap())
        .collect();
    assert_eq!(rec_cids.len(), 2);
    let shard_a = support::node(&json!({"groups": [support::link(&rec_cids[0])]}));
    let shard_b = support::node(&json!({"groups": [support::link(&rec_cids[1])]}));
    let sparse_root = support::node(&json!({
        "count": 2,
        "label": "DataGroupIndex",
        "schema": schema,
        "shards": [support::link(&shard_a.cid), support::link(&shard_b.cid)],
        "version": 2
    }));
    let mut sparse_blocks: Vec<support::Block> = s1_blocks
        .iter()
        .filter(|(k, _)| **k != s1_root && **k != orig_shard_cid)
        .map(|(_, (cid, bytes))| support::Block { cid: *cid, bytes: bytes.clone() })
        .collect();
    sparse_blocks.push(shard_a);
    sparse_blocks.push(shard_b);
    sparse_blocks.push(sparse_root.clone());
    support::write_car(&scratch.path("sparse.car"), &sparse_root.cid, &sparse_blocks);

    let compacted = scratch.run(&[
        "--json",
        "hash",
        "s3",
        "--no-output-zip",
        "--output-csv",
        "compact.csv",
        "--output-car",
        "compact.car",
        "--identity-field",
        "parcel_identifier",
        "--base-car",
        "sparse.car",
        "--base-cid",
        &sparse_root.cid.to_string(),
    ]);
    assert_eq!(compacted.code, 0, "stderr={} stdout={}", compacted.stderr, compacted.stdout);
    let (compact_index, _) = support::read_car(&scratch.path("compact.car"));
    assert_eq!(compact_index["count"], json!(3));
    assert_eq!(compact_index["shards"].as_array().unwrap().len(), 1, "sparse shards must compact into 1 shard");
    let compact_root = compacted.json()["car"]["root"].as_str().unwrap().to_string();
    let compact_val =
        scratch.run(&["--json", "validate", "compact.car", "--expected-root", &compact_root, "--output-csv", "cmp.csv"]);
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

    // Batch ZIP destination colliding with --base-car (e.g. out_zips/p2.zip IS the baseline file).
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
    let (index, _) = support::read_car(&scratch.path("base.car"));
    let (_, raw_blocks) = read_all_blocks(&scratch.path("base.car"));
    let hostile_root = support::node(&json!({
        "count": 1u64 << 62,
        "label": "DataGroupIndex",
        "schema": index["schema"],
        "shards": index["shards"],
        "version": 2
    }));
    let mut hostile_blocks: Vec<support::Block> = raw_blocks
        .iter()
        .filter(|(k, _)| **k != base_cid)
        .map(|(_, (cid, bytes))| support::Block { cid: *cid, bytes: bytes.clone() })
        .collect();
    hostile_blocks.push(hostile_root.clone());
    support::write_car(&scratch.path("hostile.car"), &hostile_root.cid, &hostile_blocks);
    let hostile = scratch.run(&[
        "hash",
        "v2",
        "--no-output-zip",
        "--output-csv",
        "hostile.csv",
        "--output-car",
        "hostile_out.car",
        "--identity-field",
        "parcel_identifier",
        "--base-car",
        "hostile.car",
        "--base-cid",
        &hostile_root.cid.to_string(),
    ]);
    assert_eq!(hostile.code, 2, "stderr={} stdout={}", hostile.stderr, hostile.stdout);
    assert!(!hostile.stderr.contains("panicked"), "{}", hostile.stderr);
    assert!(!scratch.path("hostile_out.car").exists());
}
