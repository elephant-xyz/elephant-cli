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

#[test]
fn turns_a_seed_row_into_the_seed_records() {
    let scratch = Scratch::new();
    scratch.lexicon_v2();
    pack("transform/seed/input", &scratch.path("seed.zip"));
    let ran = scratch.run(&["--json", "transform", "--input-zip", "seed.zip", "--output-zip", "out.zip"]);
    assert_eq!((ran.code, &ran.json()["mode"]), (0, &json!("seed")), "{}", ran.stderr);
    assert_eq!(text(&entries(&scratch.path("out.zip"))), text(&expected("seed")));
}

#[test]
fn runs_a_handler_package_and_builds_the_root_from_its_relationships() {
    let scratch = Scratch::new();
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
        let ran = scratch.run(&args);
        assert_eq!((ran.code, &ran.json()["mode"]), (0, &json!("handler")), "{}", ran.stderr);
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
    let began = std::time::Instant::now();
    let ran = scratch.run(&[
        "--json",
        "transform",
        "--input-zip",
        "prepared.zip",
        "--transform-zip",
        "handler.zip",
        "--timeout-ms",
        "1000",
        "--output-zip",
        "out.zip",
    ]);
    assert_eq!(ran.code, 2, "{}", ran.stderr);
    assert!(ran.stderr.contains("Transform v2 timed out after 1000ms"), "{}", ran.stderr);
    assert!(began.elapsed().as_secs() < 10);
    assert!(!scratch.path("out.zip").exists());

    let zero = scratch.run(&[
        "transform",
        "--input-zip",
        "prepared.zip",
        "--transform-zip",
        "handler.zip",
        "--timeout-ms",
        "0",
        "--output-zip",
        "out.zip",
    ]);
    assert_eq!(zero.code, 2, "{}", zero.stderr);
}

#[cfg(unix)]
#[test]
fn cleans_up_temp_dir_and_exits_promptly_on_sigterm() {
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    for (label, source) in [
        ("busy loop", "export async function handler() { for (;;) {} }\n"),
        ("timer sleep", "export async function handler() { await new Promise((r) => setTimeout(r, 60000)); }\n"),
    ] {
        let scratch = Scratch::new();
        scratch.lexicon_v2();
        pack("transform/v2/input", &scratch.path("prepared.zip"));
        zip_of(&[("handler.js", source)], &scratch.path("handler.zip"));
        let tmp = scratch.path("tmp");
        std::fs::create_dir_all(&tmp).unwrap();

        let child = Command::new(env!("CARGO_BIN_EXE_elephant-cli"))
            .args(["transform", "--input-zip", "prepared.zip", "--transform-zip", "handler.zip", "--output-zip", "out.zip"])
            .current_dir(&scratch.0)
            .env("ELEPHANT_SCHEMA_CACHE_DIR", scratch.path("schemas"))
            .env("ELEPHANT_OFFLINE", "1")
            .env("NO_COLOR", "1")
            .env("TMPDIR", &tmp)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let pid = child.id();

        // Wait until the transform workspace appears so we signal while the handler is running.
        let wait_start = Instant::now();
        while !std::fs::read_dir(&tmp)
            .unwrap()
            .flatten()
            .any(|e| e.file_name().to_string_lossy().starts_with("elephant-transform-"))
        {
            assert!(wait_start.elapsed() < Duration::from_secs(5), "{label}: transform workspace never appeared");
            std::thread::sleep(Duration::from_millis(10));
        }
        std::thread::sleep(Duration::from_millis(100));

        let signaled = Instant::now();
        let sent = Command::new("kill").args(["-TERM", &pid.to_string()]).status().unwrap();
        assert!(sent.success(), "{label}: failed to send SIGTERM");

        let output = child.wait_with_output().unwrap();
        let elapsed = signaled.elapsed();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(elapsed < Duration::from_secs(5), "{label}: exited slowly ({elapsed:?}): {stderr}");
        assert_eq!(output.status.code(), Some(143), "{label}: expected 128 + SIGTERM (143): {stderr}");
        assert!(stderr.contains("SIGTERM"), "{label}: expected SIGTERM in stderr: {stderr}");
        assert!(!stderr.contains("timed out"), "{label}: SIGTERM must not be reported as timeout: {stderr}");
        assert!(!scratch.path("out.zip").exists(), "{label}: output zip should not be written");
        let leftover: Vec<_> = std::fs::read_dir(&tmp)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with("elephant-transform-"))
            .collect();
        assert!(leftover.is_empty(), "{label}: leaked temp dirs after SIGTERM: {leftover:?}");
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
    scratch.lexicon_source_document();
    pack("transform/v2/input", &scratch.path("input.zip"));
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
    assert_eq!(ran.code, 0, "stderr: {}\nstdout: {}", ran.stderr, ran.stdout);

    let files = entries(&scratch.path("out.zip"));
    assert!(
        files.contains_key("data/source_document_property_detail.json"),
        "missing embedded source_document: {:?}",
        files.keys().collect::<Vec<_>>()
    );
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
