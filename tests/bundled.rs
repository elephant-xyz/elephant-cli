//! `--state --county --data-group --source`: prepare and transform run the script bundled into the binary
//! at states/<STATE>/<County>/<Data_group>/<source>/<step>/ (assets/county-scripts, one commit of
//! elephant-xyz/cli-configurations), so no workflow or handler ZIP is passed.
//!
//! The Mortgage input is text the node has OCR'd already (`pages`), with made-up people and places from
//! the Mortgage package's own tests, so no OCR engine is needed.

mod support;

use serde_json::{json, Value};
use support::{entries, zip_of, Scratch};

const LOCK: &str = include_str!("../assets/county-scripts/lock.json");

fn lock() -> Value {
    serde_json::from_str(LOCK).unwrap()
}

/// The bundled script at a folder path, and its sha256 in the lock.
fn bundled(path: &str) -> (String, Value) {
    let file = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/county-scripts").join(path);
    (std::fs::read_to_string(file).unwrap(), lock()["files"][path].clone())
}

const DUVAL: [&str; 8] = ["--state", "FL", "--county", "Duval", "--data-group", "Mortgage", "--source", "or.duvalclerk.com"];
const DUVAL_TRANSFORM: &str = "states/FL/Duval/Mortgage/or.duvalclerk.com/transform/handler.js";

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

/// `transform` with the four flags and the rest of the arguments.
fn transform(scratch: &Scratch, name: &[&str], output: &str) -> support::Ran {
    let mut args = vec!["transform", "--input-zip", "prepared.zip", "--output-zip", output, "--json"];
    args.extend(name);
    scratch.run(&args)
}

#[test]
fn transforms_a_mortgage_with_the_script_bundled_at_its_folder() {
    let scratch = scratch();
    mortgage_input(&scratch, "12031");
    let ran = transform(&scratch, &DUVAL, "out.zip");
    assert_eq!(ran.code, 0, "{}\n{}", ran.stdout, ran.stderr);
    let script = &ran.json()["script"];
    let (_, sha256) = bundled(DUVAL_TRANSFORM);
    assert_eq!(
        (&script["state"], &script["county"], &script["data_group"], &script["source"], &script["step"]),
        (&json!("FL"), &json!("Duval"), &json!("Mortgage"), &json!("or.duvalclerk.com"), &json!("transform"))
    );
    assert_eq!((&script["path"], &script["sha256"], &script["commit"]), (&json!(DUVAL_TRANSFORM), &sha256, &lock()["commit"]));
    assert_eq!(script["repository"], json!("elephant-xyz/cli-configurations"));
    assert_eq!(loan(&scratch.path("out.zip"))["loan_amount"], json!(325000));
}

#[test]
fn writes_what_passing_the_same_script_by_hand_writes() {
    let scratch = scratch();
    mortgage_input(&scratch, "12031");
    let (script, _) = bundled(DUVAL_TRANSFORM);
    zip_of(&[("handler.js", script.as_str())], &scratch.path("mortgage.zip"));
    let named = transform(&scratch, &DUVAL, "named.zip");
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
    assert_eq!((named.code, passed.code), (0, 0), "{}\n{}", named.stderr, passed.stderr);
    assert_eq!(entries(&scratch.path("named.zip")), entries(&scratch.path("passed.zip")));
}

#[test]
fn matches_each_folder_in_any_case_with_spaces_for_underscores() {
    let scratch = scratch();
    mortgage_input(&scratch, "12031");
    let name = ["--state", "fl", "--county", "DUVAL", "--data-group", "mortgage", "--source", "OR.DUVALCLERK.COM"];
    let ran = transform(&scratch, &name, "out.zip");
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert_eq!(ran.json()["script"]["path"], json!(DUVAL_TRANSFORM));
}

#[test]
fn refuses_a_name_no_folder_matches_and_lists_the_bundled_ones() {
    let scratch = scratch();
    mortgage_input(&scratch, "12031");
    let county = ["--state", "TX", "--county", "Harris", "--data-group", "Mortgage", "--source", "x.example.gov"];
    let ran = transform(&scratch, &county, "out.zip");
    assert_eq!(ran.code, 2, "{}", ran.stderr);
    assert!(
        ran.stderr.contains("no bundled county \"Harris\" in TX; bundled: Bexar, Collin, Dallas, Denton, Tarrant"),
        "{}",
        ran.stderr
    );
    let source = ["--state", "FL", "--county", "Duval", "--data-group", "Mortgage", "--source", "duvalclerk.com"];
    let ran = transform(&scratch, &source, "out.zip");
    assert!(
        ran.stderr.contains("no bundled source \"duvalclerk.com\" in FL/Duval/Mortgage; bundled: or.duvalclerk.com"),
        "{}",
        ran.stderr
    );
    assert!(!scratch.path("out.zip").exists());
}

#[test]
fn needs_all_four_flags() {
    let scratch = scratch();
    mortgage_input(&scratch, "12031");
    let ran = transform(&scratch, &DUVAL[..6], "out.zip");
    assert_eq!(ran.code, 2, "{}", ran.stderr);
    assert!(ran.stderr.contains("--source"), "{}", ran.stderr);
}

#[test]
fn refuses_a_named_script_with_a_script_argument() {
    let scratch = scratch();
    mortgage_input(&scratch, "12031");
    let (script, _) = bundled(DUVAL_TRANSFORM);
    zip_of(&[("handler.js", script.as_str())], &scratch.path("mortgage.zip"));
    let mut args = DUVAL.to_vec();
    args.extend(["--transform-zip", "mortgage.zip"]);
    let ran = transform(&scratch, &args, "out.zip");
    assert_eq!(ran.code, 2, "{}", ran.stderr);
    assert!(ran.stderr.contains("--state") && ran.stderr.contains("--transform-zip"), "{}", ran.stderr);
}

/// A prepared Property Improvement input as BuildSA's prepare workflow writes it, with no Seed: one day's
/// export (made-up permits and addresses) and the Record Number of the permit to transform.
fn permit_input(scratch: &Scratch) {
    let csv = concat!(
        "\"Date\",\"Record Number\",\"Record Type\",\"Description\",\"Project Name\",\"Address\",\"Expiration Date\",\"Created By\",\"Status\",\"Short Notes\",\n",
        "\"12/15/2026\",\"MEP-PLM-PMT26-00000001\",\"Plumbing General Permit\",\"\",\"\",\"123 N EXAMPLE ST City of San Antonio, TX 78201\",\"\",\"\",\"Active\",\"\",\n",
        "\"12/15/2026\",\"RES-ROF-PMT26-00000002\",\"Re-Roof Permit\",\"\",\"\",\"456 SAMPLE DR City of San Antonio, TX 78202\",\"\",\"\",\"Issued\",\"\",\n",
    );
    let captures = json!({ "version": 2, "request_identifier": "MEP-PLM-PMT26-00000001",
        "sourceUrl": "https://aca-prod.accela.com/COSA/Export2CSV.ashx?flag=0",
        "captures": [{ "name": "permits", "path": "captures/permits.csv" }] })
    .to_string();
    zip_of(&[("captures.json", captures.as_str()), ("captures/permits.csv", csv)], &scratch.path("prepared.zip"));
}

const BEXAR_PERMITS: [&str; 8] =
    ["--state", "TX", "--county", "Bexar", "--data-group", "Property Improvement", "--source", "aca-prod.accela.com"];

#[test]
fn transforms_a_permit_with_the_script_bundled_at_its_folder() {
    let scratch = Scratch::new();
    scratch.lexicon_v2();
    permit_input(&scratch);
    let ran = transform(&scratch, &BEXAR_PERMITS, "pi.zip");
    assert_eq!(ran.code, 0, "{}\n{}", ran.stdout, ran.stderr);
    assert_eq!(
        ran.json()["script"]["path"],
        json!("states/TX/Bexar/Property_Improvement/aca-prod.accela.com/transform/handler.js")
    );
    let files = entries(&scratch.path("pi.zip"));
    let written = |name: &str| -> Value {
        let (_, bytes) = files.iter().find(|(file, _)| file.ends_with(name)).unwrap_or_else(|| panic!("no {name}"));
        serde_json::from_slice(bytes).unwrap()
    };
    assert_eq!(written("/property_improvement.json")["permit_number"], json!("MEP-PLM-PMT26-00000001"));
    assert_eq!(written("/address.json")["postal_code"], json!("78201"));
    assert!(!files.keys().any(|name| name.ends_with("/parcel.json")), "no Seed is written");
    let (_, root) = files
        .iter()
        .find(|(_, bytes)| serde_json::from_slice::<Value>(bytes).is_ok_and(|value| value.get("label").is_some()))
        .expect("no root");
    assert_eq!(serde_json::from_slice::<Value>(root).unwrap()["label"], json!("Property Improvement"));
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
    scratch.run(&args)
}

const VANCE: [&str; 8] = ["--state", "NC", "--county", "Vance", "--data-group", "Mortgage", "--source", "www.vancencrod.org"];

#[test]
fn prepares_with_the_workflow_bundled_at_its_folder_and_its_default_params() {
    // The Logan recorder serves five counties. Told the county and its document types by its params.json and
    // approved by the caller, it gets as far as needing a browser.
    let scratch = Scratch::new();
    let ran = prepare(&scratch, "list", &VANCE, Some(json!({ "disclaimerApproved": true })));
    assert_ne!(ran.code, 0, "{}", ran.stdout);
    let report = ran.json();
    assert!(report["error"].as_str().unwrap().contains("Logan needs a browser"), "{report}");
    let path = "states/NC/Vance/Mortgage/www.vancencrod.org/prepare/handler.js";
    let (_, sha256) = bundled(path);
    assert_eq!((&report["script"]["path"], &report["script"]["step"]), (&json!(path), &json!("prepare")));
    assert_eq!((&report["script"]["commit"], &report["script"]["sha256"]), (&lock()["commit"], &sha256));
}

#[test]
fn leaves_an_operator_approval_to_the_caller() {
    let scratch = Scratch::new();
    let ran = prepare(&scratch, "list", &VANCE, None);
    assert_ne!(ran.code, 0, "{}", ran.stdout);
    assert!(ran.json()["error"].as_str().unwrap().contains("Logan requires an approved county"), "{}", ran.stdout);
}

#[test]
fn lets_the_callers_params_override_the_bundled_defaults() {
    let scratch = Scratch::new();
    let params = json!({ "disclaimerApproved": true, "docTypes": ["MTG"] });
    let ran = prepare(&scratch, "list", &VANCE, Some(params));
    assert_ne!(ran.code, 0, "{}", ran.stdout);
    assert!(ran.json()["error"].as_str().unwrap().contains("Expected one Logan date and all approved types"), "{}", ran.stdout);
}

#[test]
fn fetches_with_the_workflow_bundled_at_its_folder() {
    // Texas PublicSearch asks for the browser it needs to open the document.
    let scratch = Scratch::new();
    std::fs::write(scratch.path("row.json"), json!({ "request_identifier": "bexar-or:1", "instrument": "1" }).to_string())
        .unwrap();
    let name = ["--state", "TX", "--county", "Bexar", "--data-group", "Mortgage", "--source", "bexar.tx.publicsearch.us"];
    let ran = prepare(&scratch, "fetch", &name, None);
    assert_ne!(ran.code, 0, "{}", ran.stdout);
    assert_eq!(
        ran.json()["script"]["path"],
        json!("states/TX/Bexar/Mortgage/bexar.tx.publicsearch.us/prepare/handler.js"),
        "{}",
        ran.stdout
    );
    assert!(!scratch.path("out.zip").exists());
}

#[test]
fn refuses_to_prepare_a_data_group_the_county_has_no_folder_for() {
    let scratch = Scratch::new();
    let name = ["--state", "TX", "--county", "Bexar", "--data-group", "County", "--source", "x.example.gov"];
    let ran = prepare(&scratch, "list", &name, None);
    assert_eq!(ran.code, 2, "{}", ran.stdout);
    assert!(
        ran.stderr.contains("no bundled data group \"County\" in TX/Bexar; bundled: Mortgage, Property_Improvement"),
        "{}",
        ran.stderr
    );
}

#[test]
fn refuses_a_named_workflow_with_a_workflow_zip() {
    let scratch = Scratch::new();
    zip_of(&[("handler.js", "export async function list() { return [] }")], &scratch.path("flow.zip"));
    let mut name = VANCE.to_vec();
    name.extend(["--prepare-zip", "flow.zip"]);
    let ran = prepare(&scratch, "list", &name, None);
    assert_eq!(ran.code, 2, "{}", ran.stderr);
    assert!(ran.stderr.contains("--state") && ran.stderr.contains("--prepare-zip"), "{}", ran.stderr);
}
