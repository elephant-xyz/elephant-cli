//! `map` in the Transform v2 handler API, and `package --record-work`: a handler reads a value and,
//! when the run records work, says where it came from, in the source-unit paths `units` lists.

mod support;

use serde_json::{json, Value};
use std::collections::BTreeSet;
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
  await writeRelationship({ type: 'property_has_address', name: 'rel_address', from: 'property', to: 'address' });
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
  await writeRelationship({ type: 'property_has_address', name: 'rel_address', from: 'property', to: 'address' });
  await writeRelationship({ type: 'property_has_lot', name: 'rel_lot', from: 'property', to: 'lot' });
}
"#;

/// A prepared input with the fixture page and a JSON capture, and the work-aware lexicon snapshot.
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
    std::fs::write(scratch.path("mapped.js"), MAPPED).unwrap();
    std::fs::write(scratch.path("direct.js"), DIRECT).unwrap();
    scratch
}

fn package(scratch: &Scratch, handler: &str, out: &str, extra: &[&str]) -> support::Ran {
    let args = [
        &["package", "--input-dir", "prepared", "--handler", handler, "--data-group", "County", "--output-dir", out, "--json"],
        extra,
    ]
    .concat();
    scratch.run(&args)
}

/// The packed County block of a package run: its entities by name and its relationships.
fn county(scratch: &Scratch, out: &str, doc: &Value) -> Value {
    let property = doc["property_cid"].as_str().unwrap();
    let group = doc["groups"][1]["data_cid"].as_str().unwrap();
    let files = entries(&scratch.path(&format!("{out}/hashed.zip")));
    serde_json::from_slice(&files[&format!("{property}/{group}.json")]).unwrap()
}

#[test]
fn map_without_record_work_reads_the_same_values_and_writes_nothing_more() {
    let scratch = prepared();
    for extra in [&[][..], &["--embed-captures"][..]] {
        let mapped = package(&scratch, "mapped.js", "out-mapped", extra);
        assert_eq!(mapped.code, 0, "stdout: {}\nstderr: {}", mapped.stdout, mapped.stderr);
        let direct = package(&scratch, "direct.js", "out-direct", extra);
        assert_eq!(direct.code, 0, "stdout: {}\nstderr: {}", direct.stdout, direct.stderr);
        assert_eq!(mapped.json()["property_cid"], direct.json()["property_cid"]);
        assert_eq!(
            std::fs::read(scratch.path("out-mapped/property.car")).unwrap(),
            std::fs::read(scratch.path("out-direct/property.car")).unwrap()
        );
        std::fs::remove_dir_all(scratch.path("out-mapped")).unwrap();
        std::fs::remove_dir_all(scratch.path("out-direct")).unwrap();
    }
}

#[test]
fn record_work_writes_one_mapped_work_per_unit_in_the_paths_units_lists() {
    let scratch = prepared();
    let recorded = package(&scratch, "mapped.js", "out-on", &["--embed-captures", "--record-work"]);
    assert_eq!(recorded.code, 0, "stdout: {}\nstderr: {}", recorded.stdout, recorded.stderr);
    let plain = package(&scratch, "direct.js", "out-off", &["--embed-captures"]);
    assert_eq!(plain.code, 0, "stdout: {}\nstderr: {}", plain.stdout, plain.stderr);

    let on = county(&scratch, "out-on", &recorded.json());
    let off = county(&scratch, "out-off", &plain.json());
    let entities = on["entities"].as_object().unwrap();
    let works: Vec<&Value> = entities.values().filter(|entity| entity["stage"] == "mapped").collect();
    let pairs: BTreeSet<(String, String)> =
        works.iter().map(|work| (work["from"].as_str().unwrap().to_string(), work["to"].as_str().unwrap().to_string())).collect();
    let expected: BTreeSet<(String, String)> = [
        ("/html[1]/body[1]/div[1]/text()[1]", "property_legal_description_text"),
        ("/html[1]/body[1]/div[2]/text()[1]", "property_type"),
        ("$.zoning", "zoning"),
        ("$.lot.sqft", "lot_area_sqft"),
        ("$.lot.unit", "lot_area_sqft"),
    ]
    .iter()
    .map(|(from, to)| (from.to_string(), to.to_string()))
    .collect();
    assert_eq!(pairs, expected, "missing keys and null values are not units, so they map nothing");
    assert_eq!(works.len(), 5);

    // the paths are the ones `units` lists for the same captures
    let mut listed = BTreeSet::new();
    for capture in ["property-detail.html", "account.json"] {
        let ran = scratch.run(&["--json", "units", &format!("prepared/captures/{capture}")]);
        assert_eq!(ran.code, 0, "{}", ran.stderr);
        listed.extend(ran.json()["paths"].as_array().unwrap().iter().map(|unit| unit["path"].as_str().unwrap().to_string()));
    }
    assert!(pairs.iter().all(|(from, _)| listed.contains(from)), "{pairs:?} not all in {listed:?}");

    // each work is linked from its entity and to its capture's source_document
    let relationships = on["relationships"].as_object().unwrap();
    assert_eq!(relationships["property_has_work"].as_array().unwrap().len(), 3);
    assert_eq!(relationships["lot_has_work"].as_array().unwrap().len(), 2);
    assert_eq!(relationships["work_has_source_document"].as_array().unwrap().len(), 5);

    // every other entity and value is the one the plain run wrote
    let without: Value =
        entities.iter().filter(|(_, entity)| entity["stage"] != "mapped").map(|(k, v)| (k.clone(), v.clone())).collect();
    assert_eq!(without, off["entities"]);

    // a CAR with work records validates and exports as any other
    let validated = scratch.run(&["--json", "validate", "out-on/property.car", "--output-csv", "errors.csv"]);
    assert_eq!(validated.code, 0, "{}", scratch.text("errors.csv"));
}

#[test]
fn record_work_is_deterministic() {
    let scratch = prepared();
    let first = package(&scratch, "mapped.js", "out-1", &["--embed-captures", "--record-work"]);
    let second = package(&scratch, "mapped.js", "out-2", &["--embed-captures", "--record-work"]);
    assert_eq!(first.code, 0, "{}", first.stdout);
    assert_eq!(first.json(), second.json());
    assert_eq!(
        std::fs::read(scratch.path("out-1/property.car")).unwrap(),
        std::fs::read(scratch.path("out-2/property.car")).unwrap()
    );
}

/// Points mapped one leaf at a time: a polygon of `POINTS` vertices, as a county's parcel boundary.
const POINTS: usize = 1500;

/// The entities and relationships both handlers below write themselves.
const WRITTEN: &str = r#"
  await writeJson('property', { parcel_identifier: input.parcel.parcel_identifier, property_legal_description_text: 'LOT 1',
    property_type: 'SingleFamily', zoning: 'R-1' });
  await writeJson('lot', { ...LOT, lot_area_sqft: 5000 });
  await writeRelationship({ type: 'property_has_address', name: 'rel_address', from: 'property', to: 'address' });
  await writeRelationship({ type: 'property_has_lot', name: 'rel_lot', from: 'property', to: 'lot' });
"#;

/// Thousands of units through `map`: every leaf of the polygon, a unit mapped to a second field, a unit and
/// field mapped on two entities, and a selection mapped twice.
fn many_mapped() -> String {
    format!(
        r#"{LOT_FIELDS}
export async function handler({{ input, map, writeJson, writeRelationship }}) {{
  map('account', ['pts'], {{ entity: 'property', field: 'zoning' }});
  map('account', ['pts', 0], {{ entity: 'lot', field: 'lot_area_sqft' }});
  map('account', ['zoning'], {{ entity: 'property', field: 'zoning' }});
  map('account', ['zoning'], {{ entity: 'lot', class: 'lot', field: 'zoning' }});
  map('account', ['pts'], {{ entity: 'property', field: 'zoning' }});
  {WRITTEN}
}}
"#
    )
}

/// The same records written one `writeJson` and one or two `writeRelationship` calls per record, as
/// `--record-work` wrote them before it wrote them in one call per chunk.
fn many_written() -> String {
    format!(
        r#"{LOT_FIELDS}
export async function handler({{ input, writeJson, writeRelationship }}) {{
  {WRITTEN}
  const mapped = [];
  const seen = new Set();
  const add = (from, field, entity, kind) => {{
    const key = ['account', from, field, entity].join('\u0000');
    if (seen.has(key)) return;
    seen.add(key);
    mapped.push({{ capture: 'account', from, field, entity, kind }});
  }};
  for (let i = 0; i < {POINTS}; i++) for (let j = 0; j < 2; j++) add(`$.pts[${{i}}][${{j}}]`, 'zoning', 'property', 'property');
  for (let j = 0; j < 2; j++) add(`$.pts[0][${{j}}]`, 'lot_area_sqft', 'lot', 'lot');
  add('$.zoning', 'zoning', 'property', 'property');
  add('$.zoning', 'zoning', 'lot', 'lot');
  const documents = input.capture_documents || {{}};
  const works = new Map();
  for (const [at, one] of mapped.entries()) {{
    const key = [one.capture, one.from, one.field].join('\u0000');
    if (!works.has(key)) {{
      const work = `work_mapped_${{works.size + 1}}`;
      works.set(key, work);
      await writeJson(work, {{ stage: 'mapped', from: one.from, to: one.field }});
      await writeRelationship({{ type: 'work_has_source_document', name: `${{work}}_has_source_document`, from: work, to: documents[one.capture] }});
    }}
    await writeRelationship({{ type: `${{one.kind}}_has_work`, name: `${{one.kind}}_has_work_mapped_${{at + 1}}`, from: one.entity, to: works.get(key) }});
  }}
}}
"#
    )
}

const LOT_FIELDS: &str =
    "const LOT = Object.fromEntries(['lot_type', 'lot_length_feet', 'lot_width_feet', 'landscaping_features', \
    'view', 'fencing_type', 'fence_height', 'fence_length', 'driveway_material', 'driveway_condition', \
    'lot_condition_issues'].map((key) => [key, null]));";

#[test]
fn record_work_of_thousands_of_units_writes_what_one_call_per_record_wrote() {
    let scratch = prepared();
    let points: Vec<Value> = (0..POINTS).map(|at| json!([at as f64 * 1.5, at as f64 * 2.25])).collect();
    let account = json!({ "zoning": "R-1", "pts": points });
    std::fs::write(scratch.path("prepared/captures/account.json"), account.to_string()).unwrap();
    std::fs::write(scratch.path("many-mapped.js"), many_mapped()).unwrap();
    std::fs::write(scratch.path("many-written.js"), many_written()).unwrap();

    let mapped = package(&scratch, "many-mapped.js", "out-mapped", &["--embed-captures", "--record-work"]);
    assert_eq!(mapped.code, 0, "stdout: {}\nstderr: {}", mapped.stdout, mapped.stderr);
    let written = package(&scratch, "many-written.js", "out-written", &["--embed-captures"]);
    assert_eq!(written.code, 0, "stdout: {}\nstderr: {}", written.stdout, written.stderr);

    assert_eq!(mapped.json(), written.json());
    for file in ["property.car", "hashed.zip", "hash-results.csv"] {
        let (one, other) = (scratch.path(&format!("out-mapped/{file}")), scratch.path(&format!("out-written/{file}")));
        assert!(std::fs::read(one).unwrap() == std::fs::read(other).unwrap(), "{file} differs");
    }
    // one work per unit and field: every leaf, the two leaves mapped to a second field, and the zoning
    let blocks = entries(&scratch.path("out-mapped/hashed.zip"));
    let works: usize = blocks.values().map(|bytes| String::from_utf8_lossy(bytes).matches(r#""stage":"mapped""#).count()).sum();
    assert_eq!(works, 2 * POINTS + 3);
}

#[test]
fn record_work_needs_embed_captures() {
    let scratch = prepared();
    let ran = package(&scratch, "mapped.js", "out", &["--record-work"]);
    assert_eq!(ran.code, 2, "stdout: {}", ran.stdout);
    assert!(ran.stderr.contains("--record-work needs --embed-captures"), "{}", ran.stderr);
    assert!(!scratch.path("out").exists());
}

#[test]
fn map_on_an_entity_the_handler_never_wrote_fails_the_parcel() {
    let scratch = prepared();
    let handler =
        MAPPED.replace("{ entity: 'lot', field: 'lot_area_sqft' }", "{ entity: 'lot_9', class: 'lot', field: 'lot_area_sqft' }");
    std::fs::write(scratch.path("typo.js"), handler).unwrap();
    let ran = package(&scratch, "typo.js", "out", &["--embed-captures", "--record-work"]);
    assert_eq!(ran.code, 1, "stdout: {}", ran.stdout);
    assert!(ran.json()["message"].as_str().unwrap().contains("Unknown relationship source: lot_9"), "{}", ran.stdout);
}

#[test]
fn map_rejects_a_selector_of_the_wrong_kind() {
    let scratch = prepared();
    let handler = MAPPED.replace("map('account', ['zoning']", "map('account', '#zoning'");
    std::fs::write(scratch.path("wrong.js"), handler).unwrap();
    let ran = package(&scratch, "wrong.js", "out", &[]);
    assert_eq!(ran.code, 1, "stdout: {}", ran.stdout);
    assert!(ran.json()["message"].as_str().unwrap().contains("capture account is JSON"), "{}", ran.stdout);
}

#[test]
fn transform_handler_mode_offers_map_without_recording() {
    let scratch = prepared();
    support::zip_dir(&scratch.path("prepared"), &scratch.path("prepared.zip"));
    std::fs::create_dir_all(scratch.path("package")).unwrap();
    // `transform` builds no Seed for the handler: the County group here has no address to link
    let handler = MAPPED.replace(
        "  await writeRelationship({ type: 'property_has_address', name: 'rel_address', from: 'property', to: 'address' });\n",
        "",
    );
    std::fs::write(scratch.path("package/handler.js"), handler).unwrap();
    support::zip_dir(&scratch.path("package"), &scratch.path("handler.zip"));
    let ran =
        scratch.run(&["transform", "--input-zip", "prepared.zip", "--transform-zip", "handler.zip", "--output-zip", "out.zip"]);
    assert_eq!(ran.code, 0, "stdout: {}\nstderr: {}", ran.stdout, ran.stderr);
    let files = entries(&scratch.path("out.zip"));
    let property: Value = serde_json::from_slice(&files["data/property.json"]).unwrap();
    assert_eq!(property["zoning"], "R-1");
    assert_eq!(property["property_legal_description_text"], "LOT 1 BLOCK 2 EXAMPLE SUBDIVISION");
    assert!(!files.keys().any(|name| name.contains("work")), "{:?}", files.keys());
}

/// A selector a script builds from an element it holds (`#id` and `>` child steps, as Cobb's does) is walked down
/// the tree instead of searched: it must read the same value and record the same paths as the search, including the
/// `<tbody>` HTML5 implies, `nth-of-type` and `nth-child`, and a first step that is not an id (searched as before).
#[test]
fn a_walked_selector_reads_and_records_what_the_search_would() {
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
    std::fs::write(scratch.path("walk.js"), handler).unwrap();
    let ran = package(&scratch, "walk.js", "out-walk", &["--embed-captures", "--record-work"]);
    assert_eq!(ran.code, 0, "stdout: {}\nstderr: {}", ran.stdout, ran.stderr);
    let county = county(&scratch, "out-walk", &ran.json());
    let entities = county["entities"].as_object().unwrap();
    // Each walked selector records exactly the units its searched twin records.
    let mut from: std::collections::BTreeMap<String, BTreeSet<String>> = Default::default();
    for work in entities.values().filter(|entity| entity["stage"] == "mapped") {
        from.entry(work["to"].as_str().unwrap().to_string()).or_default().insert(work["from"].as_str().unwrap().to_string());
    }
    assert_eq!(from["zoning"], from["property_legal_description_text"]);
    assert!(from["zoning"].contains("/html[1]/body[1]/table[1]/tbody[1]/tr[37]/td[2]/text()[1]"));
    assert!(from["zoning"].contains("/html[1]/body[1]/table[1]/tbody[1]/tr[37]/td[2]/b[1]/text()[1]"));
}

/// A handler that writes the County group with one `extracted` work record listing `units` source-unit paths
/// of the page, as Transform's strip story writes one per capture.
fn extracted(units: usize) -> String {
    format!(
        r#"{LOT_FIELDS}
export async function handler({{ input, writeJson, writeRelationship }}) {{
  {WRITTEN}
  const source_units = [];
  for (let i = 1; i <= {units}; i++) source_units.push(`/html[1]/body[1]/table[2]/tbody[1]/tr[${{Math.ceil(i / 9)}}]/td[${{(i - 1) % 9 + 1}}]/text()[1]`);
  await writeJson('work_extracted', {{ stage: 'extracted', source_units }});
  await writeRelationship({{ type: 'work_has_source_document', name: 'work_extracted_has_source_document', from: 'work_extracted',
    to: input.capture_documents['property-detail'] }});
}}
"#
    )
}

/// The paths `extracted(units)` lists.
fn extracted_units(units: usize) -> Vec<String> {
    (1..=units)
        .map(|i| format!("/html[1]/body[1]/table[2]/tbody[1]/tr[{}]/td[{}]/text()[1]", i.div_ceil(9), (i - 1) % 9 + 1))
        .collect()
}

/// The blocks of a hashed ZIP by CID.
fn blocks(file: &std::path::Path) -> std::collections::BTreeMap<String, Vec<u8>> {
    entries(file)
        .into_iter()
        .map(|(name, bytes)| (name.rsplit_once('/').unwrap().1.trim_end_matches(".json").to_string(), bytes))
        .collect()
}

#[test]
fn a_work_record_that_fits_in_one_block_keeps_its_bytes() {
    // 30,000 paths, about 1.9 MB: under 2 MiB, so the entity is written as it always was.
    let scratch = prepared();
    std::fs::write(scratch.path("extracted.js"), extracted(30_000)).unwrap();
    let ran = package(&scratch, "extracted.js", "out", &["--embed-captures"]);
    assert_eq!(ran.code, 0, "stdout: {}\nstderr: {}", ran.stdout, ran.stderr);
    let expected =
        format!(r#"{{"source_units":{},"stage":"extracted"}}"#, serde_json::to_string(&extracted_units(30_000)).unwrap());
    assert!(expected.len() > 1 << 20 && expected.len() <= 2 << 20, "{}", expected.len());
    let held = blocks(&scratch.path("out/hashed.zip"));
    assert!(held.values().any(|bytes| *bytes == expected.as_bytes()), "the work record is not its canonical bytes");
    assert!(held.values().all(|bytes| !String::from_utf8_lossy(bytes).contains(r#""parts""#)));
}

#[test]
fn a_work_record_over_2_mib_is_split_into_parts_that_hash_validate_and_export() {
    // 60,000 paths, about 3.5 MB: one block would be refused as block_too_large, like the work record of
    // Fulton 14 007800070969 (11,165 sale rows, 3,026,377 bytes).
    let units = 60_000;
    let scratch = prepared();
    std::fs::write(scratch.path("extracted.js"), extracted(units)).unwrap();
    let ran = package(&scratch, "extracted.js", "out", &["--embed-captures"]);
    assert_eq!(ran.code, 0, "stdout: {}\nstderr: {}", ran.stdout, ran.stderr);
    let property = ran.json()["property_cid"].as_str().unwrap().to_string();

    // 1. Every block fits in 1 MiB; the work record holds its paths in parts that join back in order.
    let held = blocks(&scratch.path("out/hashed.zip"));
    let files: std::collections::BTreeMap<&String, Value> =
        held.iter().map(|(cid, bytes)| (cid, serde_json::from_slice(bytes).unwrap())).collect();
    for (cid, bytes) in &held {
        assert!(bytes.len() <= 1 << 20, "{cid} is {} bytes", bytes.len());
    }
    let work: Vec<&Value> = files.values().filter(|value| value["stage"] == "extracted").collect();
    assert_eq!(work.len(), 1);
    let parts = work[0]["source_units"]["parts"].as_array().expect("source_units in parts");
    assert!(parts.len() >= 3, "{}", parts.len());
    // Each part says where it goes: canonical JSON sorts the links by CID.
    let mut held_parts: Vec<&Value> = parts.iter().map(|part| &files[&part["/"].as_str().unwrap().to_string()]).collect();
    held_parts.sort_by_key(|part| part["index"].as_u64().unwrap());
    assert!(held_parts.iter().enumerate().all(|(at, part)| part["index"] == json!(at)));
    let joined: Vec<Value> = held_parts.iter().flat_map(|part| part["items"].as_array().unwrap().clone()).collect();
    assert_eq!(joined, extracted_units(units).into_iter().map(Value::String).collect::<Vec<_>>());

    // 2. The same CAR every run.
    let again = package(&scratch, "extracted.js", "out-again", &["--embed-captures"]);
    assert_eq!(again.code, 0, "{}", again.stdout);
    assert_eq!(ran.json(), again.json());
    assert!(
        std::fs::read(scratch.path("out/property.car")).unwrap()
            == std::fs::read(scratch.path("out-again/property.car")).unwrap()
    );

    // 3. validate takes the property CAR.
    let validated = scratch.run(&["--json", "validate", "out/property.car", "--output-csv", "car-errors.csv"]);
    assert_eq!(validated.code, 0, "{}", scratch.text("car-errors.csv"));

    // 4. county-publish's relink (CID links back to file pointers): validate takes it, and hash gives the same CIDs.
    let link = regex::Regex::new(r#"\{"/":"(b[a-z2-7]{20,100})"\}"#).unwrap();
    let folder = scratch.path(&format!("props/{property}"));
    std::fs::create_dir_all(&folder).unwrap();
    for (cid, bytes) in &held {
        let text = std::str::from_utf8(bytes).unwrap();
        let relinked = link.replace_all(text, |found: &regex::Captures<'_>| match held.contains_key(&found[1]) {
            true => format!(r#"{{"/":"./{}.json"}}"#, &found[1]),
            false => found[0].to_string(),
        });
        std::fs::write(folder.join(format!("{cid}.json")), relinked.as_bytes()).unwrap();
    }
    let validated = scratch.run(&["--json", "validate", "props", "--output-csv", "dir-errors.csv"]);
    assert_eq!(validated.code, 0, "{}", scratch.text("dir-errors.csv"));
    let hashed = scratch.run(&["--json", "hash", "props", "--output-csv", "hash.csv", "--output-car", "county.car"]);
    assert_eq!(hashed.code, 0, "{} {}", hashed.stdout, hashed.stderr);
    let root = ran.json()["groups"][1]["data_cid"].as_str().unwrap().to_string();
    let listed = scratch.text("hash.csv");
    assert!(listed.lines().any(|line| line.starts_with(&format!("{property},")) && line.contains(&root)), "{listed}");

    // 5. validate takes the county CAR, and export-tables writes the work record whole.
    let validated = scratch.run(&["--json", "validate", "county.car", "--output-csv", "county-errors.csv"]);
    assert_eq!(validated.code, 0, "{}", scratch.text("county-errors.csv"));
    let exported = scratch.run(&["--json", "export-tables", "county.car", "--output", "tables"]);
    assert_eq!(exported.code, 0, "{} {}", exported.stdout, exported.stderr);
    assert_eq!(exported.json()["tables"]["work"]["rows"], json!(1), "{}", exported.stdout);

    // 6. A part that is missing, or a split hash would not write, is a finding.
    let first = parts[0]["/"].as_str().unwrap();
    let kept = std::fs::read(folder.join(format!("{first}.json"))).unwrap();
    std::fs::remove_file(folder.join(format!("{first}.json"))).unwrap();
    let broken = scratch.run(&["--json", "validate", "props", "--output-csv", "broken.csv"]);
    assert_eq!(broken.code, 1, "{} {}", broken.stdout, broken.stderr);
    assert!(scratch.text("broken.csv").contains("/source_units/parts/0"), "{}", scratch.text("broken.csv"));
    std::fs::write(folder.join(format!("{first}.json")), kept).unwrap();
}
