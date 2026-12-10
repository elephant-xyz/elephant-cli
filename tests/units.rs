//! `elephant-cli units` and `learn-selectors`: the source units of county
//! pages and the selector sets that strip their boilerplate.
//!
//! Pages under tests/fixtures/units are real captures of Denton TX (DCAD
//! certified export records), Bexar TX (BCAD JSON) and Mecklenburg NC (tax
//! bill HTML), with phone numbers and e-mail addresses replaced. Each
//! `<page>.paths` lists the paths the page must give, in order. The `edge`
//! lists were written by hand; the county lists were checked outside this
//! crate: every HTML path, evaluated as XPath by html5lib and lxml, finds
//! exactly the unit's node and text, and every JSON path is resolved below.

mod support;

use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use support::{fixtures, pack, zip_of, Scratch};

fn pages() -> Vec<PathBuf> {
    let mut found = Vec::new();
    for county in std::fs::read_dir(fixtures().join("units")).unwrap() {
        for entry in std::fs::read_dir(county.unwrap().path()).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_some_and(|ext| ext == "html" || ext == "json") {
                found.push(path);
            }
        }
    }
    found.sort();
    found
}

fn units(scratch: &Scratch, args: &[&str]) -> Value {
    let ran = scratch.run(&[&["--json", "units"], args].concat());
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    ran.json()
}

fn paths(document: &Value) -> Vec<String> {
    document["paths"].as_array().unwrap().iter().map(|unit| unit["path"].as_str().unwrap().to_string()).collect()
}

fn text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

#[test]
fn lists_every_unit_of_each_county_page_as_its_expected_paths() {
    let scratch = Scratch::new();
    let pages = pages();
    assert_eq!(pages.len(), 11);
    for page in pages {
        let expected: Vec<String> =
            std::fs::read_to_string(page.with_extension("paths")).unwrap().lines().map(str::to_string).collect();
        let first = scratch.run(&["--json", "units", &text(&page)]);
        assert_eq!(first.code, 0, "{}", first.stderr);
        assert_eq!(paths(&first.json()), expected, "{}", page.display());
        // the same page always gives the same answer
        let second = scratch.run(&["--json", "units", &text(&page)]);
        assert_eq!(first.stdout, second.stdout, "{}", page.display());
        let document = first.json();
        assert_eq!((document["command"].as_str(), document["units"].as_u64()), (Some("units"), Some(expected.len() as u64)));
        assert_eq!(document["kept"], document["units"]);
    }
}

/// The value a canonical JSONPath names: `$`, then `.key`, `['key']` or `[index]` steps.
fn resolve<'a>(root: &'a Value, path: &str) -> Option<&'a Value> {
    let mut rest = path.strip_prefix('$')?;
    let mut at = root;
    while !rest.is_empty() {
        if let Some(after) = rest.strip_prefix("['") {
            let mut key = String::new();
            let mut chars = after.char_indices();
            let end = loop {
                match chars.next()? {
                    (_, '\\') => key.push(chars.next()?.1),
                    (index, '\'') => break index,
                    (_, letter) => key.push(letter),
                }
            };
            at = at.get(key.as_str())?;
            rest = after[end..].strip_prefix("']")?;
        } else if let Some(after) = rest.strip_prefix('[') {
            let end = after.find(']')?;
            at = at.get(after[..end].parse::<usize>().ok()?)?;
            rest = &after[end + 1..];
        } else {
            let after = rest.strip_prefix('.')?;
            let end = after.find(['.', '[']).unwrap_or(after.len());
            at = at.get(&after[..end])?;
            rest = &after[end..];
        }
    }
    Some(at)
}

#[test]
fn json_paths_name_the_values_they_were_listed_with() {
    let scratch = Scratch::new();
    for page in pages().into_iter().filter(|page| page.extension().is_some_and(|ext| ext == "json")) {
        let root: Value = serde_json::from_str(&std::fs::read_to_string(&page).unwrap()).unwrap();
        for unit in units(&scratch, &[&text(&page)])["paths"].as_array().unwrap() {
            let path = unit["path"].as_str().unwrap();
            let found = resolve(&root, path).unwrap_or_else(|| panic!("{path} does not resolve in {}", page.display()));
            let same = match (found.as_f64(), unit["value"].as_f64()) {
                (Some(left), Some(right)) => left == right,
                _ => found == &unit["value"],
            };
            assert!(same, "{path} in {}: {found} != {}", page.display(), unit["value"]);
        }
    }
}

#[test]
fn prints_each_unit_with_its_mark_in_the_text_report() {
    let scratch = Scratch::new();
    let page = fixtures().join("units/edge/page.html");
    let ran = scratch.run(&["units", &text(&page)]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    let lines: Vec<&str> = ran.stdout.lines().collect();
    assert_eq!(lines[0], "Units: 13 (html), kept: 13, stripped: 0");
    assert_eq!(lines[1], "kept\t/html[1]/head[1]/title[1]/text()[1]");
    assert_eq!(lines.len(), 14);
}

#[test]
fn learns_the_boilerplate_of_a_county_and_strips_only_it() {
    let scratch = Scratch::new();
    let dir = fixtures().join("units/mecklenburg");
    let ran = scratch.run(&["--json", "learn-selectors", &text(&dir), "--output-json", "selectors.json"]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert_eq!(
        ran.json(),
        json!({
            "command": "learn-selectors", "input": [dir], "kind": "html", "samples": 3, "threshold": 0.9,
            "parts": 142, "output_json": "selectors.json",
        })
    );
    let set: Value = serde_json::from_str(&scratch.text("selectors.json")).unwrap();
    assert_eq!(set["parts"].as_array().unwrap().len(), 142);
    let page = dir.join("00109166.html");
    let document = units(&scratch, &[&text(&page), "--selectors", "selectors.json"]);
    assert_eq!(
        (document["units"].as_u64(), document["kept"].as_u64(), document["stripped"].as_u64()),
        (Some(166), Some(24), Some(142))
    );
    let mark = |value: &str| {
        let unit = document["paths"].as_array().unwrap().iter().find(|unit| unit["value"] == value).unwrap();
        unit["kept"].as_bool().unwrap()
    };
    // the navigation and the labels go; the owner, parcel, legal description and value stay
    for boilerplate in ["Bill Search", "Parcel #:", "Location:", "Description:"] {
        assert!(!mark(boilerplate), "{boilerplate} was kept");
    }
    for data in ["BOESEL, RICHARD R", "00109166", "L11 M21-702", "$2,467,200"] {
        assert!(mark(data), "{data} was stripped");
    }
}

#[test]
fn keeps_a_learned_path_whose_value_differs_and_learns_json_only_from_every_sample() {
    let scratch = Scratch::new();
    let samples = [
        r#"{"county": "Example", "homestead": false, "owner": "A"}"#,
        r#"{"county": "Example", "homestead": false, "owner": "B"}"#,
        r#"{"county": "Example", "homestead": true, "owner": "C"}"#,
    ];
    for (index, sample) in samples.iter().enumerate() {
        std::fs::write(scratch.path(&format!("{index}.json")), sample).unwrap();
    }
    let ran = scratch.run(&["learn-selectors", "0.json", "1.json", "2.json", "--output-json", "set.json"]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    let set: Value = serde_json::from_str(&scratch.text("set.json")).unwrap();
    // `homestead: false` is on two of three records: data, not boilerplate
    assert_eq!(set["parts"], json!([{ "path": "$.county", "value": "Example" }]));
    assert_eq!(set["threshold"], json!(1));
    std::fs::write(scratch.path("other.json"), r#"{"county": "Elsewhere", "owner": "D"}"#).unwrap();
    let document = units(&scratch, &["other.json", "--selectors", "set.json"]);
    assert_eq!(document["stripped"], json!(0));
    let document = units(&scratch, &["0.json", "--selectors", "set.json"]);
    assert_eq!(paths(&document), ["$.county", "$.homestead", "$.owner"]);
    assert_eq!(document["paths"][0]["kept"], json!(false));
    let ran = scratch.run(&["learn-selectors", "0.json", "1.json", "2.json", "--threshold", "0.6", "--output-json", "set.json"]);
    assert_eq!(ran.code, 2);
    assert!(ran.stderr.contains("JSON parts are learned only from values identical on every sample"), "{}", ran.stderr);
}

#[test]
fn refuses_what_it_cannot_learn_from() {
    let scratch = Scratch::new();
    std::fs::write(scratch.path("a.json"), r#"{"a": 1}"#).unwrap();
    std::fs::write(scratch.path("b.html"), "<p>b</p>").unwrap();
    for (args, message) in [
        (vec!["a.json"], "at least 2 sample pages"),
        (vec!["a.json", "b.html"], "the samples mix HTML and JSON pages"),
        (vec!["a.json", "a.json", "--threshold", "1.5"], "--threshold 1.5 is not a share"),
        (vec!["missing.html", "b.html"], "cannot read missing.html"),
    ] {
        let ran = scratch.run(&[&["learn-selectors"], args.as_slice(), &["--output-json", "set.json"]].concat());
        assert_eq!(ran.code, 2, "{args:?}");
        assert!(ran.stderr.contains(message), "{args:?}: {}", ran.stderr);
    }
    let ran = scratch.run(&["units", "a.json", "--selectors", "b.html"]);
    assert_eq!(ran.code, 2);
    assert!(ran.stderr.contains("b.html is not a selector set"), "{}", ran.stderr);
}

/// The path of the v2 fixture capture's legal description, as `units` lists it.
fn legal_path(scratch: &Scratch) -> String {
    let capture = fixtures().join("transform/v2/input/captures/property-detail.html");
    let document = units(scratch, &[&text(&capture)]);
    let unit = document["paths"].as_array().unwrap().iter().find(|unit| unit["value"] == "LOT 1 BLOCK 2 EXAMPLE SUBDIVISION");
    unit.unwrap()["path"].as_str().unwrap().to_string()
}

#[test]
fn gives_county_handlers_the_same_paths_as_units() {
    let scratch = Scratch::new();
    scratch.lexicon_v2();
    pack("transform/v2/input", &scratch.path("prepared.zip"));
    zip_of(
        &[(
            "handler.js",
            "import * as cheerio from 'cheerio';\n\
             import units from 'units';\n\
             export async function handler({ readCapture, writeJson }) {\n\
               const $ = cheerio.load(await readCapture('property-detail'));\n\
               await writeJson('property', { property_legal_description_text: units.within($('#legal')).join('|') });\n\
             }\n",
        )],
        &scratch.path("handler.zip"),
    );
    let ran =
        scratch.run(&["transform", "--input-zip", "prepared.zip", "--transform-zip", "handler.zip", "--output-zip", "out.zip"]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    let files = support::entries(&scratch.path("out.zip"));
    let property: Value = serde_json::from_slice(&files["data/property.json"]).unwrap();
    assert_eq!(property["property_legal_description_text"], json!(legal_path(&scratch)));
}

#[test]
fn gives_packaged_handlers_the_same_paths_as_units() {
    let scratch = Scratch::new();
    scratch.lexicon_v2();
    pack("transform/v2/input", &scratch.path("prepared.zip"));
    let expected = legal_path(&scratch);
    let handler = format!(
        "import * as cheerio from 'cheerio';\n\
         import {{ within, jsonPath }} from 'units';\n\
         export async function handler({{ input, readCapture, writeJson, writeRelationship }}) {{\n\
           const $ = cheerio.load(await readCapture('property-detail'));\n\
           const found = within($('#legal')).join('|');\n\
           if (found !== '{expected}') throw new Error(`got ${{found}}`);\n\
           if (jsonPath(['owners', 0, 'owner name']) !== \"$.owners[0]['owner name']\") throw new Error('jsonPath');\n\
           await writeJson('property', {{ parcel_identifier: input.parcel.parcel_identifier, property_legal_description_text: $('#legal').text().trim(), property_type: 'SingleFamily' }});\n\
           await writeRelationship({{ type: 'property_has_address', name: 'relationship_property_address', from: 'property', to: 'address' }});\n\
         }}\n"
    );
    std::fs::write(scratch.path("handler.js"), handler).unwrap();
    let ran = scratch.run(&[
        "package",
        "--input-zip",
        "prepared.zip",
        "--handler",
        "handler.js",
        "--data-group",
        "County",
        "--output-dir",
        "out",
        "--json",
    ]);
    assert_eq!(ran.code, 0, "{}\n{}", ran.stdout, ran.stderr);
}
