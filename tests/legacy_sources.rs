//! County captures made before individual documents linked to tar.gz archives.

mod support;

use parquet::file::reader::{FileReader, SerializedFileReader};
use serde_json::{json, Value};
use std::fs;
use support::Scratch;

#[test]
fn validates_hashes_and_decodes_inline_html_and_split_pdf() {
    let scratch = Scratch::new();
    scratch.copy("lexicon-pdf-source-document", "schemas");
    let dir = scratch.path("legacy");
    fs::create_dir(&dir).unwrap();
    let write = |file: &str, doc: Value| fs::write(dir.join(file), doc.to_string()).unwrap();
    write("request.json", json!({"method":"GET","url":"https://example.com/parcel"}));
    let mut links = Vec::new();
    // Fixed gzip+base64 payloads, independent of the CLI's current capture writer.
    for (name, mime, content) in [
        ("deed#part-2-of-2", "application/pdf", "H4sIAAAAAAAAE+NSVXX1d+MCAK7XpvYHAAAA"),
        ("DEED#part-1-of-2", "application/pdf", "H4sIAAAAAAACE1MNcHHTNdQz5/oAAJDbSLMKAAAA"),
        ("detail", "text/html", "H4sIAAAAAAAAE7MpsPNJTU9MrrTRL7ADAF3jbLQNAAAA"),
        ("DEED#part-2-of-2", "application/pdf", "H4sIAAAAAAACE+NSVXX1d+MCAK7XpvYHAAAA"),
        ("deed#part-1-of-2", "application/pdf", "H4sIAAAAAAAAE1MNcHHTNdQz4VL9/w8Ak49aJAwAAAA="),
    ] {
        let i = links.len();
        write(
            &format!("source_{i}.json"),
            json!({
                "name": name,"scope":"individual","content_type":mime,"content_encoding":"gzip","content":content
            }),
        );
        write(&format!("link_{i}.json"), json!({"from":{"/":"./request.json"},"to":{"/":format!("./source_{i}.json")}}));
        links.push(json!({"/": format!("./link_{i}.json")}));
    }
    write("county.json", json!({"label":"County","relationships":{"source_http_request_has_source_document":links}}));
    let hashed = scratch.run(&["--json", "hash", "legacy", "--output-car", "legacy.car"]);
    assert_eq!(hashed.code, 0, "{}", hashed.stderr);
    let group = hashed.json()["group_cid"].as_str().unwrap().to_owned();
    let checked = scratch.run(&["validate", "legacy.car", "--output-csv", "errors.csv"]);
    assert_eq!(checked.code, 0, "{} {}", checked.stderr, scratch.text("errors.csv"));
    let exported = scratch.run(&["export-tables", "legacy.car", "--output", "tables", "--decode-source-documents"]);
    assert_eq!(exported.code, 0, "{}", exported.stderr);
    let dir = scratch.path(&format!("tables/source_documents/{group}"));
    let pdfs = fs::read_dir(dir).unwrap().map(|f| f.unwrap().path()).collect::<Vec<_>>();
    assert_eq!(pdfs.len(), 2);
    assert!(pdfs.iter().any(|p| p.to_string_lossy().ends_with("-2.pdf")));
    for path in pdfs {
        let bytes = fs::read(&path).unwrap();
        if path.file_name().unwrap().to_str().unwrap().starts_with("DEED") {
            assert_eq!(bytes, b"%PDF-1.7\n\xf0\n%%EOF\n");
        } else {
            assert_eq!(bytes, b"%PDF-1.4\n%\xff\xfe\n%%EOF\n");
        }
    }
    let file = fs::File::open(scratch.path("tables/source_document/part-00000.parquet")).unwrap();
    let table = SerializedFileReader::new(file).unwrap();
    let page =
        table.get_row_iter(None).unwrap().map(|row| row.unwrap().to_json_value()).find(|doc| doc["name"] == "detail").unwrap();
    assert_eq!(page["content_encoding"], "identity");
    assert_eq!(page["content"], "<p>Legacy</p>");
}
