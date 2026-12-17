//! `elephant-cli transform`: prepared source content to lexicon data-group
//! files, with county JavaScript run on the embedded engine.
//!
//! Inputs, scripts and expected `data/` files under tests/fixtures/transform
//! are those of runs of elephant-cli 1.58.1, which ran the same scripts on Node.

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
fn runs_the_five_county_scripts_and_builds_the_county_and_seed_groups() {
    let scratch = Scratch::new();
    scratch.lexicon_v2();
    pack("transform/scripts-mode/input", &scratch.path("prepared.zip"));
    pack("transform/scripts-mode/scripts", &scratch.path("scripts.zip"));
    let ran = scratch.run(&[
        "--json",
        "transform",
        "--input-zip",
        "prepared.zip",
        "--scripts-zip",
        "scripts.zip",
        "--output-zip",
        "out.zip",
    ]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert_eq!(text(&entries(&scratch.path("out.zip"))), text(&expected("scripts-mode")));
    assert_eq!(ran.json()["mode"], "scripts");
    // what was written validates, as it did in 1.x
    let checked = scratch.run(&["--json", "validate", "out.zip", "--output-csv", "errors.csv"]);
    assert_eq!(checked.json()["data_groups"], json!(2));
}

#[test]
fn reports_the_script_that_failed_with_what_it_threw() {
    let scratch = Scratch::new();
    scratch.lexicon_v2();
    pack("transform/scripts-mode/input", &scratch.path("prepared.zip"));
    pack("transform/failing-scripts/scripts", &scratch.path("scripts.zip"));
    let ran =
        scratch.run(&["transform", "--input-zip", "prepared.zip", "--scripts-zip", "scripts.zip", "--output-zip", "out.zip"]);
    assert_eq!(ran.code, 2);
    assert!(ran.stderr.contains("Script failed (script=data_extractor.js code=1 durationMs="), "{}", ran.stderr);
    // the unmapped-value convention: the thrown message is the JSON the caller parses
    assert!(
        ran.stderr.contains(r#"Error: {"type":"error","message":"Unknown enum value Barn.","path":"property.property_type"}"#),
        "{}",
        ran.stderr
    );
    assert!(ran.stderr.contains("data_extractor.js:2"), "the stack names the file and line: {}", ran.stderr);
    assert!(!scratch.path("out.zip").exists());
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
fn fails_a_script_that_exits_non_zero_or_leaves_a_rejection_unhandled() {
    let quiet = "require('fs').mkdirSync('owners', { recursive: true });";
    for (extractor, reason) in [
        ("console.error('bad page'); process.exit(3);", "code=3"),
        ("Promise.reject(new Error('lost'));", "Unhandled promise rejection: lost"),
        ("main().catch((error) => { console.error(error.message); process.exit(1); }); async function main() { throw new Error('inside main'); }", "inside main"),
    ] {
        let scratch = Scratch::new();
        scratch.lexicon_v2();
        pack("transform/scripts-mode/input", &scratch.path("prepared.zip"));
        let scripts = [("ownerMapping.js", quiet), ("structureMapping.js", quiet), ("layoutMapping.js", quiet), ("utilityMapping.js", quiet), ("data_extractor.js", extractor)];
        zip_of(&scripts, &scratch.path("scripts.zip"));
        let ran = scratch.run(&["transform", "--input-zip", "prepared.zip", "--scripts-zip", "scripts.zip", "--output-zip", "out.zip"]);
        assert_eq!(ran.code, 2, "{extractor}");
        assert!(ran.stderr.contains("Script failed (script=data_extractor.js") && ran.stderr.contains(reason), "{extractor}: {}", ran.stderr);
    }
}

#[test]
fn refuses_option_combinations_that_make_no_sense() {
    let scratch = Scratch::new();
    pack("transform/seed/input", &scratch.path("seed.zip"));
    for (args, reason) in [
        (vec!["--input-zip", "seed.zip", "--transform-version", "2"], "--transform-zip is required for transform v2"),
        (
            vec!["--input-zip", "seed.zip", "--transform-zip", "seed.zip", "--scripts-zip", "seed.zip"],
            "--scripts-zip cannot be used with --transform-zip",
        ),
        (vec!["--input-zip", "missing.zip"], "input-zip not found: missing.zip"),
        // a data group is named for a handler; scripts and seeds build the County and Seed groups
        (
            vec!["--input-zip", "seed.zip", "--scripts-zip", "seed.zip", "--data-group", "Property Improvement"],
            "--data-group applies to --transform-zip only",
        ),
        (vec!["--input-zip", "seed.zip", "--data-group", "County"], "--data-group applies to --transform-zip only"),
        (
            vec!["--input-zip", "seed.zip", "--embed-captures"],
            "--embed-captures applies to --transform-zip or --scripts-zip only",
        ),
    ] {
        let mut all = vec!["transform"];
        all.extend(args);
        let ran = scratch.run(&all);
        assert_eq!(ran.code, 2, "{all:?}");
        assert!(ran.stderr.contains(reason), "{all:?}: {}", ran.stderr);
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

#[test]
fn stages_a_distinct_archive_for_each_capture_even_when_their_stems_collide() {
    let scratch = Scratch::new();
    scratch.lexicon_source_document();
    let manifest = json!({"sourceUrl":"https://assessor.example.com/property", "captures":[
        {"name":"tax-detail", "path":"one.json"},
        {"name":"tax_detail", "path":"two.json"}
    ]});
    zip_of(&[("captures.json", &manifest.to_string()), ("one.json", "1"), ("two.json", "2")], &scratch.path("input.zip"));
    zip_of(&[("handler.js", "export async function handler() {}")], &scratch.path("handler.zip"));
    let ran = scratch.run(&[
        "transform",
        "--input-zip",
        "input.zip",
        "--transform-zip",
        "handler.zip",
        "--embed-captures",
        "--output-zip",
        "out.zip",
    ]);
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
fn transform_scripts_mode_embed_captures_stages_and_validates_source_document() {
    let scratch = Scratch::new();
    scratch.lexicon_source_document();

    // Build a scripts-mode input ZIP with a small HTML capture, a >4 KiB HTML capture (named with a
    // keyword like `tax` to prove county() doesn't misclassify it), and property_seed.json holding
    // source_http_request (matching real Cobb/Pima prepare captures).
    let input_dir = scratch.path("scripts-input");
    std::fs::create_dir_all(&input_dir).unwrap();
    for file in ["12345.html", "address.json", "parcel.json", "unnormalized_address.json"] {
        std::fs::copy(support::fixtures().join(format!("transform/scripts-mode/input/{file}")), input_dir.join(file)).unwrap();
    }
    let big_html = format!("<html><body>{}</body></html>", "<p>Property tax detail row</p>".repeat(250));
    std::fs::write(input_dir.join("tax_detail.html"), &big_html).unwrap();
    std::fs::write(
        input_dir.join("property_seed.json"),
        serde_json::json!({
            "parcel_id": "12345",
            "source_http_request": {
                "method": "GET",
                "url": "https://assessor.example.gov/parcel",
                "multiValueQueryString": { "parcel": ["12345"] }
            }
        })
        .to_string(),
    )
    .unwrap();

    support::zip_dir(&input_dir, &scratch.path("input.zip"));
    pack("transform/scripts-mode/scripts", &scratch.path("scripts.zip"));

    let ran = scratch.run(&[
        "--json",
        "transform",
        "--input-zip",
        "input.zip",
        "--scripts-zip",
        "scripts.zip",
        "--embed-captures",
        "--output-zip",
        "out.zip",
    ]);
    assert_eq!(ran.code, 0, "stderr: {}\nstdout: {}", ran.stderr, ran.stdout);

    let files = entries(&scratch.path("out.zip"));
    assert!(files.contains_key("data/source_http_request.json"), "missing source_http_request.json");
    assert!(
        files.contains_key("data/source_document_12345_html.json"),
        "missing small html source_document: {:?}",
        files.keys().collect::<Vec<_>>()
    );
    assert!(
        files.contains_key("data/source_document_tax_detail_html.json"),
        "missing large html source_document: {:?}",
        files.keys().collect::<Vec<_>>()
    );

    let small: serde_json::Value = serde_json::from_slice(&files["data/source_document_12345_html.json"]).unwrap();
    assert_eq!(small["name"], "12345.html");
    assert_eq!(small["scope"], "individual");
    assert_eq!(small["content_type"], "text/html");
    assert_eq!(small["content_encoding"], "tar.gz");
    assert_eq!(small["content"], json!({"/":"./source_document_12345_html.tar.gz"}));

    let large: serde_json::Value = serde_json::from_slice(&files["data/source_document_tax_detail_html.json"]).unwrap();
    assert_eq!(large["name"], "tax_detail.html");
    assert_eq!(large["scope"], "individual");
    assert_eq!(large["content_type"], "text/html");
    assert_eq!(large["content_encoding"], "tar.gz");
    assert_eq!(large["content"], json!({"/":"./source_document_tax_detail_html.tar.gz"}));

    // Validate transformed ZIP AND packed CAR against the updated lexicon schema cache.
    let validated = scratch.run(&["--json", "validate", "out.zip", "--output-csv", "errors.csv"]);
    assert_eq!(validated.code, 0, "{}", scratch.text("errors.csv"));

    let hashed = scratch.run(&[
        "--json",
        "hash",
        "out.zip",
        "--output-zip",
        "hashed.zip",
        "--output-csv",
        "hash.csv",
        "--output-car",
        "county.car",
    ]);
    assert_eq!(hashed.code, 0, "stderr: {}\nstdout: {}", hashed.stderr, hashed.stdout);
    let hash_json: serde_json::Value = serde_json::from_str(&hashed.stdout).unwrap();
    assert_eq!(hash_json["packed"], 1, "County group should pack into 1 block: {hash_json}");

    let car_valid = scratch.run(&["--json", "validate", "county.car", "--output-csv", "car_errors.csv"]);
    assert_eq!(car_valid.code, 0, "{}", scratch.text("car_errors.csv"));
}

fn run_scripts(scratch: &Scratch, script: &str) -> support::Ran {
    zip_of(
        &[
            ("ownerMapping.js", ""),
            ("structureMapping.js", ""),
            ("layoutMapping.js", ""),
            ("utilityMapping.js", ""),
            ("data_extractor.js", script),
        ],
        &scratch.path("scripts.zip"),
    );
    scratch.run(&[
        "transform",
        "--input-zip",
        "input.zip",
        "--scripts-zip",
        "scripts.zip",
        "--embed-captures",
        "--output-zip",
        "out.zip",
    ])
}

#[test]
fn scripts_archive_each_format_with_a_fixed_member_name() {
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
    input.push(("source_http_request.json", r#"{"url":"https://example.com","method":"GET"}"#));
    zip_of(&input, &scratch.path("input.zip"));
    let run = || {
        let ran = run_scripts(&scratch, "require('fs').mkdirSync('data');");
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
    zip_of(
        &[("empty.txt", ""), ("source_http_request.json", r#"{"url":"https://example.com","method":"GET"}"#)],
        &scratch.path("input.zip"),
    );
    let ran = run_scripts(&scratch, "require('fs').mkdirSync('data');");
    assert_eq!(ran.code, 2);
    assert!(ran.stderr.contains("empty.txt") && ran.stderr.contains("is empty"), "{}", ran.stderr);
    assert!(!scratch.path("out.zip").exists());
}

#[test]
fn embedding_never_overwrites_an_archive_written_by_a_script() {
    let scratch = Scratch::new();
    scratch.lexicon_source_document();
    zip_of(
        &[("data.txt", "source"), ("source_http_request.json", r#"{"url":"https://example.com","method":"GET"}"#)],
        &scratch.path("input.zip"),
    );
    let ran = run_scripts(
        &scratch,
        "const fs=require('fs'); fs.mkdirSync('data'); fs.writeFileSync('data/source_document_data_txt.tar.gz','original');",
    );
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    let files = entries(&scratch.path("out.zip"));
    assert_eq!(files["data/source_document_data_txt.tar.gz"], b"original");
    assert_member(&files["data/source_document_data_txt_2.tar.gz"], "document.txt", "source");
}

#[test]
fn scripts_can_build_a_county_group_without_seed_records() {
    let scratch = Scratch::new();
    scratch.lexicon_source_document();
    zip_of(
        &[("z.json", r#"{"name":"Example"}"#), ("source_http_request.json", r#"{"url":"https://example.com","method":"GET"}"#)],
        &scratch.path("input.zip"),
    );
    let script = r#"const fs = require('fs');
      fs.mkdirSync("data");
      if(JSON.parse(fs.readFileSync("input.json","utf8")).name !== "Example") throw Error("wrong input");
      fs.writeFileSync("data/property.json", JSON.stringify({parcel_identifier:"12345",property_type:"SingleFamily",property_legal_description_text:null}));"#;
    let ran = run_scripts(&scratch, script);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert!(!ran.stderr.contains("Seed"), "{}", ran.stderr);
    let hashed = scratch.run(&["--json", "hash", "out.zip", "--output-car", "county.car"]);
    assert_eq!(hashed.code, 0, "{}", hashed.stderr);
    assert!(hashed.json()["group_cid"].is_string());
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
