//! `ocr(bytes)` and `readCaptureBytes(name)` for handlers, in `transform` and in `package`.
//!
//! The inputs are those of `examples/ocr`: a two-page scanned PDF (images only, no text layer) and
//! the second page alone as a PNG. OCR runs Tesseract and poppler's `pdftoppm`; without them on PATH
//! these tests are skipped, unless `ELEPHANT_OCR_REQUIRED` is set, as CI sets it.

mod support;

use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::Command;
use support::{entries, zip_dir, zip_of, Scratch};

fn example() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("examples").join("ocr")
}

/// Whether the OCR programs are there; panics when they are required and missing.
fn engine() -> bool {
    let there = |program: &str, flag: &str| Command::new(program).arg(flag).output().is_ok_and(|ran| ran.status.success());
    let found = there("tesseract", "--version") && there("pdftoppm", "-v");
    if !found && std::env::var_os("ELEPHANT_OCR_REQUIRED").is_some() {
        panic!("ELEPHANT_OCR_REQUIRED is set but tesseract or pdftoppm is not on PATH");
    }
    if !found {
        eprintln!("skipped: tesseract and pdftoppm are needed on PATH");
    }
    found
}

/// The example input, with the PNG and an HTML page added as captures.
fn input(scratch: &Scratch) {
    let into = scratch.path("input");
    std::fs::create_dir_all(into.join("captures")).unwrap();
    for name in ["address.json", "parcel.json", "captures/document.pdf", "captures/page-two.png"] {
        std::fs::copy(example().join("input").join(name), into.join(name)).unwrap();
    }
    std::fs::write(into.join("captures/notes.html"), "<html><body>not a scan</body></html>").unwrap();
    let captures = json!({ "version": 2, "sourceUrl": "https://or.duvalclerk.com/", "captures": [
        { "name": "document", "path": "captures/document.pdf", "type": "pdf" },
        { "name": "page-two", "path": "captures/page-two.png", "type": "png" },
        { "name": "notes", "path": "captures/notes.html", "type": "html" },
    ]});
    std::fs::write(into.join("captures.json"), captures.to_string()).unwrap();
    zip_dir(&into, &scratch.path("input.zip"));
}

/// Run a handler given as source text with `transform`.
fn transform(scratch: &Scratch, source: &str) -> support::Ran {
    scratch.lexicon_v2();
    input(scratch);
    zip_of(&[("handler.js", source)], &scratch.path("handler.zip"));
    scratch.run(&["transform", "--input-zip", "input.zip", "--transform-zip", "handler.zip", "--output-zip", "out.zip"])
}

fn written(scratch: &Scratch, name: &str) -> Value {
    serde_json::from_slice(&entries(&scratch.path("out.zip"))[&format!("data/{name}.json")]).unwrap()
}

#[test]
fn runs_the_example_with_the_command_the_readme_gives() {
    if !engine() {
        return;
    }
    let scratch = Scratch::new();
    scratch.lexicon_v2();
    let (inputs, handler) = (example().join("input.zip"), example().join("handler.zip"));
    let ran = scratch.run(&[
        "transform",
        "--input-zip",
        inputs.to_str().unwrap(),
        "--transform-zip",
        handler.to_str().unwrap(),
        "--output-zip",
        "out.zip",
    ]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert_eq!(written(&scratch, "parcel"), json!({ "parcel_identifier": "012345-0000" }));
    assert!(ran.stderr.contains("ocr: 2 pages in "), "{}", ran.stderr);
    // the handler logs each page: the first page's text comes before the second's
    let (first, second) = (ran.stderr.find("MORTGAGE").unwrap(), ran.stderr.find("PAGE TWO").unwrap());
    assert!(first < second, "{}", ran.stderr);
    assert!(!ran.stdout.contains("MORTGAGE"), "the handler's logs are not the result: {}", ran.stdout);
}

#[test]
fn keeps_the_example_zips_in_step_with_their_sources() {
    let zipped = entries(&example().join("input.zip"));
    for (name, bytes) in &zipped {
        assert_eq!(bytes, &std::fs::read(example().join("input").join(name)).unwrap(), "examples/ocr/input.zip: {name}");
    }
    assert_eq!(zipped.len(), 4);
    let handler = entries(&example().join("handler.zip"));
    assert_eq!(handler["handler.js"], std::fs::read(example().join("handler/handler.js")).unwrap());
}

#[test]
fn reads_text_page_by_page_in_page_order_from_a_pdf_and_from_an_image() {
    if !engine() {
        return;
    }
    let scratch = Scratch::new();
    let ran = transform(
        &scratch,
        "export async function handler({ readCaptureBytes, ocr, writeJson }) {\n\
           const pdf = ocr(readCaptureBytes('document'));\n\
           const png = ocr(readCaptureBytes('page-two'));\n\
           await writeJson('pages', { pdf, png });\n\
         }\n",
    );
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    let pages = written(&scratch, "pages");
    let pdf: Vec<&str> = pages["pdf"].as_array().unwrap().iter().map(|page| page.as_str().unwrap()).collect();
    assert_eq!(pdf.len(), 2, "{pages}");
    assert!(pdf[0].starts_with("MORTGAGE") && pdf[0].contains("Parcel Identification Number: 012345-0000"), "{pages}");
    assert!(pdf[1].starts_with("PAGE TWO") && pdf[1].contains("$250,000.00"), "{pages}");
    assert_eq!(pages["png"].as_array().unwrap().len(), 1, "{pages}");
    assert!(pages["png"][0].as_str().unwrap().starts_with("PAGE TWO"), "{pages}");
    assert!(ran.stderr.contains("ocr: 2 pages in ") && ran.stderr.contains("ocr: 1 page in "), "{}", ran.stderr);
}

#[test]
fn reads_capture_bytes_exactly_as_they_are_on_disk() {
    let scratch = Scratch::new();
    let ran = transform(
        &scratch,
        "import { createHash } from 'node:crypto';\n\
         export async function handler({ readCapture, readCaptureBytes, input, writeJson }) {\n\
           const bytes = readCaptureBytes('document');\n\
           const lossy = await readCapture('document');\n\
           await writeJson('read', {\n\
             bytes: bytes instanceof Uint8Array, length: bytes.length,\n\
             sha256: createHash('sha256').update(bytes).digest('hex'),\n\
             same: input.readCaptureBytes === readCaptureBytes, lossy: lossy.length !== bytes.length,\n\
           });\n\
         }\n",
    );
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    let pdf = std::fs::read(example().join("input/captures/document.pdf")).unwrap();
    let digest: String = <sha2::Sha256 as sha2::Digest>::digest(&pdf).iter().map(|byte| format!("{byte:02x}")).collect();
    assert_eq!(
        written(&scratch, "read"),
        json!({ "bytes": true, "length": pdf.len(), "sha256": digest, "same": true, "lossy": true })
    );
}

#[test]
fn fails_with_a_clear_error_for_bytes_that_are_neither_a_pdf_nor_an_image() {
    let scratch = Scratch::new();
    let ran =
        transform(&scratch, "export async function handler({ readCaptureBytes, ocr }) { ocr(readCaptureBytes('notes')); }\n");
    assert_eq!(ran.code, 2, "{}", ran.stderr);
    assert!(
        ran.stderr.contains("ocr needs the bytes of a PDF or an image (PNG, JPEG, TIFF, GIF, BMP or WebP)"),
        "{}",
        ran.stderr
    );
    let text = transform(&Scratch::new(), "export async function handler({ ocr }) { ocr('document.pdf'); }\n");
    assert_eq!(text.code, 2, "{}", text.stderr);
    assert!(
        text.stderr.contains("ocr needs the bytes of a PDF or an image, as readCaptureBytes returns them"),
        "{}",
        text.stderr
    );
}

#[test]
fn offers_ocr_and_read_capture_bytes_in_the_strict_sandbox_of_package() {
    if !engine() {
        return;
    }
    let scratch = Scratch::new();
    scratch.lexicon_v2();
    input(&scratch);
    let handler = "export async function handler({ input, readCaptureBytes, ocr, writeJson, writeRelationship }) {\n\
                     const pages = ocr(readCaptureBytes('document'));\n\
                     const found = pages[0].match(/Parcel Identification Number: ([0-9-]+)/);\n\
                     await writeJson('property', { parcel_identifier: input.parcel.parcel_identifier,\n\
                       property_legal_description_text: `${pages.length} pages, parcel ${found[1]}`, property_type: 'SingleFamily' });\n\
                     await writeRelationship({ type: 'property_has_address', name: 'relationship_property_address', from: 'property', to: 'address' });\n\
                   }\n";
    std::fs::write(scratch.path("handler.js"), handler).unwrap();
    let args =
        ["package", "--input-dir", "input", "--handler", "handler.js", "--data-group", "County", "--output-dir", "out", "--json"];
    let ran = scratch.run(&args);
    assert_eq!((ran.code, &ran.json()["ok"]), (0, &json!(true)), "{}\n{}", ran.stdout, ran.stderr);
    assert!(ran.stderr.contains("ocr: 2 pages in "), "{}", ran.stderr);
    let found = entries(&scratch.path("out/hashed.zip"))
        .values()
        .any(|bytes| String::from_utf8_lossy(bytes).contains("2 pages, parcel 012345-0000"));
    assert!(found, "no output holds the OCR'd parcel number");

    let refused = "export async function handler({ readCaptureBytes, ocr }) { ocr(readCaptureBytes('notes')); }\n";
    std::fs::write(scratch.path("handler.js"), refused).unwrap();
    let ran = scratch.run(&args);
    assert_eq!((ran.code, &ran.json()["error_kind"]), (1, &json!("script")), "{}", ran.stdout);
    assert!(ran.json()["message"].as_str().unwrap().contains("ocr needs the bytes of a PDF or an image"), "{}", ran.stdout);
}
