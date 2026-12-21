//! `elephant-cli validate <county.car>`: the six checks on a county archive.

mod support;

use serde_json::{json, Value};
use support::county::{build, schemas, Tweaks};
use support::Scratch;

/// Validate `county.car` in the scratch directory; returns the exit code and the JSON summary.
fn validate(scratch: &Scratch) -> (i32, Value) {
    let ran = scratch.run(&["--json", "validate", "county.car", "--output-csv", "errors.csv"]);
    (ran.code, ran.json())
}

fn clean() -> Value {
    json!({ "integrity": 0, "root": 0, "index": 0, "graph": 0, "lexicon": 0, "orphans": 0 })
}

#[test]
fn passes_a_well_formed_county_car_with_the_right_counts() {
    let scratch = Scratch::new();
    let ids = schemas(&scratch);
    build(&scratch.path("county.car"), &ids, Tweaks::default());
    let (code, summary) = validate(&scratch);
    assert_eq!(code, 0);
    assert_eq!(summary["valid"], true);
    assert_eq!(summary["blocks"], 10);
    assert_eq!(summary["properties"], 2);
    assert_eq!(summary["data_groups"], 2);
    assert_eq!(summary["lookups"], 0);
    assert_eq!(summary["errors"], clean());
    assert_eq!(scratch.rows("errors.csv"), Vec::<Vec<String>>::new());
}

/// Build the county with `tweaks`, validate it, and return what the CLI said and wrote.
fn check(tweaks: Tweaks) -> (Scratch, support::county::County, support::county::Schemas, i32, Value) {
    let scratch = Scratch::new();
    let ids = schemas(&scratch);
    let county = build(&scratch.path("county.car"), &ids, tweaks);
    let (code, summary) = validate(&scratch);
    (scratch, county, ids, code, summary)
}

fn errors(changed: &[(&str, u64)]) -> Value {
    let mut errors = clean();
    for (check, count) in changed {
        errors[check] = json!(count);
    }
    errors
}

#[test]
fn counts_every_property_when_the_index_has_several_shards() {
    let (scratch, _, _, code, summary) = check(Tweaks { split: true, ..Tweaks::default() });
    assert_eq!((code, &summary["blocks"], &summary["properties"]), (0, &json!(11), &json!(2)));
    assert_eq!(summary["errors"], clean());
    assert!(scratch.rows("errors.csv").is_empty());
}

#[test]
fn follows_a_link_into_a_block_stored_under_another_shard() {
    let (_, _, _, code, summary) = check(Tweaks { shared: true, ..Tweaks::default() });
    // one block, property a's address, is looked up from property b's shard
    assert_eq!((code, &summary["lookups"], &summary["errors"]), (0, &json!(1), &clean()));
}

#[test]
fn does_not_call_a_spare_copy_of_a_linked_block_an_orphan() {
    let (_, _, _, code, summary) = check(Tweaks { spare: true, ..Tweaks::default() });
    assert_eq!((code, &summary["blocks"], &summary["errors"]), (0, &json!(12), &clean()));
}

#[test]
fn does_not_call_a_block_an_orphan_when_an_earlier_shard_links_to_it() {
    let (_, _, _, code, summary) = check(Tweaks { trailing: true, ..Tweaks::default() });
    assert_eq!((code, &summary["blocks"], &summary["lookups"], &summary["errors"]), (0, &json!(11), &json!(1), &clean()));
}

#[test]
fn does_not_call_a_block_an_orphan_when_a_later_shard_links_to_it() {
    let (_, _, _, code, summary) = check(Tweaks { late: true, ..Tweaks::default() });
    assert_eq!((code, &summary["blocks"], &summary["lookups"], &summary["errors"]), (0, &json!(11), &json!(1), &clean()));
}

#[test]
fn checks_a_root_first_file_without_indexing_it() {
    let (_, _, _, code, summary) = check(Tweaks { reversed: true, ..Tweaks::default() });
    assert_eq!((code, &summary["lookups"], &summary["errors"]), (0, &json!(0), &clean()));
    let (scratch, county, _, code, summary) = check(Tweaks { reversed: true, bad: true, ..Tweaks::default() });
    assert_eq!((code, &summary["errors"]), (1, &errors(&[("lexicon", 1)])));
    let rows = scratch.rows("errors.csv");
    assert_eq!(rows.iter().map(|row| row[0].clone()).collect::<Vec<_>>(), [county.blocks[4].cid.to_string()]);
}

#[test]
fn checks_a_gateway_export_without_indexing_it() {
    let scratch = Scratch::new();
    let ids = schemas(&scratch);
    build(&scratch.path("county.car"), &ids, Tweaks { exported: true, ..Tweaks::default() });
    let ran = scratch.run(&["--json", "validate", "county.car", "--output-csv", "errors.csv"]);
    let summary = ran.json();
    assert_eq!((ran.code, &summary["blocks"], &summary["properties"]), (0, &json!(11), &json!(2)));
    assert_eq!((&summary["lookups"], &summary["errors"]), (&json!(0), &clean()));
    assert!(!ran.stderr.contains("indexing the whole file"), "{}", ran.stderr);
}

#[test]
fn reports_a_block_whose_bytes_were_altered() {
    let scratch = Scratch::new();
    let ids = schemas(&scratch);
    let county = build(&scratch.path("county.car"), &ids, Tweaks::default());
    let mut bytes = std::fs::read(scratch.path("county.car")).unwrap();
    let at = bytes.windows(8).position(|window| window == b"parcel-a").unwrap();
    bytes[at + 7] = b'z';
    std::fs::write(scratch.path("county.car"), bytes).unwrap();
    let (code, summary) = validate(&scratch);
    assert_eq!((code, &summary["errors"]["integrity"], &summary["errors"]["orphans"]), (1, &json!(1), &json!(0)));
    let rows = scratch.rows("errors.csv");
    assert_eq!(rows.iter().map(|row| row[2].clone()).collect::<Vec<_>>(), [county.blocks[2].cid.to_string()]);
}

#[test]
fn reports_a_link_that_does_not_resolve_inside_the_car() {
    let scratch = Scratch::new();
    let ids = schemas(&scratch);
    let county = build(&scratch.path("county.car"), &ids, Tweaks { dangling: true, ..Tweaks::default() });
    let ran = scratch.run(&["--json", "validate", "county.car", "--output-csv", "errors.csv"]);
    assert_eq!((ran.code, &ran.json()["errors"]), (1, &errors(&[("graph", 1)])));
    // a missing block must not cost an index of the whole file
    assert!(!ran.stderr.contains("indexing the whole file"), "{}", ran.stderr);
    let rows = scratch.rows("errors.csv");
    assert_eq!(rows[0][2], county.blocks[7].cid.to_string());
    assert_eq!(rows[0][3], "graph");
    assert!(rows[0][4].contains(&county.nowhere.to_string()));
}

#[test]
fn reports_a_block_unreachable_from_the_root_as_an_orphan() {
    let (scratch, county, _, code, summary) = check(Tweaks { extra: true, ..Tweaks::default() });
    assert_eq!((code, &summary["blocks"], &summary["errors"]), (1, &json!(11), &errors(&[("orphans", 1)])));
    let rows = scratch.rows("errors.csv");
    assert_eq!(rows.iter().map(|row| row[2].clone()).collect::<Vec<_>>(), [county.blocks[10].cid.to_string()]);
}

#[test]
fn reports_every_other_block_as_an_orphan_when_the_index_lists_no_shards() {
    let (_, _, _, code, summary) = check(Tweaks { unlisted: true, ..Tweaks::default() });
    assert_eq!((code, &summary["properties"], &summary["data_groups"]), (1, &json!(0), &json!(0)));
    assert_eq!(summary["errors"], errors(&[("index", 1), ("orphans", 9)]));
}

#[test]
fn reads_a_shard_once_for_each_time_the_index_lists_it() {
    let (scratch, county, _, code, summary) = check(Tweaks { twice: true, ..Tweaks::default() });
    assert_eq!((code, &summary["properties"], &summary["data_groups"]), (1, &json!(4), &json!(4)));
    assert_eq!(summary["errors"], errors(&[("index", 1)]));
    let rows = scratch.rows("errors.csv");
    assert_eq!(
        rows.iter().map(|row| (row[2].as_str(), row[4].as_str())).collect::<Vec<_>>(),
        [(county.root.to_string().as_str(), "index declares 2 properties but shards hold 4")]
    );
}

#[test]
fn reports_a_listed_shard_that_is_not_in_the_car() {
    let scratch = Scratch::new();
    let ids = schemas(&scratch);
    let county = build(&scratch.path("county.car"), &ids, Tweaks { gone: true, ..Tweaks::default() });
    let ran = scratch.run(&["--json", "validate", "county.car", "--output-csv", "errors.csv"]);
    let summary = ran.json();
    assert_eq!((ran.code, &summary["properties"], &summary["data_groups"]), (1, &json!(1), &json!(1)));
    assert_eq!(summary["errors"], errors(&[("index", 2), ("orphans", 4)]));
    assert!(!ran.stderr.contains("indexing the whole file"), "{}", ran.stderr);
    let rows = scratch.rows("errors.csv");
    let found: Vec<_> = rows.iter().filter(|row| row[3] == "index").collect();
    assert_eq!(found.iter().map(|row| row[2].clone()).collect::<Vec<_>>(), [county.root.to_string(), county.root.to_string()]);
    assert!(found[0][4].contains("is not in the car"));
    assert_eq!(found[1][4], "index declares 2 properties but shards hold 1");
}

#[test]
fn fails_lexicon_on_a_pointer_missing_from_the_car() {
    let (scratch, county, _, code, summary) = check(Tweaks { lost: true, ..Tweaks::default() });
    assert_eq!(code, 1);
    assert_eq!(summary["errors"], errors(&[("graph", 1), ("lexicon", 1), ("orphans", 3)]));
    let rows = scratch.rows("errors.csv");
    let row = rows.iter().find(|row| row[3] == "root").expect("a lexicon row filed under root");
    assert_eq!(row[0], county.blocks[4].cid.to_string());
    assert!(row[4].contains(&format!("block {} is not in the car", county.nowhere)), "{}", row[4]);
}

#[test]
fn rejects_a_path_that_is_not_a_readable_file() {
    let scratch = Scratch::new();
    let ran = scratch.run(&["validate", "missing.car", "--output-csv", "errors.csv"]);
    assert_eq!(ran.code, 2);
    assert!(ran.stderr.contains("is not a readable file"), "{}", ran.stderr);
    assert!(!scratch.path("errors.csv").exists());
}

#[test]
fn reports_a_data_group_root_that_fails_its_schema() {
    let (scratch, county, ids, code, summary) = check(Tweaks { bad: true, ..Tweaks::default() });
    assert_eq!((code, &summary["data_groups"], &summary["errors"]), (1, &json!(2), &errors(&[("lexicon", 1)])));
    let rows = scratch.rows("errors.csv");
    assert_eq!((rows[0][0].clone(), rows[0][1].clone()), (county.blocks[4].cid.to_string(), ids.group));
    assert!(rows[0][3].contains("parcel_identifier"), "{}", rows[0][3]);
}

#[test]
fn accepts_a_block_written_twice_under_one_shard() {
    let (scratch, _, _, code, summary) = check(Tweaks { doubled: true, ..Tweaks::default() });
    assert_eq!((code, &summary["blocks"], &summary["errors"]), (0, &json!(11), &clean()));
    assert!(scratch.rows("errors.csv").is_empty());
}

#[test]
fn reports_a_missing_data_group_under_index_even_when_an_earlier_block_links_to_it() {
    let (scratch, county, ids, code, summary) = check(Tweaks { claimed: true, ..Tweaks::default() });
    assert_eq!((code, &summary["blocks"]), (1, &json!(11)));
    assert_eq!(summary["errors"], errors(&[("index", 1), ("lexicon", 1)]));
    let rows = scratch.rows("errors.csv");
    let found = rows.iter().find(|row| row[3] == "index").expect("an index row");
    // the row names the property, the data group and the shard, not the earlier block
    assert_eq!(found[..3], [county.blocks[5].cid.to_string(), ids.seed, county.blocks[9].cid.to_string()]);
    assert!(found[4].contains(&county.nowhere.to_string()));
}

#[test]
fn prints_a_text_report_and_exits_by_the_result() {
    let scratch = Scratch::new();
    let ids = schemas(&scratch);
    build(&scratch.path("county.car"), &ids, Tweaks::default());
    // the invocation atlas uses: `validate <file> --output-csv <csv>`, exit status 0 when clean
    let ran = scratch.run(&["validate", "county.car", "--output-csv", "errors.csv"]);
    assert_eq!(ran.code, 0);
    assert!(ran.stdout.contains("Blocks:                 10"), "{}", ran.stdout);
    assert!(ran.stdout.contains("orphans errors:         0"), "{}", ran.stdout);
    assert!(ran.stdout.contains("CAR passed every check"), "{}", ran.stdout);
    build(&scratch.path("county.car"), &ids, Tweaks { extra: true, ..Tweaks::default() });
    let ran = scratch.run(&["validate", "county.car", "--output-csv", "errors.csv"]);
    assert_eq!(ran.code, 1);
    assert!(ran.stdout.contains("orphans errors:         1"), "{}", ran.stdout);
    assert!(ran.stdout.contains("1 errors found. Check errors.csv for details."), "{}", ran.stdout);
}

#[test]
fn writes_the_findings_to_stdout_when_asked() {
    let scratch = Scratch::new();
    let ids = schemas(&scratch);
    let county = build(&scratch.path("county.car"), &ids, Tweaks { extra: true, ..Tweaks::default() });
    let ran = scratch.run(&["validate", "county.car", "--output-csv", "-"]);
    assert_eq!(ran.code, 1);
    let lines: Vec<&str> = ran.stdout.lines().collect();
    assert_eq!(lines[0], "property_cid,data_group_cid,file_path,error_path,error_message,currentValue,timestamp");
    assert!(lines[1].starts_with(&format!(",,{},orphans,block is not reachable from the root,,", county.blocks[10].cid)));
    assert_eq!(lines.len(), 2);
    // the report moves to stderr so stdout stays a clean CSV
    assert!(ran.stderr.contains("orphans errors:         1"), "{}", ran.stderr);
}

/// Build a clean county, let `damage` rewrite its bytes, validate; returns the exit code and stderr.
fn damaged(damage: impl Fn(Vec<u8>) -> Vec<u8>) -> (i32, String) {
    let scratch = Scratch::new();
    let ids = schemas(&scratch);
    build(&scratch.path("county.car"), &ids, Tweaks::default());
    let bytes = std::fs::read(scratch.path("county.car")).unwrap();
    std::fs::write(scratch.path("county.car"), damage(bytes)).unwrap();
    let ran = scratch.run(&["validate", "county.car", "--output-csv", "errors.csv"]);
    (ran.code, ran.stderr)
}

/// Where `needle` first sits in `bytes`.
fn find(bytes: &[u8], needle: &[u8]) -> usize {
    bytes.windows(needle.len()).position(|window| window == needle).expect("the bytes to damage")
}

#[test]
fn refuses_a_header_that_is_not_a_car_v1_header() {
    // a key that is not `version`: other readers refuse the archive, so it cannot be published
    let (code, said) = damaged(|mut bytes| {
        let at = find(&bytes, b"version");
        bytes[at + 2] = b'x';
        bytes
    });
    assert_eq!(code, 2, "{said}");
    assert!(said.contains("car header"), "{said}");

    // version 2 in a header shaped like version 1
    let (code, said) = damaged(|mut bytes| {
        let at = find(&bytes, b"version") + 7;
        bytes[at] = 2;
        bytes
    });
    assert_eq!(code, 2, "{said}");
    assert!(said.contains("version"), "{said}");

    // a root link without the zero byte dag-cbor puts before a CID
    let (code, said) = damaged(|mut bytes| {
        let at = find(&bytes, &[0xd8, 0x2a, 0x58]) + 4;
        assert_eq!(bytes[at], 0);
        bytes[at] = 0xbd;
        bytes
    });
    assert_eq!(code, 2, "{said}");
    assert!(said.contains("car header"), "{said}");
}

#[test]
fn refuses_lengths_no_file_could_hold_without_failing_itself() {
    // a header key claiming 2^64 - 1 bytes
    let (code, said) = damaged(|_| [&[10u8, 0xa1, 0x7b][..], &[0xff; 8]].concat());
    assert_eq!(code, 2, "{said}");
    assert!(said.contains("car header"), "{said}");

    // a CARv2 wrapper whose payload offset and size overflow when added
    let (code, said) = damaged(|_| {
        let pragma = [0x0a, 0xa1, 0x67, b'v', b'e', b'r', b's', b'i', b'o', b'n', 0x02];
        [&pragma[..], &[0; 16], &[0xff; 16], &[0; 8]].concat()
    });
    assert_eq!(code, 2, "{said}");
    assert!(said.contains("car"), "{said}");

    // a header length prefix of 2^64 - 1
    let (code, said) = damaged(|_| [&[0xff; 9][..], &[0x01, 0xa1]].concat());
    assert_eq!(code, 2, "{said}");
}

#[test]
fn enforces_max_archive_uris_guardrail_on_county_car() {
    let scratch = Scratch::new();
    scratch.lexicon_source_document();
    let manifest: Value = serde_json::from_str(&scratch.text("schemas/manifest.json")).unwrap();
    let seed_schema = manifest["Seed"]["ipfsCid"].as_str().unwrap();
    let county_schema = manifest["County"]["ipfsCid"].as_str().unwrap();

    // Build two properties referencing two distinct archive_ipfs_url values (one each).
    let archive_a = "ipfs://bafybeigdyrzt5sfp7udm7hu76uh7y26nf3efuylqabf3oclgtqy55fbzdi";
    let archive_b = "ipfs://bafybeibml5uieyxa5tufngvg7fgwbkwvlsuntwbxgtskoqynbt7wlchmfm";
    let address_json = std::fs::read_to_string(support::fixtures().join("transform/v2/input/address.json")).unwrap();
    for (dir, parcel_id, archive_uri) in [("batch/p1", "1001", archive_a), ("batch/p2", "1002", archive_b)] {
        let base = scratch.path(dir);
        std::fs::create_dir_all(&base).unwrap();
        std::fs::write(base.join("address.json"), &address_json).unwrap();
        std::fs::write(base.join("parcel.json"), format!(r#"{{"parcel_identifier":"{parcel_id}"}}"#)).unwrap();
        std::fs::write(base.join("address_has_parcel.json"), r#"{"from":{"/":"./address.json"},"to":{"/":"./parcel.json"}}"#)
            .unwrap();
        std::fs::write(
            base.join(format!("{seed_schema}.json")),
            r#"{"label":"Seed","relationships":{"address_has_parcel":{"/":"./address_has_parcel.json"}}}"#,
        )
        .unwrap();
        std::fs::write(
            base.join("property.json"),
            format!(r#"{{"parcel_identifier":"{parcel_id}","property_legal_description_text":"LOT 1","property_type":"SingleFamily"}}"#),
        )
        .unwrap();
        std::fs::write(
            base.join("source_req.json"),
            format!(r#"{{"method":"GET","url":"https://county.example.com/p/{parcel_id}"}}"#),
        )
        .unwrap();
        std::fs::write(
            base.join("source_doc.json"),
            format!(r#"{{"name":"roll.txt","scope":"archive","content_type":"text/plain","archive_ipfs_url":"{archive_uri}"}}"#),
        )
        .unwrap();
        std::fs::write(base.join("rel_pa.json"), r#"{"from":{"/":"./property.json"},"to":{"/":"./address.json"}}"#).unwrap();
        std::fs::write(base.join("rel_ps.json"), r#"{"from":{"/":"./property.json"},"to":{"/":"./source_req.json"}}"#).unwrap();
        std::fs::write(base.join("rel_sd.json"), r#"{"from":{"/":"./source_req.json"},"to":{"/":"./source_doc.json"}}"#).unwrap();
        std::fs::write(
            base.join(format!("{county_schema}.json")),
            r#"{"label":"County","relationships":{"property_has_address":{"/":"./rel_pa.json"},"property_has_source_http_request":[{"/":"./rel_ps.json"}],"source_http_request_has_source_document":[{"/":"./rel_sd.json"}]}}"#,
        )
        .unwrap();
    }

    let hashed =
        scratch.run(&["hash", "batch", "--output-zip", "hashed", "--output-csv", "hash.csv", "--output-car", "county.car"]);
    assert_eq!(hashed.code, 0, "stderr={} stdout={}", hashed.stderr, hashed.stdout);

    // Limit 2 passes (2 distinct archive URIs <= 2).
    let ok = scratch.run(&["--json", "validate", "county.car", "--max-archive-uris", "2", "--output-csv", "ok.csv"]);
    assert_eq!(ok.code, 0, "{}", scratch.text("ok.csv"));

    // Limit 1 fails under lexicon with clear archive_ipfs_url finding.
    let fail = scratch.run(&["--json", "validate", "county.car", "--max-archive-uris", "1", "--output-csv", "fail.csv"]);
    assert_eq!(fail.code, 1, "{}", fail.stdout);
    assert_eq!(fail.json()["errors"]["lexicon"], json!(1));
    let rows = scratch.rows("fail.csv");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0][3], "archive_ipfs_url");
    assert!(rows[0][4].contains("2 distinct archive_ipfs_url values"), "{}", rows[0][4]);

    // 0 disables the check.
    let disabled = scratch.run(&["--json", "validate", "county.car", "--max-archive-uris", "0", "--output-csv", "off.csv"]);
    assert_eq!(disabled.code, 0, "{}", scratch.text("off.csv"));
}

#[test]
fn requires_real_links_for_relationships_and_both_endpoints() {
    use support::{link, node, write_car};
    let scratch = Scratch::new();
    let ids = schemas(&scratch);
    let property = node(&json!({"parcel_identifier": "101"}));
    let address = node(&json!({"city": "Tampa"}));
    let valid = json!({"from":link(&property.cid), "to":link(&address.cid)});
    let relation = node(&valid);
    // Keep each CAR free of orphan blocks. Only the schema check can catch the bare strings.
    let bad_from = node(&json!({"from":property.cid.to_string(),"to":link(&address.cid)}));
    let bad_to = node(&json!({"from":link(&property.cid),"to":address.cid.to_string()}));
    for (value, blocks) in [
        (json!([link(&bad_from.cid)]), vec![bad_from, address]),
        (json!([link(&bad_to.cid)]), vec![bad_to, property]),
        (json!(["x".repeat(59)]), vec![]),
        (json!([relation.cid.to_string()]), vec![]),
        (json!([{"from":{"parcel_identifier":"101"}, "to":{"city":"Tampa"}}]), vec![]),
        (json!([null]), vec![]),
        (json!("not an array"), vec![]),
    ] {
        let root = node(&json!({"label":"County","relationships":{"property_has_address":value}}));
        let shard = node(&json!({"properties":[{"property_cid":link(&root.cid),"data_groups":{&ids.group:link(&root.cid)}}]}));
        let head = node(&json!({"label":"CountyIndex","properties":1,"version":1,"shards":[link(&shard.cid)]}));
        let mut all = vec![root, shard, head.clone()];
        all.extend(blocks);
        write_car(&scratch.path("county.car"), &head.cid, &all);
        let (code, summary) = validate(&scratch);
        assert_eq!(code, 1, "{value}: {summary}");
        assert_eq!(summary["errors"], errors(&[("lexicon", 1)]));
    }
}

#[test]
fn verifies_expected_root_on_a_county_car() {
    let scratch = Scratch::new();
    let ids = schemas(&scratch);
    let county = build(&scratch.path("county.car"), &ids, Tweaks::default());
    let root = county.root.to_string();

    // Matching --expected-root passes and reports the verified root CID.
    let ok = scratch.run(&["--json", "validate", "county.car", "--expected-root", &root, "--output-csv", "ok.csv"]);
    assert_eq!(ok.code, 0, "stderr={} stdout={}", ok.stderr, ok.stdout);
    assert_eq!(ok.json()["valid"], json!(true));
    assert_eq!(ok.json()["root"], json!(root));
    assert_eq!(ok.json()["expected_root"], json!(root));
    assert_eq!(ok.json()["errors"], clean());

    // Expected-root consumers may fetch a replacement for damaged content,
    // but must retry local setup failures without discarding the cached CAR.
    let mut bytes = std::fs::read(scratch.path("county.car")).unwrap();
    bytes.pop();
    for damaged in [&bytes[..3], bytes.as_slice()] {
        std::fs::write(scratch.path("damaged.car"), damaged).unwrap();
        let bad = scratch.run(&["--json", "validate", "damaged.car", "--expected-root", &root, "--output-csv", "damaged.csv"]);
        assert_eq!(bad.code, 1, "{}", bad.stdout);
        assert_eq!(bad.json()["errors"]["integrity"], json!(1));
    }
    let absent = scratch.run(&["--json", "validate", "absent.car", "--expected-root", &root]);
    assert_eq!(absent.code, 2);
    assert!(absent.json().get("valid").is_none());

    // Mismatched --expected-root fails with exit 1 and a root finding.
    let other = county.blocks[0].cid.to_string();
    let wrong = scratch.run(&["--json", "validate", "county.car", "--expected-root", &other, "--output-csv", "wrong.csv"]);
    assert_eq!(wrong.code, 1, "stderr={} stdout={}", wrong.stderr, wrong.stdout);
    assert_eq!(wrong.json()["valid"], json!(false));
    assert_eq!(wrong.json()["errors"]["root"], json!(1));
    let rows = scratch.rows("wrong.csv");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0][3], "root");
    assert!(rows[0][4].contains(&other), "{}", rows[0][4]);

    // Invalid CID syntax fails with exit 2.
    let bad_cid = scratch.run(&["validate", "county.car", "--expected-root", "not-a-cid", "--output-csv", "bad.csv"]);
    assert_eq!(bad_cid.code, 2, "stdout={}", bad_cid.stdout);
    assert!(bad_cid.stderr.contains("--expected-root"), "{}", bad_cid.stderr);

    // Non-CAR input with --expected-root fails with exit 2.
    scratch.copy("validate/clean", "clean");
    let non_car = scratch.run(&["validate", "clean", "--expected-root", &root, "--output-csv", "non_car.csv"]);
    assert_eq!(non_car.code, 2, "stdout={}", non_car.stdout);
    assert!(non_car.stderr.contains("--expected-root"), "{}", non_car.stderr);

    // Tampered referenced block still fails even when --expected-root matches the header root.
    let mut bytes = std::fs::read(scratch.path("county.car")).unwrap();
    let at = bytes.windows(8).position(|window| window == b"parcel-a").unwrap();
    bytes[at + 7] = b'z';
    std::fs::write(scratch.path("county.car"), bytes).unwrap();
    let tampered = scratch.run(&["--json", "validate", "county.car", "--expected-root", &root, "--output-csv", "tampered.csv"]);
    assert_eq!(tampered.code, 1, "stderr={} stdout={}", tampered.stderr, tampered.stdout);
    assert_eq!(tampered.json()["errors"]["integrity"], json!(1));
}
