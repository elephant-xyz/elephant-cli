//! An older lexicon must not let inline source documents through.

mod support;

use serde_json::json;
use support::Scratch;

#[test]
fn hash_rejects_inline_documents_in_both_layouts() {
    let scratch = Scratch::new();
    scratch.copy("seedless/mortgage", "loan");
    scratch.copy("lexicon-mortgage", "schemas");
    let source = |name, mime, encoding, content| {
        json!({
            "name": name, "scope": "individual", "content_type": mime, "content_encoding": encoding, "content": content
        })
    };
    for doc in [
        source("page", "text/html", "identity", "<p>Legacy</p>"),
        source("deed#part-1-of-2", "application/pdf", "gzip", "H4sIAAAAAAACE1MNcHHTNdQz4VL9/w8Ak49aJAwAAAA="),
        source("index", "application/json", "zstd", "KLUv/SACEQAAe30="),
        source("page", "text/html", "tar.gz", "page.tar.gz"),
        json!({"name":"page","scope":"individual","content":"<p>inline</p>"}),
    ] {
        std::fs::write(scratch.path("loan/source_document.json"), doc.to_string()).unwrap();
        for layout in [None, Some("--linked")] {
            let mut args = vec!["hash", "loan", "--output-car", "loan.car"];
            args.extend(layout);
            let hashed = scratch.run(&args);
            assert_eq!(hashed.code, 1, "{doc} {layout:?}: {}", hashed.stdout);
            assert!(hashed.stderr.contains("tar.gz"), "{}", hashed.stderr);
            assert!(scratch.rows("hash-results.csv").is_empty());
        }
    }
}

#[test]
fn validates_against_the_current_source_format_even_with_an_old_county_schema() {
    let scratch = Scratch::new();
    support::legacy_car(&scratch);
    let checked = scratch.run(&["validate", "legacy.car", "--output-csv", "issues.csv"]);
    assert_eq!(checked.code, 1, "{} {}", checked.stdout, scratch.text("issues.csv"));
    assert!(scratch.text("issues.csv").contains("tar.gz"), "{}", scratch.text("issues.csv"));
}

#[test]
fn rejects_a_local_inline_document_even_when_the_schema_allows_it() {
    let scratch = Scratch::new();
    scratch.copy("lexicon-pdf-source-document", "schemas");
    for file in ["source.json", "nested/source.json"] {
        let relation = json!({"from":{"/":"./request.json"},"to":{"/":format!("./{file}")}});
        support::zip_of(
            &[
                ("request.json", r#"{"method":"GET","url":"https://example.com/parcel"}"#),
                (
                    file,
                    r#"{"name":"page","scope":"individual","content_type":"text/html","content_encoding":"identity","content":"<p>Legacy</p>"}"#,
                ),
                ("rel.json", &relation.to_string()),
                (
                    "county.json",
                    r#"{"label":"County","relationships":{"source_http_request_has_source_document":[{"/":"./rel.json"}]}}"#,
                ),
            ],
            &scratch.path("data.zip"),
        );
        let checked = scratch.run(&["validate", "data.zip", "--output-csv", "issues.csv"]);
        assert_eq!(checked.code, 1, "{file}: {} {}", checked.stdout, scratch.text("issues.csv"));
        assert!(scratch.text("issues.csv").contains("tar.gz"), "{}", scratch.text("issues.csv"));
    }
}
