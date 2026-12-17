//! `transform --embed-captures` with a PDF capture, and `export-tables --decode-source-documents`
//! giving the same bytes back.

mod support;

use parquet::file::reader::{FileReader, SerializedFileReader};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use support::Scratch;

/// A prepared property whose only capture is `captures/mortgage.pdf` holding `pdf`.
fn prepared(scratch: &Scratch, pdf: &[u8]) {
    scratch.lexicon_source_document();
    scratch.copy("transform/v2/input", "prepared");
    std::fs::remove_file(scratch.path("prepared/captures/property-detail.html")).unwrap();
    std::fs::write(scratch.path("prepared/captures/mortgage.pdf"), pdf).unwrap();
    let captures = r#"{
  "version": 2,
  "sourceUrl": "https://county.example.com/recorder?instrument=2026-123456",
  "captures": [{ "name": "mortgage", "path": "captures/mortgage.pdf" }]
}"#;
    std::fs::write(scratch.path("prepared/captures.json"), captures).unwrap();
    scratch.embed_captures();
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

/// Check the chunk bound and remove one raw leaf without damaging any other CAR frame.
fn drop_chunk(file: &Path) {
    let mut bytes = std::fs::read(file).unwrap();
    let mut at = 0;
    let header = support::unvarint(&bytes, &mut at);
    at += header;
    let mut chunk = None;
    while at < bytes.len() {
        let start = at;
        let len = support::unvarint(&bytes, &mut at);
        let cid = cid::Cid::read_bytes(&bytes[at..at + len]).unwrap();
        assert!(len - cid.encoded_len() <= 256 << 10);
        at += len;
        if cid.codec() == support::RAW {
            chunk = Some(start..at);
        }
    }
    bytes.drain(chunk.unwrap());
    std::fs::write(file, bytes).unwrap();
}

#[test]
fn embeds_a_small_pdf_byte_for_byte_and_decodes_it_back() {
    let scratch = Scratch::new();
    let pdf = scan(20_000);
    prepared(&scratch, &pdf);

    let checked = scratch.run(&["--json", "validate", "county.car", "--output-csv", "errors.csv"]);
    assert_eq!(checked.code, 0, "stderr={} stdout={} errors={}", checked.stderr, checked.stdout, scratch.text("errors.csv"));

    let raw = scratch.run(&["--json", "export-tables", "county.car", "--output", "tables-raw"]);
    assert_eq!(raw.code, 0, "{}", raw.stderr);
    let documents = rows(&scratch.path("tables-raw/source_document"));
    assert_eq!(documents.len(), 1, "{documents:?}");
    assert_eq!(documents[0]["name"], "mortgage");
    assert_eq!(documents[0]["content_type"], "application/pdf");
    assert_eq!(documents[0]["content_encoding"], "tar.gz");
    let link = documents[0]["content"].as_str().unwrap();
    assert_eq!(cid::Cid::try_from(link).unwrap().codec(), support::RAW);
    assert!(!scratch.path("tables-raw/source_documents").exists(), "no decoded files without the flag");

    let decoding = scratch.run(&["--json", "export-tables", "county.car", "--output", "tables", "--decode-source-documents"]);
    assert_eq!(decoding.code, 0, "{}", decoding.stderr);
    // Even when decoded, a binary row still points to the original archive.
    let documents = rows(&scratch.path("tables/source_document"));
    assert_eq!(documents[0]["content"], link);
    let files = decoded(&scratch.path("tables"));
    assert_eq!(files.len(), 1, "{:?}", files.iter().map(|file| &file.0).collect::<Vec<_>>());
    assert!(files[0].0.ends_with("/mortgage.pdf"), "{}", files[0].0);
    assert_eq!(sha(&files[0].1), sha(&pdf));
    assert_eq!(decoding.json()["source_files"], 1, "{}", decoding.stdout);
}

#[test]
fn splits_a_10_mib_scan_into_unixfs_chunks_and_decodes_one_document() {
    let scratch = Scratch::new();
    let pdf = scan(10 << 20);
    prepared(&scratch, &pdf);

    let checked = scratch.run(&["--json", "validate", "county.car", "--output-csv", "errors.csv"]);
    assert_eq!(checked.code, 0, "stderr={} stdout={} errors={}", checked.stderr, checked.stdout, scratch.text("errors.csv"));

    let decoding = scratch.run(&["--json", "export-tables", "county.car", "--output", "tables", "--decode-source-documents"]);
    assert_eq!(decoding.code, 0, "{}", decoding.stderr);
    let documents = rows(&scratch.path("tables/source_document"));
    assert_eq!(documents.len(), 1);
    assert_eq!(documents[0]["name"], "mortgage");
    assert_eq!(documents[0]["content_type"], "application/pdf");
    assert_eq!(cid::Cid::try_from(documents[0]["content"].as_str().unwrap()).unwrap().codec(), 0x70);
    let files = decoded(&scratch.path("tables"));
    assert_eq!(files.len(), 1, "one UnixFS file: {:?}", files.iter().map(|file| &file.0).collect::<Vec<_>>());
    assert!(files[0].0.ends_with("/mortgage.pdf"), "{}", files[0].0);
    assert_eq!(sha(&files[0].1), sha(&pdf));

    drop_chunk(&scratch.path("county.car"));
    let checked = scratch.run(&["validate", "county.car", "--output-csv", "errors.csv"]);
    assert_eq!(checked.code, 1, "{}", checked.stdout);
    assert!(scratch.text("errors.csv").contains("missing UnixFS block"), "{}", scratch.text("errors.csv"));
}

#[test]
fn numbers_colliding_pdf_paths_even_when_they_differ_in_case() {
    let scratch = Scratch::new();
    scratch.lexicon_source_document();
    scratch.copy("transform/v2/input", "prepared");
    std::fs::write(
        scratch.path("prepared/captures.json"),
        r#"{
        "version":2, "sourceUrl":"https://county.example.com/deeds",
        "captures":[{"name":"tax/deed","path":"a.pdf"},{"name":"tax_deed","path":"b.pdf"},{"name":"TAX_DEED.PDF","path":"c.pdf"}]
    }"#,
    )
    .unwrap();
    let pdfs = [scan(50), scan(80), scan(100)];
    std::fs::write(scratch.path("prepared/a.pdf"), &pdfs[0]).unwrap();
    std::fs::write(scratch.path("prepared/b.pdf"), &pdfs[1]).unwrap();
    std::fs::write(scratch.path("prepared/c.pdf"), &pdfs[2]).unwrap();
    scratch.embed_captures();
    let decoding = scratch.run(&["export-tables", "county.car", "--output", "tables", "--decode-source-documents"]);
    assert_eq!(decoding.code, 0, "{}", decoding.stderr);
    let files = decoded(&scratch.path("tables"));
    let mut names: Vec<_> = files.iter().map(|(file, _)| file.rsplit('/').next().unwrap().to_ascii_lowercase()).collect();
    names.sort();
    assert_eq!(names, ["tax_deed-2.pdf", "tax_deed-3.pdf", "tax_deed.pdf"]);
    for pdf in pdfs {
        assert!(files.iter().any(|(_, bytes)| bytes == &pdf));
    }
}

#[test]
fn writes_one_copy_per_property_when_requests_or_index_entries_repeat() {
    let scratch = Scratch::new();
    let pdf = scan(100);
    prepared(&scratch, &pdf);
    let files = support::entries(&scratch.path("transformed.zip"));
    for name in ["a", "b", "c", "d"] {
        let dir = scratch.path("batch").join(name);
        std::fs::create_dir_all(&dir).unwrap();
        for (file, bytes) in &files {
            std::fs::write(dir.join(file.strip_prefix("data/").unwrap()), bytes).unwrap();
        }
        if name == "c" {
            std::fs::write(dir.join("source_http_request.json"), r#"{"method":"GET","url":"https://example.org/another"}"#)
                .unwrap();
        }
        if name == "d" {
            std::fs::write(dir.join("parcel.json"), r#"{"parcel_identifier":"98765"}"#).unwrap();
        }
    }
    let hash = scratch.run(&["hash", "batch", "--output-zip", "hashed", "--output-car", "batch.car"]);
    assert_eq!(hash.code, 0, "{}", hash.stderr);
    let run = scratch.run(&["--json", "export-tables", "batch.car", "--output", "tables", "--decode-source-documents"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    let files = decoded(&scratch.path("tables"));
    assert_eq!(files.len(), 2, "{files:?}");
    assert!(files.iter().all(|(path, bytes)| path.ends_with("/mortgage.pdf") && bytes == &pdf), "{files:?}");
    assert_eq!(run.json()["source_files"], 2);
    assert_eq!(rows(&scratch.path("tables/source_document")).len(), 1);
}
