//! The work ledger `package` writes: its encoder held to the reference encoder (`columns.py`) on the
//! cases `tests/fixtures/ledger/generate.py` wrote, and its reader to what a reader of untrusted ledgers refuses.

#[path = "../src/ledger.rs"]
mod ledger;

use serde_json::{json, Value};
use std::collections::BTreeSet;

fn strings(value: &Value) -> BTreeSet<String> {
    value.as_array().unwrap().iter().map(|item| item.as_str().unwrap().to_string()).collect()
}

#[test]
fn encodes_every_case_byte_for_byte_as_columns_py_and_reads_it_back() {
    let file = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/ledger/cases.json");
    let cases: Vec<Value> = serde_json::from_str(&std::fs::read_to_string(file).unwrap()).unwrap();
    for case in &cases {
        let name = &case["name"];
        let maps: BTreeSet<ledger::Mapping> = case["maps"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| {
                let at = |index: usize| row[index].as_str().unwrap().to_string();
                (at(0), at(1), at(2), at(3))
            })
            .collect();
        let (extracted, retained, document) =
            (strings(&case["extracted"]), strings(&case["retained"]), case["doc"].as_str().unwrap());
        let encoded = ledger::encode(&maps, &extracted, &retained, document);
        if case.get("error").is_some() {
            assert!(encoded.is_err(), "{name}: columns.py refuses it");
            continue;
        }
        let encoded = encoded.unwrap_or_else(|error| panic!("{name}: {error}"));
        // Equal values are equal bytes: the bundle writes both through the same canonical JSON.
        assert_eq!(encoded, case["ledger"], "{name}");
        let back = ledger::decode(&case["ledger"]).unwrap_or_else(|error| panic!("{name}: {error}"));
        assert_eq!(back, ledger::Decoded { maps, extracted, retained, document: document.to_string() }, "{name}");
    }
}

/// A small ledger to break: mapped, retained, stripped and never-extracted paths.
fn good() -> Value {
    let maps = [("property", "c1", "$.a[1]", "f"), ("property", "c2", "$.b", "g"), ("lot", "c1", "$.a[2]", "f")];
    let maps = maps.iter().map(|(a, b, c, d)| (a.to_string(), b.to_string(), c.to_string(), d.to_string())).collect();
    let extracted = ["$.a[1]", "$.a[2]", "$.a[3]", "$.c"].map(str::to_string).into();
    let retained = ["$.a[1]"].map(str::to_string).into();
    ledger::encode(&maps, &extracted, &retained, "doc").unwrap()
}

#[test]
fn refuses_what_encode_could_not_have_written() {
    let good = good();
    assert!(ledger::decode(&good).is_ok());
    let with = |pointer: &str, value: Value| {
        let mut bad = good.clone();
        let (parent, key) = pointer.rsplit_once('/').unwrap();
        bad.pointer_mut(parent).unwrap()[key] = value;
        bad
    };
    let without = |key: &str| {
        let mut bad = good.clone();
        bad.as_object_mut().unwrap().remove(key);
        bad
    };
    let tree = |paths: Value, shapes: Value| {
        let mut bad = good.clone();
        bad["paths"] = paths;
        bad["shapes"] = shapes;
        bad
    };
    // A shape per level, each expanding 1024 times what the next holds.
    let bomb: Vec<Value> =
        (0..5).map(|at| if at == 0 { json!({"{0:1024}": 1}) } else { json!({"{0:1024}": [at - 1]}) }).collect();
    let mut deep = json!(1);
    for _ in 0..300 {
        deep = json!({ "a": deep });
    }
    let cases = [
        (tree(json!({"$.a{": 1}), json!([])), "malformed selector"),
        (tree(json!({"$.a{1,}": 1}), json!([])), "malformed selector"),
        (tree(json!({"$.a{:3}": 1}), json!([])), "malformed selector"),
        (tree(json!({"$.a{3:1}": 1}), json!([])), "malformed selector"),
        (tree(json!({"$.a{2:2}": 1}), json!([])), "malformed selector"),
        (tree(json!({"$.a{01,2}": 1}), json!([])), "malformed selector"),
        (tree(json!({"$.a{1:2:3}": 1}), json!([])), "malformed selector"),
        (tree(json!({"$.a{}": 1}), json!([])), "malformed selector"),
        (tree(json!({"$.a{x}": 1}), json!([])), "malformed selector"),
        (tree(json!({"$.a{99999999999999999999}": 1}), json!([])), "malformed selector"),
        (tree(json!({"$.a{0:99999999999}": 1}), json!([])), "expands past"),
        (tree(json!({"$.a1": 1, "$.a{1,2}": 0}), json!([])), "listed twice"),
        (tree(json!({"$.a": true}), json!([])), "bad path status"),
        (tree(json!({"$.a": 2}), json!([])), "bad path status"),
        (tree(json!({"$.a": "1"}), json!([])), "bad path status"),
        (tree(json!({"$.a": 1.0}), json!([])), "bad path status"),
        (tree(deep, json!([])), "nest deeper"),
        (tree(json!([0]), json!([])), "bad shape reference"),
        (tree(json!([0]), json!([{"a": [0]}])), "bad shape reference"),
        (tree(json!({"a": [0, 1]}), json!([])), "bad shape reference"),
        (tree(json!({"a": [-1]}), json!([])), "bad shape reference"),
        (with("/labels", json!({})), "neither extracted nor mapped"),
        (with("/counts/extracted", json!(99)), "counts"),
        (with("/version", json!(2)), "version 1 ledger"),
        (with("/stage", json!("mapped")), "exactly counts"),
        (with("/extra", json!(1)), "exactly counts"),
        (without("shapes"), "exactly counts"),
        (with("/source_document", json!(1)), "source_document"),
        (with("/shapes", json!([1])), "shapes are objects"),
        (with("/labels/property/entities", json!(["c2", "c1"])), "not sorted and unique"),
        (with("/labels/property/entities", json!(["c1", "c1"])), "not sorted and unique"),
        (with("/labels/property/fields/f", json!([0])), "one cell per entity"),
        (with("/labels/property/fields/f", json!([99, null])), "bad cell"),
        (with("/labels/property/fields/f", json!([0.0, null])), "bad cell"),
        (with("/labels/property/fields/f", json!([[], null])), "bad cell"),
        (with("/labels/property/fields/f", json!([[1, 0], null])), "bad cell"),
        (with("/labels/property/fields/f", json!([[0, 0], null])), "bad cell"),
        (with("/labels/property/more", json!({})), "exactly entities"),
        (tree(json!([4]), Value::Array(bomb)), "expands past"),
    ];
    for (bad, why) in cases {
        let error = ledger::decode(&bad).expect_err(&format!("{why}: {bad}"));
        assert!(error.contains(why), "{why}: got {error}");
    }
}
