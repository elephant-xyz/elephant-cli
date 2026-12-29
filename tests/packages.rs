//! `export-tables` on a directory of packages: one county CAR per name, such as a recording year.
//!
//! The records are copies of `tests/fixtures/seedless/mortgage` with their own loan and request.

mod support;

use parquet::file::reader::{FileReader, SerializedFileReader};
use serde_json::{json, Value};
use support::{fixtures, read_car_blocks, Scratch};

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
    let split = export(&scratch, "packages", "many");
    assert_eq!(split.code, 0, "{}", split.stderr);
    let expected = rows(&scratch, "one");
    assert_eq!(expected.iter().find(|(name, _)| name == "loan").unwrap().1.len(), LOANS.len());
    // the address and the source are the same in every loan: one row, as from one CAR
    assert_eq!(expected.iter().find(|(name, _)| name == "address").unwrap().1.len(), 1);
    assert_eq!(rows(&scratch, "many"), expected);
    assert!(!scratch.path("one/packages.json").exists(), "one CAR has no list");
}

#[test]
fn the_list_is_one_raw_block_named_by_the_tables_and_the_atlas_page() {
    let scratch = scratch();
    let args = ["--json", "export-tables", "packages", "--output", "tables", "--atlas-page", "osceola.json"];
    let ran = scratch.run(&[&args[..], &["--county", "osceola", "--state", "FL", "--fips", "12097"]].concat());
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    let list = support::text(&scratch.text("tables/packages.json"));
    let root = list.cid.to_string();
    assert!(root.starts_with("bafkrei"), "{root}");

    let (car_root, blocks) = read_car_blocks(&scratch.path("tables/packages.car"));
    assert_eq!((car_root, blocks.len()), (list.cid, 1));
    assert_eq!(blocks[&root].bytes, list.bytes);

    let schema = read_index(&scratch, "packages/2025.car")["schema"].clone();
    let package = |year: &str| json!({ "cid": { "/": root_of(&scratch, &format!("packages/{year}.car")) }, "count": 2 });
    let document: Value = serde_json::from_slice(&list.bytes).unwrap();
    let packages = json!({ "2025": package("2025"), "2026": package("2026") });
    assert_eq!(
        document,
        json!({ "count": 4, "label": "DataGroupPackages", "packages": packages, "schema": schema, "version": 1 })
    );

    let tables: Value = serde_json::from_str(&scratch.text("tables/tables.json")).unwrap();
    let page: Value = serde_json::from_str(&scratch.text("osceola.json")).unwrap();
    let summary = ran.json();
    assert_eq!(tables["county_root"]["/"], root);
    assert_eq!(page["groups"]["mortgage"], json!({ "cid": root, "schema": schema, "tables": summary["root"] }));
    assert_eq!(summary["county_root"], root);
    assert_eq!(summary["packages"]["2026"]["count"], 2);
}

fn root_of(scratch: &Scratch, car: &str) -> String {
    read_car_blocks(&scratch.path(car)).0.to_string()
}

fn read_index(scratch: &Scratch, car: &str) -> Value {
    support::read_car(&scratch.path(car)).0
}

#[test]
fn new_records_change_only_their_package_and_the_list() {
    let scratch = scratch();
    assert_eq!(export(&scratch, "packages", "before").code, 0);
    loan(&scratch, "2026", "2026000003");
    hash(&scratch, "2026", "packages/2026.car");
    assert_eq!(export(&scratch, "packages", "after").code, 0);
    let list = |dir: &str| -> Value { serde_json::from_str(&scratch.text(&format!("{dir}/packages.json"))).unwrap() };
    let (before, after) = (list("before"), list("after"));
    assert_eq!(before["packages"]["2025"], after["packages"]["2025"]);
    assert_ne!(before["packages"]["2026"]["cid"], after["packages"]["2026"]["cid"]);
    assert_eq!((&before["count"], &after["count"]), (&json!(4), &json!(5)));
}

#[test]
fn refuses_packages_that_cannot_share_a_list() {
    let refused = |scratch: &Scratch, reason: &str| {
        let ran = export(scratch, "packages", "tables");
        assert_eq!(ran.code, 2, "{}", ran.stdout);
        assert!(ran.stderr.contains(reason), "{}", ran.stderr);
        assert!(!scratch.path("tables/tables.json").exists());
    };
    let same = scratch();
    std::fs::copy(same.path("packages/2025.car"), same.path("packages/2024.car")).unwrap();
    refused(&same, "packages 2024 and 2025 are the same archive");

    let twice = scratch();
    loan(&twice, "2026", "2025000001");
    hash(&twice, "2026", "packages/2026.car");
    refused(&twice, "is in packages 2025 and 2026");

    let legacy = scratch();
    std::fs::copy(fixtures().join("export-tables/county.car"), legacy.path("packages/2024.car")).unwrap();
    refused(&legacy, "a package needs a DataGroupIndex root");

    let named = scratch();
    std::fs::rename(named.path("packages/2025.car"), named.path("packages/Year 2025.car")).unwrap();
    refused(&named, "a package name may hold");

    let empty = scratch();
    std::fs::remove_dir_all(empty.path("packages")).unwrap();
    std::fs::create_dir_all(empty.path("packages")).unwrap();
    refused(&empty, "holds no .car files");
}
