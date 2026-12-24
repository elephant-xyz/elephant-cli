//! A county publication names a data group without the stray spaces the lexicon label may carry
//! (`HOA` for the lexicon's `"HOA "`, manifest key `HOA_`). `transform` must find the group and write
//! the root label exactly as the lexicon spells it, so `validate` accepts it.

mod support;

use serde_json::{json, Value};
use support::{entries, write_file, zip_of, Scratch};

fn args(line: &str) -> Vec<&str> {
    line.split(' ').collect()
}

fn root_label(zip: &std::path::Path, group: &str) -> Value {
    let files = entries(zip);
    let (_, bytes) = files.iter().find(|(name, _)| name.ends_with(&format!("{group}.json"))).expect("root file in output");
    serde_json::from_slice::<Value>(bytes).unwrap()["label"].clone()
}

#[test]
fn publication_without_trailing_space_finds_the_lexicon_group_and_keeps_its_label() {
    let scratch = Scratch::new();
    scratch.lexicon();
    let manifest: Value = serde_json::from_str(&scratch.text("schemas/manifest.json")).unwrap();
    let group = manifest["HOA_"]["ipfsCid"].as_str().expect("fixture lexicon has the HOA_ group").to_string();

    let conf = scratch.path("hoa-conf");
    write_file(
        &conf,
        "states/FL/Example/manifest.yaml",
        "\
version: 1
sources:
  assessor: {mode: direct, host: assessor.example.org}
datasets:
  parcels: {sources: [assessor]}
transforms:
  hoa: {dataset: parcels}
publications:
  HOA: [hoa]
",
    );
    write_file(&conf, "states/FL/Example/sources/assessor/prepare/handler.js", "export async function fetch() {}\n");
    write_file(
        &conf,
        "states/FL/Example/transforms/hoa/handler.js",
        r#"export async function handler({ input, writeJson, writeRelationship }) {
  const request = input.captures.captures[0].request;
  const source = { ...request, multiValueQueryString: null, body: null, json: null, headers: null };
  await writeJson('property', {
    source_http_request: source,
    request_identifier: 'PARCEL-001',
    parcel_identifier: 'PARCEL-001',
    property_legal_description_text: null,
    property_type: 'SingleFamily',
  });
  await writeJson('homeowners_association', {
    source_http_request: source,
    request_identifier: 'PARCEL-001',
    homeowners_association_name: null,
    homeowners_association_type: null,
    homeowners_association_amount: 42,
    homeowners_association_year: 2026,
    homeowners_association_fee_frequency: 'Monthly',
    amenities: null,
    security_features: null,
    sunbiz_document_number: null,
    company_cid: null,
    property_manager_cid: null,
  });
  await writeRelationship({
    type: 'property_has_homeowners_association',
    name: 'rel_hoa',
    from: 'property',
    to: 'homeowners_association',
  });
}
"#,
    );
    let captures = json!({
        "version": 2,
        "request_identifier": "PARCEL-001",
        "captures": [{
            "name": "parcel-detail",
            "path": "captures/parcel-detail.json",
            "type": "json",
            "request": { "method": "GET", "url": "https://assessor.example.org/parcel/PARCEL-001" }
        }]
    })
    .to_string();
    zip_of(&[("captures.json", &captures), ("captures/parcel-detail.json", "{}")], &scratch.path("prepared.zip"));

    let env = [("ELEPHANT_CLI_CONFIGURATIONS", conf.to_str().unwrap())];
    let run = scratch.run_with(
        &args("--json transform --state FL --county Example --transform hoa --input-zip prepared.zip --output-zip out.zip --offline"),
        &env,
    );
    assert_eq!(run.code, 0, "transform must find the HOA_ group: {}\n{}", run.stdout, run.stderr);
    assert_eq!(root_label(&scratch.path("out.zip"), &group), json!("HOA "));
}
