//! `map` in the Transform v2 handler API, and the work ledgers of `package`: a handler reads a value and, when the
//! run records work, says where it came from, in the source-unit paths `units` lists; the strip records Transform's
//! handler wrapper writes are folded into the same ledgers.

mod support;

use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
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

/// The snapshot's `work` class is the old per-field record: give it the ledger's shape, as the lexicon defines it
/// from the release that ships the ledger (elephant-xyz/lexicon, feat/work-ledger).
fn ledger_lexicon(scratch: &Scratch) {
    let manifest: Value = serde_json::from_str(&scratch.text("schemas/manifest.json")).unwrap();
    let file = format!("schemas/{}.json", manifest["work"]["ipfsCid"].as_str().unwrap());
    let count = json!({ "type": "integer", "minimum": 0 });
    let work = json!({
        "$schema": "https://json-schema.org/draft-07/schema#",
        "title": "work",
        "type": "object",
        "additionalProperties": false,
        "required": ["version", "source_document", "counts", "labels", "paths", "shapes"],
        "properties": {
            "version": { "type": "integer", "minimum": 1 },
            "source_document": { "type": "string" },
            "counts": {
                "type": "object",
                "additionalProperties": false,
                "required": ["extracted", "retained", "mapped", "mapped_retained"],
                "properties": { "extracted": count, "retained": count, "mapped": count, "mapped_retained": count }
            },
            "labels": { "type": "object" },
            "paths": { "type": "object" },
            "shapes": { "type": "array", "items": { "type": "object" } }
        }
    });
    std::fs::write(scratch.path(&file), work.to_string()).unwrap();
}

/// A prepared input with the fixture page and a JSON capture, and the work-aware lexicon snapshot.
fn prepared() -> Scratch {
    let scratch = Scratch::new();
    scratch.copy("lexicon-work", "schemas");
    ledger_lexicon(&scratch);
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

/// The work ledgers of a County block, by their CID.
fn ledgers(county: &Value) -> BTreeMap<String, Value> {
    let entities = county["entities"].as_object().unwrap();
    entities.iter().filter(|(_, entity)| entity.get("labels").is_some()).map(|(cid, work)| (cid.clone(), work.clone())).collect()
}

/// The work ledgers of a County block by the name of their capture, which stands for the `source_document` CID, and
/// with each entity CID in `labels` given as the entity it is (`property` or `lot`).
fn named(county: &Value) -> BTreeMap<String, Value> {
    let entities = county["entities"].as_object().unwrap();
    let name = |cid: &Value| {
        let entity = &entities[cid.as_str().unwrap()];
        json!(if entity.get("parcel_identifier").is_some() { "property" } else { "lot" })
    };
    let mut named = BTreeMap::new();
    for mut work in ledgers(county).into_values() {
        let document = entities[work["source_document"].as_str().unwrap()]["name"].as_str().unwrap().to_string();
        work["source_document"] = json!(document);
        for group in work["labels"].as_object_mut().unwrap().values_mut() {
            for entity in group["entities"].as_array_mut().unwrap() {
                *entity = name(entity);
            }
        }
        named.insert(document, work);
    }
    named
}

/// The entities of a County block other than its work ledgers.
fn data(county: &Value) -> Value {
    let entities = county["entities"].as_object().unwrap();
    entities.iter().filter(|(_, entity)| entity.get("labels").is_none()).map(|(k, v)| (k.clone(), v.clone())).collect()
}

/// The (from, to) pairs of a relationship type.
fn edges(county: &Value, kind: &str) -> BTreeSet<(String, String)> {
    let list = county["relationships"][kind].as_array().cloned().unwrap_or_default();
    list.iter().map(|edge| (edge["from"].as_str().unwrap().to_string(), edge["to"].as_str().unwrap().to_string())).collect()
}

/// Every edge a ledger implies: from each entity it names, by `<class>_has_work`, and to its document.
fn assert_linked(county: &Value) {
    let works = ledgers(county);
    let mut named: BTreeMap<String, BTreeSet<(String, String)>> = BTreeMap::new();
    for (cid, work) in &works {
        for (label, group) in work["labels"].as_object().unwrap() {
            for entity in group["entities"].as_array().unwrap() {
                named.entry(format!("{label}_has_work")).or_default().insert((entity.as_str().unwrap().into(), cid.clone()));
            }
        }
    }
    let kinds: BTreeSet<String> =
        county["relationships"].as_object().unwrap().keys().filter(|kind| kind.ends_with("_has_work")).cloned().collect();
    assert_eq!(kinds, named.keys().cloned().collect());
    for (kind, pairs) in named {
        assert_eq!(edges(county, &kind), pairs, "{kind}");
    }
    let documents = works.iter().map(|(cid, work)| (cid.clone(), work["source_document"].as_str().unwrap().into())).collect();
    assert_eq!(edges(county, "work_has_source_document"), documents);
}

#[test]
fn record_work_writes_one_ledger_per_source_document_of_the_paths_units_lists() {
    let scratch = prepared();
    let recorded = package(&scratch, "mapped.js", "out-on", &["--embed-captures", "--record-work"]);
    assert_eq!(recorded.code, 0, "stdout: {}\nstderr: {}", recorded.stdout, recorded.stderr);
    let plain = package(&scratch, "direct.js", "out-off", &["--embed-captures"]);
    assert_eq!(plain.code, 0, "stdout: {}\nstderr: {}", plain.stdout, plain.stderr);

    let on = county(&scratch, "out-on", &recorded.json());
    let off = county(&scratch, "out-off", &plain.json());
    // one per capture mapped from; missing keys and null values are not units, so they map nothing
    let counts = |mapped: usize| json!({ "extracted": 0, "retained": 0, "mapped": mapped, "mapped_retained": 0 });
    assert_eq!(
        named(&on),
        BTreeMap::from([
            (
                "account".to_string(),
                json!({
                    "version": 1, "source_document": "account", "counts": counts(3), "shapes": [],
                    "paths": { "$": { ".lot": { ".sqft": null, ".unit": null }, ".zoning": null } },
                    "labels": {
                        "lot": { "entities": ["lot"], "fields": { "lot_area_sqft": [[0, 1]] } },
                        "property": { "entities": ["property"], "fields": { "zoning": [2] } }
                    }
                })
            ),
            (
                "property-detail".to_string(),
                json!({
                    "version": 1, "source_document": "property-detail", "counts": counts(2), "shapes": [],
                    "paths": { "/html[1]/body[1]/div[{1,2}]/text()[1]": null },
                    "labels": {
                        "property": { "entities": ["property"], "fields": { "property_legal_description_text": [0], "property_type": [1] } }
                    }
                })
            ),
        ])
    );

    // the paths are the ones `units` lists for the same captures
    let mut listed = BTreeSet::new();
    for capture in ["property-detail.html", "account.json"] {
        let ran = scratch.run(&["--json", "units", &format!("prepared/captures/{capture}")]);
        assert_eq!(ran.code, 0, "{}", ran.stderr);
        listed.extend(ran.json()["paths"].as_array().unwrap().iter().map(|unit| unit["path"].as_str().unwrap().to_string()));
    }
    for path in ["/html[1]/body[1]/div[1]/text()[1]", "/html[1]/body[1]/div[2]/text()[1]", "$.lot.sqft", "$.lot.unit", "$.zoning"]
    {
        assert!(listed.contains(path), "{path} not in {listed:?}");
    }

    // each ledger is linked from every entity it names and to its capture's source_document
    assert_linked(&on);

    // every other entity and value is the one the plain run wrote
    assert_eq!(data(&on), off["entities"]);

    // a CAR with work ledgers validates and exports as any other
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

/// Thousands of units through `map`, more than one call carries: every leaf of the polygon, a unit mapped to a
/// second field, a unit and field mapped on two entities, and a selection mapped twice.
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

const LOT_FIELDS: &str =
    "const LOT = Object.fromEntries(['lot_type', 'lot_length_feet', 'lot_width_feet', 'landscaping_features', \
    'view', 'fencing_type', 'fence_height', 'fence_length', 'driveway_material', 'driveway_condition', \
    'lot_condition_issues'].map((key) => [key, null]));";

#[test]
fn record_work_of_thousands_of_units_maps_every_one() {
    let scratch = prepared();
    let points: Vec<Value> = (0..POINTS).map(|at| json!([at as f64 * 1.5, at as f64 * 2.25])).collect();
    let account = json!({ "zoning": "R-1", "pts": points });
    std::fs::write(scratch.path("prepared/captures/account.json"), account.to_string()).unwrap();
    std::fs::write(scratch.path("many-mapped.js"), many_mapped()).unwrap();

    let mapped = package(&scratch, "many-mapped.js", "out-mapped", &["--embed-captures", "--record-work"]);
    assert_eq!(mapped.code, 0, "stdout: {}\nstderr: {}", mapped.stdout, mapped.stderr);
    let county = county(&scratch, "out-mapped", &mapped.json());
    let works = ledgers(&county);
    let [work] = works.values().collect::<Vec<_>>()[..] else { panic!("one ledger: {works:?}") };
    // every leaf and the zoning ($.zoning sorts last); on the property every leaf and the zoning, on the lot the two
    // leaves of the first point and the zoning
    assert_eq!(work["counts"]["mapped"], 2 * POINTS + 1);
    let (property, lot) = (&work["labels"]["property"]["fields"], &work["labels"]["lot"]["fields"]);
    assert_eq!(property["zoning"], json!([(0..=2 * POINTS).collect::<Vec<_>>()]));
    assert_eq!(lot["lot_area_sqft"][0].as_array().unwrap().len(), 2);
    assert_eq!(lot["zoning"], json!([2 * POINTS]));
    assert_linked(&county);
    let validated = scratch.run(&["--json", "validate", "out-mapped/property.car", "--output-csv", "errors.csv"]);
    assert_eq!(validated.code, 0, "{}", scratch.text("errors.csv"));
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
    // Each walked selector records exactly the units its searched twin records.
    let works = named(&county);
    let fields = &works["property-detail"]["labels"]["property"]["fields"];
    assert_eq!(fields["zoning"], fields["property_legal_description_text"]);
    // both twins of a cell: its text and its `<b>`'s, a subtree two rows share
    let table = json!({ "/tr[37]/td[2]": [0], "/tr[3]": { "/td[1]/text()[1]": null, "/td[2]": [0] } });
    let paths =
        json!({ "/html[1]/body[1]": { "/p[2]/text()[1]": null, "/span[1]/text()[1]": null, "/table[1]/tbody[1]": table } });
    assert_eq!(works["property-detail"]["paths"], paths);
    assert_eq!(works["property-detail"]["shapes"], json!([{ "/b[1]/text()[1]": null, "/text()[1]": null }]));
}

/// `handler` wrapped as Transform's `wrapHandlerWithWork` wraps a county handler: after it, per page, the strip
/// records `strip_work_extracted_<n>` and `strip_work_retained_<n>` linked to the page's `source_document`.
/// `$.lot.unit` is mapped but stripped, and the `use` div is mapped but never extracted.
fn stripped(handler: &str) -> String {
    let strip = json!({
        "property-detail": {
            "extracted": ["/html[1]/body[1]/h1[1]/text()[1]", "/html[1]/body[1]/div[1]/text()[1]", "/html[1]/head[1]/title[1]/text()[1]"],
            "retained": ["/html[1]/body[1]/div[1]/text()[1]"],
        },
        "account": {
            "extracted": ["$.zoning", "$.lot.sqft", "$.lot.unit", "$.owners[0].name"],
            "retained": ["$.zoning", "$.lot.sqft", "$.owners[0].name"],
        },
    });
    let wrapped = handler.replace("export async function handler(", "async function county(");
    format!(
        r#"{wrapped}
const STRIP = {strip};
export async function handler(ctx) {{
  await county(ctx);
  let n = 0;
  for (const [name, lists] of Object.entries(STRIP)) {{
    n += 1;
    for (const stage of ['extracted', 'retained']) {{
      const entity = `strip_work_${{stage}}_${{n}}`;
      await ctx.writeJson(entity, {{ stage, source_units: lists[stage] }});
      await ctx.writeRelationship({{ type: 'work_has_source_document', name: `rel_${{entity}}_has_source_document`, from: entity,
        to: ctx.input.capture_documents[name] }});
    }}
  }}
}}
"#
    )
}

#[test]
fn strip_records_become_ledgers_without_record_work() {
    let scratch = prepared();
    std::fs::write(scratch.path("stripped.js"), stripped(DIRECT)).unwrap();
    let ran = package(&scratch, "stripped.js", "out-strip", &["--embed-captures"]);
    assert_eq!(ran.code, 0, "stdout: {}\nstderr: {}", ran.stdout, ran.stderr);
    let plain = package(&scratch, "direct.js", "out-plain", &["--embed-captures"]);
    assert_eq!(plain.code, 0, "stdout: {}\nstderr: {}", plain.stdout, plain.stderr);
    let (strip, plain) = (county(&scratch, "out-strip", &ran.json()), county(&scratch, "out-plain", &plain.json()));

    let account = json!({ "$": { ".lot": { ".sqft": 1, ".unit": 0 }, ".owners[0].name": 1, ".zoning": 1 } });
    let page = json!({ "/html[1]": { "/body[1]": { "/div[1]/text()[1]": 1, "/h1[1]/text()[1]": 0 }, "/head[1]/title[1]/text()[1]": 0 } });
    let ledger = |document: &str, counts: [usize; 2], paths: &Value| {
        let counts = json!({ "extracted": counts[0], "retained": counts[1], "mapped": 0, "mapped_retained": 0 });
        let work =
            json!({ "version": 1, "source_document": document, "counts": counts, "labels": {}, "paths": paths, "shapes": [] });
        (document.to_string(), work)
    };
    assert_eq!(named(&strip), BTreeMap::from([ledger("account", [4, 3], &account), ledger("property-detail", [3, 1], &page)]));
    // the strip records themselves are not written: only the ledgers and their links to the documents
    assert_linked(&strip);
    assert_eq!(data(&strip), plain["entities"]);
    let validated = scratch.run(&["--json", "validate", "out-strip/property.car", "--output-csv", "errors.csv"]);
    assert_eq!(validated.code, 0, "{}", scratch.text("errors.csv"));
}

#[test]
fn record_work_and_the_strip_share_one_ledger_per_source_document() {
    let scratch = prepared();
    std::fs::write(scratch.path("stripped.js"), stripped(MAPPED)).unwrap();
    let ran = package(&scratch, "stripped.js", "out-1", &["--embed-captures", "--record-work"]);
    assert_eq!(ran.code, 0, "stdout: {}\nstderr: {}", ran.stdout, ran.stderr);
    let county = county(&scratch, "out-1", &ran.json());

    // `$.lot.unit` stays mapped but stripped (0), the `use` div mapped but never extracted (null)
    let works = named(&county);
    assert_eq!(
        works["account"],
        json!({
            "version": 1, "source_document": "account", "shapes": [],
            "counts": { "extracted": 4, "retained": 3, "mapped": 3, "mapped_retained": 2 },
            "paths": { "$": { ".lot": { ".sqft": 1, ".unit": 0 }, ".owners[0].name": 1, ".zoning": 1 } },
            "labels": {
                "lot": { "entities": ["lot"], "fields": { "lot_area_sqft": [[0, 1]] } },
                "property": { "entities": ["property"], "fields": { "zoning": [3] } }
            }
        })
    );
    assert_eq!(
        works["property-detail"],
        json!({
            "version": 1, "source_document": "property-detail", "shapes": [],
            "counts": { "extracted": 3, "retained": 1, "mapped": 2, "mapped_retained": 1 },
            "paths": { "/html[1]": {
                "/body[1]": { "/div[1]/text()[1]": 1, "/div[2]/text()[1]": null, "/h1[1]/text()[1]": 0 },
                "/head[1]/title[1]/text()[1]": 0
            } },
            "labels": {
                "property": { "entities": ["property"], "fields": { "property_legal_description_text": [0], "property_type": [1] } }
            }
        })
    );

    assert_linked(&county);
    let validated = scratch.run(&["--json", "validate", "out-1/property.car", "--output-csv", "errors.csv"]);
    assert_eq!(validated.code, 0, "{}", scratch.text("errors.csv"));

    // the same input gives the same bytes
    let again = package(&scratch, "stripped.js", "out-2", &["--embed-captures", "--record-work"]);
    assert_eq!(again.json(), ran.json());
    assert_eq!(
        std::fs::read(scratch.path("out-2/property.car")).unwrap(),
        std::fs::read(scratch.path("out-1/property.car")).unwrap()
    );
}

#[test]
fn a_strip_record_of_another_shape_fails_the_parcel() {
    let scratch = prepared();
    std::fs::write(
        scratch.path("bad.js"),
        stripped(DIRECT).replace("{ stage, source_units: lists[stage] }", "{ stage, source_units: [1] }"),
    )
    .unwrap();
    let ran = package(&scratch, "bad.js", "out", &["--embed-captures"]);
    assert_eq!(ran.code, 1, "stdout: {}", ran.stdout);
    assert!(ran.json()["message"].as_str().unwrap().contains("strip_work_extracted_1 is not"), "{}", ran.stdout);
}

/// A page whose text nests `levels` deep, every level holding text, as its strip records would list it.
fn deep(scratch: &Scratch, levels: usize) -> support::Ran {
    let paths: Vec<String> = (0..levels).map(|at| format!("/html[1]{}/text()[1]", "/div[1]".repeat(at))).collect();
    let units = format!("{{ stage, source_units: name === 'account' ? lists[stage] : {} }}", json!(paths));
    std::fs::write(scratch.path("deep.js"), stripped(DIRECT).replace("{ stage, source_units: lists[stage] }", &units)).unwrap();
    package(scratch, "deep.js", &format!("out-{levels}"), &["--embed-captures"])
}

/// The ledger of a page nested deeper than a packed data group can hold as JSON fails the parcel, naming the
/// document, rather than writing a block that does not parse.
#[test]
fn a_ledger_nested_deeper_than_json_readers_take_fails_the_parcel() {
    let scratch = prepared();
    let deepest = deep(&scratch, 124);
    assert_eq!(deepest.code, 0, "stdout: {}", deepest.stdout);
    let validated = scratch.run(&["--json", "validate", "out-124/property.car", "--output-csv", "errors.csv"]);
    assert_eq!(validated.code, 0, "{}", scratch.text("errors.csv"));
    let deeper = deep(&scratch, 125);
    assert_eq!(deeper.code, 1, "stdout: {}", deeper.stdout);
    let message = deeper.json()["message"].as_str().unwrap().to_string();
    assert!(message.starts_with("The work ledger of ") && message.contains("nest deeper than 124"), "{message}");
}

#[test]
fn a_source_unit_of_too_many_steps_fails_the_parcel() {
    let scratch = prepared();
    let long = format!("$.{}", vec!["a"; 2000].join("."));
    let units = format!("{{ stage, source_units: name === 'account' ? [{}] : lists[stage] }}", json!(long));
    std::fs::write(scratch.path("long.js"), stripped(DIRECT).replace("{ stage, source_units: lists[stage] }", &units)).unwrap();
    let ran = package(&scratch, "long.js", "out", &["--embed-captures"]);
    assert_eq!(ran.code, 1, "stdout: {}", ran.stdout);
    assert!(ran.json()["message"].as_str().unwrap().contains("more than 1024 steps"), "{}", ran.stdout);
}
