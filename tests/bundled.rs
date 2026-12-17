//! `--state --county --data-group --source`: prepare and transform run the script at
//! states/<STATE>/<County>/<Data_group>/<source>/<step>/ of elephant-xyz/cli-configurations, so no workflow or
//! handler ZIP is passed.
//!
//! What is built in follows the merged repository, so these run against tests/fixtures/cli-configurations
//! through `ELEPHANT_CLI_CONFIGURATIONS`. They use Osceola's appraiser scripts: `list` turns the parcel IDs
//! given in `--params` into rows without the network, and `transform` reads a parcel record, here with a
//! made-up address and parcel ID. The transform test checks its output against today's lexicon, online.

mod support;

use serde_json::{json, Value};
use support::{entries, zip_of, Scratch};

const LOCAL: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/cli-configurations");

/// Run the CLI with the test scripts in place of the built-in ones.
fn run(scratch: &Scratch, args: &[&str]) -> support::Ran {
    scratch.run_with(args, &[("ELEPHANT_CLI_CONFIGURATIONS", LOCAL)])
}

/// As `run`, online, so the lexicon is today's from lexicon.elephant.xyz (into an empty cache), not a
/// snapshot. The lexicon sometimes answers 50x for a moment: such a run is tried again, up to five times.
fn live(scratch: &Scratch, args: &[&str]) -> support::Ran {
    let env = [("ELEPHANT_CLI_CONFIGURATIONS", LOCAL), ("ELEPHANT_OFFLINE", "0")];
    let busy = |ran: &support::Ran| {
        ran.code != 0
            && ["status: 50", "status code 50", " 502", " 503", " 504"]
                .iter()
                .any(|text| ran.stderr.contains(text) || ran.stdout.contains(text))
    };
    let mut ran = scratch.run_with(args, &env);
    for _ in 0..4 {
        if !busy(&ran) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_secs(10));
        ran = scratch.run_with(args, &env);
    }
    ran
}

const COUNTY: [&str; 8] =
    ["--state", "FL", "--county", "Osceola", "--data-group", "County", "--source", "search.property-appraiser.org"];
const COUNTY_PREPARE: &str = "states/FL/Osceola/County/search.property-appraiser.org/prepare/handler.js";
const COUNTY_TRANSFORM: &str = "states/FL/Osceola/County/search.property-appraiser.org/transform/handler.js";
const PARCEL: &str = "012345678900000010";

/// A prepared County input as Osceola's prepare workflow writes it: the appraiser's record for one parcel.
fn parcel_input(scratch: &Scratch) {
    let record = json!({ "value": [{
        "strap": format!("{PARCEL}       "), "SitusStreet": "123 EXAMPLE AVE", "situsCity": "KISSIMMEE",
        "situsZip": "34744", "subName": "SAMPLE SHORES", "Legals": "SAMPLE SHORES PB 1 PG 1 LOT 1 ", "ayb": 1990,
        "eyb": 1990, "dorDesc": "SINGLE FAMILY-IMPROVED", "livunits": 1, "numofbuildings": 1,
        "lat": 28.28, "lon": -81.37 }] })
    .to_string();
    let request = json!({ "method": "GET", "url": "https://search.property-appraiser.org/api/v1/ParcelMarket",
        "multiValueQueryString": { "$filter": [format!("strap eq '{PARCEL}'")] } });
    let captures = json!({ "version": 2, "request_identifier": PARCEL,
        "sourceUrl": format!("https://search.property-appraiser.org/api/v1/ParcelMarket?%24filter=strap+eq+%27{PARCEL}%27"),
        "captures": [{ "name": "parcel", "path": "captures/parcel.json", "type": "json", "request": request }] })
    .to_string();
    zip_of(&[("captures.json", captures.as_str()), ("captures/parcel.json", record.as_str())], &scratch.path("prepared.zip"));
}

/// `transform` with the four flags and the rest of the arguments.
fn transform(scratch: &Scratch, name: &[&str], output: &str) -> support::Ran {
    let mut args = vec!["transform", "--input-zip", "prepared.zip", "--output-zip", output, "--json"];
    args.extend(name);
    run(scratch, &args)
}

/// `prepare <operation>` with the four flags and the rest of the arguments.
fn prepare(scratch: &Scratch, operation: &str, name: &[&str], params: Option<Value>) -> support::Ran {
    let mut args = vec!["prepare", operation, "--json"];
    args.extend(name);
    match operation {
        "list" => args.extend(["--from", "2026-01-02", "--to", "2026-01-02", "--output-jsonl", "rows.jsonl"]),
        _ => args.extend(["--input", "row.json", "--output-zip", "out.zip"]),
    }
    if let Some(params) = params {
        std::fs::write(scratch.path("params.json"), params.to_string()).unwrap();
        args.extend(["--params", "params.json"]);
    }
    run(scratch, &args)
}

#[test]
fn transforms_with_the_script_built_in_at_its_folder() {
    let scratch = Scratch::new();
    parcel_input(&scratch);
    let mut args = vec!["transform", "--input-zip", "prepared.zip", "--output-zip", "out.zip", "--json", "--embed-captures"];
    args.extend(COUNTY);
    let ran = live(&scratch, &args);
    assert_eq!(ran.code, 0, "{}\n{}", ran.stdout, ran.stderr);
    let script = &ran.json()["script"];
    assert_eq!(
        (&script["state"], &script["county"], &script["data_group"], &script["source"], &script["step"]),
        (&json!("FL"), &json!("Osceola"), &json!("County"), &json!("search.property-appraiser.org"), &json!("transform"))
    );
    assert_eq!((&script["path"], &script["commit"]), (&json!(COUNTY_TRANSFORM), &json!("local")));
    assert_eq!(script["repository"], json!(LOCAL));
    assert_eq!(script["sha256"].as_str().map(str::len), Some(64));
    let files = entries(&scratch.path("out.zip"));
    let (_, bytes) = files.iter().find(|(name, _)| name.ends_with("/property.json")).expect("no property.json");
    let property: Value = serde_json::from_slice(bytes).unwrap();
    assert_eq!((&property["parcel_identifier"], &property["property_type"]), (&json!(PARCEL), &json!("SingleFamily")));
    let checked = live(&scratch, &["validate", "out.zip"]);
    assert_eq!(checked.code, 0, "{}\n{}", checked.stdout, checked.stderr);
}

#[test]
fn matches_each_folder_in_any_case_with_spaces_for_underscores() {
    let scratch = Scratch::new();
    let name =
        ["--state", "fl", "--county", "osceola", "--data-group", "sales history", "--source", "SEARCH.property-appraiser.org"];
    let ran = prepare(&scratch, "list", &name, Some(json!({ "parcel_ids": [PARCEL] })));
    assert_eq!(
        ran.json()["script"]["path"],
        json!("states/FL/Osceola/Sales_History/search.property-appraiser.org/prepare/handler.js"),
        "{}\n{}",
        ran.stdout,
        ran.stderr
    );
}

#[test]
fn lists_with_the_workflow_built_in_at_its_folder() {
    let scratch = Scratch::new();
    let ran = prepare(&scratch, "list", &COUNTY, Some(json!({ "parcel_ids": [PARCEL, "01-2345-6789-00000020"] })));
    assert_eq!(ran.code, 0, "{}\n{}", ran.stdout, ran.stderr);
    let report = ran.json();
    assert_eq!((&report["script"]["path"], &report["script"]["step"]), (&json!(COUNTY_PREPARE), &json!("prepare")));
    assert_eq!(report["script"]["commit"], json!("local"));
    let rows: Vec<Value> = std::fs::read_to_string(scratch.path("rows.jsonl"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let ids: Vec<&Value> = rows.iter().map(|row| &row["request_identifier"]).collect();
    assert_eq!(ids, [&json!(PARCEL), &json!("012345678900000020")]);
}

#[test]
fn passes_the_callers_params_to_the_workflow() {
    let scratch = Scratch::new();
    let ran = prepare(&scratch, "list", &COUNTY, None);
    assert_ne!(ran.code, 0, "{}", ran.stdout);
    let report = ran.json();
    assert!(report["error"].as_str().unwrap().contains("Supply params.rows or params.parcel_ids"), "{report}");
    assert_eq!(report["script"]["path"], json!(COUNTY_PREPARE), "a failed run names its script");
}

#[test]
fn refuses_a_name_no_folder_matches_and_lists_the_built_in_ones() {
    let scratch = Scratch::new();
    parcel_input(&scratch);
    let name = ["--state", "FL", "--county", "Harris", "--data-group", "County", "--source", "x.example.gov"];
    let ran = transform(&scratch, &name, "out.zip");
    assert_eq!(ran.code, 2, "{}", ran.stderr);
    assert!(ran.stderr.contains("no built-in county \"Harris\" in FL; built in: Osceola, Pasco"), "{}", ran.stderr);
    let name = ["--state", "FL", "--county", "Osceola", "--data-group", "County", "--source", "property-appraiser.org"];
    let ran = transform(&scratch, &name, "out.zip");
    assert_eq!(ran.code, 2, "{}", ran.stderr);
    assert!(
        ran.stderr.contains(
            "no built-in source \"property-appraiser.org\" in FL/Osceola/County; built in: search.property-appraiser.org"
        ),
        "{}",
        ran.stderr
    );
    let name = ["--state", "FL", "--county", "Osceola", "--data-group", "HOA", "--source", "x.example.gov"];
    let ran = prepare(&scratch, "list", &name, None);
    assert_eq!(ran.code, 2, "{}", ran.stderr);
    assert!(
        ran.stderr.contains("no built-in data group \"HOA\" in FL/Osceola; built in: County, Sales_History"),
        "{}",
        ran.stderr
    );
    assert!(!scratch.path("out.zip").exists());
}

#[test]
fn needs_all_four_flags() {
    let scratch = Scratch::new();
    parcel_input(&scratch);
    let ran = transform(&scratch, &COUNTY[..6], "out.zip");
    assert_eq!(ran.code, 2, "{}", ran.stderr);
    assert!(ran.stderr.contains("--source"), "{}", ran.stderr);
}

#[test]
fn refuses_a_named_script_with_a_script_argument() {
    let scratch = Scratch::new();
    parcel_input(&scratch);
    zip_of(&[("handler.js", "export async function handler() {}")], &scratch.path("handler.zip"));
    let mut name = COUNTY.to_vec();
    name.extend(["--transform-zip", "handler.zip"]);
    let ran = transform(&scratch, &name, "out.zip");
    assert_eq!(ran.code, 2, "{}", ran.stderr);
    assert!(ran.stderr.contains("--state") && ran.stderr.contains("--transform-zip"), "{}", ran.stderr);
    zip_of(&[("handler.js", "export async function list() { return [] }")], &scratch.path("flow.zip"));
    let mut name = COUNTY.to_vec();
    name.extend(["--prepare-zip", "flow.zip"]);
    let ran = prepare(&scratch, "list", &name, None);
    assert_eq!(ran.code, 2, "{}", ran.stderr);
    assert!(ran.stderr.contains("--state") && ran.stderr.contains("--prepare-zip"), "{}", ran.stderr);
}

#[test]
fn skips_an_empty_placeholder() {
    let scratch = Scratch::new();
    let name = ["--state", "TX", "--county", "Duval", "--data-group", "County", "--source", "services9.arcgis.com"];
    let ran = prepare(&scratch, "list", &name, None);
    assert_eq!(ran.code, 2, "{}", ran.stderr);
    assert!(ran.stderr.contains("no built-in state \"TX\"; built in: FL"), "{}", ran.stderr);
}

#[test]
fn says_when_nothing_is_built_in_at_a_level() {
    let scratch = Scratch::new();
    std::fs::create_dir_all(scratch.path("empty/states")).unwrap();
    let ran = scratch.run_with(
        &[
            "prepare",
            "list",
            "--state",
            "FL",
            "--county",
            "Osceola",
            "--data-group",
            "County",
            "--source",
            "x.example.gov",
            "--from",
            "2026-01-02",
            "--to",
            "2026-01-02",
            "--output-jsonl",
            "rows.jsonl",
        ],
        &[("ELEPHANT_CLI_CONFIGURATIONS", scratch.path("empty").to_str().unwrap())],
    );
    assert_eq!(ran.code, 2, "{}", ran.stderr);
    assert!(ran.stderr.contains("no built-in state \"FL\"; built in: none"), "{}", ran.stderr);
}
