//! `elephant-cli transform`: prepared source content to lexicon data-group
//! files, with handlers run on the embedded engine.
//!
//! Inputs, handlers and expected `data/` files under tests/fixtures/transform
//! are those of runs of elephant-cli 1.58.1, which ran the same handlers on Node.

mod support;

use serde_json::json;
use std::collections::BTreeMap;
use support::{entries, fixtures, pack, zip_of, Scratch};

/// The files a fixture's `expected/` directory holds, as `data/<name>` entries.
fn expected(fixture: &str) -> BTreeMap<String, Vec<u8>> {
    let dir = fixtures().join("transform").join(fixture).join("expected");
    let mut found = BTreeMap::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        found.insert(format!("data/{}", path.file_name().unwrap().to_string_lossy()), std::fs::read(path).unwrap());
    }
    found
}

fn text(files: &BTreeMap<String, Vec<u8>>) -> BTreeMap<&str, String> {
    files.iter().map(|(name, bytes)| (name.as_str(), String::from_utf8_lossy(bytes).into_owned())).collect()
}

/// Pointing `TMPDIR` at an existing regular file guarantees any disk-backed temp dir fails even as root.
fn blocked_tmp(scratch: &Scratch) -> String {
    let blocker = scratch.path("tmp-blocker");
    std::fs::write(&blocker, b"not a directory").unwrap();
    blocker.to_string_lossy().into_owned()
}

/// Verify ZIP entries are written in sorted byte order with Deflate compression.
fn assert_sorted_deflated(path: &std::path::Path) {
    let mut archive = zip::ZipArchive::new(std::fs::File::open(path).unwrap()).unwrap();
    let mut names = Vec::with_capacity(archive.len());
    for i in 0..archive.len() {
        let entry = archive.by_index(i).unwrap();
        assert_eq!(entry.compression(), zip::CompressionMethod::Deflated);
        names.push(entry.name().unwrap().to_string());
    }
    assert!(names.is_sorted(), "ZIP entries must be sorted");
}

#[test]
fn turns_a_seed_row_into_the_seed_records() {
    let scratch = Scratch::new();
    let blocked = blocked_tmp(&scratch);
    scratch.lexicon_v2();
    pack("transform/seed/input", &scratch.path("seed.zip"));
    let ran = scratch.run_with(
        &["--json", "transform", "--input-zip", "seed.zip", "--output-zip", "out.zip"],
        &[("TMPDIR", blocked.as_str())],
    );
    assert_eq!((ran.code, &ran.json()["mode"]), (0, &json!("seed")), "{}", ran.stderr);
    assert_sorted_deflated(&scratch.path("out.zip"));
    assert_eq!(text(&entries(&scratch.path("out.zip"))), text(&expected("seed")));
}

#[test]
fn runs_a_handler_package_and_builds_the_root_from_its_relationships() {
    let scratch = Scratch::new();
    let blocked = blocked_tmp(&scratch);
    scratch.lexicon_v2();
    pack("transform/v2/input", &scratch.path("prepared.zip"));
    pack("transform/v2/handler", &scratch.path("handler.zip"));
    // `--transform-version 2` is what 1.x required; the package alone is enough now
    for extra in [&["--transform-version", "2"][..], &[]] {
        let mut args = vec![
            "--json",
            "transform",
            "--input-zip",
            "prepared.zip",
            "--transform-zip",
            "handler.zip",
            "--output-zip",
            "out.zip",
        ];
        args.extend(extra);
        let ran = scratch.run_with(&args, &[("TMPDIR", blocked.as_str())]);
        assert_eq!((ran.code, &ran.json()["mode"]), (0, &json!("handler")), "{}", ran.stderr);
        assert_sorted_deflated(&scratch.path("out.zip"));
        assert_eq!(text(&entries(&scratch.path("out.zip"))), text(&expected("v2")));
    }
}

/// Run a handler given as source text against the v2 fixture input; returns the CLI run.
fn handle(scratch: &Scratch, source: &str) -> support::Ran {
    scratch.lexicon_v2();
    pack("transform/v2/input", &scratch.path("prepared.zip"));
    zip_of(&[("handler.js", source)], &scratch.path("handler.zip"));
    scratch.run(&[
        "--json",
        "transform",
        "--input-zip",
        "prepared.zip",
        "--transform-zip",
        "handler.zip",
        "--output-zip",
        "out.zip",
    ])
}

#[test]
fn gives_handlers_cheerio() {
    let scratch = Scratch::new();
    let ran = handle(
        &scratch,
        "import * as cheerio from 'cheerio';\n\
         export async function handler({ readCapture, writeJson }) {\n\
           const $ = cheerio.load(await readCapture('property-detail'));\n\
           await writeJson('property', { property_legal_description_text: $('#legal').text().trim() });\n\
         }\n",
    );
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    let files = entries(&scratch.path("out.zip"));
    let property: serde_json::Value = serde_json::from_slice(&files["data/property.json"]).unwrap();
    assert_eq!(property["property_legal_description_text"], "LOT 1 BLOCK 2 EXAMPLE SUBDIVISION");
    assert!(property.get("request_identifier").is_none());
    assert!(property.get("source_http_request").is_none());
    // no relationship was written, so there is no data-group root
    assert_eq!(files.len(), 1);
}

#[test]
fn preserves_ecmascript_number_formatting_in_handler_write_json() {
    let scratch = Scratch::new();
    let ran = handle(
        &scratch,
        "export async function handler({ writeJson }) {\n\
           await writeJson('property', { whole: 1.0, big: 1e21, small: 0.1e-6 });\n\
         }\n",
    );
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    let raw = String::from_utf8(entries(&scratch.path("out.zip"))["data/property.json"].clone()).unwrap();
    assert!(raw.contains("\"whole\": 1,"), "{raw}");
    assert!(raw.contains("\"big\": 1e+21,"), "{raw}");
    assert!(raw.contains("\"small\": 1e-7"), "{raw}");
}

#[test]
fn keeps_a_handler_inside_its_working_directory() {
    for read in
        ["fs.readFileSync('/etc/hostname', 'utf8')", "fs.readFileSync('../../../../etc/hostname', 'utf8')", "fs.readdirSync('/')"]
    {
        let scratch = Scratch::new();
        let ran = handle(&scratch, &format!("import fs from 'node:fs';\nexport async function handler() {{ {read}; }}\n"));
        assert_eq!(ran.code, 2, "{read}");
        assert!(ran.stderr.contains("EACCES: permission denied"), "{read}: {}", ran.stderr);
    }
}

#[test]
fn stops_a_handler_at_its_time_limit() {
    let scratch = Scratch::new();
    let began = std::time::Instant::now();
    let ran = handle(&scratch, "export const config = { timeoutMs: 1000 };\nexport async function handler() { for (;;) {} }\n");
    assert_eq!(ran.code, 2);
    assert!(ran.stderr.contains("Transform v2 timed out after 1000ms"), "{}", ran.stderr);
    assert!(began.elapsed().as_secs() < 10);
}

#[test]
fn caps_a_handler_time_limit_with_timeout_ms_flag() {
    let scratch = Scratch::new();
    scratch.lexicon_v2();
    pack("transform/v2/input", &scratch.path("prepared.zip"));
    zip_of(
        &[("handler.js", "export const config = { timeoutMs: 300000 };\nexport async function handler() { for (;;) {} }\n")],
        &scratch.path("handler.zip"),
    );
    let run = |ms| {
        scratch.run(&[
            "transform",
            "--input-zip",
            "prepared.zip",
            "--transform-zip",
            "handler.zip",
            "--timeout-ms",
            ms,
            "--output-zip",
            "out.zip",
        ])
    };
    let began = std::time::Instant::now();
    let ran = run("1000");
    assert_eq!(ran.code, 2, "{}", ran.stderr);
    assert!(ran.stderr.contains("Transform v2 timed out after 1000ms"), "{}", ran.stderr);
    assert!(began.elapsed().as_secs() < 10);
    assert!(!scratch.path("out.zip").exists());

    let zero = run("0");
    assert_eq!(zero.code, 2, "{}", zero.stderr);
}

#[cfg(unix)]
#[test]
fn exits_promptly_on_sigterm_without_temp_dir_leaks() {
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    for (label, tail) in [("busy loop", "for (;;) {}"), ("timer sleep", "await new Promise((r) => setTimeout(r, 60000));")] {
        let scratch = Scratch::new();
        scratch.lexicon_v2();
        pack("transform/v2/input", &scratch.path("prepared.zip"));
        let ready = support::http::serve(|_| support::http::ok("ready"));
        let source = format!(
            "import http from 'node:http';\n\
             export async function handler() {{\n\
               await new Promise((r) => http.get('{}/ready', (res) => {{ res.on('data', () => {{}}); res.on('end', r); }}));\n\
               {tail}\n\
             }}\n",
            ready.url
        );
        zip_of(&[("handler.js", &source)], &scratch.path("handler.zip"));
        let tmp = scratch.path("tmp");
        std::fs::create_dir_all(&tmp).unwrap();

        let tmp_str = tmp.to_str().unwrap();
        let child = scratch
            .command(
                &["transform", "--input-zip", "prepared.zip", "--transform-zip", "handler.zip", "--output-zip", "out.zip"],
                &[("TMPDIR", tmp_str), ("ELEPHANT_OFFLINE", "0")],
            )
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let pid = child.id();

        // Wait until the handler signals it is running so we send SIGTERM mid-execution.
        let wait_start = Instant::now();
        while ready.requests().is_empty() {
            assert!(wait_start.elapsed() < Duration::from_secs(5), "{label}: handler never started");
            std::thread::sleep(Duration::from_millis(10));
        }
        std::thread::sleep(Duration::from_millis(50));

        let signaled = Instant::now();
        let sent = Command::new("kill").args(["-TERM", &pid.to_string()]).status().unwrap();
        assert!(sent.success(), "{label}: failed to send SIGTERM");

        let output = child.wait_with_output().unwrap();
        let elapsed = signaled.elapsed();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(elapsed < Duration::from_secs(5), "{label}: exited slowly ({elapsed:?}): {stderr}");
        assert_eq!(output.status.code(), Some(143), "{label}: expected 128 + SIGTERM (143): {stderr}");
        assert!(!stderr.contains("timed out"), "{label}: SIGTERM must not be reported as timeout: {stderr}");
        assert!(!scratch.path("out.zip").exists(), "{label}: output zip should not be written");
        assert_eq!(std::fs::read_dir(&tmp).unwrap().count(), 0, "{label}: created or leaked temp dirs");
    }
}

#[test]
fn rejects_what_a_handler_may_not_write() {
    let entity = "await writeJson('property', {}); await writeJson('address', {});";
    for (body, reason) in [
        ("await writeJson('Property', {});", "Invalid output name \"Property\". Output names must be snake_case stems."),
        ("await writeJson('property', {}); await writeJson('property', {});", "Duplicate output name: property"),
        ("await writeRelationship({ type: 'property_has_address', name: 'r', from: 'property', to: 'address' });", "Unknown relationship source: property"),
        (&format!("{entity} await writeRelationship({{ type: 'no_such', name: 'r', from: 'property', to: 'address' }});"), "Relationship type \"no_such\" is not valid for County"),
        (
            &format!("{entity} for (const name of ['a', 'b']) await writeRelationship({{ type: 'property_has_address', name, from: 'property', to: 'address' }});"),
            "Relationship type \"property_has_address\" only allows one relationship",
        ),
        ("await readCapture('missing');", "Unknown capture: missing"),
    ] {
        let scratch = Scratch::new();
        let ran = handle(&scratch, &format!("export async function handler({{ readCapture, writeJson, writeRelationship }}) {{ {body} }}\n"));
        assert_eq!(ran.code, 2, "{body}");
        assert!(ran.stderr.contains(reason), "{body}: {}", ran.stderr);
    }
    let scratch = Scratch::new();
    let ran = handle(&scratch, "export const config = { timeoutMs: 5 };\nexport async function handler() {}\n");
    assert!(ran.stderr.contains("Transform v2 timeoutMs must be between 1000ms and 600000ms"), "{}", ran.stderr);
    let ran = handle(&scratch, "export const nothing = 1;\n");
    assert!(ran.stderr.contains("Transform v2 package must export a handler function"), "{}", ran.stderr);
}

#[test]
fn fails_a_handler_that_exits_non_zero_or_leaves_a_rejection_unhandled() {
    for (body, reason) in [
        ("console.error('bad page'); process.exit(3);", "bad page"),
        ("Promise.reject(new Error('lost'));", "Unhandled promise rejection: lost"),
        ("throw new Error('inside handler');", "inside handler"),
    ] {
        let scratch = Scratch::new();
        let ran = handle(&scratch, &format!("export async function handler() {{ {body} }}"));
        assert_eq!(ran.code, 2, "{body}");
        assert!(ran.stderr.contains(reason), "{body}: {}", ran.stderr);
        assert!(!scratch.path("out.zip").exists());
    }
}

#[test]
fn refuses_option_combinations_that_make_no_sense() {
    let scratch = Scratch::new();
    pack("transform/seed/input", &scratch.path("seed.zip"));
    for (args, reason) in [
        (vec!["--input-zip", "seed.zip", "--scripts-zip", "seed.zip"], "--scripts-zip"),
        (vec!["--input-zip", "seed.zip", "--transform-version", "2"], "--transform-zip is required for transform v2"),
        (vec!["--input-zip", "seed.zip", "--transform-version", "1"], "--transform-version 1 is not supported"),
        (vec!["--input-zip", "missing.zip"], "input-zip not found: missing.zip"),
        (vec!["--input-zip", "seed.zip", "--data-group", "County"], "--data-group applies to --transform-zip or --state only"),
        (vec!["--input-zip", "seed.zip", "--embed-captures"], "--embed-captures applies to --transform-zip or --state only"),
    ] {
        let mut all = vec!["transform"];
        all.extend(args);
        let ran = scratch.run(&all);
        assert_eq!(ran.code, 2, "{all:?}");
        assert!(ran.stderr.contains(reason), "{all:?}: {}", ran.stderr);
        assert!(!scratch.path("transformed-data.zip").exists(), "{all:?}");
    }
}

/// A source archive contains exactly one file, independent of the capture path.
fn assert_member(bytes: &[u8], name: &str, value: &str) {
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(bytes));
    let mut members = archive.entries().unwrap();
    let mut document = members.next().unwrap().unwrap();
    assert_eq!(document.path().unwrap().to_str(), Some(name));
    assert_eq!(std::io::read_to_string(&mut document).unwrap(), value);
    assert!(members.next().is_none());
}

fn embed(scratch: &Scratch) -> support::Ran {
    zip_of(&[("handler.js", "export async function handler() {}")], &scratch.path("handler.zip"));
    scratch.run(&[
        "transform",
        "--input-zip",
        "input.zip",
        "--transform-zip",
        "handler.zip",
        "--embed-captures",
        "--output-zip",
        "out.zip",
    ])
}

#[test]
fn stages_a_distinct_archive_for_each_capture_even_when_their_stems_collide() {
    let scratch = Scratch::new();
    scratch.lexicon_source_document();
    let manifest = json!({"sourceUrl":"https://assessor.example.com/property", "captures":[
        {"name":"tax-detail", "path":"one.json"},
        {"name":"tax_detail", "path":"two.json"}
    ]});
    zip_of(&[("captures.json", &manifest.to_string()), ("one.json", "1"), ("two.json", "2")], &scratch.path("input.zip"));
    let ran = embed(&scratch);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    let files = entries(&scratch.path("out.zip"));
    for (stem, name, value) in
        [("source_document_tax_detail", "tax-detail", "1"), ("source_document_tax_detail_2", "tax_detail", "2")]
    {
        let doc: serde_json::Value = serde_json::from_slice(&files[&format!("data/{stem}.json")]).unwrap();
        assert_eq!(doc["name"], name);
        assert_eq!(doc["content_encoding"], "tar.gz");
        assert_eq!(doc["content"], json!({"/":format!("./{stem}.tar.gz")}));
        let bytes = &files[&format!("data/{stem}.tar.gz")];
        assert_member(bytes, "document.json", value);
    }
}

#[test]
fn transform_v2_embed_captures_stages_and_autolinks_source_document() {
    let scratch = Scratch::new();
    let blocked = blocked_tmp(&scratch);
    scratch.lexicon_source_document();
    pack("transform/v2/input", &scratch.path("input.zip"));
    pack("transform/v2/handler", &scratch.path("handler.zip"));

    let ran = scratch.run_with(
        &[
            "--json",
            "transform",
            "--input-zip",
            "input.zip",
            "--transform-zip",
            "handler.zip",
            "--data-group",
            "County",
            "--embed-captures",
            "--output-zip",
            "out.zip",
        ],
        &[("TMPDIR", blocked.as_str())],
    );
    assert_eq!(ran.code, 0, "stderr: {}\nstdout: {}", ran.stderr, ran.stdout);

    assert_sorted_deflated(&scratch.path("out.zip"));
    let files = entries(&scratch.path("out.zip"));
    assert!(
        files.contains_key("data/source_document_property_detail.json"),
        "missing embedded source_document: {:?}",
        files.keys().collect::<Vec<_>>()
    );
    assert!(files.contains_key("data/source_document_property_detail.tar.gz"));
    assert!(files.contains_key("data/work_ledger_1.json"));
    let doc: serde_json::Value = serde_json::from_slice(&files["data/source_document_property_detail.json"]).unwrap();
    assert_eq!(doc["name"], "property-detail");
    assert_eq!(doc["scope"], "individual");
    assert_eq!(doc["content_type"], "text/html");
    assert_eq!(doc["content_encoding"], "tar.gz");
    assert_eq!(doc["content"], json!({"/":"./source_document_property_detail.tar.gz"}));

    // Validate the transformed ZIP against the updated lexicon schema cache
    let validated = scratch.run(&["--json", "validate", "out.zip", "--output-csv", "errors.csv"]);
    assert_eq!(validated.code, 0, "{}", scratch.text("errors.csv"));
}

#[test]
fn links_each_capture_once_to_its_own_request_even_for_a_large_pdf() {
    let scratch = Scratch::new();
    scratch.lexicon_source_document();
    scratch.copy("transform/v2/input", "input");
    let detail = json!({"method":"GET", "url":"https://assessor.example.com/property"});
    let deed = json!({"method":"POST", "url":"https://recorder.example.com/deed",
        "headers":{"content-type":"application/json"}, "json":{"instrument":"456"}});
    let manifest = json!({"version":2,"captures":[
        {"name":"property-detail","path":"captures/property-detail.html","request":detail},
        {"name":"deed","path":"captures/deed.pdf","request":deed}
    ]});
    std::fs::write(scratch.path("input/captures.json"), manifest.to_string()).unwrap();
    std::fs::write(scratch.path("input/captures/deed.pdf"), vec![0xff; 512 * 1024 + 1]).unwrap();
    support::zip_dir(&scratch.path("input"), &scratch.path("input.zip"));
    pack("transform/v2/handler", &scratch.path("handler.zip"));
    let ran = scratch.run(&[
        "--json",
        "transform",
        "--input-zip",
        "input.zip",
        "--transform-zip",
        "handler.zip",
        "--data-group",
        "County",
        "--embed-captures",
        "--output-zip",
        "out.zip",
    ]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    let files = entries(&scratch.path("out.zip"));
    let load = |link: &serde_json::Value| -> serde_json::Value {
        serde_json::from_slice(&files[&link["/"].as_str().unwrap().replacen("./", "data/", 1)]).unwrap()
    };
    let county = files
        .iter()
        .filter(|(name, _)| name.ends_with(".json"))
        .map(|(_, bytes)| serde_json::from_slice::<serde_json::Value>(bytes).unwrap())
        .find(|doc| doc["label"] == "County")
        .unwrap();
    let links = county["relationships"]["source_http_request_has_source_document"].as_array().unwrap();
    let mut actual = Vec::new();
    for link in links {
        let edge = load(link);
        actual.push((load(&edge["to"])["name"].as_str().unwrap().to_owned(), load(&edge["from"])));
    }
    actual.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(actual, [("deed".into(), deed), ("property-detail".into(), detail)]);
    let checked = scratch.run(&["--json", "validate", "out.zip", "--output-csv", "errors.csv"]);
    assert_eq!(checked.code, 0, "{}", scratch.text("errors.csv"));
}

#[test]
fn archives_each_capture_format_with_a_fixed_member_name() {
    let scratch = Scratch::new();
    scratch.lexicon_source_document();
    let sources = [
        ("deed.pdf", "document.pdf"),
        ("receipt.json", "receipt.json"),
        ("parcel-detail.json", "document.json"),
        ("detail.htm", "document.html"),
        ("rows.csv", "document.csv"),
        ("rows.tsv", "document.tsv"),
        ("records.xml", "document.xml"),
        ("notes.txt", "document.txt"),
    ];
    let mut input: Vec<_> = sources.iter().map(|(name, _)| (*name, *name)).collect();
    let captures: Vec<_> = sources.iter().map(|(name, _)| json!({"name":name,"path":name})).collect();
    let manifest = json!({"sourceUrl":"https://example.com","captures":captures}).to_string();
    input.push(("captures.json", &manifest));
    zip_of(&input, &scratch.path("input.zip"));
    let run = || {
        let ran = embed(&scratch);
        assert_eq!(ran.code, 0, "{}", ran.stderr);
        entries(&scratch.path("out.zip"))
    };
    let files = run();
    assert_eq!(files, run());
    for (name, member) in sources {
        let path = format!("data/source_document_{}.tar.gz", name.replace(['.', '-'], "_"));
        let bytes = files.get(&path).unwrap_or_else(|| panic!("missing {path}"));
        assert_member(bytes, member, name);
    }
}

#[test]
fn an_empty_capture_produces_no_archive_or_output_zip() {
    let scratch = Scratch::new();
    scratch.lexicon_source_document();
    let manifest = r#"{"captures":[{"name":"empty.txt","path":"empty.txt"}]}"#;
    zip_of(&[("empty.txt", ""), ("captures.json", manifest)], &scratch.path("input.zip"));
    let ran = embed(&scratch);
    assert_eq!(ran.code, 2);
    assert!(ran.stderr.contains("empty.txt") && ran.stderr.contains("is empty"), "{}", ran.stderr);
    assert!(!scratch.path("out.zip").exists());
}

#[test]
fn rejects_inline_sources_written_directly_by_a_handler() {
    let scratch = Scratch::new();
    let ran = handle(
        &scratch,
        r#"
        export async function handler({writeJson}) {
            await writeJson('detail', {scope:'individual',name:'detail',content_type:'text/html',
                                        content_encoding:'identity',content:'<p>Old format</p>'});
        }"#,
    );
    assert_eq!(ran.code, 2, "{}", ran.stdout);
    assert!(ran.stderr.contains("tar.gz"), "{}", ran.stderr);
    assert!(!scratch.path("out.zip").exists());
}

#[test]
fn guards_in_memory_zip_unpacking_against_traversal_conflicts_and_entry_floods() {
    use std::io::Write;

    let scratch = Scratch::new();
    scratch.lexicon_v2();

    // 1. Traversal, POSIX/Windows absolute, and drive-qualified entries are ignored and invisible in VFS
    let manifest = r#"{"version":2,"captures":[{"name":"doc","path":"captures/doc.txt"}]}"#;
    zip_of(
        &[
            ("../escape.txt", "bad"),
            ("/abs.txt", "bad"),
            ("\\win.txt", "bad"),
            ("C:/drive.txt", "bad"),
            ("C:\\drive2.txt", "bad"),
            ("./C:nested.txt", "bad"),
            ("captures.json", manifest),
            ("captures/doc.txt", "safe"),
        ],
        &scratch.path("traversal-input.zip"),
    );
    let handler = r#"
import fs from 'node:fs';
export async function handler({ readCapture, writeJson }) {
  const value = await readCapture('doc');
  await writeJson('property', {
    value,
    escape_in_root: fs.existsSync('../escape.txt'),
    escape_in_input: fs.existsSync('../input/escape.txt'),
    outside_in_root: fs.existsSync('../outside.js'),
    abs_in_root: fs.existsSync('../abs.txt'),
    abs_in_input: fs.existsSync('../input/abs.txt'),
    win_in_input: fs.existsSync('../input/win.txt'),
    drive_in_input: fs.existsSync('../input/drive.txt'),
    drive2_in_input: fs.existsSync('../input/drive2.txt'),
    nested_drive_in_input: fs.existsSync('../input/nested.txt'),
  });
}
"#;
    zip_of(&[("../outside.js", "bad"), ("handler.js", handler)], &scratch.path("traversal-handler.zip"));
    let run = |input: &str, output: &str| {
        scratch.run(&[
            "--json",
            "transform",
            "--input-zip",
            input,
            "--transform-zip",
            "traversal-handler.zip",
            "--output-zip",
            output,
        ])
    };
    let ran = run("traversal-input.zip", "safe.zip");
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    let prop: serde_json::Value = serde_json::from_slice(&entries(&scratch.path("safe.zip"))["data/property.json"]).unwrap();
    assert_eq!(
        prop,
        json!({
            "value": "safe",
            "escape_in_root": false,
            "escape_in_input": false,
            "outside_in_root": false,
            "abs_in_root": false,
            "abs_in_input": false,
            "win_in_input": false,
            "drive_in_input": false,
            "drive2_in_input": false,
            "nested_drive_in_input": false,
        })
    );

    // 2. Empty, truncated, and trailing-garbage ZIPs exit 2 with valid JSON and preserve existing output
    let sentinel = b"keep-sentinel";
    std::fs::write(scratch.path("sentinel.zip"), sentinel).unwrap();
    for (name, bytes) in [("empty.zip", &b""[..]), ("truncated.zip", &b"PK\x03\x04short"[..])] {
        std::fs::write(scratch.path(name), bytes).unwrap();
        let bad = run(name, "sentinel.zip");
        assert_eq!(bad.code, 2, "{name}: {}\n{}", bad.stdout, bad.stderr);
        assert!(bad.json()["error"].is_string(), "{name}: {}", bad.stdout);
        assert_eq!(std::fs::read(scratch.path("sentinel.zip")).unwrap(), sentinel);
    }
    let mut trailing = std::fs::read(scratch.path("traversal-input.zip")).unwrap();
    trailing.extend_from_slice(b"trailing-garbage");
    std::fs::write(scratch.path("trailing.zip"), trailing).unwrap();
    let bad_trailing = run("trailing.zip", "sentinel.zip");
    assert_eq!(bad_trailing.code, 2, "{}", bad_trailing.stdout);
    assert!(bad_trailing.json()["error"].is_string());
    assert_eq!(std::fs::read(scratch.path("sentinel.zip")).unwrap(), sentinel);

    // 3. Conflicting file and directory entry fails cleanly without producing output
    zip_of(
        &[("captures.json", manifest), ("captures/doc.txt", "a"), ("captures/doc.txt/nested", "b")],
        &scratch.path("conflict.zip"),
    );
    let conflict = run("conflict.zip", "conflict-out.zip");
    assert_eq!(conflict.code, 2, "{}", conflict.stdout);
    assert!(!scratch.path("conflict-out.zip").exists());

    // 4. Pre-index ZIP64 guard rejects entry floods BEFORE ZipArchive::new decodes directory headers
    // (no actual central-directory records exist; if ZipArchive::new ran first it would report invalid ZIP)
    let mut z64_flood = Vec::new();
    let z64_off = 0u64;
    z64_flood.extend_from_slice(&[0x50, 0x4b, 0x06, 0x06]); // ZIP64 EOCD signature
    z64_flood.extend_from_slice(&44u64.to_le_bytes()); // size of remaining record
    z64_flood.extend_from_slice(&[0u8; 12]); // versions + disk numbers
    z64_flood.extend_from_slice(&65_537u64.to_le_bytes()); // entries on disk
    z64_flood.extend_from_slice(&65_537u64.to_le_bytes()); // total entries (> MAX_ZIP_ENTRIES)
    z64_flood.extend_from_slice(&(65_537u64 * 46).to_le_bytes()); // cd_size
    z64_flood.extend_from_slice(&0u64.to_le_bytes()); // cd_offset
    assert_eq!(z64_flood.len(), 56);
    z64_flood.extend_from_slice(&[0x50, 0x4b, 0x06, 0x07]); // ZIP64 EOCD locator
    z64_flood.extend_from_slice(&0u32.to_le_bytes());
    z64_flood.extend_from_slice(&z64_off.to_le_bytes());
    z64_flood.extend_from_slice(&1u32.to_le_bytes());
    z64_flood.extend_from_slice(&[0x50, 0x4b, 0x05, 0x06]); // EOCD with ZIP64 sentinels
    z64_flood.extend_from_slice(&[0u8; 4]);
    z64_flood.extend_from_slice(&0xFFFFu16.to_le_bytes());
    z64_flood.extend_from_slice(&0xFFFFu16.to_le_bytes());
    z64_flood.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
    z64_flood.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
    z64_flood.extend_from_slice(&0u16.to_le_bytes());
    std::fs::write(scratch.path("z64-flood.zip"), z64_flood).unwrap();
    let pre_flooded = run("z64-flood.zip", "z64-flood-out.zip");
    assert_eq!(pre_flooded.code, 2, "{}", pre_flooded.stdout);
    assert!(pre_flooded.stderr.contains("exceeds 65536 entries"), "{}", pre_flooded.stderr);
    assert!(!scratch.path("z64-flood-out.zip").exists());

    // 5. Exact entry-count boundaries: 65,535 (ZIP32) and 65,536 (ZIP64) succeed; 65,537 fails.
    // Also check ZIP64 oversized extensible sector and conflicting EOCD candidates fail closed.
    let write_many = |name: &str, total: u32| {
        let path = scratch.path(name);
        let file = std::fs::File::create(&path).unwrap();
        let mut writer = zip::ZipWriter::new(std::io::BufWriter::new(file));
        let opts = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
        writer.start_file("captures.json", opts).unwrap();
        writer.write_all(manifest.as_bytes()).unwrap();
        writer.start_file("captures/doc.txt", opts).unwrap();
        writer.write_all(b"safe").unwrap();
        for i in 0..total - 2 {
            writer.start_file(format!("e{i}"), opts).unwrap();
        }
        writer.finish().unwrap();
    };
    for (zip_name, count, out_name) in [("max-zip32.zip", 65_535, "max32-out.zip"), ("max-zip64.zip", 65_536, "max64-out.zip")] {
        write_many(zip_name, count);
        let ok = run(zip_name, out_name);
        assert_eq!(ok.code, 0, "{zip_name} ({count} entries) must succeed: {}", ok.stderr);
    }
    write_many("flood.zip", 65_537);
    let flooded = run("flood.zip", "flood-out.zip");
    assert_eq!(flooded.code, 2, "{}", flooded.stdout);
    assert!(flooded.stderr.contains("exceeds"), "{}", flooded.stderr);
    assert!(!scratch.path("flood-out.zip").exists());

    // Conflicting EOCD candidates (valid archive + appended fake exact-end EOCD pointing at non-CD bytes)
    let mut conflicting_eocd = std::fs::read(scratch.path("traversal-input.zip")).unwrap();
    let cd_off = 0u32;
    let fake_cd_size = conflicting_eocd.len() as u32;
    conflicting_eocd.extend_from_slice(&[0x50, 0x4b, 0x05, 0x06]);
    conflicting_eocd.extend_from_slice(&[0u8; 4]);
    conflicting_eocd.extend_from_slice(&1u16.to_le_bytes());
    conflicting_eocd.extend_from_slice(&1u16.to_le_bytes());
    conflicting_eocd.extend_from_slice(&fake_cd_size.to_le_bytes());
    conflicting_eocd.extend_from_slice(&cd_off.to_le_bytes());
    conflicting_eocd.extend_from_slice(&0u16.to_le_bytes());
    std::fs::write(scratch.path("conflicting-eocd.zip"), conflicting_eocd).unwrap();
    let bad_eocd = run("conflicting-eocd.zip", "bad-eocd-out.zip");
    assert_eq!(bad_eocd.code, 2, "{}", bad_eocd.stdout);
    assert!(!scratch.path("bad-eocd-out.zip").exists());

    // Multi-disk EOCD metadata on an otherwise valid ZIP must fail closed (never fall back to an earlier EOCD)
    let mut bad_disk = std::fs::read(scratch.path("traversal-input.zip")).unwrap();
    let eocd_at = bad_disk.windows(4).rposition(|w| w == [0x50, 0x4b, 0x05, 0x06]).unwrap();
    bad_disk[eocd_at + 4..eocd_at + 6].copy_from_slice(&1u16.to_le_bytes());
    std::fs::write(scratch.path("bad-disk.zip"), bad_disk).unwrap();
    let bad_disk_run = run("bad-disk.zip", "bad-disk-out.zip");
    assert_eq!(bad_disk_run.code, 2, "{}", bad_disk_run.stdout);
    assert!(bad_disk_run.stderr.contains("multi-disk"), "{}", bad_disk_run.stderr);
    assert!(!scratch.path("bad-disk-out.zip").exists());

    // ZIP64 oversized extensible data sector (> 64 KiB) rejected before ZipArchive::new
    let mut z64_ext = Vec::new();
    let ext_len = 65 * 1024u64;
    z64_ext.extend_from_slice(&[0x50, 0x4b, 0x06, 0x06]);
    z64_ext.extend_from_slice(&(44 + ext_len).to_le_bytes());
    z64_ext.extend_from_slice(&[0u8; 44]);
    z64_ext.resize(56 + ext_len as usize, 0);
    z64_ext.extend_from_slice(&[0x50, 0x4b, 0x06, 0x07]);
    z64_ext.extend_from_slice(&0u32.to_le_bytes());
    z64_ext.extend_from_slice(&0u64.to_le_bytes());
    z64_ext.extend_from_slice(&1u32.to_le_bytes());
    z64_ext.extend_from_slice(&[0x50, 0x4b, 0x05, 0x06]);
    z64_ext.extend_from_slice(&[0u8; 4]);
    z64_ext.extend_from_slice(&0xFFFFu16.to_le_bytes());
    z64_ext.extend_from_slice(&0xFFFFu16.to_le_bytes());
    z64_ext.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
    z64_ext.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
    z64_ext.extend_from_slice(&0u16.to_le_bytes());
    std::fs::write(scratch.path("z64-ext.zip"), z64_ext).unwrap();
    let bad_z64_ext = run("z64-ext.zip", "z64-ext-out.zip");
    assert_eq!(bad_z64_ext.code, 2, "{}", bad_z64_ext.stdout);
    assert!(bad_z64_ext.stderr.contains("record size"), "{}", bad_z64_ext.stderr);
    assert!(!scratch.path("z64-ext-out.zip").exists());

    // 6. Duplicate raw and duplicate normalized ZIP entry names are rejected cleanly
    let dup_path = scratch.path("dup.zip");
    zip_of(&[("captures.json", manifest), ("captures/doc1.txt", "one"), ("captures/doc2.txt", "two")], &dup_path);
    let mut raw = std::fs::read(&dup_path).unwrap();
    for pos in 0..raw.len().saturating_sub(17) {
        if &raw[pos..pos + 17] == b"captures/doc2.txt" {
            raw[pos..pos + 17].copy_from_slice(b"captures/doc1.txt");
        }
    }
    std::fs::write(&dup_path, raw).unwrap();
    let dup = run("dup.zip", "dup-out.zip");
    assert_eq!(dup.code, 2, "{}", dup.stdout);
    assert!(dup.stderr.contains("duplicate"), "{}", dup.stderr);
    assert!(!scratch.path("dup-out.zip").exists());

    zip_of(
        &[("captures.json", manifest), ("captures/doc.txt", "one"), ("./captures/doc.txt", "two")],
        &scratch.path("dup-norm.zip"),
    );
    let dup_norm = run("dup-norm.zip", "dup-norm-out.zip");
    assert_eq!(dup_norm.code, 2, "{}", dup_norm.stdout);
    assert!(dup_norm.stderr.contains("duplicate"), "{}", dup_norm.stderr);
    assert!(!scratch.path("dup-norm-out.zip").exists());

    // 7. Capture paths ending with '/' or '/.' are rejected cleanly
    for bad_path in ["captures/doc.txt/", "captures/doc.txt/."] {
        let bad_manifest = json!({"version":2,"captures":[{"name":"doc","path":bad_path}]}).to_string();
        zip_of(&[("captures.json", &bad_manifest), ("captures/doc.txt", "safe")], &scratch.path("bad-cap.zip"));
        let bad = run("bad-cap.zip", "bad-cap-out.zip");
        assert_eq!(bad.code, 2, "{bad_path}: {}", bad.stdout);
        assert!(bad.stderr.contains("Invalid capture path"), "{bad_path}: {}", bad.stderr);
        assert!(!scratch.path("bad-cap-out.zip").exists());
    }
}

#[test]
fn supports_multifile_cjs_and_esm_handlers_and_direct_vfs_operations_without_temp_files() {
    let scratch = Scratch::new();
    scratch.lexicon_v2();
    pack("transform/v2/input", &scratch.path("prepared.zip"));
    let blocked = blocked_tmp(&scratch);
    let env_blocked = [("TMPDIR", blocked.as_str())];

    // Multi-file CommonJS handler package (require relative module, folder index, JSON, and direct fs reads/writes)
    zip_of(
        &[
            ("config.json", r#"{"tag":"cjs-ok"}"#),
            ("lib/index.js", "exports.suffix = () => '-idx';\n"),
            ("lib/helper.js", "exports.label = (s) => s.trim().toUpperCase();\n"),
            (
                "handler.js",
                r#"
const fs = require('fs');
const fsp = require('fs/promises');
const cfg = require('./config.json');
const lib = require('./lib');
const { label } = require('./lib/helper');
const errCode = (fn) => { try { fn(); return null; } catch (e) { return e.code; } };
const asyncErrCode = async (fn) => { try { await fn(); return null; } catch (e) { return e.code; } };
const pause = (ms) => new Promise((r) => setTimeout(r, ms));
exports.handler = async ({ readCapture, writeJson }) => {
  const manifest = JSON.parse(fs.readFileSync('../input/captures.json', 'utf8'));
  fs.mkdirSync('scratch/nested', { recursive: true });
  const dirBefore = fs.statSync('scratch/nested').mtimeMs;
  await pause(5);
  fs.writeFileSync('scratch/nested/note.txt', 'hello');
  const dirAfterCreate = fs.statSync('scratch/nested').mtimeMs;
  await pause(5);
  fs.writeFileSync('scratch/nested/note.txt', 'hello');
  const dirAfterOverwrite = fs.statSync('scratch/nested').mtimeMs;
  const st = fs.statSync('scratch/nested/note.txt');
  const note = fs.readFileSync('scratch/nested/note.txt', 'utf8');
  // POSIX ENOTDIR when traversing through a regular file (including force rm)
  const enotdir = [
    errCode(() => fs.readFileSync('scratch/nested/note.txt/child', 'utf8')),
    errCode(() => fs.statSync('scratch/nested/note.txt/child')),
    errCode(() => fs.readdirSync('scratch/nested/note.txt/child')),
    errCode(() => fs.writeFileSync('scratch/nested/note.txt/child', 'x')),
    errCode(() => fs.rmSync('scratch/nested/note.txt/child', { force: true })),
  ];
  // Embedded NUL bytes rejected consistently across sync and promise fs APIs
  const nul_codes = [
    errCode(() => fs.writeFileSync('bad\0name', 'x')),
    errCode(() => fs.readFileSync('bad\0name', 'utf8')),
    errCode(() => fs.statSync('bad\0name')),
    errCode(() => fs.mkdirSync('bad\0dir')),
    errCode(() => fs.readdirSync('bad\0dir')),
    errCode(() => fs.rmSync('bad\0name', { force: true })),
    await asyncErrCode(() => fsp.writeFile('bad\0name', 'x')),
    await asyncErrCode(() => fsp.readFile('bad\0name', 'utf8')),
  ];
  // Case-sensitive lookups: ./lib/Helper and ../DATA must not alias ./lib/helper.js or ../data
  const case_sensitive = [
    errCode(() => require('./lib/Helper')),
    fs.existsSync('../DATA'),
  ];
  // Deep path nesting and >4096-byte paths rejected consistently across sync and promise fs APIs
  const deep = Array.from({ length: 70 }, (_, i) => `d${i}`).join('/');
  const longPath = 'a'.repeat(4100);
  const path_limit_codes = [
    errCode(() => fs.mkdirSync(deep, { recursive: true })),
    errCode(() => fs.writeFileSync(longPath, 'x')),
    errCode(() => fs.readFileSync(longPath, 'utf8')),
    errCode(() => fs.statSync(longPath)),
    errCode(() => fs.readdirSync(deep)),
    errCode(() => fs.rmSync(longPath, { force: true })),
    await asyncErrCode(() => fsp.readFile(longPath, 'utf8')),
  ];
  const dir_size = fs.statSync('scratch').size;
  await pause(5);
  fs.unlinkSync('scratch/nested/note.txt');
  const dirAfterUnlink = fs.statSync('scratch/nested').mtimeMs;
  fs.rmSync('scratch', { recursive: true });
  const raw = await readCapture('property-detail');
  await writeJson('property', {
    tag: cfg.tag + lib.suffix(),
    note,
    dir_size,
    mtime_positive: st.mtimeMs > 0,
    dir_mtime_create: dirAfterCreate > dirBefore,
    dir_mtime_overwrite_unchanged: dirAfterOverwrite === dirAfterCreate,
    dir_mtime_unlink: dirAfterUnlink > dirAfterOverwrite,
    enotdir,
    nul_codes,
    case_sensitive,
    path_limit_codes,
    captures: manifest.captures.length,
    len: label(raw).length,
  });
};
"#,
            ),
        ],
        &scratch.path("cjs-handler.zip"),
    );
    let cjs = scratch.run_with(
        &["transform", "--input-zip", "prepared.zip", "--transform-zip", "cjs-handler.zip", "--output-zip", "cjs-out.zip"],
        &env_blocked,
    );
    assert_eq!(cjs.code, 0, "{}", cjs.stderr);
    let cjs_prop: serde_json::Value =
        serde_json::from_slice(&entries(&scratch.path("cjs-out.zip"))["data/property.json"]).unwrap();
    assert_eq!(cjs_prop["tag"], "cjs-ok-idx");
    assert_eq!(cjs_prop["note"], "hello");
    assert_eq!(cjs_prop["dir_size"], 0);
    assert_eq!(cjs_prop["mtime_positive"], true);
    assert_eq!(cjs_prop["dir_mtime_create"], true);
    assert_eq!(cjs_prop["dir_mtime_overwrite_unchanged"], true);
    assert_eq!(cjs_prop["dir_mtime_unlink"], true);
    assert_eq!(cjs_prop["enotdir"], json!(["ENOTDIR", "ENOTDIR", "ENOTDIR", "ENOTDIR", "ENOTDIR"]));
    assert_eq!(cjs_prop["nul_codes"], json!(["EINVAL", "EINVAL", "EINVAL", "EINVAL", "EINVAL", "EINVAL", "EINVAL", "EINVAL"]));
    assert_eq!(cjs_prop["case_sensitive"], json!(["MODULE_NOT_FOUND", false]));
    assert_eq!(cjs_prop["path_limit_codes"], json!(["EINVAL", "EINVAL", "EINVAL", "EINVAL", "EINVAL", "EINVAL", "EINVAL"]));
    assert_eq!(cjs_prop["captures"], 1);

    // Multi-file ESM handler package (import relative .js and folder index)
    zip_of(
        &[
            ("lib/index.js", "export const part = 'esm';\n"),
            ("lib/fmt.js", "export const join = (a, b) => `${a}:${b}`;\n"),
            (
                "handler.js",
                r#"
import { part } from './lib';
import { join } from './lib/fmt';
export async function handler({ writeJson }) {
  await writeJson('property', { mode: join(part, 'ok') });
}
"#,
            ),
        ],
        &scratch.path("esm-handler.zip"),
    );
    let esm = scratch.run_with(
        &["transform", "--input-zip", "prepared.zip", "--transform-zip", "esm-handler.zip", "--output-zip", "esm-out.zip"],
        &env_blocked,
    );
    assert_eq!(esm.code, 0, "{}", esm.stderr);
    let esm_prop: serde_json::Value =
        serde_json::from_slice(&entries(&scratch.path("esm-out.zip"))["data/property.json"]).unwrap();
    assert_eq!(esm_prop, json!({ "mode": "esm:ok" }));
}

#[cfg(unix)]
#[test]
fn output_symlink_stays_intact_preserves_target_permissions_and_rejects_readonly_target() {
    use std::os::unix::fs::PermissionsExt;

    let scratch = Scratch::new();
    scratch.lexicon_v2();
    pack("transform/seed/input", &scratch.path("seed.zip"));
    let target = scratch.path("target.zip");
    std::fs::write(&target, b"old").unwrap();
    // 0o664 tests preserving group-write bits even under a 0022 umask.
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o664)).unwrap();
    let link = scratch.path("link.zip");
    std::os::unix::fs::symlink(&target, &link).unwrap();

    let ran = scratch.run(&["transform", "--input-zip", "seed.zip", "--output-zip", "link.zip"]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert!(link.symlink_metadata().unwrap().file_type().is_symlink(), "output symlink was replaced");
    assert_eq!(target.metadata().unwrap().permissions().mode() & 0o777, 0o664);
    assert_eq!(text(&entries(&target)), text(&expected("seed")));

    // Read-only existing output must fail cleanly without overwriting (for non-root users).
    let ro = scratch.path("readonly.zip");
    std::fs::write(&ro, b"protected").unwrap();
    std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o444)).unwrap();
    if std::fs::OpenOptions::new().write(true).open(&ro).is_err() {
        let refused = scratch.run(&["transform", "--input-zip", "seed.zip", "--output-zip", "readonly.zip"]);
        assert_eq!(refused.code, 2, "{}", refused.stdout);
        assert_eq!(std::fs::read(&ro).unwrap(), b"protected");
    }
    let _ = std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o644));
}

#[test]
fn validates_transformed_output_in_memory_without_temp_files_or_csv() {
    let scratch = Scratch::new();
    let blocked = blocked_tmp(&scratch);
    scratch.lexicon_source_document();
    pack("transform/v2/input", &scratch.path("input.zip"));
    pack("transform/v2/handler", &scratch.path("handler.zip"));

    // Baseline without --validate: no "validation" field in JSON.
    let baseline = scratch.run_with(
        &[
            "--json",
            "transform",
            "--input-zip",
            "input.zip",
            "--transform-zip",
            "handler.zip",
            "--data-group",
            "County",
            "--embed-captures",
            "--output-zip",
            "baseline.zip",
        ],
        &[("TMPDIR", blocked.as_str())],
    );
    assert_eq!(baseline.code, 0, "{}", baseline.stderr);
    assert!(baseline.json().get("validation").is_none(), "baseline should omit validation: {}", baseline.stdout);

    // Combined transform --validate with --json: validates in memory with blocked TMPDIR, writes no CSV.
    let combined = scratch.run_with(
        &[
            "--json",
            "transform",
            "--input-zip",
            "input.zip",
            "--transform-zip",
            "handler.zip",
            "--data-group",
            "County",
            "--embed-captures",
            "--validate",
            "--output-zip",
            "combined.zip",
        ],
        &[("TMPDIR", blocked.as_str())],
    );
    assert_eq!(combined.code, 0, "stderr: {}\nstdout: {}", combined.stderr, combined.stdout);
    let report = combined.json();
    assert_eq!(report["command"], "transform");
    assert_eq!(report["mode"], "handler");
    assert_eq!(report["output_zip"], "combined.zip");
    assert_eq!(report["files"], baseline.json()["files"]);
    assert_eq!(
        report["validation"],
        json!({
            "valid": true,
            "data_groups": 1,
            "error_count": 0,
            "errors": [],
        })
    );
    assert_eq!(entries(&scratch.path("combined.zip")), entries(&scratch.path("baseline.zip")));
    assert_sorted_deflated(&scratch.path("combined.zip"));

    // Text mode also reports validation passed.
    let text_run = scratch.run_with(
        &[
            "transform",
            "--input-zip",
            "input.zip",
            "--transform-zip",
            "handler.zip",
            "--data-group",
            "County",
            "--embed-captures",
            "--validate",
            "--output-zip",
            "combined-text.zip",
        ],
        &[("TMPDIR", blocked.as_str())],
    );
    assert_eq!(text_run.code, 0, "{}", text_run.stderr);
    assert!(text_run.stdout.contains("Validation:     passed (1 data group)"), "{}", text_run.stdout);

    // Zero CSV files written anywhere in scratch dir.
    let csvs: Vec<_> = std::fs::read_dir(&scratch.0)
        .unwrap()
        .flatten()
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "csv"))
        .collect();
    assert!(csvs.is_empty(), "unexpected CSV files created: {csvs:?}");
}

#[test]
fn transform_validate_matches_standalone_validate_for_invalid_outputs_and_preserves_existing_zip() {
    let scratch = Scratch::new();
    let blocked = blocked_tmp(&scratch);
    scratch.lexicon_source_document();
    pack("transform/v2/input", &scratch.path("input.zip"));

    let cases: &[(&str, &str)] = &[
        (
            "bad-enum",
            r#"
            export async function handler({ input, writeJson, writeRelationship }) {
                await writeJson('property', { parcel_identifier: input.parcel.parcel_identifier, property_type: 'NotAType' });
                await writeJson('address', input.address);
                await writeRelationship({ type: 'property_has_address', name: 'rel_addr', from: 'property', to: 'address' });
            }
            "#,
        ),
        (
            "orphan-file",
            r#"
            export async function handler({ input, writeJson, writeRelationship }) {
                await writeJson('property', { parcel_identifier: input.parcel.parcel_identifier, property_type: 'SingleFamily', property_legal_description_text: null });
                await writeJson('address', input.address);
                await writeJson('orphan', { note: 'unlinked' });
                await writeRelationship({ type: 'property_has_address', name: 'rel_addr', from: 'property', to: 'address' });
            }
            "#,
        ),
        (
            "missing-link",
            r#"
            import fs from 'node:fs';
            export async function handler({ input, writeJson, writeRelationship }) {
                await writeJson('property', { parcel_identifier: input.parcel.parcel_identifier, property_type: 'SingleFamily', property_legal_description_text: null });
                await writeJson('address', input.address);
                await writeRelationship({ type: 'property_has_address', name: 'rel_addr', from: 'property', to: 'address' });
                fs.unlinkSync('../data/address.json');
            }
            "#,
        ),
        (
            "corrupt-archive",
            r#"
            import fs from 'node:fs';
            export async function handler({ input, writeJson, writeRelationship }) {
                await writeJson('property', { parcel_identifier: input.parcel.parcel_identifier, property_type: 'SingleFamily', property_legal_description_text: null });
                await writeJson('source_http_request', input.source_http_request);
                await writeJson('source_document', {
                    name: 'detail',
                    scope: 'individual',
                    content_type: 'text/html',
                    content_encoding: 'tar.gz',
                    content: { '/': './detail.tar.gz' },
                });
                fs.writeFileSync('../data/detail.tar.gz', 'not-valid-gzip');
                await writeRelationship({ type: 'property_has_source_http_request', name: 'rel_req', from: 'property', to: 'source_http_request' });
                await writeRelationship({ type: 'source_http_request_has_source_document', name: 'rel_doc', from: 'source_http_request', to: 'source_document' });
            }
            "#,
        ),
        (
            "nested-and-hidden",
            r#"
            import fs from 'node:fs';
            export async function handler({ input, writeJson, writeRelationship }) {
                await writeJson('property', { parcel_identifier: input.parcel.parcel_identifier, property_type: 'SingleFamily', property_legal_description_text: null });
                await writeJson('address', input.address);
                await writeRelationship({ type: 'property_has_address', name: 'rel_addr', from: 'property', to: 'address' });
                fs.mkdirSync('../data/sub', { recursive: true });
                fs.writeFileSync('../data/sub/nested.json', JSON.stringify(input.address));
                fs.writeFileSync('../data/.hidden.json', '{"ignored":true}');
                fs.writeFileSync('../data/rel_addr.json', JSON.stringify({ from: { '/': './property.json' }, to: { '/': './sub/nested.json' } }));
            }
            "#,
        ),
    ];

    for (name, source) in cases {
        let handler_zip = format!("{name}-handler.zip");
        zip_of(&[("handler.js", source)], &scratch.path(&handler_zip));

        // 1. Standalone transform -> validate
        let standalone_zip = format!("{name}.zip");
        let standalone_csv = format!("{name}.csv");
        let t = scratch.run(&[
            "--json",
            "transform",
            "--input-zip",
            "input.zip",
            "--transform-zip",
            &handler_zip,
            "--data-group",
            "County",
            "--embed-captures",
            "--output-zip",
            &standalone_zip,
        ]);
        assert_eq!(t.code, 0, "{name} standalone transform failed: {}", t.stderr);
        let v = scratch.run(&["--json", "validate", &standalone_zip, "--output-csv", &standalone_csv]);
        assert_eq!(v.code, 1, "{name} standalone validate expected exit 1: {} {}", v.stdout, v.stderr);
        let standalone_errors: Vec<serde_json::Value> = scratch
            .rows(&standalone_csv)
            .into_iter()
            .map(|row| {
                let file_name = std::path::Path::new(&row[2]).file_name().unwrap().to_string_lossy().into_owned();
                json!({
                    "property_cid": row[0],
                    "data_group_cid": row[1],
                    "file_path": file_name,
                    "error_path": row[3],
                    "error_message": row[4],
                    "current_value": row[5],
                })
            })
            .collect();
        assert!(!standalone_errors.is_empty(), "{name}: expected at least one finding");

        // 2. Combined transform --validate with existing sentinel output (same stem name for exact property_cid parity!)
        let sentinel = b"keep-existing-output";
        std::fs::write(scratch.path(&standalone_zip), sentinel).unwrap();
        let combined = scratch.run_with(
            &[
                "--json",
                "transform",
                "--input-zip",
                "input.zip",
                "--transform-zip",
                &handler_zip,
                "--data-group",
                "County",
                "--embed-captures",
                "--validate",
                "--output-zip",
                &standalone_zip,
            ],
            &[("TMPDIR", blocked.as_str())],
        );
        assert_eq!(combined.code, 1, "{name}: stderr={} stdout={}", combined.stderr, combined.stdout);
        assert_eq!(
            std::fs::read(scratch.path(&standalone_zip)).unwrap(),
            sentinel,
            "{name}: existing output ZIP must stay untouched on validation failure"
        );
        let report = combined.json();
        assert_eq!(report["command"], "transform", "{name}: {report}");
        assert_eq!(report["mode"], "handler", "{name}: {report}");
        assert!(report.get("output_zip").is_none(), "{name}: output_zip should be omitted: {report}");
        assert!(report.get("files").is_none(), "{name}: files should be omitted: {report}");
        assert_eq!(report["validation"]["valid"], false, "{name}: {report}");
        assert_eq!(report["validation"]["data_groups"], v.json()["data_groups"], "{name}: {report}");
        assert_eq!(report["validation"]["error_count"], standalone_errors.len(), "{name}: {report}");
        assert_eq!(report["validation"]["errors"], json!(standalone_errors), "{name}: parity mismatch");

        // 3. Text mode with nonexistent destination: writes no output ZIP and reports findings on stdout.
        let fresh_zip = format!("{name}-fresh.zip");
        let text_run = scratch.run_with(
            &[
                "transform",
                "--input-zip",
                "input.zip",
                "--transform-zip",
                &handler_zip,
                "--data-group",
                "County",
                "--embed-captures",
                "--validate",
                "--output-zip",
                &fresh_zip,
            ],
            &[("TMPDIR", blocked.as_str())],
        );
        assert_eq!(text_run.code, 1, "{name} text: {}", text_run.stderr);
        assert!(!scratch.path(&fresh_zip).exists(), "{name}: fresh output ZIP should not be created");
        assert!(text_run.stdout.contains("Transform failed validation (handler mode)"), "{name}: {}", text_run.stdout);
    }
}

#[test]
fn transform_validate_skips_validation_on_manifest_outcomes_and_fails_closed_on_missing_schema_or_roots() {
    let scratch = Scratch::new();
    scratch.lexicon_source_document();
    pack("transform/v2/input", &scratch.path("input.zip"));

    // 1. Manifest outcomes (skip/reject/block/retry) with --validate must NOT run validation or write output.
    let conf = scratch.path("conf");
    support::write_file(
        &conf,
        "states/AZ/Pinal/manifest.yaml",
        "\
version: 1
sources:
  assessor:
    mode: direct
    host: example.com
datasets:
  assessor:
    sources: [assessor]
transforms:
  t_skip:
    dataset: assessor
  t_reject:
    dataset: assessor
  t_block:
    dataset: assessor
  t_retry:
    dataset: assessor
publications:
  County: [t_skip, t_reject, t_block, t_retry]
",
    );
    support::write_file(&conf, "states/AZ/Pinal/sources/assessor/prepare/handler.js", "export async function fetch() {}\n");
    support::write_file(
        &conf,
        "states/AZ/Pinal/transforms/t_skip/handler.js",
        "export async function handler({ skip }) { skip('NO_RECORD'); }\n",
    );
    support::write_file(
        &conf,
        "states/AZ/Pinal/transforms/t_reject/handler.js",
        "export async function handler({ reject }) { reject('BAD_DATA'); }\n",
    );
    support::write_file(
        &conf,
        "states/AZ/Pinal/transforms/t_block/handler.js",
        "export async function handler({ block }) { block('CAPTCHA_WALL'); }\n",
    );
    support::write_file(
        &conf,
        "states/AZ/Pinal/transforms/t_retry/handler.js",
        "export async function handler({ retry }) { retry('TRY_LATER'); }\n",
    );

    // Empty schema cache proves validation is never invoked on explicit non-producing outcomes.
    let empty_schemas = scratch.path("empty-schemas");
    std::fs::create_dir_all(&empty_schemas).unwrap();
    for (tf, outcome, reason) in [
        ("t_skip", "skipped", "NO_RECORD"),
        ("t_reject", "rejected", "BAD_DATA"),
        ("t_block", "blocked", "CAPTCHA_WALL"),
        ("t_retry", "retryable", "TRY_LATER"),
    ] {
        let out = format!("{tf}.zip");
        let ran = scratch.run_with(
            &[
                "--json",
                "transform",
                "--state",
                "AZ",
                "--county",
                "Pinal",
                "--transform",
                tf,
                "--input-zip",
                "input.zip",
                "--validate",
                "--output-zip",
                &out,
            ],
            &[
                ("ELEPHANT_CLI_CONFIGURATIONS", &conf.to_string_lossy()),
                ("ELEPHANT_SCHEMA_CACHE_DIR", &empty_schemas.to_string_lossy()),
            ],
        );
        assert_eq!(ran.code, 1, "{tf}: stderr={} stdout={}", ran.stderr, ran.stdout);
        let report = ran.json();
        assert_eq!((&report["outcome"], &report["reason"]), (&json!(outcome), &json!(reason)), "{tf}: {report}");
        assert!(report.get("validation").is_none(), "{tf}: outcome must not include validation: {report}");
        assert!(!scratch.path(&out).exists(), "{tf}: output zip must not be written");
    }

    // 2. Handler producing files with no data-group root -> exit 2, no output ZIP.
    zip_of(
        &[(
            "handler.js",
            "export async function handler({ writeJson }) { await writeJson('property', { parcel_identifier: 'P-1' }); }\n",
        )],
        &scratch.path("no-root.zip"),
    );
    let no_root = scratch.run(&[
        "--json",
        "transform",
        "--input-zip",
        "input.zip",
        "--transform-zip",
        "no-root.zip",
        "--validate",
        "--output-zip",
        "no-root-out.zip",
    ]);
    assert_eq!(no_root.code, 2, "{}", no_root.stdout);
    assert!(no_root.json()["error"].as_str().unwrap().contains("No files found to validate"), "{}", no_root.stdout);
    assert!(no_root.json().get("error_kind").is_none(), "{}", no_root.stdout);
    assert!(!scratch.path("no-root-out.zip").exists());

    // 3. Inline individual source with --validate -> exit 2 (same as transform without --validate).
    zip_of(
        &[(
            "handler.js",
            r#"export async function handler({ writeJson }) {
                await writeJson('detail', { scope: 'individual', name: 'detail', content_type: 'text/html', content_encoding: 'identity', content: '<p>Old</p>' });
            }"#,
        )],
        &scratch.path("inline-source.zip"),
    );
    let inline = scratch.run(&[
        "--json",
        "transform",
        "--input-zip",
        "input.zip",
        "--transform-zip",
        "inline-source.zip",
        "--validate",
        "--output-zip",
        "inline-out.zip",
    ]);
    assert_eq!(inline.code, 2, "{}", inline.stdout);
    assert!(inline.stderr.contains("tar.gz"), "{}", inline.stderr);
    assert!(!scratch.path("inline-out.zip").exists());

    // 4. Missing entity/relationship schema during validation offline -> exit 2 with dependency_unavailable.
    let partial_schemas = scratch.path("partial-schemas");
    scratch.copy("lexicon-source-document", "partial-schemas");
    let manifest: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(partial_schemas.join("manifest.json")).unwrap()).unwrap();
    let prop_cid = manifest["property"]["ipfsCid"].as_str().unwrap();
    std::fs::remove_file(partial_schemas.join(format!("{prop_cid}.json"))).unwrap();
    pack("transform/v2/handler", &scratch.path("handler.zip"));
    let missing_schema = scratch.run_with(
        &[
            "--json",
            "transform",
            "--input-zip",
            "input.zip",
            "--transform-zip",
            "handler.zip",
            "--data-group",
            "County",
            "--embed-captures",
            "--validate",
            "--output-zip",
            "missing-schema-out.zip",
        ],
        &[("ELEPHANT_SCHEMA_CACHE_DIR", &partial_schemas.to_string_lossy())],
    );
    assert_eq!(missing_schema.code, 2, "stderr={} stdout={}", missing_schema.stderr, missing_schema.stdout);
    assert_eq!(missing_schema.json()["error_kind"], "dependency_unavailable", "{}", missing_schema.stdout);
    assert!(!scratch.path("missing-schema-out.zip").exists());

    // 5. Seed mode with --validate matches standalone transform (seed) + validate.
    pack("transform/seed/input", &scratch.path("seed.zip"));
    let seed_standalone = scratch.run(&["--json", "transform", "--input-zip", "seed.zip", "--output-zip", "seed-out.zip"]);
    assert_eq!(seed_standalone.code, 0, "{}", seed_standalone.stderr);
    let seed_val = scratch.run(&["--json", "validate", "seed-out.zip", "--output-csv", "seed-val.csv"]);
    let seed_combined =
        scratch.run(&["--json", "transform", "--input-zip", "seed.zip", "--validate", "--output-zip", "seed-out.zip"]);
    assert_eq!(seed_combined.code, seed_val.code, "stderr={} stdout={}", seed_combined.stderr, seed_combined.stdout);
    assert_eq!(seed_combined.json()["mode"], "seed");
    assert_eq!(seed_combined.json()["validation"]["valid"], seed_val.json()["valid"]);
    assert_eq!(seed_combined.json()["validation"]["error_count"], seed_val.json()["error_count"]);
}
