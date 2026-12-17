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
fn rejects_the_removed_scripts_zip_option() {
    let scratch = Scratch::new();
    pack("transform/seed/input", &scratch.path("seed.zip"));
    let ran = scratch.run(&["transform", "--input-zip", "seed.zip", "--scripts-zip", "scripts.zip"]);
    assert_eq!(ran.code, 2);
    assert!(ran.stderr.contains("unexpected argument '--scripts-zip'"), "{}", ran.stderr);
    assert!(!scratch.path("transformed-data.zip").exists());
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
        (vec!["--input-zip", "seed.zip", "--transform-version", "2"], "--transform-zip is required for transform v2"),
        (vec!["--input-zip", "seed.zip", "--transform-version", "1"], "--transform-version 1 is not supported"),
        (vec!["--input-zip", "missing.zip"], "input-zip not found: missing.zip"),
        (vec!["--input-zip", "seed.zip", "--data-group", "County"], "--data-group applies to --transform-zip only"),
        (vec!["--input-zip", "seed.zip", "--embed-captures"], "--embed-captures applies to --transform-zip only"),
    ] {
        let mut all = vec!["transform"];
        all.extend(args);
        let ran = scratch.run(&all);
        assert_eq!(ran.code, 2, "{all:?}");
        assert!(ran.stderr.contains(reason), "{all:?}: {}", ran.stderr);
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
    assert_eq!(doc["content_encoding"], "identity");

    // Validate the transformed ZIP against the updated lexicon schema cache
    let validated = scratch.run(&["--json", "validate", "out.zip", "--output-csv", "errors.csv"]);
    assert_eq!(validated.code, 0, "{}", scratch.text("errors.csv"));
}

#[test]
fn links_each_capture_and_all_its_parts_to_their_own_request() {
    let scratch = Scratch::new();
    scratch.copy("lexicon-pdf-source-document", "schemas");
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
        .values()
        .map(|bytes| serde_json::from_slice::<serde_json::Value>(bytes).unwrap())
        .find(|doc| doc["label"] == "County")
        .unwrap();
    let links = county["relationships"]["source_http_request_has_source_document"].as_array().unwrap();
    let mut actual = Vec::new();
    for link in links {
        let edge = load(link);
        actual.push((load(&edge["to"])["name"].as_str().unwrap().to_owned(), load(&edge["from"])));
    }
    actual.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        actual,
        [("deed#part-1-of-2".into(), deed.clone()), ("deed#part-2-of-2".into(), deed), ("property-detail".into(), detail)]
    );
    let checked = scratch.run(&["--json", "validate", "out.zip", "--output-csv", "errors.csv"]);
    assert_eq!(checked.code, 0, "{}", scratch.text("errors.csv"));
}
