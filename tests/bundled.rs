//! `--county <slug> --data-group <label>`: prepare and transform run the county script bundled into the
//! binary (assets/county-scripts), so no workflow or handler ZIP is passed.
//!
//! The Mortgage input is text the node has OCR'd already (`pages`), with made-up people and places from
//! county-scripts' own tests, so no OCR engine is needed.

mod support;

use serde_json::{json, Value};
use support::{entries, zip_of, Scratch};

const LOCK: &str = include_str!("../assets/county-scripts/lock.json");

fn lock() -> Value {
    serde_json::from_str(LOCK).unwrap()
}

/// The lock's entry for one county source's `command` script for `group`.
fn pinned(county: &str, source: &str, group: &str, command: &str) -> Value {
    lock()["counties"][county]["sources"][source]["groups"][group][command].clone()
}

/// The bundled bytes of a script the lock pins, as text.
fn bundled(script: &Value) -> String {
    let file = format!("assets/county-scripts/{}.js", script["sha256"].as_str().unwrap());
    std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(file)).unwrap()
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
    let pinned = pinned("duval-fl", "or.duvalclerk.com", "Mortgage", "transform");
    assert_eq!(
        (&script["county"], &script["command"], &script["data_group"], &script["source"]),
        (&json!("duval-fl"), &json!("transform"), &json!("Mortgage"), &json!("or.duvalclerk.com"))
    );
    assert_eq!((&script["commit"], &script["sha256"]), (&lock()["commit"], &pinned["sha256"]));
    assert_eq!(script["path"], json!("shared/mortgage"));
    assert_eq!(loan(&scratch.path("out.zip"))["loan_amount"], json!(325000));
}

#[test]
fn writes_what_passing_the_same_package_by_hand_writes() {
    let scratch = scratch();
    mortgage_input(&scratch, "12031");
    std::fs::create_dir_all(scratch.path("handler")).unwrap();
    let mortgage = bundled(&pinned("duval-fl", "or.duvalclerk.com", "Mortgage", "transform"));
    zip_of(&[("handler.js", mortgage.as_str())], &scratch.path("mortgage.zip"));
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
    let mortgage = bundled(&pinned("duval-fl", "or.duvalclerk.com", "Mortgage", "transform"));
    zip_of(&[("handler.js", mortgage.as_str())], &scratch.path("mortgage.zip"));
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
    zip_of(&[("captures.json", captures.as_str()), ("captures/permits.csv", csv)], &scratch.path("permits.zip"));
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
fn transforms_a_permit_with_the_script_bundled_for_its_source() {
    let scratch = permit_scratch();
    permit_input(&scratch);
    let ran = scratch.run(&PERMITS);
    assert_eq!(ran.code, 0, "{}\n{}", ran.stdout, ran.stderr);
    let script = &ran.json()["script"];
    assert_eq!(
        (&script["data_group"], &script["source"], &script["source_url"]),
        (&json!("Property Improvement"), &json!("aca-prod.accela.com_COSA"), &json!("https://aca-prod.accela.com/COSA/"))
    );
    let files = entries(&scratch.path("pi.zip"));
    let written = |name: &str| -> Value {
        let (_, bytes) = files.iter().find(|(file, _)| file.ends_with(name)).unwrap_or_else(|| panic!("no {name}"));
        serde_json::from_slice(bytes).unwrap()
    };
    assert_eq!(written("/property_improvement.json")["permit_number"], json!("MEP-PLM-PMT26-00000001"));
    assert_eq!(written("/address.json")["postal_code"], json!("78201"));
    assert!(!files.keys().any(|name| name.ends_with("/parcel.json")), "no Seed is written");
}

#[test]
fn writes_what_passing_the_bundled_permit_script_by_hand_writes() {
    let scratch = permit_scratch();
    permit_input(&scratch);
    let script = bundled(&pinned("bexar-tx", "aca-prod.accela.com_COSA", "Property Improvement", "transform"));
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
    let pinned = pinned("vance-nc", "www.vancencrod.org", "Mortgage", "prepare");
    assert_eq!((&report["script"]["county"], &report["script"]["command"]), (&json!("vance-nc"), &json!("prepare")));
    assert_eq!((&report["script"]["commit"], &report["script"]["sha256"]), (&lock()["commit"], &pinned["sha256"]));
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
    assert_eq!(ran.json()["script"]["path"], json!("shared/texas-publicsearch/prepare.js"), "{}", ran.stdout);
    assert!(!scratch.path("out.zip").exists());
}

#[test]
fn refuses_to_prepare_a_data_group_the_county_has_no_workflow_for() {
    let scratch = Scratch::new();
    let ran = prepare(&scratch, "list", "bexar-tx", "County", None);
    assert_eq!(ran.code, 2, "{}", ran.stdout);
    assert!(
        ran.stderr.contains("bexar-tx has no prepare script for data group \"County\"; it has: Mortgage, Property Improvement"),
        "{}",
        ran.stderr
    );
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
