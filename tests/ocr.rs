//! `ocr(bytes)` and `readCaptureBytes(name)` for handlers, in `transform`.
//!
//! The inputs are those of `examples/ocr`: a two-page scanned PDF (images only, no text layer) and
//! the second page alone as a PNG. Only Apple silicon Macs run the embedded reader.

mod support;

use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use support::{entries, zip_dir, zip_of, Scratch};

fn example() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("examples").join("ocr")
}

#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
#[test]
fn reports_unsupported_ocr_when_called() {
    for handler in [
        "export async function handler({ readCaptureBytes, ocr }) { ocr(readCaptureBytes('document')); }",
        "exports.handler = ({ readCaptureBytes }) => require('ocr')(readCaptureBytes('document'));",
        "import read from 'ocr';\nexport async function handler({ readCaptureBytes }) { read(readCaptureBytes('document')); }",
    ] {
        let scratch = Scratch::new();
        let ran = transform(&scratch, handler);
        assert_eq!(ran.code, 2, "{}", ran.stderr);
        assert!(ran.stderr.contains("ocr requires macOS on Apple silicon"), "{}", ran.stderr);
        assert!(!scratch.path("out.zip").exists());
    }
}

/// The example input, with the PNG and an HTML page added as captures.
fn input(scratch: &Scratch) {
    let into = scratch.path("input");
    std::fs::create_dir_all(into.join("captures")).unwrap();
    for name in ["address.json", "parcel.json", "captures/document.pdf", "captures/page-two.png"] {
        std::fs::copy(example().join("input").join(name), into.join(name)).unwrap();
    }
    std::fs::write(into.join("captures/notes.html"), "<html><body>not a scan</body></html>").unwrap();
    for name in ["blank-last", "one-line"] {
        std::fs::copy(support::fixtures().join(format!("ocr/{name}.tiff")), into.join(format!("captures/{name}.tiff"))).unwrap();
    }
    let captures = json!({ "version": 2, "sourceUrl": "https://or.duvalclerk.com/", "captures": [
        { "name": "document", "path": "captures/document.pdf", "type": "pdf" },
        { "name": "page-two", "path": "captures/page-two.png", "type": "png" },
        { "name": "notes", "path": "captures/notes.html", "type": "html" },
        { "name": "blank-last", "path": "captures/blank-last.tiff", "type": "tiff" },
        { "name": "one-line", "path": "captures/one-line.tiff", "type": "tiff" },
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

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[test]
fn runs_the_example_with_the_command_the_readme_gives() {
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

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[test]
fn reads_text_page_by_page_in_page_order_from_a_pdf_and_from_an_image() {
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

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[test]
fn reads_only_the_first_pages_asked_for() {
    let scratch = Scratch::new();
    let ran = transform(
        &scratch,
        "export async function handler({ readCaptureBytes, ocr, writeJson }) {\n\
           const first = ocr(readCaptureBytes('document'), { pages: 1 });\n\
           const more = ocr(readCaptureBytes('document'), { pages: 5 });\n\
           await writeJson('pages', { first, more });\n\
         }\n",
    );
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    let pages = written(&scratch, "pages");
    assert_eq!(pages["first"].as_array().unwrap().len(), 1, "{pages}");
    assert!(pages["first"][0].as_str().unwrap().starts_with("MORTGAGE"), "{pages}");
    assert_eq!(pages["more"].as_array().unwrap().len(), 2, "a limit past the last page reads them all: {pages}");
    assert!(ran.stderr.contains("ocr: 1 page in ") && ran.stderr.contains("ocr: 2 pages in "), "{}", ran.stderr);
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[test]
fn refuses_a_page_limit_that_is_not_a_whole_number_of_pages() {
    for limit in ["0", "2.5", "'4'", "1001"] {
        let scratch = Scratch::new();
        let handler = format!(
            "export async function handler({{ readCaptureBytes, ocr }}) {{ ocr(readCaptureBytes('document'), {{ pages: {limit} }}); }}\n"
        );
        let ran = transform(&scratch, &handler);
        assert_eq!(ran.code, 2, "{limit}: {}", ran.stderr);
        assert!(ran.stderr.contains("ocr: pages is how many pages to read from the start"), "{limit}: {}", ran.stderr);
    }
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

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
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

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[test]
fn keeps_a_blank_page_of_a_tiff_as_an_empty_string() {
    let scratch = Scratch::new();
    let ran = transform(
        &scratch,
        "export async function handler({ readCaptureBytes, ocr, writeJson }) {\n\
           await writeJson('pages', { pages: ocr(readCaptureBytes('blank-last')) });\n\
         }\n",
    );
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert_eq!(written(&scratch, "pages"), json!({ "pages": ["FIRST PAGE", ""] }));
    assert!(ran.stderr.contains("ocr: 2 pages in "), "{}", ran.stderr);
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[test]
fn reads_a_line_once_on_a_short_image_and_across_the_middle_of_a_page() {
    // Vision reads a page in two halves; a 700x60 image is too short for halves, and a line
    // centred near the middle of a 2550x3300 page is in both halves
    let scratch = Scratch::new();
    let ran = transform(
        &scratch,
        "export async function handler({ readCaptureBytes, ocr, writeJson }) {\n\
           await writeJson('pages', { pages: ocr(readCaptureBytes('one-line')) });\n\
         }\n",
    );
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert_eq!(written(&scratch, "pages"), json!({ "pages": vec!["Parcel Number 012345-0000"; 4] }));
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod reader {
    use super::*;

    /// Populate a private cache with the embedded reader, then replace only that copy for the test.
    fn stand_in(scratch: &Scratch, body: &str) -> support::Ran {
        scratch.lexicon_v2();
        input(scratch);
        let home = scratch.0.to_str().unwrap();
        let env = [("HOME", home), ("TMPDIR", home)];
        let args = ["transform", "--input-zip", "input.zip", "--transform-zip", "handler.zip", "--output-zip", "out.zip"];
        let handler = scratch.path("handler.zip");
        zip_of(&[("handler.js", "exports.handler = ({ ocr }) => ocr(Buffer.from('%PDF-'));")], &handler);
        assert_eq!(scratch.run_with(&args, &env).code, 2);
        let cache = scratch.path("Library/Caches/elephant-cli");
        let reader = std::fs::read_dir(cache).unwrap().next().unwrap().unwrap().path();
        std::fs::write(reader, format!("#!/bin/sh\n{body}\n")).unwrap();

        let source = "export const config = { timeoutMs: 1000 };\n\
                      export async function handler({ readCaptureBytes, ocr }) { ocr(readCaptureBytes('document')); }";
        zip_of(&[("handler.js", source)], &handler);
        let began = std::time::Instant::now();
        let ran = scratch.run_with(&args, &env);
        assert_eq!(ran.code, 2, "{}", ran.stderr);
        assert!(began.elapsed().as_secs() < 10, "transform ran {:?}: {}", began.elapsed(), ran.stderr);
        assert!(!std::fs::read_dir(&scratch.0)
            .unwrap()
            .flatten()
            .any(|entry| entry.file_name().to_string_lossy().starts_with("elephant-ocr-")));
        ran
    }

    #[test]
    fn stops_ocr_at_the_handler_time_limit_in_transform() {
        let scratch = Scratch::new();
        stand_in(&scratch, r#"echo $$ > "$HOME/reader.pid"; exec sleep 30"#);
        let pid = scratch.text("reader.pid");
        let running = std::process::Command::new("kill").args(["-0", pid.trim()]).output().unwrap().status.success();
        assert!(!running, "the reader outlived the handler");
    }

    #[test]
    fn refuses_a_pdf_of_more_pages_than_ocr_reads() {
        let ran = stand_in(&Scratch::new(), "echo 1001");
        assert!(ran.stderr.contains("the PDF has 1001 pages; ocr reads at most 1000"), "{}", ran.stderr);
    }
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[test]
fn gives_each_engines_text_per_page_when_asked() {
    let scratch = Scratch::new();
    let ran = transform(
        &scratch,
        "export async function handler({ readCaptureBytes, ocr, writeJson }) {\n\
           await writeJson('pages', { pages: ocr(readCaptureBytes('document'), { engines: true }) });\n\
         }",
    );
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    let output = written(&scratch, "pages");
    let pages = output["pages"].as_array().unwrap();
    assert_eq!(pages.len(), 2, "{pages:?}");
    let keys: Vec<&str> = pages[0].as_object().unwrap().keys().map(String::as_str).collect();
    // LiveText is a private API. When it fails, the whole document uses Vision alone.
    assert!(keys == ["vision", "livetext"] || keys == ["vision"], "{keys:?}");
    assert_eq!(pages[0]["livetext"].is_string(), pages[1]["livetext"].is_string());
    assert!(pages[0]["vision"].as_str().unwrap().contains("Parcel Identification Number: 012345-0000"), "{pages:?}");
    assert!(pages[1]["vision"].as_str().unwrap().starts_with("PAGE TWO"), "{pages:?}");
    assert!(ran.stderr.contains("(vision"), "{}", ran.stderr);
}
