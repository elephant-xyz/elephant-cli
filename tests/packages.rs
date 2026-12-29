//! `export-tables` on a directory that holds the tables of each package, such as one per recording year.
//!
//! The records are copies of `tests/fixtures/seedless/mortgage` with their own loan and request.

mod support;

use parquet::file::reader::{FileReader, SerializedFileReader};
use serde_json::{json, Value};
use support::{read_car_blocks, Scratch};

/// Mortgages by instrument number, whose first four digits are the recording year.
const LOANS: [&str; 4] = ["2025000001", "2025000002", "2026000001", "2026000002"];

fn loan(scratch: &Scratch, dir: &str, number: &str) {
    let name = format!("{dir}/{number}");
    scratch.copy("seedless/mortgage", &name);
    for file in ["loan.json", "source_http_request.json"] {
        let path = scratch.path(&name).join(file);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("2020000001"), "{file}");
        let text = text.replace("2020000001", number).replace("2020-01-01", &format!("{}-01-02", &number[..4]));
        std::fs::write(path, text).unwrap();
    }
}

fn hash(scratch: &Scratch, dir: &str, car: &str) -> Value {
    let ran = scratch.run(&["--json", "hash", dir, "--output-csv", "hash.csv", "--output-car", car]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    ran.json()
}

/// `whole.car` with all loans, and `packages/<year>.car` with those of each year.
fn scratch() -> Scratch {
    let scratch = Scratch::new();
    scratch.copy("lexicon-mortgage", "schemas");
    std::fs::create_dir_all(scratch.path("packages")).unwrap();
    for number in LOANS {
        loan(&scratch, "all", number);
        loan(&scratch, &number[..4], number);
    }
    hash(&scratch, "all", "whole.car");
    hash(&scratch, "2025", "packages/2025.car");
    hash(&scratch, "2026", "packages/2026.car");
    scratch
}

fn export(scratch: &Scratch, input: &str, output: &str) -> support::Ran {
    scratch.run(&["--json", "export-tables", input, "--output", output])
}

/// `tables/<year>` of each package, and nothing else of it.
fn each(scratch: &Scratch) {
    for year in ["2025", "2026"] {
        let ran = export(scratch, &format!("packages/{year}.car"), &format!("tables/{year}"));
        assert_eq!(ran.code, 0, "{}", ran.stderr);
    }
}

/// The rows of every table, sorted: packages change their order, not their content.
fn rows(scratch: &Scratch, output: &str) -> Vec<(String, Vec<String>)> {
    let manifest: Value = serde_json::from_str(&scratch.text(&format!("{output}/tables.json"))).unwrap();
    let tables = manifest["tables"].as_object().unwrap();
    let read = |(name, table): (&String, &Value)| {
        let mut rows = Vec::new();
        for at in 0..table["parts"].as_array().unwrap().len() {
            let file = scratch.path(output).join(name).join(format!("part-{at:05}.parquet"));
            let reader = SerializedFileReader::new(std::fs::File::open(file).unwrap()).unwrap();
            rows.extend(reader.get_row_iter(None).unwrap().map(|row| row.unwrap().to_json_value().to_string()));
        }
        assert_eq!(table["rows"], rows.len(), "{name}");
        rows.sort();
        (name.clone(), rows)
    };
    tables.iter().map(read).collect()
}

#[test]
fn packages_give_the_rows_of_the_whole_county() {
    let scratch = scratch();
    let whole = export(&scratch, "whole.car", "one");
    assert_eq!(whole.code, 0, "{}", whole.stderr);
    each(&scratch);
    // the CARs are not needed any more
    std::fs::remove_dir_all(scratch.path("packages")).unwrap();
    let joined = export(&scratch, "tables", "many");
    assert_eq!(joined.code, 0, "{}", joined.stderr);
    let expected = rows(&scratch, "one");
    let count = |name: &str| expected.iter().find(|(table, _)| table == name).unwrap().1.len();
    assert_eq!(count("loan"), LOANS.len());
    // the address is the same in every loan: one row, as from one CAR
    assert_eq!(count("address"), 1);
    let single =
        |year: &str| rows(&scratch, &format!("tables/{year}")).into_iter().find(|(table, _)| table == "address").unwrap().1.len();
    assert_eq!(single("2025") + single("2026"), 2);
    assert_eq!(rows(&scratch, "many"), expected);
}

#[test]
fn the_manifest_and_the_page_name_every_package() {
    let scratch = scratch();
    each(&scratch);
    let args = ["--json", "export-tables", "tables", "--output", "many", "--atlas-page", "page.json"];
    let ran = scratch.run(&[&args[..], &["--county", "osceola", "--state", "FL", "--fips", "12097"]].concat());
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    let summary = ran.json();
    let root = |year: &str| {
        let manifest: Value = serde_json::from_str(&scratch.text(&format!("tables/{year}/tables.json"))).unwrap();
        manifest["county_root"]["/"].as_str().unwrap().to_string()
    };
    let roots = json!({ "2025": root("2025"), "2026": root("2026") });
    assert_eq!(summary["county_roots"], roots);
    assert!(summary.get("county_root").is_none());
    let text = scratch.text("many/tables.json");
    let manifest: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(manifest["version"], 2);
    assert_eq!(manifest["county_roots"], json!({ "2025": { "/": root("2025") }, "2026": { "/": root("2026") } }));
    assert!(manifest.get("county_root").is_none());
    assert!(text.starts_with(r#"{"codec":"zstd","county_roots":{"2025":"#), "{text}");
    let page: Value = serde_json::from_str(&scratch.text("page.json")).unwrap();
    let group = &page["groups"]["mortgage"];
    assert_eq!(group["packages"], roots);
    assert_eq!(group["tables"], summary["root"]);
    assert!(group["schema"].as_str().unwrap().starts_with("bafkrei"));
    assert!(group.get("cid").is_none());
    let (car_root, blocks) = read_car_blocks(&scratch.path("many/tables.car"));
    assert_eq!(car_root.to_string(), summary["root"].as_str().unwrap());
    assert_eq!(blocks.len(), 1);
}

#[test]
fn a_new_record_changes_only_its_package() {
    let scratch = scratch();
    each(&scratch);
    let args = |output: &str| {
        let ran = export(&scratch, "tables", output);
        assert_eq!(ran.code, 0, "{}", ran.stderr);
        ran.json()
    };
    let before = args("before");
    loan(&scratch, "2026", "2026000003");
    hash(&scratch, "2026", "packages/2026.car");
    let ran = export(&scratch, "packages/2026.car", "tables/2026");
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    let after = args("after");
    assert_eq!(before["county_roots"]["2025"], after["county_roots"]["2025"]);
    assert_ne!(before["county_roots"]["2026"], after["county_roots"]["2026"]);
    assert_ne!(before["root"], after["root"]);
    assert_eq!(after["tables"]["loan"]["rows"], 5);
}

#[test]
fn refuses_tables_that_cannot_be_joined() {
    let scratch = scratch();
    each(&scratch);
    let refused = |reason: &str| {
        let ran = export(&scratch, "tables", "many");
        assert_eq!(ran.code, 2, "{reason}");
        assert!(ran.stderr.contains(reason), "{reason}: {}", ran.stderr);
        assert!(!scratch.path("many/tables.json").exists());
    };
    // a part that is not the one its manifest names
    let part = scratch.path("tables/2026/loan/part-00000.parquet");
    let kept = std::fs::read(&part).unwrap();
    std::fs::copy(scratch.path("tables/2025/loan/part-00000.parquet"), &part).unwrap();
    refused("but tables.json names");
    std::fs::write(&part, kept).unwrap();
    // the same package twice
    std::fs::rename(scratch.path("tables/2026"), scratch.path("kept")).unwrap();
    assert_eq!(export(&scratch, "packages/2025.car", "tables/copy").code, 0);
    refused("have the same root");
    std::fs::remove_dir_all(scratch.path("tables/copy")).unwrap();
    // an export that has not finished
    std::fs::create_dir(scratch.path("tables/2026")).unwrap();
    refused("cannot read");
    std::fs::remove_dir(scratch.path("tables/2026")).unwrap();
    std::fs::rename(scratch.path("kept"), scratch.path("tables/Year 2026")).unwrap();
    refused("may hold only a-z, 0-9, - and _");
    std::fs::remove_dir_all(scratch.path("tables")).unwrap();
    std::fs::create_dir(scratch.path("tables")).unwrap();
    refused("holds no tables directories");
}
