//! Seedless Mortgage groups: a Mortgage group with no Seed, its loan linked to the address it
//! secures and not to a parcel, validated, hashed and listed in a county CAR by its own root CID
//! (`group_cid`) instead of a `property_cid`. Only a Mortgage group may go without a Seed.
//!
//! The schema cache is `tests/fixtures/lexicon-mortgage`: the live lexicon after lexicon PR 236,
//! whose Mortgage group requires only `source_http_request_has_source_document`.

mod support;

use serde_json::{json, Value};
use support::{read_car, Scratch};

/// The Mortgage group schema of `lexicon-mortgage`.
const MORTGAGE: &str = "bafkreibtzseceeapegbz2amjltnp5paitkk4jrarl73yzxyl7bnz7skujq";

fn scratch() -> Scratch {
    let scratch = Scratch::new();
    scratch.copy("lexicon-mortgage", "schemas");
    scratch
}

/// Every shard entry of a county CAR, in order.
fn entries(car: &str, scratch: &Scratch) -> Vec<Value> {
    let (index, blocks) = read_car(&scratch.path(car));
    assert_eq!(index["label"], "CountyIndex");
    let shards = index["shards"].as_array().unwrap();
    shards.iter().flat_map(|shard| blocks[shard["/"].as_str().unwrap()]["properties"].as_array().unwrap().clone()).collect()
}

#[test]
fn validates_a_mortgage_group_with_no_seed() {
    let scratch = scratch();
    scratch.copy("seedless/mortgage", "loan");
    let ran = scratch.run(&["--json", "validate", "loan", "--output-csv", "errors.csv"]);
    assert_eq!(ran.code, 0, "{}\n{}", ran.stdout, scratch.text("errors.csv"));
    assert_eq!(ran.json()["data_groups"], json!(1));
}

#[test]
fn hashes_a_seedless_group_by_its_own_root_cid_into_a_car_validate_accepts() {
    let scratch = scratch();
    scratch.copy("seedless/mortgage", "loan");
    let args = ["--json", "hash", "loan", "--output-zip", "hashed.zip", "--output-csv", "hash.csv", "--output-car", "county.car"];
    let ran = scratch.run(&args);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    let summary = ran.json();
    let group = summary["group_cid"].as_str().expect("group_cid").to_string();
    assert_eq!(summary["property_cid"], Value::Null);
    assert_eq!(
        entries("county.car", &scratch),
        vec![json!({ "data_groups": { MORTGAGE: { "/": group } }, "group_cid": { "/": group } })]
    );
    // the hashed ZIP is filed under the group, and the CSV leaves the property column empty
    assert!(support::entries(&scratch.path("hashed.zip")).keys().all(|name| name.starts_with(&format!("{group}/"))));
    assert_eq!(
        scratch.rows("hash.csv"),
        vec![vec![String::new(), MORTGAGE.to_string(), group.clone(), "mortgage.json".to_string(), String::new()]]
    );
    // the text report names it as a group
    let text = scratch.run(&args[1..]);
    assert!(text.stdout.contains(&format!("Group CID:           {group}")), "{}", text.stdout);
    let checked = scratch.run(&["--json", "validate", "county.car", "--output-csv", "errors.csv"]);
    assert_eq!(checked.code, 0, "{}\n{}", checked.stdout, scratch.text("errors.csv"));
    assert_eq!(checked.json()["data_groups"], json!(1));
}

#[test]
fn lists_seeded_properties_by_property_cid_and_seedless_groups_by_group_cid_in_one_car() {
    let scratch = scratch();
    scratch.copy("lexicon", "schemas");
    scratch.copy("lexicon-mortgage", "schemas");
    scratch.copy("validate/clean", "county/house");
    scratch.copy("seedless/mortgage", "county/loan");
    let ran = scratch.run(&[
        "--json",
        "hash",
        "county",
        "--output-zip",
        "hashed",
        "--output-csv",
        "hash.csv",
        "--output-car",
        "county.car",
    ]);
    assert_eq!((ran.code, &ran.json()["succeeded"]), (0, &json!(2)), "{}", ran.stderr);
    let listed = entries("county.car", &scratch);
    let keys: Vec<Vec<&String>> = listed.iter().map(|entry| entry.as_object().unwrap().keys().collect()).collect();
    assert_eq!(keys, vec![vec!["data_groups", "property_cid"], vec!["data_groups", "group_cid"]]);
    assert_eq!(listed[1]["data_groups"][MORTGAGE], listed[1]["group_cid"]);
}

#[test]
fn keeps_refusing_any_other_data_group_with_no_seed() {
    let scratch = scratch();
    scratch.copy("lexicon", "schemas");
    scratch.copy("validate/clean", "house");
    std::fs::remove_file(scratch.path("house/seed.json")).unwrap();
    let ran = scratch.run(&["hash", "house", "--output-zip", "hashed.zip", "--output-csv", "hash.csv"]);
    assert_eq!(ran.code, 2, "{}", ran.stderr);
    assert!(
        ran.stderr.contains(
            "the property has no Seed data group (only a Mortgage group may go without one; found Property Management)"
        ),
        "{}",
        ran.stderr
    );
}

#[test]
fn refuses_a_seedless_folder_that_holds_more_than_one_data_group() {
    let scratch = scratch();
    scratch.copy("seedless/mortgage", "loan");
    std::fs::copy(scratch.path("loan/mortgage.json"), scratch.path("loan/second.json")).unwrap();
    let ran = scratch.run(&["hash", "loan", "--output-zip", "hashed.zip", "--output-csv", "hash.csv"]);
    assert_eq!(ran.code, 2, "{}", ran.stderr);
    assert!(
        ran.stderr.contains("a Mortgage group without a Seed is keyed by its own root CID, so it must be the only data group in its folder; found 2: mortgage.json, second.json"),
        "{}",
        ran.stderr
    );
}

#[test]
fn exports_tables_from_a_car_with_a_seedless_group() {
    let scratch = scratch();
    scratch.copy("seedless/mortgage", "loan");
    let ran = scratch.run(&[
        "--json",
        "hash",
        "loan",
        "--output-zip",
        "hashed.zip",
        "--output-csv",
        "hash.csv",
        "--output-car",
        "county.car",
    ]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    let exported = scratch.run(&["--json", "export-tables", "county.car", "--output", "tables"]);
    assert_eq!(exported.code, 0, "{}\n{}", exported.stdout, exported.stderr);
    let tables = exported.json()["tables"].clone();
    assert_eq!(
        (&tables["properties"]["rows"], &tables["loan"]["rows"], &tables["loan_has_address"]["rows"]),
        (&json!(0), &json!(1), &json!(1)),
        "{tables}"
    );
    // the loan belongs to no property: its property_cid is null, its data_group_cid the group
    let file = std::fs::File::open(scratch.path("tables/loan/part-00000.parquet")).unwrap();
    let reader = parquet::file::reader::SerializedFileReader::new(file).unwrap();
    let row = parquet::file::reader::FileReader::get_row_iter(&reader, None).unwrap().next().unwrap().unwrap().to_json_value();
    let group = ran.json()["group_cid"].clone();
    assert_eq!(
        (&row["property_cid"], &row["data_group_cid"], &row["loan_identifier"]),
        (&Value::Null, &json!(MORTGAGE), &json!("12031:2020000001")),
        "{row} {group}"
    );
}

#[test]
fn flags_a_car_that_lists_any_other_data_group_by_group_cid() {
    let scratch = scratch();
    scratch.copy("lexicon", "schemas");
    scratch.copy("validate/clean", "house");
    let ran = scratch.run(&[
        "hash",
        "house",
        "--linked",
        "--output-zip",
        "hashed.zip",
        "--output-csv",
        "hash.csv",
        "--output-car",
        "house.car",
    ]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    // the same blocks, the Property Management group listed alone by group_cid
    let (_, blocks) = read_car(&scratch.path("house.car"));
    let rows = scratch.rows("hash.csv");
    let row = rows.iter().find(|row| row[3] == "property_management.json").unwrap();
    let (schema, root) = (row[1].clone(), row[2].clone());
    let mut kept: Vec<support::Block> = blocks
        .values()
        .filter(|value| value.get("properties").is_none() && value.get("shards").is_none())
        .map(support::node)
        .collect();
    let shard =
        support::node(&json!({ "properties": [{ "data_groups": { schema: { "/": root } }, "group_cid": { "/": root } }] }));
    let index =
        support::node(&json!({ "label": "CountyIndex", "properties": 1, "shards": [support::link(&shard.cid)], "version": 1 }));
    kept.push(shard);
    kept.push(index.clone());
    support::write_car(&scratch.path("county.car"), &index.cid, &kept);
    let checked = scratch.run(&["validate", "county.car", "--output-csv", "errors.csv"]);
    assert_eq!(checked.code, 1, "{}", checked.stdout);
    assert!(
        scratch.text("errors.csv").contains("a data group listed by group_cid, without a Seed, must be a Mortgage group"),
        "{}",
        scratch.text("errors.csv")
    );
}

/// A Mortgage handler that writes one loan and the address it secures, linking the parcel only
/// when the input has one.
const MORTGAGE_HANDLER: &str = r#"
export async function handler({ input, readCapture, writeJson, writeRelationship }) {
  const loan = JSON.parse(await readCapture('loan'));
  await writeJson('loan_1', loan);
  await writeJson('address_1', { unnormalized_address: loan.property_address_as_written });
  await writeRelationship({ type: 'loan_has_address', name: 'loan_has_address_1', from: 'loan_1', to: 'address_1' });
  if (input.parcel) await writeRelationship({ type: 'parcel_has_loan', name: 'parcel_has_loan_1', from: 'parcel', to: 'loan_1' });
}
"#;

/// A prepared input with only captures: the loan as JSON, no address.json or parcel.json.
fn seedless_input(scratch: &Scratch, handler: &str) {
    let loan = scratch.text("loan/loan.json");
    let captures = r#"{"version":2,"sourceUrl":"https://or.duvalclerk.com/Details/GetDocumentByInstrumentNumber/OR/2020000001","captures":[{"name":"loan","path":"captures/loan.json"}]}"#;
    support::zip_of(&[("captures.json", captures), ("captures/loan.json", &loan)], &scratch.path("prepared.zip"));
    support::zip_of(&[("handler.js", handler)], &scratch.path("handler.zip"));
}

#[test]
fn transforms_a_mortgage_input_with_no_seed_files_into_a_seedless_group_hash_and_validate_accept() {
    let scratch = scratch();
    scratch.copy("seedless/mortgage", "loan");
    seedless_input(&scratch, MORTGAGE_HANDLER);
    let args = [
        "transform",
        "--input-zip",
        "prepared.zip",
        "--transform-zip",
        "handler.zip",
        "--data-group",
        "Mortgage",
        "--embed-captures",
        "--output-zip",
        "out.zip",
    ];
    let ran = scratch.run(&args);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    // the handler saw no parcel: no Seed record and no parcel_has_loan
    let names: Vec<String> = support::entries(&scratch.path("out.zip")).into_keys().collect();
    let seeded = ["/parcel.json", "/address.json", "/parcel_has_loan_1.json"];
    assert!(!names.iter().any(|name| seeded.iter().any(|end| name.ends_with(end))), "{names:?}");
    assert!(names.iter().any(|name| name.ends_with("/loan_has_address_1.json")), "{names:?}");
    std::fs::create_dir(scratch.path("group")).unwrap();
    let unzipped =
        std::process::Command::new("unzip").args(["-q", "../out.zip"]).current_dir(scratch.path("group")).status().unwrap();
    assert!(unzipped.success());
    let hashed = scratch.run(&[
        "--json",
        "hash",
        "group/data",
        "--output-zip",
        "hashed.zip",
        "--output-csv",
        "hash.csv",
        "--output-car",
        "county.car",
    ]);
    assert_eq!(hashed.code, 0, "{}", hashed.stderr);
    assert!(hashed.json()["group_cid"].is_string(), "{}", hashed.stdout);
    let checked = scratch.run(&["validate", "county.car", "--output-csv", "errors.csv"]);
    assert_eq!(checked.code, 0, "{}\n{}", checked.stdout, scratch.text("errors.csv"));
}

#[test]
fn keeps_requiring_the_seed_files_for_any_other_data_group() {
    let scratch = scratch();
    scratch.copy("seedless/mortgage", "loan");
    seedless_input(&scratch, "export async function handler() {}");
    let ran = scratch.run(&[
        "transform",
        "--input-zip",
        "prepared.zip",
        "--transform-zip",
        "handler.zip",
        "--data-group",
        "County",
        "--output-zip",
        "out.zip",
    ]);
    assert_eq!(ran.code, 2, "{}", ran.stderr);
    assert!(ran.stderr.contains("address.json"), "{}", ran.stderr);
}

/// `package` on the Seedless input of `seedless_input`, building `group` with `handler.js` into `out`.
fn package(scratch: &Scratch, group: &str, out: &str, extra: &[&str]) -> support::Ran {
    std::fs::write(scratch.path("handler.js"), MORTGAGE_HANDLER).unwrap();
    let mut args = vec![
        "--json",
        "package",
        "--input-zip",
        "prepared.zip",
        "--handler",
        "handler.js",
        "--data-group",
        group,
        "--output-dir",
        out,
    ];
    args.extend(extra);
    scratch.run(&args)
}

#[test]
fn packages_a_mortgage_input_with_no_seed_files_as_a_seedless_group_keyed_by_group_cid() {
    let scratch = scratch();
    scratch.copy("seedless/mortgage", "loan");
    seedless_input(&scratch, MORTGAGE_HANDLER);
    let ran = package(&scratch, "Mortgage", "out", &[]);
    assert_eq!(ran.code, 0, "{}\n{}", ran.stdout, ran.stderr);
    let doc = ran.json();
    let group = doc["group_cid"].as_str().expect("group_cid").to_string();
    assert!(doc.get("property_cid").is_none(), "{doc}");
    assert_eq!(doc["groups"], json!([{ "data_group_cid": MORTGAGE, "data_cid": group, "file": format!("{MORTGAGE}.json") }]));
    // no Seed: the CAR lists the group by its own root, the CSV leaves the property empty, the ZIP is filed under the group
    assert_eq!(
        entries("out/property.car", &scratch),
        vec![json!({ "data_groups": { MORTGAGE: { "/": group } }, "group_cid": { "/": group } })]
    );
    assert_eq!(
        scratch.rows("out/hash-results.csv"),
        vec![vec![String::new(), MORTGAGE.to_string(), group.clone(), format!("{MORTGAGE}.json"), String::new()]]
    );
    let zipped = support::entries(&scratch.path("out/hashed.zip"));
    assert!(zipped.keys().all(|name| name.starts_with(&format!("{group}/"))), "{:?}", zipped.keys());
    let checked = scratch.run(&["validate", "out/property.car", "--output-csv", "errors.csv"]);
    assert_eq!(checked.code, 0, "{}\n{}", checked.stdout, scratch.text("errors.csv"));
    // the text report names it as a group
    let text = scratch.run(&[
        "package",
        "--input-zip",
        "prepared.zip",
        "--handler",
        "handler.js",
        "--data-group",
        "Mortgage",
        "--output-dir",
        "text",
    ]);
    assert_eq!(text.code, 0, "{}", text.stderr);
    assert!(text.stdout.contains(&format!("Group CID:     {group}")), "{}", text.stdout);

    // the same group `transform --embed-captures` and `hash` give
    let transformed = scratch.run(&[
        "transform",
        "--input-zip",
        "prepared.zip",
        "--transform-zip",
        "handler.zip",
        "--data-group",
        "Mortgage",
        "--embed-captures",
        "--output-zip",
        "transformed.zip",
    ]);
    assert_eq!(transformed.code, 0, "{}", transformed.stderr);
    std::fs::create_dir(scratch.path("group")).unwrap();
    let unzipped = std::process::Command::new("unzip")
        .args(["-q", "../transformed.zip"])
        .current_dir(scratch.path("group"))
        .status()
        .unwrap();
    assert!(unzipped.success());
    let hashed = scratch.run(&["--json", "hash", "group/data", "--output-zip", "hashed.zip", "--output-csv", "hash.csv"]);
    assert_eq!(hashed.code, 0, "{}", hashed.stderr);
    assert_eq!(hashed.json()["group_cid"], json!(group));
}

#[test]
fn keeps_requiring_the_seed_files_when_packaging_any_other_data_group() {
    let scratch = scratch();
    scratch.copy("seedless/mortgage", "loan");
    seedless_input(&scratch, MORTGAGE_HANDLER);
    let ran = package(&scratch, "County", "out", &[]);
    assert_eq!(ran.code, 1, "{}\n{}", ran.stdout, ran.stderr);
    assert_eq!(ran.json()["error_kind"], json!("invalid_input"));
    assert!(ran.json()["message"].as_str().unwrap().contains("Missing required input file: address.json"), "{}", ran.stdout);
    assert!(!scratch.path("out/property.car").exists());

    // a Mortgage input with only one of the two Seed files is an unfinished Seed, not a Seedless group
    let parcel = r#"{"parcel_identifier":"1","request_identifier":"1"}"#;
    let loan = scratch.text("loan/loan.json");
    let captures = r#"{"version":2,"captures":[{"name":"loan","path":"captures/loan.json"}]}"#;
    support::zip_of(
        &[("captures.json", captures), ("captures/loan.json", &loan), ("parcel.json", parcel)],
        &scratch.path("prepared.zip"),
    );
    let ran = package(&scratch, "Mortgage", "half", &[]);
    assert_eq!(ran.code, 1, "{}\n{}", ran.stdout, ran.stderr);
    assert!(ran.json()["message"].as_str().unwrap().contains("Missing required input file: address.json"), "{}", ran.stdout);
}

#[test]
fn keeps_requiring_the_seed_files_for_a_mortgage_input_with_property_seed_or_seed_evidence() {
    let scratch = scratch();
    scratch.copy("seedless/mortgage", "loan");
    seedless_input(&scratch, MORTGAGE_HANDLER);
    let ran = package(&scratch, "Mortgage", "out", &["--property-seed"]);
    assert_eq!(ran.code, 1, "{}\n{}", ran.stdout, ran.stderr);
    assert_eq!(ran.json()["error_kind"], json!("invalid_input"));
    assert!(ran.json()["message"].as_str().unwrap().contains("Missing required input file: property.json"), "{}", ran.stdout);
    assert!(!scratch.path("out/property.car").exists());

    let ran = package(&scratch, "Mortgage", "evidence", &["--seed-evidence", "seed.json"]);
    assert_eq!(ran.code, 1, "{}\n{}", ran.stdout, ran.stderr);
    assert!(ran.json()["message"].as_str().unwrap().contains("--seed-evidence needs a Seed"), "{}", ran.stdout);
    assert!(!scratch.path("seed.json").exists());
}
