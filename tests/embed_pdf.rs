//! `package --embed-captures` with a PDF capture, and `export-tables --decode-source-documents`
//! giving the same bytes back.
//!
//! The schema cache is `tests/fixtures/lexicon-pdf-source-document`: the source-document snapshot
//! with the `source_document` schema of lexicon PR 236 (`application/pdf`, gzip or zstd only).

mod support;

use flate2::read::GzDecoder;
use parquet::file::reader::{FileReader, SerializedFileReader};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::{Path, PathBuf};
use support::Scratch;

const HANDLER: &str = r#"
export async function handler({ input, writeJson, writeRelationship }) {
  await writeJson('property', {
    parcel_identifier: input.parcel.parcel_identifier,
    property_legal_description_text: 'LOT 1 BLOCK 2',
    property_type: 'SingleFamily',
  });
  await writeRelationship({ type: 'property_has_address', name: 'rel_pa', from: 'property', to: 'address' });
}
"#;

/// A prepared property whose only capture is `captures/mortgage.pdf` holding `pdf`.
fn prepared(scratch: &Scratch, pdf: &[u8]) {
    scratch.copy("lexicon-pdf-source-document", "schemas");
    scratch.copy("transform/v2/input", "prepared");
    std::fs::remove_file(scratch.path("prepared/captures/property-detail.html")).unwrap();
    std::fs::write(scratch.path("prepared/captures/mortgage.pdf"), pdf).unwrap();
    let captures = r#"{
  "version": 2,
  "sourceUrl": "https://county.example.com/recorder?instrument=2026-123456",
  "captures": [{ "name": "mortgage", "path": "captures/mortgage.pdf" }]
}"#;
    std::fs::write(scratch.path("prepared/captures.json"), captures).unwrap();
    std::fs::write(scratch.path("handler.js"), HANDLER).unwrap();
    let packaged = scratch.run(&[
        "package",
        "--input-dir",
        "prepared",
        "--handler",
        "handler.js",
        "--data-group",
        "County",
        "--output-dir",
        "pkg",
        "--embed-captures",
        "--json",
    ]);
    assert_eq!(packaged.code, 0, "stderr={} stdout={}", packaged.stderr, packaged.stdout);
}

/// Bytes that are not UTF-8 and do not compress, as a scanned document's are.
fn scan(len: usize) -> Vec<u8> {
    let mut state = 0x9e37_79b9_7f4a_7c15u64;
    let mut bytes = b"%PDF-1.7\n%\xe2\xe3\xcf\xd3\n".to_vec();
    while bytes.len() < len - 6 {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        bytes.extend_from_slice(&state.to_le_bytes());
    }
    bytes.truncate(len - 6);
    bytes.extend_from_slice(b"%%EOF\n");
    bytes
}

fn sha(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// The rows of every part of a table.
fn rows(dir: &Path) -> Vec<Value> {
    let mut parts: Vec<PathBuf> = std::fs::read_dir(dir).unwrap().map(|entry| entry.unwrap().path()).collect();
    parts.sort();
    parts
        .iter()
        .flat_map(|part| {
            let reader = SerializedFileReader::new(std::fs::File::open(part).unwrap()).unwrap();
            reader.get_row_iter(None).unwrap().map(|row| row.unwrap().to_json_value()).collect::<Vec<_>>()
        })
        .collect()
}

/// The decoded source files `export-tables` wrote, as (path below `source_documents`, bytes).
fn decoded(dir: &Path) -> Vec<(String, Vec<u8>)> {
    let root = dir.join("source_documents");
    let mut found = Vec::new();
    for property in std::fs::read_dir(&root).unwrap() {
        let property = property.unwrap().path();
        for file in std::fs::read_dir(&property).unwrap() {
            let file = file.unwrap().path();
            let name = file.strip_prefix(&root).unwrap().to_string_lossy().to_string();
            found.push((name, std::fs::read(&file).unwrap()));
        }
    }
    found.sort();
    found
}

/// The size of the largest block in a CAR (v1: varint header, then varint-framed CID + data).
fn largest_block(file: &Path) -> usize {
    let bytes = std::fs::read(file).unwrap();
    let varint = |at: &mut usize| {
        let (mut value, mut shift) = (0usize, 0);
        loop {
            let byte = bytes[*at];
            *at += 1;
            value |= ((byte & 0x7f) as usize) << shift;
            if byte & 0x80 == 0 {
                return value;
            }
            shift += 7;
        }
    };
    let mut at = 0;
    let header = varint(&mut at);
    at += header;
    let mut largest = 0;
    while at < bytes.len() {
        let len = varint(&mut at);
        // a CIDv1 of a sha2-256 multihash is 36 bytes
        largest = largest.max(len - 36);
        at += len;
    }
    largest
}

#[test]
fn embeds_a_small_pdf_byte_for_byte_and_decodes_it_back() {
    let scratch = Scratch::new();
    let pdf = scan(20_000);
    prepared(&scratch, &pdf);

    let checked = scratch.run(&["--json", "validate", "pkg/property.car", "--output-csv", "errors.csv"]);
    assert_eq!(checked.code, 0, "stderr={} stdout={} errors={}", checked.stderr, checked.stdout, scratch.text("errors.csv"));

    let raw = scratch.run(&["--json", "export-tables", "pkg/property.car", "--output", "tables-raw"]);
    assert_eq!(raw.code, 0, "{}", raw.stderr);
    let documents = rows(&scratch.path("tables-raw/source_document"));
    assert_eq!(documents.len(), 1, "{documents:?}");
    assert_eq!(documents[0]["name"], "mortgage");
    assert_eq!(documents[0]["content_type"], "application/pdf");
    assert_eq!(documents[0]["content_encoding"], "gzip");
    let gz = cid::multibase::Base::Base64Pad.decode(documents[0]["content"].as_str().unwrap()).unwrap();
    let mut inline = Vec::new();
    GzDecoder::new(gz.as_slice()).read_to_end(&mut inline).unwrap();
    assert_eq!(sha(&inline), sha(&pdf));
    assert!(!scratch.path("tables-raw/source_documents").exists(), "no decoded files without the flag");

    let decoding =
        scratch.run(&["--json", "export-tables", "pkg/property.car", "--output", "tables", "--decode-source-documents"]);
    assert_eq!(decoding.code, 0, "{}", decoding.stderr);
    // The PDF row keeps its gzip+base64 content: Parquet holds text, the file holds the bytes.
    let documents = rows(&scratch.path("tables/source_document"));
    assert_eq!(documents[0]["content_encoding"], "gzip");
    let files = decoded(&scratch.path("tables"));
    assert_eq!(files.len(), 1, "{:?}", files.iter().map(|file| &file.0).collect::<Vec<_>>());
    assert!(files[0].0.ends_with("/mortgage.pdf"), "{}", files[0].0);
    assert_eq!(sha(&files[0].1), sha(&pdf));
    assert_eq!(decoding.json()["source_files"], 1, "{}", decoding.stdout);
}

#[test]
fn splits_a_10_mib_scan_into_blocks_under_2_mib_and_decodes_it_back() {
    let scratch = Scratch::new();
    let pdf = scan(10 << 20);
    prepared(&scratch, &pdf);

    assert!(largest_block(&scratch.path("pkg/property.car")) <= 2 << 20);
    let checked = scratch.run(&["--json", "validate", "pkg/property.car", "--output-csv", "errors.csv"]);
    assert_eq!(checked.code, 0, "stderr={} stdout={} errors={}", checked.stderr, checked.stdout, scratch.text("errors.csv"));

    let decoding =
        scratch.run(&["--json", "export-tables", "pkg/property.car", "--output", "tables", "--decode-source-documents"]);
    assert_eq!(decoding.code, 0, "{}", decoding.stderr);
    let documents = rows(&scratch.path("tables/source_document"));
    assert!(documents.len() > 1, "a 10 MiB scan is carried in parts");
    let count = documents.len();
    let mut names: Vec<&str> = documents.iter().map(|row| row["name"].as_str().unwrap()).collect();
    names.sort();
    let mut expected: Vec<String> = (1..=count).map(|at| format!("mortgage#part-{at}-of-{count}")).collect();
    expected.sort();
    assert_eq!(names, expected);
    assert!(documents.iter().all(|row| row["content_type"] == "application/pdf"));

    let files = decoded(&scratch.path("tables"));
    assert_eq!(files.len(), 1, "the parts join into one file: {:?}", files.iter().map(|file| &file.0).collect::<Vec<_>>());
    assert!(files[0].0.ends_with("/mortgage.pdf"), "{}", files[0].0);
    assert_eq!(sha(&files[0].1), sha(&pdf));
}
