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
    scratch.lexicon_source_document();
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

fn transform(scratch: &Scratch, handler: &str, out: &str, embed: bool) -> support::Ran {
    support::zip_dir(&scratch.path("prepared"), &scratch.path("prepared.zip"));
    support::zip_of(&[("handler.js", handler)], &scratch.path("handler.zip"));
    let mut args = vec!["transform", "--input-zip", "prepared.zip", "--transform-zip", "handler.zip", "--output-zip", out];
    if embed {
        args.push("--embed-captures");
    }
    scratch.run(&args)
}

#[test]
fn map_rejects_a_selector_of_the_wrong_kind() {
    let scratch = prepared();
    let handler = MAPPED.replace("map('account', ['zoning']", "map('account', '#zoning'");
    let ran = transform(&scratch, &handler, "out.zip", false);
    assert_eq!(ran.code, 2, "{}", ran.stderr);
    assert!(ran.stderr.contains("capture account is JSON"), "{}", ran.stderr);
}

#[test]
fn map_reads_the_same_values_as_cheerio_and_json_parse() {
    let scratch = prepared();
    let ran = transform(&scratch, MAPPED, "out.zip", false);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    let direct = transform(&scratch, DIRECT, "direct.zip", false);
    assert_eq!(direct.code, 0, "{}", direct.stderr);
    let files = entries(&scratch.path("out.zip"));
    assert_eq!(files, entries(&scratch.path("direct.zip")));
    let property: Value = serde_json::from_slice(&files["data/property.json"]).unwrap();
    assert_eq!(property["zoning"], "R-1");
    assert_eq!(property["property_legal_description_text"], "LOT 1 BLOCK 2 EXAMPLE SUBDIVISION");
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
    let ran = transform(&scratch, handler, "out.zip", false);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
}

fn embedded(scratch: &Scratch, handler: &str) -> Value {
    let ran = transform(scratch, handler, "out.zip", true);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    for args in [
        &["validate", "out.zip", "--output-csv", "errors.csv"][..],
        &["hash", "out.zip", "--output-car", "county.car"],
        &["validate", "county.car", "--output-csv", "errors.csv"],
    ] {
        let ran = scratch.run(args);
        assert_eq!(
            ran.code,
            0,
            "{args:?}: {} {} {}",
            ran.stdout,
            ran.stderr,
            std::fs::read_to_string(scratch.path("errors.csv")).unwrap_or_default()
        );
    }
    let (index, blocks) = support::read_car(&scratch.path("county.car"));
    let shard = &blocks[index["shards"][0]["/"].as_str().unwrap()];
    blocks[shard["groups"][0]["/"].as_str().unwrap()].clone()
}

#[test]
fn direct_reads_keep_the_units_of_each_document_without_claiming_any_mapping() {
    let county = embedded(&prepared(), DIRECT);
    let links = &county["relationships"]["work_has_source_document"];
    assert_eq!(links.as_array().map(Vec::len), Some(2));
    for link in links.as_array().unwrap() {
        let entity = |end: &str| &county["entities"][link[end].as_str().unwrap()];
        let work = entity("from");
        assert_eq!(work["source_document"], link["to"]);
        let paths = match entity("to")["name"].as_str().unwrap() {
            "property-detail" => 5,
            "account" => 4,
            name => panic!("unexpected document {name}"),
        };
        assert_eq!(work["counts"], json!({"extracted":paths,"retained":paths,"mapped":0,"mapped_retained":0}));
        assert_eq!(work["labels"], json!({}));
    }
}

#[test]
fn map_links_each_output_field_to_its_source_units_in_the_car() {
    let handler = MAPPED.replace(
        "  const lot = map",
        "  map('account', ['zoning'], { entity: 'property', field: 'zoning' });\n  const lot = map",
    );
    let county = embedded(&prepared(), &handler);
    let edges = &county["relationships"];
    let lot = &edges["property_has_lot"];
    let (property, lot) = (&lot["from"], &lot["to"]);
    assert!(property.is_string() && lot.is_string());
    assert_eq!(edges["property_has_work"].as_array().unwrap().len(), 2);
    assert_eq!(edges["work_has_source_document"].as_array().unwrap().len(), 2);
    for edge in edges["work_has_source_document"].as_array().unwrap() {
        let cid = &edge["from"];
        let work = &county["entities"][cid.as_str().unwrap()];
        assert_eq!(work["source_document"], edge["to"]);
        assert!(edges["property_has_work"].as_array().unwrap().contains(&json!({"from":property,"to":cid})));
        let name = &county["entities"][edge["to"].as_str().unwrap()]["name"];
        if name == "property-detail" {
            assert_eq!(work["counts"], json!({"extracted":5,"retained":5,"mapped":2,"mapped_retained":2}));
            assert_eq!(
                work["labels"],
                json!({"property":{"entities":[property],"fields":{
                    "property_legal_description_text":[0],"property_type":[1]
                }}})
            );
            continue;
        }
        assert_eq!(name, "account");
        assert_eq!(edges["lot_has_work"], json!([{"from":lot,"to":cid}]));
        assert_eq!(work["counts"], json!({"extracted":4,"retained":4,"mapped":3,"mapped_retained":3}));
        assert_eq!(work["paths"], json!({"$":{".lot":{".sqft":1,".unit":1},".owners[0].name":1,".zoning":1}}));
        assert_eq!(
            work["labels"],
            json!({
                "property":{"entities":[property],"fields":{"zoning":[3]}},
                "lot":{"entities":[lot],"fields":{"lot_area_sqft":[[0,1]]}}
            })
        );
    }
}

#[test]
fn strip_records_replace_the_default_retention_and_leave_only_one_ledger() {
    let handler = MAPPED.replace(
        "  const legal =",
        r#"
    for (const stage of ['extracted', 'retained']) {
        const from = 'strip_work_' + stage + '_1';
        const paths = ['$.lot.sqft', '$.owners[0].name', '$.zoning'];
        if (stage === 'extracted') paths.push('$.lot.unit');
        await writeJson(from, {stage, source_units: paths});
        await writeRelationship({type:'work_has_source_document', name:'rel_' + stage, from, to:input.capture_documents.account});
    }
    const legal ="#,
    );
    let scratch = prepared();
    let county = embedded(&scratch, &handler);
    assert!(!entries(&scratch.path("out.zip")).keys().any(|name| name.contains("strip_work")));
    assert_eq!(county["relationships"]["work_has_source_document"].as_array().unwrap().len(), 2);
    let work = county["entities"].as_object().unwrap().values().find(|value| value["labels"]["lot"].is_object()).unwrap();
    assert_eq!(work["counts"], json!({"extracted":4,"retained":3,"mapped":3,"mapped_retained":2}));
    assert_eq!(work["paths"]["$"][".lot"][".unit"], 0);
}

#[test]
fn only_real_units_are_counted_across_scalar_json_html_and_unsupported_captures() {
    let scratch = prepared();
    let captures = json!({"captures":[
        {"name":"area","path":"area.json"},
        {"name":"page","path":"page.html"},
        {"name":"deed","path":"deed.pdf"},
        {"name":"rows","path":"rows.csv"},
        {"name":"broken","path":"broken.json"}
    ]});
    for (name, text) in [
        ("captures.json", captures.to_string().as_str()),
        ("area.json", "5000"),
        ("page.html", "<div id='value' title='hint'>A<b>B</b></div>"),
        ("rows.csv", "area\n5000"),
        ("broken.json", "{not json"),
    ] {
        std::fs::write(scratch.path(&format!("prepared/{name}")), text).unwrap();
    }
    std::fs::write(scratch.path("prepared/deed.pdf"), b"%PDF-1.5\xff").unwrap();
    let county = embedded(
        &scratch,
        r#"
    export async function handler({ map, writeJson, readCaptureBytes }) {
        readCaptureBytes('deed');
        map('rows', 'body', {entity:'site', class:'lot', field:'lot_area_sqft'});
        const area = Number(map('area', 'body', {entity:'site', class:'lot', field:'lot_area_sqft'}));
        const legal = map('page', '#value', {entity:'property_1', field:'property_legal_description_text'});
        await writeJson('property_1', {parcel_identifier:'123', property_type:'SingleFamily', property_legal_description_text:legal});
        const lot = Object.fromEntries(['lot_type','lot_length_feet','lot_width_feet','landscaping_features','view',
          'fencing_type','fence_height','fence_length','driveway_material','driveway_condition','lot_condition_issues'].map(k=>[k,null]));
        await writeJson('site', {...lot,lot_area_sqft:area});
    }"#,
    );
    let links = county["relationships"]["work_has_source_document"].as_array().unwrap();
    assert_eq!(links.len(), 5);
    for edge in links {
        let name = &county["entities"][edge["to"].as_str().unwrap()]["name"];
        let work = &county["entities"][edge["from"].as_str().unwrap()];
        let (total, mapped) = match name.as_str().unwrap() {
            "area" => (1, 1),
            "page" => (3, 2),
            _ => {
                assert_eq!(work["labels"], json!({}));
                (0, 0)
            }
        };
        assert_eq!(
            work["counts"],
            json!({"extracted":total,"retained":total,"mapped":mapped,"mapped_retained":mapped}),
            "{name}"
        );
    }
}

#[test]
fn json_selectors_use_the_path_of_the_key_or_index_actually_read() {
    let handler = MAPPED.replace("['zoning']", "['owners', '0', 'name']");
    let county = embedded(&prepared(), &handler);
    let work = county["entities"].as_object().unwrap().values().find(|value| value["labels"]["lot"].is_object()).unwrap();
    assert_eq!(work["labels"]["property"]["fields"]["zoning"], json!([2]));
}

#[test]
fn a_real_read_needs_a_written_entity_and_field() {
    for (target, expected) in
        [("entity:'lot_9', field:'lot_area_sqft'", "lot_9.lot_area_sqft"), ("entity:'lot', field:'missing'", "lot.missing")]
    {
        let scratch = prepared();
        let handler = MAPPED.replace("entity: 'lot', field: 'lot_area_sqft'", target);
        let ran = transform(&scratch, &handler, "out.zip", true);
        assert_eq!(ran.code, 2);
        assert!(ran.stderr.contains(expected), "{}", ran.stderr);
        assert!(!scratch.path("out.zip").exists());
    }
}

#[test]
fn map_and_extraction_agree_even_when_the_manifest_misidentifies_a_page() {
    let scratch = prepared();
    let coverage = |county: Value| {
        county["entities"]
            .as_object()
            .unwrap()
            .values()
            .filter(|v| v["counts"].is_object())
            .map(|v| {
                let name = county["entities"][v["source_document"].as_str().unwrap()]["name"].as_str().unwrap().to_owned();
                (name, json!([v["counts"], v["paths"], v["labels"]]))
            })
            .collect::<std::collections::BTreeMap<_, _>>()
    };
    let page = scratch.text("prepared/captures/property-detail.html");
    std::fs::write(scratch.path("prepared/captures/property-detail.html"), format!("\u{feff}{page}")).unwrap();
    let expected = coverage(embedded(&scratch, MAPPED));
    for (html, json) in [("page.json", "page.html"), ("detail.aspx", "account")] {
        let captures = json!({"captures":[{"name":"property-detail","path":html},{"name":"account","path":json}]});
        std::fs::write(scratch.path("prepared/captures.json"), captures.to_string()).unwrap();
        std::fs::copy(scratch.path("prepared/captures/property-detail.html"), scratch.path(&format!("prepared/{html}"))).unwrap();
        std::fs::copy(scratch.path("prepared/captures/account.json"), scratch.path(&format!("prepared/{json}"))).unwrap();
        assert_eq!(coverage(embedded(&scratch, MAPPED)), expected);
    }
}

#[test]
fn a_deep_document_gets_an_empty_ledger_only_when_no_mapping_would_be_lost() {
    let scratch = prepared();
    let deep = format!("<div id='legal'>LOT 1</div><div id='use'>Single Family</div>{}", "<font>x".repeat(130));
    std::fs::write(scratch.path("prepared/captures/property-detail.html"), deep).unwrap();
    let direct = transform(&scratch, DIRECT, "direct.zip", true);
    assert_eq!(direct.code, 0, "{}", direct.stderr);
    assert!(direct.stderr.contains("source_document_property_detail") && direct.stderr.contains("124"), "{}", direct.stderr);
    let files = entries(&scratch.path("direct.zip"));
    let work: Value = serde_json::from_slice(&files["data/work_ledger_2.json"]).unwrap();
    assert_eq!(work["counts"], json!({"extracted":0,"retained":0,"mapped":0,"mapped_retained":0}));
    let mapped = transform(&scratch, MAPPED, "mapped.zip", true);
    assert_eq!(mapped.code, 2, "{}", mapped.stderr);
    assert!(mapped.stderr.contains("nest deeper"), "{}", mapped.stderr);
}

#[test]
fn an_unrepresentable_json_key_does_not_silently_drop_real_reads() {
    let scratch = prepared();
    std::fs::write(scratch.path("prepared/captures/account.json"), r#"{"\ud800":1,"zoning":"R-1","lot":{"sqft":5000}}"#).unwrap();
    let direct = transform(&scratch, DIRECT, "direct.zip", true);
    assert_eq!(direct.code, 0, "{}", direct.stderr);
    assert!(direct.stderr.contains("account"), "{}", direct.stderr);
    let mapped = transform(&scratch, MAPPED, "mapped.zip", true);
    assert_eq!(mapped.code, 2, "{}", mapped.stderr);
    assert!(mapped.stderr.contains("account"), "{}", mapped.stderr);
}
