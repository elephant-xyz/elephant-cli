//! `export-tables --by-year` and `upload --by-year --package`: one county CAR as a package per recording year.
//!
//! The records are copies of `tests/fixtures/seedless/mortgage` with their own loan and request.

mod support;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use support::http::{ok, serve, status, Reply, Request, Server};
use support::{read_car_blocks, Ran, Scratch};

/// Mortgages by instrument number, whose first four digits are the recording year.
const LOANS: [&str; 4] = ["2025000001", "2025000002", "2026000001", "2026000002"];
const BY_YEAR: [&str; 2] = ["--by-year", "recording_date"];

fn loan(scratch: &Scratch, dir: &str, number: &str, date: Option<&str>) {
    let name = format!("{dir}/{number}");
    scratch.copy("seedless/mortgage", &name);
    for file in ["loan.json", "source_http_request.json"] {
        let path = scratch.path(&name).join(file);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("2020000001"), "{file}");
        let date = date.map_or("null".to_string(), |date| format!("\"{date}\""));
        std::fs::write(path, text.replace("2020000001", number).replace("\"2020-01-01\"", &date)).unwrap();
    }
}

fn hash(scratch: &Scratch, dir: &str, extra: &[&str]) -> String {
    let car = format!("{dir}.car");
    let ran = scratch.run(&[&["--json", "hash", dir, "--output-csv", "hash.csv", "--output-car", &car], extra].concat());
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    ran.json()["car"]["root"].as_str().unwrap().to_string()
}

/// `whole.car` with all loans, and `2025.car` and `2026.car` with those of one year.
fn scratch() -> Scratch {
    let scratch = Scratch::new();
    scratch.copy("lexicon-mortgage", "schemas");
    for number in LOANS {
        let date = format!("{}-01-02", &number[..4]);
        loan(&scratch, "whole", number, Some(&date));
        loan(&scratch, &number[..4], number, Some(&date));
    }
    for dir in ["whole", "2025", "2026"] {
        hash(&scratch, dir, &[]);
    }
    scratch
}

fn root(scratch: &Scratch, car: &str) -> String {
    read_car_blocks(&scratch.path(car)).0.to_string()
}

fn export(scratch: &Scratch, output: &str, extra: &[&str]) -> Ran {
    let page = format!("{output}.json");
    let county = ["--atlas-page", &page, "--county", "osceola", "--state", "FL", "--fips", "12097"];
    scratch.run(&[&["--json", "export-tables", "whole.car", "--output", output], &county[..], extra].concat())
}

fn raw(bytes: &[u8]) -> String {
    let hash = cid::multihash::Multihash::wrap(0x12, &Sha256::digest(bytes)).unwrap();
    cid::Cid::new_v1(0x55, hash).to_string()
}

/// The schema that the index of the county CAR names.
fn schema(scratch: &Scratch) -> String {
    let (root, blocks) = read_car_blocks(&scratch.path("whole.car"));
    let index: Value = serde_json::from_slice(&blocks[&root.to_string()].bytes).unwrap();
    index["schema"]["/"].as_str().or(index["schema"].as_str()).unwrap().to_string()
}

fn read(scratch: &Scratch, file: &str) -> Value {
    serde_json::from_str(&scratch.text(file)).unwrap()
}

/// The CAR in an upload request.
fn sent(request: &Request) -> Vec<u8> {
    let start = request.body.windows(4).position(|end| end == b"\r\n\r\n").unwrap() + 4;
    let end = request.body.windows(4).rposition(|end| end == b"\r\n--").unwrap();
    request.body[start..end].to_vec()
}

fn sent_root(request: &Request) -> String {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("sent.car"), sent(request)).unwrap();
    read_car_blocks(&dir.path().join("sent.car")).0.to_string()
}

/// A node that takes everything, and serves tables and the root of each CAR.
fn node() -> Server {
    let stored: Arc<Mutex<HashMap<String, Vec<u8>>>> = Arc::default();
    serve(move |request| {
        let mut stored = stored.lock().unwrap();
        let (path, query) = request.path.split_once('?').unwrap_or((&request.path, ""));
        match path {
            "/api/v0/dag/import" => {
                let dir = tempfile::tempdir().unwrap();
                let file = dir.path().join("sent.car");
                std::fs::write(&file, sent(request)).unwrap();
                let (root, blocks) = read_car_blocks(&file);
                let root = root.to_string();
                stored.insert(root.clone(), blocks[&root].bytes.clone());
                ok(format!("{}\n", json!({ "Root": { "Cid": { "/": root }, "PinErrorMsg": "" } })))
            }
            "/api/v0/add" => {
                let bytes = sent(request);
                let cid = raw(&bytes);
                stored.insert(cid.clone(), bytes);
                ok(format!("{}\n", json!({ "Hash": cid })))
            }
            "/api/v0/pin/ls" => {
                let cid = query.trim_start_matches("arg=").split('&').next().unwrap();
                match stored.contains_key(cid) {
                    true => ok(json!({ "Keys": { cid: { "Type": "recursive" } } }).to_string()),
                    false => Reply { status: 500, ..ok("not pinned") },
                }
            }
            _ => stored.get(path.trim_start_matches("/ipfs/")).map_or(status(404), |block| ok(block.clone())),
        }
    })
}

fn upload(scratch: &Scratch, node: &Server, input: &str, extra: &[&str]) -> Ran {
    scratch.run(&[&["--json", "upload", input, "--api", &node.url, "--gateway", &node.url, "--timeout", "2"], extra].concat())
}

#[test]
fn names_the_car_that_hash_writes_for_each_year() {
    let scratch = scratch();
    let ran = export(&scratch, "tables", &BY_YEAR);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    let (y2025, y2026) = (root(&scratch, "2025.car"), root(&scratch, "2026.car"));
    let summary = ran.json();
    assert_eq!(summary["packages"], json!({ "2025": { "root": y2025, "records": 2 }, "2026": { "root": y2026, "records": 2 } }));
    // The list is a raw block with these exact bytes, which Atlas reads.
    let list = scratch.text("tables/packages.json");
    assert_eq!(
        list,
        format!(
            r#"{{"count":4,"label":"DataGroupPackages","packages":{{"2025":{{"cid":{{"/":"{y2025}"}},"count":2}},"2026":{{"cid":{{"/":"{y2026}"}},"count":2}}}},"schema":"{}","version":1}}"#,
            schema(&scratch)
        )
    );
    let named = raw(list.as_bytes());
    assert_eq!(summary["county_root"], named);
    assert_eq!(summary["car_root"], root(&scratch, "whole.car"));
    // The tables and the page have the same fields as for one CAR.
    let manifest = read(&scratch, "tables/tables.json");
    assert_eq!((&manifest["version"], &manifest["county_root"]), (&json!(1), &json!({ "/": named })));
    let page = read(&scratch, "tables.json");
    assert_eq!(page["groups"]["mortgage"], json!({ "cid": named, "schema": schema(&scratch), "tables": summary["root"] }));

    // One set of tables, with the rows of the whole county.
    let whole = export(&scratch, "whole-tables", &[]);
    assert_eq!(whole.json()["tables"], summary["tables"]);
    assert_eq!((&summary["tables"]["loan"]["rows"], &summary["tables"]["address"]["rows"]), (&json!(4), &json!(1)));
}

#[test]
fn sends_the_car_that_hash_writes_for_the_year() {
    let scratch = scratch();
    let node = node();
    for (year, car) in [("2025", "whole.car"), ("2026", "whole.car"), ("2026", "packed.car")] {
        // The county CAR can be compressed. A package is sent uncompressed.
        if car == "packed.car" {
            hash(&scratch, "whole", &["--compress-car"]);
            std::fs::rename(scratch.path("whole.car"), scratch.path("packed.car")).unwrap();
        }
        let ran = upload(&scratch, &node, car, &[&BY_YEAR[..], &["--package", year]].concat());
        assert_eq!(ran.code, 0, "{}", ran.stderr);
        let year_car = format!("{year}.car");
        assert_eq!((&ran.json()["root"], &ran.json()["package"]), (&json!(root(&scratch, &year_car)), &json!(year)));
        let requests = node.requests();
        let request = requests.iter().rev().find(|request| request.method == "POST").unwrap();
        assert!(sent(request) == std::fs::read(scratch.path(&year_car)).unwrap(), "{year}");
    }
}

#[test]
fn uploads_the_list_with_the_tables() {
    let scratch = scratch();
    let summary = export(&scratch, "tables", &BY_YEAR).json();
    let node = node();
    let sent = upload(&scratch, &node, "tables", &[]);
    assert_eq!(sent.code, 0, "{}", sent.stderr);
    assert_eq!((&sent.json()["root"], &sent.json()["county_root"]), (&summary["root"], &summary["county_root"]));
    // Last come the list and the tables that name it.
    let imports: Vec<_> = node.requests().iter().filter(|r| r.path.contains("dag/import")).map(sent_root).collect();
    assert_eq!(json!(imports), json!([summary["county_root"], summary["root"]]));

    let refused = upload(&scratch, &node, "tables", &[&BY_YEAR[..], &["--package", "2025"]].concat());
    assert_eq!(refused.code, 2);
    assert!(refused.stderr.contains("apply to .car uploads only"), "{}", refused.stderr);
    // Without its list, nothing would lead to the packages.
    std::fs::copy(scratch.path("2025.car"), scratch.path("tables/packages.car")).unwrap();
    let node = self::node();
    let refused = upload(&scratch, &node, "tables", &[]);
    assert_eq!(refused.code, 2);
    assert!(refused.stderr.contains("is not the list of packages"), "{}", refused.stderr);
    assert!(node.requests().is_empty());
}

#[test]
fn a_new_record_changes_only_its_year() {
    let scratch = scratch();
    let packages = |output: &str| export(&scratch, output, &BY_YEAR).json()["packages"].clone();
    let before = packages("before");
    loan(&scratch, "whole", "2026000003", Some("2026-02-03"));
    loan(&scratch, "whole", "2026000004", None);
    hash(&scratch, "whole", &[]);
    let after = packages("after");
    assert_eq!(before["2025"], after["2025"]);
    assert_ne!(before["2026"]["root"], after["2026"]["root"]);
    assert_eq!((&after["2026"]["records"], &after["undated"]["records"]), (&json!(3), &json!(1)));
}

#[test]
fn a_smaller_car_stays_whole() {
    let scratch = scratch();
    let over = |bytes: u64, output: &str| {
        let ran = export(&scratch, output, &[&BY_YEAR[..], &["--by-year-over", &bytes.to_string()]].concat());
        assert_eq!(ran.code, 0, "{}", ran.stderr);
        (ran.json(), read(&scratch, &format!("{output}.json")))
    };
    let size = std::fs::metadata(scratch.path("whole.car")).unwrap().len();
    let (summary, page) = over(size, "at");
    assert!(summary.get("packages").is_none());
    assert_eq!(page["groups"]["mortgage"]["cid"], root(&scratch, "whole.car"));
    let plain = export(&scratch, "plain", &[]).json();
    assert_eq!(plain["root"], summary["root"], "the same tables as without the option");
    let (summary, page) = over(size - 1, "above");
    assert!(summary["packages"].is_object());
    assert_eq!(page["groups"]["mortgage"]["cid"], summary["county_root"]);
}

#[test]
fn refuses_what_it_cannot_split() {
    let scratch = scratch();
    let node = node();
    let ran = upload(&scratch, &node, "whole.car", &[&BY_YEAR[..], &["--package", "2024"]].concat());
    assert_eq!(ran.code, 2);
    assert!(ran.stderr.contains("no package 2024 in this CAR; it has 2025, 2026"), "{}", ran.stderr);
    let limit = ["--package", "2025", "--s3-api", &node.url, "--s3-above", "100"];
    let ran = upload(&scratch, &node, "whole.car", &[&BY_YEAR[..], &limit].concat());
    assert_eq!(ran.code, 2);
    assert!(ran.stderr.contains("but one request can send only 100"), "{}", ran.stderr);
    let ran = export(&scratch, "tables", &["--by-year", "loan_identifier"]);
    assert_eq!(ran.code, 2);
    assert!(ran.stderr.contains("not a date such as 2026-01-31"), "{}", ran.stderr);
    assert!(!scratch.path("tables/tables.json").exists());
    assert!(node.requests().is_empty());
}
