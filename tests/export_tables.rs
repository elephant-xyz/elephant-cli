//! `elephant-cli export-tables`: a county CAR as Parquet tables.
//!
//! The archive, the expected columns and rows (tests/fixtures/export-tables/
//! expected-tables.json) and the summaries come from elephant-cli 1.58.1.

mod support;

use parquet::file::reader::{FileReader, SerializedFileReader};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::Path;
use support::{fixtures, Scratch};

fn fixture(name: &str) -> Value {
    serde_json::from_slice(&std::fs::read(fixtures().join("export-tables").join(name)).unwrap()).unwrap()
}

/// Column names with physical types, and rows as JSON, of every part of a table in order.
fn table(dir: &Path) -> (Vec<(String, String)>, Vec<Value>) {
    let mut parts: Vec<_> = std::fs::read_dir(dir).unwrap().map(|entry| entry.unwrap().path()).collect();
    parts.sort();
    let mut columns = Vec::new();
    let mut rows = Vec::new();
    for part in parts {
        let reader = SerializedFileReader::new(std::fs::File::open(part).unwrap()).unwrap();
        let schema = reader.metadata().file_metadata().schema_descr();
        columns = schema.columns().iter().map(|column| (column.name().to_string(), column.physical_type().to_string())).collect();
        rows.extend(reader.get_row_iter(None).unwrap().map(|row| row.unwrap().to_json_value()));
    }
    (columns, rows)
}

/// The dump of the 1.x parts printed 64-bit integers as `"7n"`.
fn plain(value: &Value) -> Value {
    match value {
        Value::String(text) if text.ends_with('n') && text[..text.len() - 1].parse::<i64>().is_ok() => {
            json!(text[..text.len() - 1].parse::<i64>().unwrap() as f64)
        }
        Value::Number(number) => json!(number.as_f64()),
        Value::Object(fields) => fields.iter().map(|(key, value)| (key.clone(), plain(value))).collect(),
        other => other.clone(),
    }
}

fn export(scratch: &Scratch, extra: &[&str]) -> support::Ran {
    scratch.lexicon();
    scratch.copy("export-tables", "in");
    let mut args = vec!["--json", "export-tables", "in/county.car", "--output", "tables"];
    args.extend(extra);
    scratch.run(&args)
}

#[test]
fn exports_the_tables_columns_and_rows_elephant_cli_1_exported() {
    let scratch = Scratch::new();
    let ran = export(&scratch, &["--output-json", "export.json"]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    let summary = ran.json();
    let golden = fixture("export.json");
    assert_eq!(summary["tables"], golden["tables"], "tables, rows and parts, in the order first written");
    assert_eq!((&summary["county_root"], &summary["parts"]), (&golden["countyRoot"], &golden["parts"]));
    assert_eq!((&summary["part_size_bytes"], &summary["codec"]), (&json!(1073741824u64), &json!("zstd")));
    assert_eq!(summary["command"], "export-tables");
    // --output-json keeps the record 1.x wrote, which publication notes hold
    let record: Value = serde_json::from_str(&scratch.text("export.json")).unwrap();
    assert_eq!((&record["countyRoot"], &record["partSizeBytes"]), (&summary["county_root"], &summary["part_size_bytes"]));
    assert_eq!(
        (&record["root"], &record["tables"], &record["exportedAt"]),
        (&summary["root"], &summary["tables"], &summary["exported_at"])
    );
    assert!(record.get("command").is_none() && record.get("county_root").is_none(), "{record}");

    let expected = fixture("expected-tables.json");
    for (name, rows) in expected["rows"].as_object().unwrap() {
        let (columns, found) = table(&scratch.path("tables").join(name));
        let wanted: Vec<(String, String)> = expected["columns"][name]
            .as_array()
            .unwrap()
            .iter()
            .map(|column| (column[0].as_str().unwrap().to_string(), column[1].as_str().unwrap().to_string()))
            .collect();
        assert_eq!(columns, wanted, "{name} columns");
        let found: Vec<Value> = found.iter().map(plain).collect();
        let rows: Vec<Value> = rows.as_array().unwrap().iter().map(plain).collect();
        assert_eq!(found, rows, "{name} rows");
    }
}

#[test]
fn records_every_part_in_one_raw_manifest_shared_by_the_page_and_both_summaries() {
    let scratch = Scratch::new();
    let ran = export(&scratch, &["--atlas-page", "in/existing.before.json", "--output-json", "export.json"]);
    let summary = ran.json();
    let record: Value = serde_json::from_str(&scratch.text("export.json")).unwrap();
    let page: Value = serde_json::from_str(&scratch.text("in/existing.before.json")).unwrap();
    let manifest = support::text(&scratch.text("tables/tables.json"));
    let root = manifest.cid.to_string();
    assert_eq!(summary["root"], root);
    assert_eq!(record["root"], root);
    assert_eq!(page["groups"]["county"]["tables"], root);
    assert_eq!(page["groups"]["county"]["cid"], summary["county_root"]);
    assert_eq!(record["manifest"], summary["manifest"]);
    assert_eq!(std::fs::read(record["manifest"].as_str().unwrap()).unwrap(), manifest.bytes);
    support::write_car(&scratch.path("expected.car"), &manifest.cid, std::slice::from_ref(&manifest));
    assert_eq!(std::fs::read(record["car"].as_str().unwrap()).unwrap(), std::fs::read(scratch.path("expected.car")).unwrap());
    let document: Value = serde_json::from_slice(&manifest.bytes).unwrap();
    assert_eq!(document["version"], 1);
    assert_eq!(document["codec"], summary["codec"]);
    assert_eq!(document["part_size_bytes"], summary["part_size_bytes"]);
    assert_eq!(document["label"], "CountyTables");
    assert_eq!(document["county_root"]["/"], summary["county_root"]);
    let names: Vec<&String> = document["tables"].as_object().unwrap().keys().collect();
    let mut sorted = names.clone();
    sorted.sort();
    assert_eq!(names, sorted, "tables by name");
    for (name, table) in document["tables"].as_object().unwrap() {
        let bytes = std::fs::read(scratch.path("tables").join(name).join("part-00000.parquet")).unwrap();
        let part = &table["parts"][0];
        // a part of one chunk is a raw block: its CID is the hash of the file
        let raw = cid::Cid::new_v1(0x55, cid::multihash::Multihash::<64>::wrap(0x12, &Sha256::digest(&bytes)).unwrap());
        assert_eq!((&part["cid"]["/"], &part["bytes"]), (&json!(raw.to_string()), &json!(bytes.len())), "{name}");
        assert_eq!(part["rows"], table["rows"]);
    }
    assert!(ran.stderr.is_empty(), "{}", ran.stderr);
}

#[test]
fn splits_tables_into_parts_where_elephant_cli_1_did() {
    let scratch = Scratch::new();
    let ran = export(&scratch, &["--part-size", "300"]);
    let golden = fixture("small.json");
    let summary = ran.json();
    assert_eq!((&summary["tables"], &summary["parts"]), (&golden["tables"], &golden["parts"]));
    let expected = fixture("expected-tables.json");
    let (_, rows) = table(&scratch.path("tables/tax"));
    assert_eq!(
        rows.iter().map(plain).collect::<Vec<_>>(),
        expected["rows"]["tax"].as_array().unwrap().iter().map(plain).collect::<Vec<_>>()
    );
}

#[test]
fn writes_a_new_atlas_page() {
    let scratch = Scratch::new();
    scratch.lexicon();
    scratch.copy("export-tables", "in");
    let ran = scratch.run(&[
        "export-tables",
        "in/county.car",
        "--output",
        "tables",
        "--atlas-page",
        "atlas/counties/IL/test.json",
        "--county",
        "test",
        "--state",
        "IL",
        "--fips",
        "17161",
    ]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    let lines: Vec<&str> = ran.stdout.lines().collect();
    assert!(lines[0].starts_with("Tables written: tables (8 tables, 8 parts, root bafkrei"), "{}", ran.stdout);
    assert_eq!(lines[1], "Atlas page written: atlas/counties/IL/test.json group county");
    let root = lines[0].rsplit(' ').next().unwrap().trim_end_matches(')');
    let golden = fixture("page.json");
    let text = scratch.text("atlas/counties/IL/test.json");
    // the page 1.x wrote, but for the tables root: the Parquet encoder differs
    let mut expected = golden.clone();
    expected["groups"]["county"]["tables"] = json!(root);
    assert_eq!(text, format!("{}\n", serde_json::to_string_pretty(&expected).unwrap()));
}

#[test]
fn updates_an_existing_atlas_page_in_place() {
    let scratch = Scratch::new();
    let ran = export(&scratch, &["--atlas-page", "in/existing.before.json"]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    let mut expected = fixture("existing.json");
    expected["groups"]["county"]["tables"] = ran.json()["root"].clone();
    let text = scratch.text("in/existing.before.json");
    assert_eq!(text, format!("{}\n", serde_json::to_string_pretty(&expected).unwrap()));
}

#[test]
fn refuses_bad_options_before_writing_tables() {
    let scratch = Scratch::new();
    for (extra, reason) in [
        (vec!["--part-size", "1.5g"], "--part-size must be a positive byte count such as 1g, got 1.5g"),
        (vec!["--atlas-page", "page.json", "--county", "test", "--state", "IL"], "--fips is required to create page.json"),
        (
            vec!["--atlas-page", "page.json", "--county", "t", "--state", "il", "--fips", "17161"],
            "--state must be a two-letter code, got il",
        ),
        (
            vec!["--atlas-page", "in/existing.before.json", "--fips", "99999"],
            "--fips 99999 does not match fips \"17161\" in in/existing.before.json",
        ),
    ] {
        let ran = export(&scratch, &extra);
        assert_eq!(ran.code, 2, "{extra:?}");
        assert!(ran.stderr.contains(reason), "{extra:?}: {}", ran.stderr);
        assert!(!scratch.path("tables/properties").exists(), "{extra:?}");
    }
}

#[test]
fn refuses_inline_sources_even_without_decoding() {
    let scratch = Scratch::new();
    support::legacy_car(&scratch);
    for extra in [None, Some("--decode-source-documents")] {
        let mut args = vec!["export-tables", "legacy.car", "--output", "tables"];
        args.extend(extra);
        let run = scratch.run(&args);
        assert_eq!(run.code, 2, "{args:?} {}", run.stderr);
        assert!(run.stderr.contains("individual source") && run.stderr.contains("tar.gz"), "{}", run.stderr);
        assert!(!scratch.path("tables/tables.car").exists());
    }
}

#[test]
fn requires_a_cid_for_an_individual_source_labelled_tar_gz() {
    let uri = format!("/ipfs/{}", support::text("source").cid);
    for content in [json!("page.tar.gz"), json!({"/":uri})] {
        let scratch = Scratch::new();
        support::source_car(
            &scratch,
            &json!({
                "content":content,"content_encoding":"tar.gz","content_type":"text/html","name":"detail","scope":"individual"
            }),
        );
        let run = scratch.run(&["export-tables", "legacy.car", "--output", "tables"]);
        assert_eq!(run.code, 2, "{content} {}", run.stderr);
        assert!(run.stderr.contains("tar.gz"), "{}", run.stderr);
    }
}

#[test]
fn keeps_shared_archive_references_when_decoding_individual_sources() {
    let scratch = Scratch::new();
    let url = "ipfs://bafybeigdyrzt5sfp7udm7hu76uh7y26nf3efuylqabf3oclgtqy55fbzdi";
    support::source_car(
        &scratch,
        &json!({
            "name":"roll.txt","scope":"archive","content_type":"text/plain","archive_ipfs_url":url
        }),
    );
    let run = scratch.run(&["export-tables", "legacy.car", "--output", "tables", "--decode-source-documents"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    let (_, rows) = table(&scratch.path("tables/source_document"));
    assert_eq!(rows[0]["archive_ipfs_url"], url);
}

#[test]
fn decode_source_documents_restores_text_from_the_archive() {
    let scratch = Scratch::new();
    scratch.lexicon_source_document();
    scratch.copy("transform/v2/input", "prepared");

    // Repeated HTML can be compressed across rows once decoded.
    let big_html = format!(
        "<!doctype html><html><body><div id=\"legal\">LOT 1 BLOCK 2</div><div id=\"use\">Single Family</div>{}</body></html>",
        "<section class=\"row\"><span>Tax Record</span><span>2026</span></section>".repeat(160)
    );
    std::fs::write(scratch.path("prepared/captures/property-detail.html"), &big_html).unwrap();
    scratch.embed_captures();

    // Default export keeps the archive CID.
    let raw_export = scratch.run(&["--json", "export-tables", "county.car", "--output", "tables-raw"]);
    assert_eq!(raw_export.code, 0, "{}", raw_export.stderr);
    let (_, raw_rows) = table(&scratch.path("tables-raw/source_document"));
    assert_eq!(raw_rows.len(), 1);
    assert_eq!(raw_rows[0]["content_encoding"], "tar.gz");
    assert!(cid::Cid::try_from(raw_rows[0]["content"].as_str().unwrap()).is_ok());

    // --decode-source-documents decodes to plain UTF-8 ("identity") and records metadata.
    let dec_export =
        scratch.run(&["--json", "export-tables", "county.car", "--output", "tables-decoded", "--decode-source-documents"]);
    assert_eq!(dec_export.code, 0, "{}", dec_export.stderr);
    let (_, dec_rows) = table(&scratch.path("tables-decoded/source_document"));
    assert_eq!(dec_rows.len(), 1);
    assert_eq!(dec_rows[0]["content_encoding"], "identity");
    assert_eq!(dec_rows[0]["content"], big_html);

    let reader = SerializedFileReader::new(
        std::fs::File::open(scratch.path("tables-decoded/source_document/part-00000.parquet")).unwrap(),
    )
    .unwrap();
    let kv = reader.metadata().file_metadata().key_value_metadata().unwrap();
    assert!(kv.iter().any(|entry| entry.key == "elephant.decode_source_documents" && entry.value.as_deref() == Some("true")));
}

#[test]
fn exports_non_utf8_html_as_text_without_changing_its_archive() {
    let scratch = Scratch::new();
    scratch.lexicon_source_document();
    scratch.copy("transform/v2/input", "prepared");
    let html = b"<p>caf\xe9</p>";
    std::fs::write(scratch.path("prepared/captures/property-detail.html"), html).unwrap();
    scratch.embed_captures();

    let run = scratch.run(&["export-tables", "county.car", "--output", "tables", "--decode-source-documents"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    let (_, rows) = table(&scratch.path("tables/source_document"));
    assert_eq!(rows[0]["content"], "<p>caf\u{fffd}</p>");

    let files = support::entries(&scratch.path("transformed.zip"));
    let bytes = &files["data/source_document_property_detail.tar.gz"];
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(bytes.as_slice()));
    let mut original = Vec::new();
    std::io::Read::read_to_end(&mut archive.entries().unwrap().next().unwrap().unwrap(), &mut original).unwrap();
    assert_eq!(original, html);
}
