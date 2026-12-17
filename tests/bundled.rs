//! `--county <slug> --data-group <label>`: prepare and transform run the county script bundled into the
//! binary (assets/county-scripts), so no workflow or handler ZIP is passed. `scripts` lists what is bundled.
//!
//! The Mortgage input is text the node has OCR'd already (`pages`), with made-up people and places from
//! county-scripts' own tests, so no OCR engine is needed.

mod support;

use serde_json::{json, Value};
use support::{entries, zip_of, Scratch};

const LOCK: &str = include_str!("../assets/county-scripts/lock.json");
const MORTGAGE: &str = include_str!("../assets/county-scripts/shared/transform/Mortgage/handler.js");

fn lock() -> Value {
    serde_json::from_str(LOCK).unwrap()
}

fn scratch() -> Scratch {
    let scratch = Scratch::new();
    scratch.copy("lexicon-mortgage", "schemas");
    scratch
}

fn page1() -> String {
    // a MIN whose last digit passes the Luhn check, as the package reads it
    [
        "DEED OF TRUST",
        "MIN: 100123400000012349",
        "DEFINITIONS",
        "(A) \"Borrower\" is JANE Q SAMPLE AND JOHN A EXAMPLE, WIFE AND HUSBAND, currently residing at 1 Test Road.",
        "(B) \"Lender\" is Example Home Loans, LLC. Lender is a Limited Liability Company organized and existing",
        "FLORIDA - Single Family - Fannie Mae/Freddie Mac UNIFORM INSTRUMENT Form 3010",
    ]
    .join("\n")
}

const PAGE2: &str = "(E) \"Note\" means the promissory note dated March 31, 2026, and signed by each Borrower\n\
Borrower who signed the Note to pay Lender Dollars (U.S. $325,000.00) plus interest.\n\
in regular monthly payments and to pay the debt in full not later than April 1, 2056.";

const PAGE3: &str = "which currently has the address of 1 Test Road, Testville, FL 32099 (\"Property Address\")";

/// A prepared Mortgage input with no Seed: the receipt and three pages of OCR'd text.
fn mortgage_input(scratch: &Scratch, fips: &str) {
    let receipt = json!({ "fips": fips, "loans": [{
        "instrumentNumber": "D1", "requestIdentifier": "sample-or:D1", "recordDate": "2026-04-05",
        "state": "FL", "county": "sample", "sourceUrl": "https://clerk.example.gov/doc?id=D1",
        "pages": [{ "vision": "p1" }, { "vision": "p2" }, { "vision": "p3" }] }] });
    let captures = json!({ "sourceUrl": "https://clerk.example.gov/doc?id=D1", "captures": [
        { "name": "receipt", "path": "captures/receipt.json" }, { "name": "p1", "path": "captures/p1.txt" },
        { "name": "p2", "path": "captures/p2.txt" }, { "name": "p3", "path": "captures/p3.txt" }] });
    let (receipt, captures, page1) = (receipt.to_string(), captures.to_string(), page1());
    let files = [
        ("captures.json", captures.as_str()),
        ("captures/receipt.json", receipt.as_str()),
        ("captures/p1.txt", page1.as_str()),
        ("captures/p2.txt", PAGE2),
        ("captures/p3.txt", PAGE3),
    ];
    zip_of(&files, &scratch.path("prepared.zip"));
    for (name, text) in files {
        let path = scratch.path(&format!("prepared/{name}"));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
}

fn loan(output: &std::path::Path) -> Value {
    let files = entries(output);
    let (_, bytes) = files.iter().find(|(name, _)| name.ends_with("loan_1.json")).expect("no loan_1.json written");
    serde_json::from_slice(bytes).unwrap()
}

#[test]
fn lists_the_bundled_counties_and_their_scripts_per_command() {
    let scratch = scratch();
    let ran = scratch.run(&["scripts", "--json"]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    let listed = ran.json();
    let county =
        |slug: &str| listed["counties"].as_array().unwrap().iter().find(|county| county["county"] == slug).unwrap().clone();
    let bexar = county("bexar-tx");
    assert_eq!((&bexar["state"], &bexar["fips"]), (&json!("TX"), &json!("48029")));
    assert_eq!(bexar["prepare"]["Mortgage"]["path"], json!("texas/handler.js"));
    assert_eq!(bexar["prepare"]["Mortgage"]["commit"], lock()["counties"]["bexar-tx"]["prepare"]["Mortgage"]["commit"]);
    assert_eq!(bexar["transform"]["Mortgage"]["path"], json!("dist/mortgage/handler.js"));
    assert_eq!(
        bexar["transform"]["Property Improvement"]["scripts"]["accela"]["match"],
        json!(["https://aca-prod.accela.com/COSA"])
    );
    assert_eq!(county("duval-fl")["prepare"]["Mortgage"]["path"], json!("duval/handler.js"));
    assert_eq!(listed["counties"].as_array().unwrap().len(), lock()["counties"].as_object().unwrap().len());
}

#[test]
fn transforms_a_mortgage_with_the_package_bundled_for_the_county() {
    let scratch = scratch();
    mortgage_input(&scratch, "12031");
    let args = [
        "transform",
        "--county",
        "duval-fl",
        "--data-group",
        "Mortgage",
        "--input-zip",
        "prepared.zip",
        "--output-zip",
        "out.zip",
        "--json",
    ];
    let ran = scratch.run(&args);
    assert_eq!(ran.code, 0, "{}\n{}", ran.stdout, ran.stderr);
    let script = &ran.json()["script"];
    let pinned = &lock()["shared"]["transform"]["Mortgage"];
    assert_eq!(
        (&script["county"], &script["command"], &script["data_group"]),
        (&json!("duval-fl"), &json!("transform"), &json!("Mortgage"))
    );
    assert_eq!((&script["commit"], &script["sha256"]), (&pinned["commit"], &pinned["sha256"]));
    assert_eq!(loan(&scratch.path("out.zip"))["loan_amount"], json!(325000));
}

#[test]
fn writes_what_passing_the_same_package_by_hand_writes() {
    let scratch = scratch();
    mortgage_input(&scratch, "12031");
    std::fs::create_dir_all(scratch.path("handler")).unwrap();
    zip_of(&[("handler.js", MORTGAGE)], &scratch.path("mortgage.zip"));
    let bundled = scratch.run(&[
        "transform",
        "--county",
        "duval-fl",
        "--data-group",
        "Mortgage",
        "--input-zip",
        "prepared.zip",
        "--output-zip",
        "bundled.zip",
    ]);
    let passed = scratch.run(&[
        "transform",
        "--transform-zip",
        "mortgage.zip",
        "--data-group",
        "Mortgage",
        "--input-zip",
        "prepared.zip",
        "--output-zip",
        "passed.zip",
    ]);
    assert_eq!((bundled.code, passed.code), (0, 0), "{}\n{}", bundled.stderr, passed.stderr);
    assert_eq!(entries(&scratch.path("bundled.zip")), entries(&scratch.path("passed.zip")));
}

#[test]
fn refuses_an_unknown_county_and_names_the_bundled_ones() {
    let scratch = scratch();
    mortgage_input(&scratch, "12031");
    let ran = scratch.run(&[
        "transform",
        "--county",
        "duval",
        "--data-group",
        "Mortgage",
        "--input-zip",
        "prepared.zip",
        "--output-zip",
        "out.zip",
    ]);
    assert_eq!(ran.code, 2, "{}", ran.stderr);
    assert!(ran.stderr.contains("unknown county \"duval\"") && ran.stderr.contains("duval-fl"), "{}", ran.stderr);
}

#[test]
fn refuses_a_data_group_the_county_has_no_script_for() {
    let scratch = scratch();
    mortgage_input(&scratch, "12031");
    let ran = scratch.run(&[
        "transform",
        "--county",
        "duval-fl",
        "--data-group",
        "Lot",
        "--input-zip",
        "prepared.zip",
        "--output-zip",
        "out.zip",
    ]);
    assert_eq!(ran.code, 2, "{}", ran.stderr);
    assert!(ran.stderr.contains("duval-fl has no transform script for data group \"Lot\"; it has: Mortgage"), "{}", ran.stderr);
}

#[test]
fn refuses_a_receipt_from_another_county() {
    let scratch = scratch();
    mortgage_input(&scratch, "48201");
    let ran = scratch.run(&[
        "transform",
        "--county",
        "duval-fl",
        "--data-group",
        "Mortgage",
        "--input-zip",
        "prepared.zip",
        "--output-zip",
        "out.zip",
    ]);
    assert_eq!(ran.code, 2, "{}", ran.stderr);
    assert!(ran.stderr.contains("receipt.json is for FIPS 48201, but duval-fl is FIPS 12031"), "{}", ran.stderr);
    assert!(!scratch.path("out.zip").exists());
}

#[test]
fn refuses_a_county_with_a_script_argument() {
    let scratch = scratch();
    mortgage_input(&scratch, "12031");
    zip_of(&[("handler.js", MORTGAGE)], &scratch.path("mortgage.zip"));
    let ran = scratch.run(&[
        "transform",
        "--county",
        "duval-fl",
        "--data-group",
        "Mortgage",
        "--transform-zip",
        "mortgage.zip",
        "--input-zip",
        "prepared.zip",
        "--output-zip",
        "out.zip",
    ]);
    assert_eq!(ran.code, 2, "{}", ran.stderr);
    assert!(ran.stderr.contains("--county") && ran.stderr.contains("--transform-zip"), "{}", ran.stderr);
}

/// A prepared Property Improvement input in the layout Bexar's permit builds write: the Seed, the published
/// County property, and BuildSA export rows (made-up numbers), with `sourceUrl` naming where they came from.
fn permit_input(scratch: &Scratch, source_url: Option<&str>) {
    let row = |number: &str, kind: &str, date: &str| {
        json!({ "Record Number": number, "Record Type": kind, "Status": "Issued", "Date": date, "_source": {
            "file": "Building_2024-01-01_2024-01-31.csv", "sha256": "0".repeat(64), "csv_row": 1, "captured_at": "2026-12-01T00:00:00Z",
            "request": { "url": "https://aca-prod.accela.com/COSA/Cap/CapHome.aspx?module=Building&TabName=Building",
                "form": { "txtGSStartDate": "01/01/2024", "txtGSEndDate": "01/31/2024" } } } })
    };
    let permits = json!({ "bcad_prop_id": "1", "rows": [
        row("RES-PMT24-0002", "Re-Roof Permit", "01/15/2024"), row("MEP-PLM24-0001", "Plumbing General Permit", "01/10/2024")] });
    let property = json!({ "parcel_identifier": "12345", "property_type": "SingleFamily" });
    let captures = match source_url {
        Some(url) => json!({ "version": 2, "sourceUrl": url, "captures": [
            { "name": "property", "path": "captures/property.json" }, { "name": "permits", "path": "captures/permits.json" }] }),
        None => json!({ "version": 2, "captures": [
            { "name": "property", "path": "captures/property.json" }, { "name": "permits", "path": "captures/permits.json" }] }),
    };
    let (permits, property, captures) = (permits.to_string(), property.to_string(), captures.to_string());
    let parcel = std::fs::read_to_string(support::fixtures().join("transform/v2/input/parcel.json")).unwrap();
    let address = std::fs::read_to_string(support::fixtures().join("transform/v2/input/address.json")).unwrap();
    zip_of(
        &[
            ("parcel.json", parcel.as_str()),
            ("address.json", address.as_str()),
            ("captures.json", captures.as_str()),
            ("captures/property.json", property.as_str()),
            ("captures/permits.json", permits.as_str()),
        ],
        &scratch.path("permits.zip"),
    );
}

fn permit_scratch() -> Scratch {
    let scratch = Scratch::new();
    scratch.lexicon_v2();
    scratch
}

const PERMITS: [&str; 10] = [
    "transform",
    "--county",
    "bexar-tx",
    "--data-group",
    "Property Improvement",
    "--input-zip",
    "permits.zip",
    "--output-zip",
    "pi.zip",
    "--json",
];

#[test]
fn picks_the_permit_script_whose_url_matches_the_inputs_source_url() {
    let scratch = permit_scratch();
    permit_input(&scratch, Some("https://aca-prod.accela.com/COSA/Cap/CapHome.aspx?module=Building"));
    let ran = scratch.run(&PERMITS);
    assert_eq!(ran.code, 0, "{}\n{}", ran.stdout, ran.stderr);
    let script = &ran.json()["script"];
    assert_eq!((&script["data_group"], &script["script"]), (&json!("Property Improvement"), &json!("accela")));
    assert_eq!(script["source_url"], json!("https://aca-prod.accela.com/COSA/Cap/CapHome.aspx?module=Building"));
    let files = entries(&scratch.path("pi.zip"));
    let (_, first) =
        files.iter().find(|(name, _)| name.ends_with("property_improvement_1.json")).expect("no improvement written");
    assert_eq!(serde_json::from_slice::<Value>(first).unwrap()["permit_number"], json!("MEP-PLM24-0001"));
}

#[test]
fn writes_what_passing_the_matched_permit_script_by_hand_writes() {
    let scratch = permit_scratch();
    permit_input(&scratch, Some("https://aca-prod.accela.com/COSA/Cap/CapHome.aspx?module=Building"));
    let script = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("assets/county-scripts/bexar-tx/transform/Property Improvement/accela/handler.js"),
    )
    .unwrap();
    zip_of(&[("handler.js", script.as_str())], &scratch.path("accela.zip"));
    let bundled = scratch.run(&PERMITS[..9]);
    let passed = scratch.run(&[
        "transform",
        "--transform-zip",
        "accela.zip",
        "--data-group",
        "Property Improvement",
        "--input-zip",
        "permits.zip",
        "--output-zip",
        "passed.zip",
    ]);
    assert_eq!((bundled.code, passed.code), (0, 0), "{}\n{}", bundled.stderr, passed.stderr);
    assert_eq!(entries(&scratch.path("pi.zip")), entries(&scratch.path("passed.zip")));
}

#[test]
fn refuses_a_permit_input_whose_source_url_no_script_matches() {
    let scratch = permit_scratch();
    permit_input(&scratch, Some("https://kirbytx.org/permits"));
    let ran = scratch.run(&PERMITS);
    assert_eq!(ran.code, 2, "{}", ran.stderr);
    assert!(ran.stderr.contains("no bexar-tx Property Improvement script matches https://kirbytx.org/permits"), "{}", ran.stderr);
    assert!(
        ran.stderr.contains("accela") && ran.stderr.contains("hansen") && ran.stderr.contains("city-permits"),
        "{}",
        ran.stderr
    );
}

#[test]
fn refuses_a_permit_input_that_does_not_say_where_it_came_from() {
    let scratch = permit_scratch();
    permit_input(&scratch, None);
    let ran = scratch.run(&PERMITS);
    assert_eq!(ran.code, 2, "{}", ran.stderr);
    assert!(ran.stderr.contains("captures.json has no sourceUrl"), "{}", ran.stderr);
}

/// `prepare <operation> --county <slug> --data-group <label>` with the rest of the arguments.
fn prepare(scratch: &Scratch, operation: &str, county: &str, group: &str, params: Option<Value>) -> support::Ran {
    let mut args = vec!["prepare", operation, "--county", county, "--data-group", group, "--json"];
    match operation {
        "list" => args.extend(["--from", "2026-01-02", "--to", "2026-01-02", "--output-jsonl", "rows.jsonl"]),
        _ => args.extend(["--input", "row.json", "--output-zip", "out.zip"]),
    }
    if let Some(params) = params {
        std::fs::write(scratch.path("params.json"), params.to_string()).unwrap();
        args.extend(["--params", "params.json"]);
    }
    scratch.run(&args)
}

#[test]
fn prepares_with_the_workflow_bundled_for_the_county_and_its_default_params() {
    // Logan serves five counties with one script. Told the county and its document types by the CLI and
    // approved by the caller, it gets as far as needing a browser.
    let scratch = Scratch::new();
    let ran = prepare(&scratch, "list", "vance-nc", "Mortgage", Some(json!({ "disclaimerApproved": true })));
    assert_ne!(ran.code, 0, "{}", ran.stdout);
    let report = ran.json();
    assert!(report["error"].as_str().unwrap().contains("Logan needs a browser"), "{report}");
    let pinned = &lock()["counties"]["vance-nc"]["prepare"]["Mortgage"];
    assert_eq!((&report["script"]["county"], &report["script"]["command"]), (&json!("vance-nc"), &json!("prepare")));
    assert_eq!((&report["script"]["commit"], &report["script"]["sha256"]), (&pinned["commit"], &pinned["sha256"]));
}

#[test]
fn leaves_an_operator_approval_to_the_caller() {
    let scratch = Scratch::new();
    let ran = prepare(&scratch, "list", "vance-nc", "Mortgage", None);
    assert_ne!(ran.code, 0, "{}", ran.stdout);
    assert!(ran.json()["error"].as_str().unwrap().contains("Logan requires an approved county"), "{}", ran.stdout);
}

#[test]
fn lets_the_callers_params_override_the_bundled_defaults() {
    let scratch = Scratch::new();
    let params = json!({ "disclaimerApproved": true, "docTypes": ["MTG"] });
    let ran = prepare(&scratch, "list", "vance-nc", "Mortgage", Some(params));
    assert_ne!(ran.code, 0, "{}", ran.stdout);
    assert!(ran.json()["error"].as_str().unwrap().contains("Expected one Logan date and all approved types"), "{}", ran.stdout);
}

#[test]
fn fetches_with_the_workflow_bundled_for_the_county() {
    // Texas PublicSearch asks for the browser it needs to open the document.
    let scratch = Scratch::new();
    std::fs::write(scratch.path("row.json"), json!({ "request_identifier": "bexar-or:1", "instrument": "1" }).to_string())
        .unwrap();
    let ran = prepare(&scratch, "fetch", "bexar-tx", "Mortgage", None);
    assert_ne!(ran.code, 0, "{}", ran.stdout);
    assert_eq!(ran.json()["script"]["path"], json!("texas/handler.js"), "{}", ran.stdout);
    assert!(!scratch.path("out.zip").exists());
}

#[test]
fn refuses_to_prepare_a_data_group_the_county_has_no_workflow_for() {
    let scratch = Scratch::new();
    let ran = prepare(&scratch, "list", "bexar-tx", "County", None);
    assert_eq!(ran.code, 2, "{}", ran.stdout);
    assert!(ran.stderr.contains("bexar-tx has no prepare script for data group \"County\"; it has: Mortgage"), "{}", ran.stderr);
}

#[test]
fn refuses_to_prepare_an_unknown_county() {
    let scratch = Scratch::new();
    let ran = prepare(&scratch, "list", "harris-tx", "Mortgage", None);
    assert_eq!(ran.code, 2, "{}", ran.stdout);
    assert!(ran.stderr.contains("unknown county \"harris-tx\"") && ran.stderr.contains("bexar-tx"), "{}", ran.stderr);
}

#[test]
fn refuses_a_county_with_a_workflow_zip() {
    let scratch = Scratch::new();
    zip_of(&[("handler.js", "export async function list() { return [] }")], &scratch.path("flow.zip"));
    let ran = scratch.run(&[
        "prepare",
        "list",
        "--county",
        "bexar-tx",
        "--data-group",
        "Mortgage",
        "--prepare-zip",
        "flow.zip",
        "--from",
        "2026-01-02",
        "--to",
        "2026-01-02",
        "--output-jsonl",
        "rows.jsonl",
    ]);
    assert_eq!(ran.code, 2, "{}", ran.stderr);
    assert!(ran.stderr.contains("--county") && ran.stderr.contains("--prepare-zip"), "{}", ran.stderr);
}
