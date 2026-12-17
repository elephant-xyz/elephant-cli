//! Reading HTML and JSON captures with the Transform v2 handler API.

mod support;

use serde_json::{json, Value};
use support::{entries, Scratch};

/// The same County group, read once through `map` and once straight from the page.
const MAPPED: &str = r#"
const LOT = Object.fromEntries(['lot_type', 'lot_length_feet', 'lot_width_feet', 'landscaping_features', 'view', 'fencing_type',
  'fence_height', 'fence_length', 'driveway_material', 'driveway_condition', 'lot_condition_issues'].map((key) => [key, null]));

export async function handler({ input, map, writeJson, writeRelationship }) {
  const legal = map('property-detail', '#legal', { entity: 'property', field: 'property_legal_description_text' });
  const use = map('property-detail', '#use', { entity: 'property', field: 'property_type' });
  const zoning = map('account', ['zoning'], { entity: 'property', field: 'zoning' });
  const lot = map('account', ['lot'], { entity: 'lot', field: 'lot_area_sqft' });
  map('account', ['missing', 'key'], { entity: 'lot', field: 'lot_size_acre' });
  map('account', ['empty'], { entity: 'lot', field: 'lot_size_acre' });
  await writeJson('property', {
    parcel_identifier: input.parcel.parcel_identifier,
    property_legal_description_text: legal,
    property_type: use === 'Single Family' ? 'SingleFamily' : null,
    zoning,
  });
  await writeJson('lot', { ...LOT, lot_area_sqft: lot.sqft });
  await writeRelationship({ type: 'property_has_lot', name: 'rel_lot', from: 'property', to: 'lot' });
}
"#;

const DIRECT: &str = r#"
import * as cheerio from 'cheerio';

const LOT = Object.fromEntries(['lot_type', 'lot_length_feet', 'lot_width_feet', 'landscaping_features', 'view', 'fencing_type',
  'fence_height', 'fence_length', 'driveway_material', 'driveway_condition', 'lot_condition_issues'].map((key) => [key, null]));

export async function handler({ input, readCapture, writeJson, writeRelationship }) {
  const $ = cheerio.load(await readCapture('property-detail'));
  const account = JSON.parse(await readCapture('account'));
  await writeJson('property', {
    parcel_identifier: input.parcel.parcel_identifier,
    property_legal_description_text: $('#legal').text().trim(),
    property_type: $('#use').text().trim() === 'Single Family' ? 'SingleFamily' : null,
    zoning: account.zoning,
  });
  await writeJson('lot', { ...LOT, lot_area_sqft: account.lot.sqft });
  await writeRelationship({ type: 'property_has_lot', name: 'rel_lot', from: 'property', to: 'lot' });
}
"#;

fn prepared() -> Scratch {
    let scratch = Scratch::new();
    scratch.copy("lexicon-work", "schemas");
    scratch.copy("transform/v2/input", "prepared");
    std::fs::write(
        scratch.path("prepared/captures/account.json"),
        r#"{"zoning":"R-1","lot":{"sqft":5000,"unit":"SF"},"empty":null,"owners":[{"name":"JANE Q PUBLIC"}]}"#,
    )
    .unwrap();
    std::fs::write(
        scratch.path("prepared/captures.json"),
        json!({
            "version": 2,
            "sourceUrl": "https://county.example.com/detail?parcel=12345",
            "captures": [
                { "name": "property-detail", "path": "captures/property-detail.html", "type": "html" },
                { "name": "account", "path": "captures/account.json", "type": "json" }
            ]
        })
        .to_string(),
    )
    .unwrap();
    scratch
}

fn transform(scratch: &Scratch, handler: &str, out: &str) -> support::Ran {
    support::zip_dir(&scratch.path("prepared"), &scratch.path("prepared.zip"));
    support::zip_of(&[("handler.js", handler)], &scratch.path("handler.zip"));
    scratch.run(&["transform", "--input-zip", "prepared.zip", "--transform-zip", "handler.zip", "--output-zip", out])
}

#[test]
fn map_rejects_a_selector_of_the_wrong_kind() {
    let scratch = prepared();
    let handler = MAPPED.replace("map('account', ['zoning']", "map('account', '#zoning'");
    let ran = transform(&scratch, &handler, "out.zip");
    assert_eq!(ran.code, 2, "{}", ran.stderr);
    assert!(ran.stderr.contains("capture account is JSON"), "{}", ran.stderr);
}

#[test]
fn map_reads_the_same_values_as_cheerio_and_json_parse() {
    let scratch = prepared();
    let ran = transform(&scratch, MAPPED, "out.zip");
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    let direct = transform(&scratch, DIRECT, "direct.zip");
    assert_eq!(direct.code, 0, "{}", direct.stderr);
    let files = entries(&scratch.path("out.zip"));
    assert_eq!(files, entries(&scratch.path("direct.zip")));
    let property: Value = serde_json::from_slice(&files["data/property.json"]).unwrap();
    assert_eq!(property["zoning"], "R-1");
    assert_eq!(property["property_legal_description_text"], "LOT 1 BLOCK 2 EXAMPLE SUBDIVISION");
    assert!(!files.keys().any(|name| name.contains("work")), "{:?}", files.keys());
}

/// A selector a script builds from an element it holds (`#id` and `>` child steps, as Cobb's does) is walked down
/// the tree instead of searched: it must read the same value as the search, including the
/// `<tbody>` HTML5 implies, `nth-of-type` and `nth-child`, and a first step that is not an id (searched as before).
#[test]
fn a_walked_selector_reads_what_the_search_would() {
    let scratch = prepared();
    let rows: String = (1..=40).map(|n| format!("<tr><td>r{n}a</td><td>r{n}b <b>bold</b></td></tr>")).collect();
    std::fs::write(
        scratch.path("prepared/captures/property-detail.html"),
        format!(
            "<!DOCTYPE html><html><head><title>P</title></head><body><div id=\"legal\">LOT 1</div><div id=\"use\">Single Family</div>\
             <table id=\"sales\">{rows}</table><p>x</p><span>s1</span><p>y</p></body></html>"
        ),
    )
    .unwrap();
    let handler = r#"
export async function handler({ input, map, writeJson }) {
  const walked = [
    '#sales > tbody > tr:nth-of-type(37) > td:nth-of-type(2)',
    '#sales > tbody > tr:nth-child(3) > td',
    'html > body > p:nth-of-type(2)',
    'body > span',
  ];
  const searched = [
    '#sales tbody tr:nth-of-type(37) td:nth-of-type(2)',
    '#sales tbody tr:nth-child(3) td',
    'html body p:nth-of-type(2)',
    'body span',
  ];
  const values = walked.map((selector, at) => [map('property-detail', selector, { entity: 'property', field: 'zoning' }),
    map('property-detail', searched[at], { entity: 'property', field: 'property_legal_description_text' })]);
  const expected = [['r37b bold', 'r37b bold'], ['r3ar3b bold', 'r3ar3b bold'], ['y', 'y'], ['s1', 's1']];
  if (JSON.stringify(values) !== JSON.stringify(expected)) throw new Error('walked and searched values differ: ' + JSON.stringify(values));
  await writeJson('property', {
    parcel_identifier: input.parcel.parcel_identifier,
    property_legal_description_text: 'LOT 1',
    property_type: 'SingleFamily',
    zoning: 'R-1',
  });
}
"#;
    let ran = transform(&scratch, handler, "out.zip");
    assert_eq!(ran.code, 0, "{}", ran.stderr);
}
