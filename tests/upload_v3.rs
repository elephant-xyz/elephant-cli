//! `hash --format-version 3`: the county CAR's index as the lexicon's Upload data group
//! (DataGroupIndex v3), and every reader taking it as it takes v2.

mod support;

use parquet::file::reader::{FileReader, SerializedFileReader};
use serde_json::{json, Value};
use std::path::Path;
use support::{read_car, read_car_blocks, Ran, Scratch};

const SHARDS: &str = "data_group_index_has_data_group_index_shard";
const REFERENCES: &str = "data_group_index_shard_has_data_group_reference";

/// The lexicon from the test cache, with the Upload data group and its classes laid over it.
fn county() -> Scratch {
    let scratch = Scratch::new();
    scratch.lexicon();
    scratch.lexicon_upload();
    scratch.copy("hash/batch/county", "county");
    scratch
}

fn hash(scratch: &Scratch, input: &str, car: &str, extra: &[&str]) -> Ran {
    let csv = format!("{car}.csv");
    let mut args = vec!["--json", "hash", input, "--output-csv", &csv, "--output-car", car];
    args.extend_from_slice(extra);
    scratch.run(&args)
}

fn validate(scratch: &Scratch, car: &str) -> Ran {
    scratch.run(&["--json", "validate", car, "--output-csv", &format!("{car}-errors.csv")])
}

/// Every row of every table, as sorted JSON lines.
fn rows(dir: &Path) -> Vec<String> {
    let mut rows = Vec::new();
    for table in std::fs::read_dir(dir).unwrap() {
        let table = table.unwrap().path();
        if !table.is_dir() {
            continue;
        }
        for part in std::fs::read_dir(&table).unwrap() {
            let reader = SerializedFileReader::new(std::fs::File::open(part.unwrap().path()).unwrap()).unwrap();
            let name = table.file_name().unwrap().to_string_lossy().into_owned();
            rows.extend(reader.get_row_iter(None).unwrap().map(|row| format!("{name} {}", row.unwrap().to_json_value())));
        }
    }
    rows.sort();
    rows
}

#[test]
fn writes_the_index_as_the_lexicon_upload_group() {
    let scratch = county();
    let ran = hash(&scratch, "county", "v3.car", &["--format-version", "3"]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    let summary = ran.json();
    assert_eq!(summary["car"]["format_version"], 3);
    let (root, blocks) = read_car(&scratch.path("v3.car"));
    assert_eq!(root["label"], "Upload");
    let shard_edges = root["relationships"][SHARDS].as_array().unwrap();
    assert_eq!(shard_edges.len(), 1);
    let index = &root["entities"][shard_edges[0]["from"].as_str().unwrap()];
    assert_eq!(index["label"], "DataGroupIndex");
    assert_eq!(index["format_version"], "3");
    assert_eq!(index["count"], 2);
    assert!(index["merkle_cid"].as_str().unwrap().starts_with("bafkrei"));
    let shard = &root["entities"][shard_edges[0]["to"].as_str().unwrap()];
    assert_eq!(shard["position"], 0);
    // The part's references link the same packed groups the CSV lists.
    let part_cid = root["relationships"][REFERENCES]["parts"][0]["/"].as_str().unwrap();
    let part = &blocks[part_cid];
    let mut linked: Vec<&str> =
        part["entities"].as_object().unwrap().values().map(|reference| reference["block_cid"]["/"].as_str().unwrap()).collect();
    linked.sort();
    assert_eq!(linked.len(), 2);
    for group in linked.iter().copied() {
        assert!(blocks.contains_key(group), "{group} is not in the CAR");
    }
    // Without the flag the index stays v2, over the same packed groups.
    let v2 = hash(&scratch, "county", "v2.car", &[]);
    assert_eq!(v2.code, 0, "{}", v2.stderr);
    assert_eq!(v2.json()["car"]["format_version"], 2);
    let (root, blocks) = read_car(&scratch.path("v2.car"));
    assert_eq!(root["version"], 2);
    let shard = &blocks[root["shards"][0]["/"].as_str().unwrap()];
    let mut listed: Vec<&str> = shard["groups"].as_array().unwrap().iter().map(|link| link["/"].as_str().unwrap()).collect();
    listed.sort();
    assert_eq!(linked, listed);
    let refused = hash(&scratch, "county", "v4.car", &["--format-version", "4"]);
    assert_eq!(refused.code, 2, "{}", refused.stderr);
}

#[test]
fn validate_and_export_tables_read_v3_as_they_read_v2() {
    let scratch = county();
    assert_eq!(hash(&scratch, "county", "v2.car", &[]).code, 0);
    assert_eq!(hash(&scratch, "county", "v3.car", &["--format-version", "3"]).code, 0);
    // The fixture's records predate this lexicon, so both have the same findings about them, and v3 no others.
    let (v2, v3) = (validate(&scratch, "v2.car"), validate(&scratch, "v3.car"));
    assert_eq!(v3.code, v2.code, "{}\n{}", v3.stdout, scratch.text("v3.car-errors.csv"));
    for field in ["valid", "properties", "data_groups", "errors", "error_count"] {
        assert_eq!(v3.json()[field], v2.json()[field], "{field}");
    }
    let findings = |name: &str| -> Vec<String> {
        let mut rows: Vec<String> = scratch.rows(name).into_iter().skip(1).map(|row| row[1..5].join(",")).collect();
        rows.sort();
        rows
    };
    assert_eq!(findings("v3.car-errors.csv"), findings("v2.car-errors.csv"));
    for (car, out) in [("v2.car", "tables-v2"), ("v3.car", "tables-v3")] {
        let ran = scratch.run(&["--json", "export-tables", car, "--output", out]);
        assert_eq!(ran.code, 0, "{}", ran.stderr);
    }
    let rows_v3 = rows(&scratch.path("tables-v3"));
    assert!(!rows_v3.is_empty());
    assert_eq!(rows_v3, rows(&scratch.path("tables-v2")));
}

#[test]
fn validate_checks_each_part_against_the_lexicon_and_the_merkle_ids() {
    let scratch = county();
    assert_eq!(hash(&scratch, "county", "v3.car", &["--format-version", "3"]).code, 0);
    // Without the Upload group in the lexicon, a v3 CAR cannot be checked and is not valid.
    let mut manifest: Value = serde_json::from_str(&scratch.text("schemas/manifest.json")).unwrap();
    let full = manifest.clone();
    manifest.as_object_mut().unwrap().remove("Upload");
    std::fs::write(scratch.path("schemas/manifest.json"), manifest.to_string()).unwrap();
    let ran = validate(&scratch, "v3.car");
    assert_eq!(ran.code, 1, "{}", ran.stdout);
    assert!(scratch.text("v3.car-errors.csv").contains("no Upload data group"), "{}", scratch.text("v3.car-errors.csv"));
    std::fs::write(scratch.path("schemas/manifest.json"), full.to_string()).unwrap();

    // A root whose index no longer matches its shards is refused, as is a CAR that lies about its count.
    let (cid, blocks) = read_car_blocks(&scratch.path("v3.car"));
    let mut root: Value = serde_json::from_slice(&blocks[&cid.to_string()].bytes).unwrap();
    let index = root["relationships"][SHARDS][0]["from"].as_str().unwrap().to_string();
    let mut record = root["entities"][&index].clone();
    record["count"] = json!(3);
    let renamed = support::node(&record).cid.to_string();
    root["entities"].as_object_mut().unwrap().remove(&index);
    root["entities"][&renamed] = record;
    root["relationships"][SHARDS][0]["from"] = json!(renamed);
    let root = support::node(&root);
    let mut kept: Vec<support::Block> = blocks.into_values().filter(|block| block.cid != cid).collect();
    kept.push(support::Block { cid: root.cid, bytes: root.bytes.clone() });
    support::write_car(&scratch.path("bad.car"), &root.cid, &kept);
    let ran = validate(&scratch, "bad.car");
    assert_eq!(ran.code, 1, "{}", ran.stdout);
    assert!(scratch.text("bad.car-errors.csv").contains("merkle_cid"), "{}", scratch.text("bad.car-errors.csv"));
}

#[test]
fn incremental_merges_read_and_write_v3_and_move_a_v2_base_to_v3() {
    let scratch = county();
    let id = ["--identity-field", "parcel_identifier", "--no-output-zip"];
    let base_v2 = hash(&scratch, "county", "base-v2.car", &id);
    assert_eq!(base_v2.code, 0, "{}", base_v2.stderr);
    let base_v3 = hash(&scratch, "county", "base-v3.car", &[&id[..], &["--format-version", "3"]].concat());
    assert_eq!(base_v3.code, 0, "{}", base_v3.stderr);
    let v2_root = base_v2.json()["car"]["root"].as_str().unwrap().to_string();
    let v3_root = base_v3.json()["car"]["root"].as_str().unwrap().to_string();
    for (base, root, out) in [("base-v3.car", &v3_root, "next-from-v3.car"), ("base-v2.car", &v2_root, "next-from-v2.car")] {
        let ran = hash(
            &scratch,
            "county",
            out,
            &[&id[..], &["--format-version", "3", "--base-car", base, "--base-cid", root.as_str()]].concat(),
        );
        assert_eq!(ran.code, 0, "{base}: {}", ran.stderr);
        let summary = ran.json();
        assert_eq!(summary["records"]["unchanged"], 2, "{base}: {summary}");
        // Unchanged records under the same identities give the same v3 root.
        assert_eq!(summary["car"]["root"], v3_root.as_str(), "{base}");
        let (checked, plain) = (validate(&scratch, out), validate(&scratch, "base-v2.car"));
        assert_eq!(checked.json()["errors"], plain.json()["errors"], "{}", checked.stdout);
    }
}

/// Tables of a v3 county CAR, written as v1 and as v2.
fn exported(scratch: &Scratch) {
    assert_eq!(hash(scratch, "county", "v3.car", &["--format-version", "3"]).code, 0);
    for (version, out) in [("1", "tables-v1"), ("2", "tables-v2")] {
        let ran = scratch.run(&["--json", "export-tables", "v3.car", "--output", out, "--format-version", version]);
        assert_eq!(ran.code, 0, "{}", ran.stderr);
        assert_eq!(ran.json()["format_version"], version.parse::<u64>().unwrap());
    }
}

#[test]
fn writes_tables_v2_as_the_lexicon_upload_tables_group() {
    let scratch = county();
    exported(&scratch);
    let document: Value = serde_json::from_str(&scratch.text("tables-v2/tables.json")).unwrap();
    assert_eq!(document["label"], "Upload Tables");
    // Still one raw block: the parts are pinned one by one, never walked to through the root.
    let (root, blocks) = read_car_blocks(&scratch.path("tables-v2/tables.car"));
    assert_eq!(root.codec(), 0x55);
    assert_eq!(blocks[&root.to_string()].bytes, scratch.text("tables-v2/tables.json").into_bytes());
    // The index is the county root's own entity.
    let (county, _) = read_car(&scratch.path("v3.car"));
    let index_key = county["relationships"][SHARDS][0]["from"].as_str().unwrap();
    let edge = &document["relationships"]["tabular_export_has_data_group_index"];
    assert_eq!(edge["to"], index_key);
    assert_eq!(document["entities"][index_key], county["entities"][index_key]);
    // The same Parquet parts as v1, listed per table in order.
    let v1: Value = serde_json::from_str(&scratch.text("tables-v1/tables.json")).unwrap();
    let mut from_v1: Vec<(String, u64, String)> = Vec::new();
    for (name, table) in v1["tables"].as_object().unwrap() {
        for (at, part) in table["parts"].as_array().unwrap().iter().enumerate() {
            from_v1.push((name.clone(), at as u64, part["cid"]["/"].as_str().unwrap().to_string()));
        }
    }
    let mut from_v2: Vec<(String, u64, String)> = Vec::new();
    let entities = &document["entities"];
    for table_edge in document["relationships"]["tabular_export_table_has_tabular_export_part"].as_array().unwrap() {
        let (table, part) = (&entities[table_edge["from"].as_str().unwrap()], &entities[table_edge["to"].as_str().unwrap()]);
        let cid = part["block_cid"]["/"].as_str().unwrap().to_string();
        from_v2.push((table["name"].as_str().unwrap().to_string(), part["position"].as_u64().unwrap(), cid));
    }
    from_v1.sort();
    from_v2.sort();
    assert!(!from_v1.is_empty());
    assert_eq!(from_v2, from_v1);
    assert_eq!(rows(&scratch.path("tables-v2")), rows(&scratch.path("tables-v1")));
}

#[test]
fn tables_v2_need_a_v3_county_and_the_lexicon_upload_tables_group() {
    let scratch = county();
    assert_eq!(hash(&scratch, "county", "v2.car", &[]).code, 0);
    let ran = scratch.run(&["export-tables", "v2.car", "--output", "tables", "--format-version", "2"]);
    assert_eq!(ran.code, 2, "{}", ran.stderr);
    assert!(ran.stderr.contains("needs a DataGroupIndex v3 county CAR"), "{}", ran.stderr);
    assert_eq!(hash(&scratch, "county", "v3.car", &["--format-version", "3"]).code, 0);
    let mut manifest: Value = serde_json::from_str(&scratch.text("schemas/manifest.json")).unwrap();
    manifest.as_object_mut().unwrap().remove("Upload_Tables");
    std::fs::write(scratch.path("schemas/manifest.json"), manifest.to_string()).unwrap();
    let ran = scratch.run(&["export-tables", "v3.car", "--output", "tables", "--format-version", "2"]);
    assert_eq!(ran.code, 2, "{}", ran.stderr);
    assert!(ran.stderr.contains("no Upload Tables data group"), "{}", ran.stderr);
    let ran = scratch.run(&["export-tables", "v3.car", "--output", "tables", "--format-version", "3"]);
    assert_eq!(ran.code, 2, "{}", ran.stderr);
}
