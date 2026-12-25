//! Data groups without a Seed are listed individually by their own root CIDs.
//!
//! The schema cache is `tests/fixtures/lexicon-mortgage`: the Mortgage snapshot with linked sources,
//! whose Mortgage group requires only `source_http_request_has_source_document`.

mod support;

use serde_json::{json, Value};
use support::{read_car, Scratch};

/// The Mortgage group schema of `lexicon-mortgage`.
const MORTGAGE: &str = "bafkreicfnr3o4jb4knjoq7beynndxoy3r433zayqrom5buvweezvwdfgia";

fn scratch() -> Scratch {
    let scratch = Scratch::new();
    scratch.copy("lexicon-mortgage", "schemas");
    scratch
}

/// Every shard entry of a county CAR, in order.
fn entries(car: &str, scratch: &Scratch) -> Vec<Value> {
    let (index, blocks) = read_car(&scratch.path(car));
    assert_eq!(index["label"], "DataGroupIndex");
    assert_eq!(index["version"], 2);
    let shards = index["shards"].as_array().unwrap();
    shards.iter().flat_map(|shard| blocks[shard["/"].as_str().unwrap()]["groups"].as_array().unwrap().clone()).collect()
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
    assert_eq!(summary["packed"], 1);
    let group = summary["group_cid"].as_str().expect("group_cid").to_string();
    assert_eq!(summary["property_cid"], Value::Null);
    assert_eq!(summary["group_cids"], json!([group]));
    let (root, _) = read_car(&scratch.path("county.car"));
    assert_eq!(root, json!({"label":"DataGroupIndex","version":2,"schema":MORTGAGE,"count":1,"shards":root["shards"]}));
    assert_eq!(entries("county.car", &scratch), vec![json!({"/":group})]);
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
fn rejects_mixed_schemas_across_a_batch() {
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
    assert_ne!(ran.code, 0);
    assert!(ran.stderr.contains("one data-group schema"), "{}", ran.stderr);
    assert!(!scratch.path("county.car").exists());
}

#[test]
fn hashes_independent_groups_even_when_they_share_a_schema() {
    let scratch = Scratch::new();
    scratch.lexicon();
    scratch.copy("validate/clean", "groups");
    std::fs::remove_file(scratch.path("groups/seed.json")).unwrap();
    let company = scratch.text("groups/company.json").replace("Acme", "Another");
    let relation = scratch.text("groups/relationship_property_has_company.json").replace("company.json", "other.json");
    let group = scratch.text("groups/property_management.json").replace("relationship_property_has_company.json", "rel.json");
    for (file, value) in [("other.json", company), ("rel.json", relation), ("second.json", group)] {
        std::fs::write(scratch.path("groups").join(file), value).unwrap();
    }
    let ran = scratch.run(&["--json", "hash", "groups", "--output-zip", "groups.zip", "--output-car", "groups.car"]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    let rows = scratch.rows("hash-results.csv");
    assert_eq!(rows.len(), 2);
    assert_ne!(rows[0][2], rows[1][2]);
    assert_eq!(ran.json()["group_cids"], json!([rows[0][2], rows[1][2]]));
    assert_eq!(ran.json()["property_cid"], Value::Null);
    assert_eq!(ran.json()["group_cid"], Value::Null);
    let listed = entries("groups.car", &scratch);
    assert_eq!(listed.len(), 2);
    for (entry, row) in listed.iter().zip(&rows) {
        assert!(row[0].is_empty());
        assert_eq!(entry, &json!({"/":row[2]}));
    }
    let checked = scratch.run(&["--json", "validate", "groups.car"]);
    assert_eq!(checked.code, 0, "{} {}", checked.stdout, scratch.text("submit_errors.csv"));
    assert_eq!(checked.json()["data_groups"], 2);
    let files = support::entries(&scratch.path("groups.zip"));
    assert_eq!(files.len(), 2);
    for row in rows {
        assert!(files.contains_key(&format!("{}.json", row[2])));
    }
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
fn refuses_a_group_cid_that_does_not_match_its_only_group() {
    let scratch = scratch();
    scratch.copy("lexicon", "schemas");
    scratch.copy("validate/clean", "house");
    let ran =
        scratch.run(&["hash", "house", "--output-zip", "hashed.zip", "--output-csv", "hash.csv", "--output-car", "house.car"]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    // Deliberately point group_cid at a different block.
    let (_, blocks) = read_car(&scratch.path("house.car"));
    let rows = scratch.rows("hash.csv");
    let row = rows.iter().find(|row| row[3] == "property_management.json").unwrap();
    let (schema, root) = (row[1].clone(), row[2].clone());
    let mut kept: Vec<support::Block> = blocks
        .values()
        .filter(|value| value.get("groups").is_none() && value.get("shards").is_none())
        .map(support::node)
        .collect();
    let shard =
        support::node(&json!({ "properties": [{ "data_groups": { schema: { "/": root } }, "group_cid": { "/": row[0] } }] }));
    let index =
        support::node(&json!({ "label": "CountyIndex", "properties": 1, "shards": [support::link(&shard.cid)], "version": 1 }));
    kept.push(shard);
    kept.push(index.clone());
    support::write_car(&scratch.path("county.car"), &index.cid, &kept);
    let checked = scratch.run(&["validate", "county.car", "--output-csv", "errors.csv"]);
    assert_eq!(checked.code, 1, "{}", checked.stdout);
    assert!(scratch.text("errors.csv").contains("must list exactly that data group"), "{}", scratch.text("errors.csv"));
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
    scratch.ledger_schema();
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
fn county_handler_accepts_each_missing_record_independently() {
    let scratch = Scratch::new();
    scratch.lexicon_source_document();
    let captures = r#"{"captures":[{"name":"page","path":"page.html"}],"sourceUrl":"https://example.com/detail"}"#;
    for (extra, expected) in [(None, "null,null"), (Some("address.json"), "{},null"), (Some("parcel.json"), "null,{}")] {
        let mut files = vec![("captures.json", captures), ("page.html", "<p>Page</p>")];
        if let Some(name) = extra {
            files.push((name, "{}"));
        }
        support::zip_of(&files, &scratch.path("input.zip"));
        let handler = format!(
            r#"export async function handler({{ input }}) {{
            if (JSON.stringify([input.address,input.parcel]) !== '[{expected}]') throw Error('wrong records');
        }}"#
        );
        support::zip_of(&[("handler.js", &handler)], &scratch.path("handler.zip"));
        let ran = scratch.run(&[
            "transform",
            "--input-zip",
            "input.zip",
            "--transform-zip",
            "handler.zip",
            "--embed-captures",
            "--output-zip",
            "out.zip",
        ]);
        assert_eq!(ran.code, 0, "{}", ran.stderr);
    }
    let checked = scratch.run(&["validate", "out.zip"]);
    assert_eq!(checked.code, 0, "{} {}", checked.stderr, scratch.text("submit_errors.csv"));
    let ran = scratch.run(&["--json", "hash", "out.zip", "--output-car", "county.car"]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    let group = ran.json()["group_cid"].as_str().unwrap().to_owned();
    assert_eq!(entries("county.car", &scratch)[0]["/"], group);
    let checked = scratch.run(&["validate", "county.car"]);
    assert_eq!(checked.code, 0, "{} {}", checked.stderr, scratch.text("submit_errors.csv"));
    let exported = scratch.run(&["--json", "export-tables", "county.car", "--output", "tables"]);
    assert_eq!(exported.code, 0, "{}", exported.stderr);
    assert_eq!(exported.json()["tables"]["properties"]["rows"], 0);
    assert_eq!(exported.json()["tables"]["source_document"]["rows"], 1);
}

/// Link an actual archive to a standalone Mortgage group independently of the handler.
fn archived_loan(member: &str) -> Scratch {
    let scratch = scratch();
    scratch.copy("seedless/mortgage", "loan");
    let doc = json!({"name":"receipt","scope":"individual","content_type":"application/json",
        "content_encoding":"tar.gz","content":{"/":"./source.tar.gz"}});
    std::fs::write(scratch.path("loan/source_document.json"), doc.to_string()).unwrap();
    let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    let mut archive = tar::Builder::new(gz);
    let mut header = tar::Header::new_ustar();
    header.set_size(2);
    archive.append_data(&mut header, member, &b"{}"[..]).unwrap();
    let bytes = archive.into_inner().unwrap().finish().unwrap();
    std::fs::write(scratch.path("loan/source.tar.gz"), bytes).unwrap();
    scratch
}

#[test]
fn resolves_an_archive_beside_a_nested_source_document() {
    let scratch = archived_loan("receipt.json");
    let loan = scratch.path("loan");
    std::fs::create_dir(loan.join("nested")).unwrap();
    for name in ["source_document.json", "source.tar.gz"] {
        std::fs::rename(loan.join(name), loan.join("nested").join(name)).unwrap();
    }
    let relation = json!({"from":{"/":"./source_http_request.json"},"to":{"/":"./nested/source_document.json"}});
    std::fs::write(loan.join("relationship_source_http_request_has_source_document.json"), relation.to_string()).unwrap();
    support::zip_dir(&loan, &scratch.path("loan.zip"));
    let hashed = scratch.run(&["hash", "loan.zip", "--output-car", "loan.car"]);
    assert_eq!(hashed.code, 0, "{}", hashed.stderr);
    for file in ["loan.car", "loan.zip"] {
        let checked = scratch.run(&["validate", file, "--output-csv", "issues.csv"]);
        assert_eq!(checked.code, 0, "{file}: {}", scratch.text("issues.csv"));
    }
}

#[test]
fn validates_the_archive_member_before_hashing() {
    let scratch = archived_loan("wrong.json");
    let checked = scratch.run(&["validate", "loan", "--output-csv", "issues.csv"]);
    assert_eq!(checked.code, 1, "{} {}", checked.stdout, checked.stderr);
    let issues = scratch.rows("issues.csv");
    assert_eq!(issues.len(), 1, "{issues:?}");
    assert!(issues[0][4].contains("receipt.json"), "{issues:?}");
}

#[test]
fn rejects_a_misnamed_source_even_when_the_archive_hash_matches() {
    let scratch = archived_loan("document.json");
    let hashed = scratch.run(&["hash", "loan", "--output-car", "loan.car"]);
    assert_eq!(hashed.code, 0, "{}", hashed.stderr);
    let checked = scratch.run(&["validate", "loan.car", "--output-csv", "issues.csv"]);
    assert_eq!(checked.code, 1, "{} {}", checked.stdout, checked.stderr);
    assert!(scratch.text("issues.csv").contains("receipt.json"), "{}", scratch.text("issues.csv"));
}

#[test]
fn validates_hashed_sources_offline_and_checks_their_cids() {
    let scratch = archived_loan("receipt.json");
    let hashed = scratch.run(&["hash", "loan", "--output-zip", "hashed.zip"]);
    assert_eq!(hashed.code, 0, "{}", hashed.stderr);
    let validate = |path: &str| scratch.run(&["validate", path, "--output-csv", "issues.csv"]);
    let checked = validate("hashed.zip");
    assert_eq!(checked.code, 0, "{} {}", checked.stdout, scratch.text("issues.csv"));
    std::fs::create_dir(scratch.path("bad")).unwrap();
    for (name, mut bytes) in support::entries(&scratch.path("hashed.zip")) {
        if name.ends_with(".tar.gz") {
            bytes.push(0);
        }
        std::fs::write(scratch.path("bad").join(name.rsplit('/').next().unwrap()), bytes).unwrap();
    }
    let checked = validate("bad");
    assert_eq!(checked.code, 1, "{}", checked.stdout);
    assert!(scratch.text("issues.csv").contains("archive has CID"), "{}", scratch.text("issues.csv"));
}

#[test]
fn a_shared_archive_must_match_every_documents_expected_filename() {
    let scratch = archived_loan("receipt.json");
    std::fs::create_dir(scratch.path("batch")).unwrap();
    for (file, name) in [("a.zip", "receipt"), ("b.zip", "parcel"), ("c.zip", "receipt.json")] {
        let mut doc: Value = serde_json::from_str(&scratch.text("loan/source_document.json")).unwrap();
        doc["name"] = json!(name);
        std::fs::write(scratch.path("loan/source_document.json"), doc.to_string()).unwrap();
        support::zip_dir(&scratch.path("loan"), &scratch.path("batch").join(file));
    }
    let hash = scratch.run(&["hash", "batch", "--output-zip", "hashed", "--output-car", "county.car"]);
    assert_eq!(hash.code, 0, "{}", hash.stderr);
    let checked = scratch.run(&["validate", "county.car", "--output-csv", "issues.csv"]);
    assert_eq!(checked.code, 1, "{}", checked.stdout);
    assert!(scratch.text("issues.csv").contains("document.json"), "{}", scratch.text("issues.csv"));
}

#[test]
fn reports_bad_archives_in_stable_order() {
    let scratch = archived_loan("wrong.json");
    let mut root: Value = serde_json::from_str(&scratch.text("loan/mortgage.json")).unwrap();
    let links = root["relationships"]["source_http_request_has_source_document"].as_array_mut().unwrap();
    for n in 0..5 {
        let archive = format!("bad{n}.tar.gz");
        std::fs::write(scratch.path(&format!("loan/{archive}")), [n]).unwrap();
        let doc = json!({"name":format!("source{n}"),"scope":"individual","content_type":"text/html",
            "content_encoding":"tar.gz","content":{"/":format!("./{archive}")}});
        std::fs::write(scratch.path(&format!("loan/doc{n}.json")), doc.to_string()).unwrap();
        let rel = json!({"from":{"/":"./source_http_request.json"},"to":{"/":format!("./doc{n}.json")}});
        std::fs::write(scratch.path(&format!("loan/link{n}.json")), rel.to_string()).unwrap();
        links.push(json!({"/":format!("./link{n}.json")}));
    }
    std::fs::write(scratch.path("loan/mortgage.json"), root.to_string()).unwrap();
    let hash = scratch.run(&["hash", "loan", "--output-car", "loan.car"]);
    assert_eq!(hash.code, 0, "{}", hash.stderr);
    let findings = || {
        let checked = scratch.run(&["validate", "loan.car", "--output-csv", "issues.csv"]);
        assert_eq!(checked.code, 1, "{}", checked.stdout);
        let issues = scratch.rows("issues.csv");
        assert_eq!(issues.len(), 6, "{issues:?}");
        issues.into_iter().map(|row| (row[2].clone(), row[4].clone())).collect::<Vec<_>>()
    };
    assert_eq!(findings(), findings());
}

/// `validate` must not push the files of other programs out of memory by keeping every page of a large CAR.
#[cfg(target_os = "linux")]
#[test]
fn lets_go_of_what_it_has_read_of_a_car() {
    let scratch = archived_loan("receipt.json");
    std::fs::create_dir(scratch.path("batch")).unwrap();
    let mut seed = 1u64;
    for n in 0..200 {
        // 512 KiB that do not compress
        let source: Vec<u8> = (0..65_536)
            .flat_map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                seed.to_le_bytes()
            })
            .collect();
        let mut archive = tar::Builder::new(flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::none()));
        let mut header = tar::Header::new_ustar();
        header.set_size(source.len() as u64);
        archive.append_data(&mut header, "receipt.json", source.as_slice()).unwrap();
        std::fs::write(scratch.path("loan/source.tar.gz"), archive.into_inner().unwrap().finish().unwrap()).unwrap();
        support::zip_dir(&scratch.path("loan"), &scratch.path("batch").join(format!("{n}.zip")));
    }
    let hash = scratch.run(&["hash", "batch", "--no-output-zip", "--output-car", "county.car"]);
    assert_eq!(hash.code, 0, "{}", hash.stderr);
    let mut child = scratch.command(&["validate", "county.car"], &[]).stdout(std::process::Stdio::null()).spawn().unwrap();
    let mut peak = 0u64;
    let code = loop {
        let status = std::fs::read_to_string(format!("/proc/{}/status", child.id())).unwrap_or_default();
        // The pages of a file on tmpfs count as shared memory.
        let mapped = status.lines().filter_map(|line| {
            let size = line.strip_prefix("RssFile:").or_else(|| line.strip_prefix("RssShmem:"))?;
            size.trim().strip_suffix(" kB")?.parse::<u64>().ok()
        });
        peak = peak.max(mapped.sum());
        if let Some(status) = child.try_wait().unwrap() {
            break status.code();
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    };
    assert_eq!(code, Some(0));
    let size = std::fs::metadata(scratch.path("county.car")).unwrap().len() / 1024;
    assert!(peak > 0 && peak < size * 3 / 4, "{peak} kB of a CAR of {size} kB");
}

#[test]
fn preserves_individual_scope_in_a_request_body() {
    let scratch = scratch();
    scratch.copy("seedless/mortgage", "loan");
    let request = json!({"method":"POST","url":"https://example.com/search",
        "headers":{"content-type":"application/json"},"json":{"scope":"individual","content_type":"x", (MORTGAGE):{"scope":"individual"}}});
    std::fs::write(scratch.path("loan/source_http_request.json"), request.to_string()).unwrap();
    let hashed = scratch.run(&["hash", "loan", "--output-car", "loan.car"]);
    assert_eq!(hashed.code, 0, "{}", hashed.stderr);
    let checked = scratch.run(&["validate", "loan.car", "--output-csv", "issues.csv"]);
    assert_eq!(checked.code, 0, "{}", scratch.text("issues.csv"));
}

#[test]
fn separate_county_and_mortgage_publications_share_the_address_entity() {
    let county = Scratch::new();
    county.lexicon_source_document();
    county.copy("hash/single/property", "record");
    std::fs::remove_file(county.path("record/seed.json")).unwrap();
    std::fs::write(
        county.path("record/property.json"),
        r#"{"parcel_identifier":"12345","property_legal_description_text":null,"property_type":"LandParcel"}"#,
    )
    .unwrap();
    let mortgage = scratch();
    mortgage.copy("seedless/mortgage", "record");
    let address = json!({"city_name":"JACKSONVILLE","country_code":"US","plus_four_postal_code":null,"postal_code":"32256","state_code":"FL","street_name":"EXAMPLE","street_post_directional_text":null,"street_pre_directional_text":null,"street_number":"100","street_suffix_type":null,"unit_identifier":null,"route_number":null,"township":null,"range":null,"section":null,"block":null});
    for record in [&county, &mortgage] {
        std::fs::write(record.path("record/address.json"), address.to_string()).unwrap();
    }
    let publish = |dir: &Scratch, relation: &str| {
        let hash = dir.run(&["--json", "hash", "record", "--output-car", "record.car"]);
        assert_eq!(hash.code, 0, "{}", hash.stderr);
        let validation = dir.run(&["validate", "record.car"]);
        assert_eq!(validation.code, 0, "{} {}", validation.stderr, dir.text("submit_errors.csv"));
        let export = dir.run(&["export-tables", "record.car", "--output", "tables"]);
        assert_eq!(export.code, 0, "{}", export.stderr);
        let row = |table: &str| {
            use parquet::file::reader::{FileReader, SerializedFileReader};
            let file = std::fs::File::open(dir.path(&format!("tables/{table}/part-00000.parquet"))).unwrap();
            SerializedFileReader::new(file).unwrap().get_row_iter(None).unwrap().next().unwrap().unwrap().to_json_value()
        };
        let address = row("address");
        assert!(address["cid"].is_string());
        assert_eq!(address["cid"], row(relation)["to_cid"]);
        assert!(address["property_cid"].is_null());
        (hash.json()["car"]["root"].clone(), address["cid"].clone())
    };
    let (county_root, first) = publish(&county, "property_has_address");
    let (mortgage_root, second) = publish(&mortgage, "loan_has_address");
    assert_ne!(county_root, mortgage_root);
    assert_eq!(first, second);
}

#[test]
fn rejects_bad_versions_counts_shards_and_unpacked_records() {
    use support::{link, node, write_car};
    let dir = scratch();
    for (key, value) in
        [("version", json!(1)), ("count", json!(2)), ("schema", json!("bad")), ("shard", Value::Null), ("linked", Value::Null)]
    {
        let group = node(&json!({"label":"Mortgage","relationships":{}}));
        let shard =
            node(&if key == "shard" { json!({"groups":[group.cid.to_string()]}) } else { json!({"groups":[link(&group.cid)]}) });
        let mut root = json!({"label":"DataGroupIndex","version":2,"count":1,"schema":MORTGAGE,"shards":[link(&shard.cid)]});
        if !value.is_null() {
            root[key] = value;
        }
        let index = node(&root);
        write_car(&dir.path("bad.car"), &index.cid, &[group, shard, index.clone()]);
        let ran = dir.run(&["validate", "bad.car"]);
        assert_eq!(ran.code, 1, "{key} {}", ran.stdout);
        let message = match key {
            "count" => "index declares",
            "shard" => "groups",
            "linked" => "packed data group",
            _ => key,
        };
        assert!(dir.text("submit_errors.csv").contains(message), "{key} {}", dir.text("submit_errors.csv"));
        let export = dir.run(&["export-tables", "bad.car", "--output", "tables"]);
        assert_ne!(export.code, 0, "{key}");
        assert!(export.stderr.contains(message), "{key} {}", export.stderr);
    }
}
