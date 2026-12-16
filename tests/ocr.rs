//! `ocr(bytes)` and `readCaptureBytes(name)` for handlers, in `transform` and in `package`.
//!
//! The inputs are those of `examples/ocr`: a two-page scanned PDF (images only, no text layer) and
//! the second page alone as a PNG. On macOS `ocr` reads with Apple Vision and LiveText, built into
//! the binary; elsewhere, and with `ELEPHANT_OCR_ENGINE=tesseract`, with Tesseract and poppler's
//! `pdftoppm`. Without those on PATH the Tesseract tests are skipped, unless `ELEPHANT_OCR_REQUIRED`
//! is set, as CI sets it.

mod support;

use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::Command;
use support::{entries, zip_dir, zip_of, Scratch};

fn example() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("examples").join("ocr")
}

/// Whether Tesseract and pdftoppm are there; panics when they are required and missing.
fn tesseract() -> bool {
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

/// Whether the default engine can run: Apple's, built in, on macOS; Tesseract elsewhere.
fn engine() -> bool {
    cfg!(target_os = "macos") || tesseract()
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
fn reads_only_the_first_pages_asked_for() {
    if !engine() {
        return;
    }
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
    // OCR of two pages takes more than package's default 15 s on a slow runner (an Intel Mac in CI)
    let args = [
        "package",
        "--input-dir",
        "input",
        "--handler",
        "handler.js",
        "--data-group",
        "County",
        "--output-dir",
        "out",
        "--timeout-ms",
        "120000",
        "--json",
    ];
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

#[test]
fn keeps_a_blank_page_of_a_tiff_as_an_empty_string() {
    if !engine() {
        return;
    }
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

#[test]
fn reads_a_line_once_on_a_short_image_and_across_the_middle_of_a_page() {
    // Vision reads a page in two halves; a 700x60 image is too short for halves, and a line
    // centred near the middle of a 2550x3300 page is in both halves
    if !cfg!(target_os = "macos") {
        return;
    }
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

/// A directory of stand-ins for the OCR programs, first on PATH, and a TMPDIR of its own to look in.
fn stand_ins(scratch: &Scratch, programs: &[(&str, &str)]) -> Vec<(String, String)> {
    use std::os::unix::fs::PermissionsExt;
    let bin = scratch.path("bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::create_dir_all(scratch.path("tmp")).unwrap();
    for (name, body) in programs {
        let file = bin.join(name);
        std::fs::write(&file, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default());
    vec![
        ("PATH".to_string(), path),
        ("TMPDIR".to_string(), scratch.path("tmp").display().to_string()),
        ("PIDFILE".to_string(), scratch.path("tesseract.pid").display().to_string()),
        ("ELEPHANT_OCR_ENGINE".to_string(), "tesseract".to_string()),
    ]
}

/// The OCR scratch directories left in the stand-ins' TMPDIR.
fn left(scratch: &Scratch) -> Vec<String> {
    std::fs::read_dir(scratch.path("tmp"))
        .unwrap()
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with("elephant-ocr-"))
        .collect()
}

/// Whether the stand-in Tesseract, which wrote its process id, still runs.
fn running(scratch: &Scratch) -> bool {
    let pid = scratch.text("tesseract.pid");
    Command::new("kill").args(["-0", pid.trim()]).output().is_ok_and(|ran| ran.status.success())
}

const SLOW: &str = "echo $$ > \"$PIDFILE\"; exec sleep 30";

#[test]
fn stops_ocr_at_the_handler_time_limit_in_transform_and_package() {
    let handler = "export const config = { timeoutMs: 1000 };\n\
                   export async function handler({ readCaptureBytes, ocr }) { ocr(readCaptureBytes('page-two')); }\n";

    let scratch = Scratch::new();
    scratch.lexicon_v2();
    input(&scratch);
    zip_of(&[("handler.js", handler)], &scratch.path("handler.zip"));
    let env = stand_ins(&scratch, &[("tesseract", SLOW)]);
    let env: Vec<(&str, &str)> = env.iter().map(|(key, value)| (key.as_str(), value.as_str())).collect();
    let began = std::time::Instant::now();
    let ran = scratch
        .run_with(&["transform", "--input-zip", "input.zip", "--transform-zip", "handler.zip", "--output-zip", "out.zip"], &env);
    assert_eq!(ran.code, 2, "{}", ran.stderr);
    assert!(began.elapsed().as_secs() < 10, "transform ran {:?}: {}", began.elapsed(), ran.stderr);
    assert!(!running(&scratch), "tesseract outlived the handler");
    assert_eq!(left(&scratch), Vec::<String>::new());

    let scratch = Scratch::new();
    scratch.lexicon_v2();
    input(&scratch);
    std::fs::write(scratch.path("handler.js"), handler).unwrap();
    let env = stand_ins(&scratch, &[("tesseract", SLOW)]);
    let env: Vec<(&str, &str)> = env.iter().map(|(key, value)| (key.as_str(), value.as_str())).collect();
    let began = std::time::Instant::now();
    let args =
        ["package", "--input-dir", "input", "--handler", "handler.js", "--data-group", "County", "--output-dir", "out", "--json"];
    let ran = scratch.run_with(&args, &env);
    assert_eq!((ran.code, &ran.json()["error_kind"]), (1, &json!("timeout")), "{}\n{}", ran.stdout, ran.stderr);
    assert!(began.elapsed().as_secs() < 10, "package ran {:?}: {}", began.elapsed(), ran.stderr);
    assert!(!running(&scratch), "tesseract outlived the handler");
    assert_eq!(left(&scratch), Vec::<String>::new());
}

#[test]
fn refuses_a_pdf_of_more_pages_than_ocr_reads() {
    let scratch = Scratch::new();
    scratch.lexicon_v2();
    input(&scratch);
    zip_of(
        &[("handler.js", "export async function handler({ readCaptureBytes, ocr }) { ocr(readCaptureBytes('document')); }\n")],
        &scratch.path("handler.zip"),
    );
    let env = stand_ins(&scratch, &[("pdfinfo", "echo 'Pages:          1001'"), ("pdftoppm", "exit 3"), ("tesseract", "exit 3")]);
    let env: Vec<(&str, &str)> = env.iter().map(|(key, value)| (key.as_str(), value.as_str())).collect();
    let ran = scratch
        .run_with(&["transform", "--input-zip", "input.zip", "--transform-zip", "handler.zip", "--output-zip", "out.zip"], &env);
    assert_eq!(ran.code, 2, "{}", ran.stderr);
    assert!(ran.stderr.contains("the PDF has 1001 pages; ocr reads at most 1000"), "{}", ran.stderr);
    assert_eq!(left(&scratch), Vec::<String>::new());
}

/// What a handler reading every engine's text of the PDF wrote, run with extra environment.
fn engines(scratch: &Scratch, env: &[(&str, &str)]) -> (support::Ran, Value) {
    scratch.lexicon_v2();
    input(scratch);
    let source = "export async function handler({ readCaptureBytes, ocr, writeJson }) {\n\
                    await writeJson('pages', { pages: ocr(readCaptureBytes('document'), { engines: true }) });\n\
                  }\n";
    zip_of(&[("handler.js", source)], &scratch.path("handler.zip"));
    let ran = scratch
        .run_with(&["transform", "--input-zip", "input.zip", "--transform-zip", "handler.zip", "--output-zip", "out.zip"], env);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    let pages = written(scratch, "pages")["pages"].clone();
    (ran, pages)
}

#[test]
fn gives_each_engines_text_per_page_when_asked() {
    if !engine() {
        return;
    }
    let scratch = Scratch::new();
    let (ran, pages) = engines(&scratch, &[]);
    let pages = pages.as_array().unwrap().clone();
    assert_eq!(pages.len(), 2, "{pages:?}");
    let keys: Vec<&str> = pages[0].as_object().unwrap().keys().map(String::as_str).collect();
    if cfg!(target_os = "macos") {
        // LiveText is a private API: when it fails, Vision alone
        assert!(keys == ["vision", "livetext"] || keys == ["vision"], "{keys:?}");
        assert!(pages[0]["vision"].as_str().unwrap().contains("Parcel Identification Number: 012345-0000"), "{pages:?}");
        assert!(ran.stderr.contains("(vision"), "{}", ran.stderr);
        return;
    }
    assert_eq!(keys, ["tesseract"]);
    assert!(pages[1]["tesseract"].as_str().unwrap().starts_with("PAGE TWO"), "{pages:?}");
}

#[test]
fn reads_with_tesseract_on_any_platform_when_asked() {
    if !tesseract() {
        return;
    }
    let scratch = Scratch::new();
    let (ran, pages) = engines(&scratch, &[("ELEPHANT_OCR_ENGINE", "tesseract")]);
    assert_eq!(pages.as_array().unwrap().len(), 2, "{pages}");
    assert!(pages[0]["tesseract"].as_str().unwrap().contains("Parcel Identification Number: 012345-0000"), "{pages}");
    assert!(pages[1]["tesseract"].as_str().unwrap().starts_with("PAGE TWO"), "{pages}");
    assert!(ran.stderr.contains("(tesseract)"), "{}", ran.stderr);
}

#[test]
fn refuses_an_engine_it_does_not_know() {
    let scratch = Scratch::new();
    scratch.lexicon_v2();
    input(&scratch);
    zip_of(
        &[("handler.js", "export async function handler({ readCaptureBytes, ocr }) { ocr(readCaptureBytes('document')); }\n")],
        &scratch.path("handler.zip"),
    );
    let ran = scratch.run_with(
        &["transform", "--input-zip", "input.zip", "--transform-zip", "handler.zip", "--output-zip", "out.zip"],
        &[("ELEPHANT_OCR_ENGINE", "paper")],
    );
    assert_eq!(ran.code, 2, "{}", ran.stderr);
    assert!(ran.stderr.contains("ELEPHANT_OCR_ENGINE is \"paper\"; it may be apple or tesseract"), "{}", ran.stderr);
}
