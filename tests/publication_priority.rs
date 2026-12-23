//! `elephant-cli hash --state --county --data-group`: the `publication_priority` of a county manifest decides which
//! source's record an identity keeps, by the URLs of the requests linked or embedded in the packed records.

mod support;

use serde_json::{json, Value};
use support::{read_car_blocks, Ran, Scratch};

const SITE: &str = "https://search.property-appraiser.org/detail";
const ASSETS: &str = "https://assets.property-appraiser.org/photo.jpg";
const ROLL: &str = "https://files.property-appraiser.org/roll.csv";
const COUNTY: [&str; 6] = ["--state", "FL", "--county", "Lee", "--data-group", "County"];

fn setup() -> Scratch {
    let scratch = Scratch::new();
    scratch.lexicon_source_document();
    support::priority_county(&scratch);
    scratch
}

/// Transform one capture into `<name>.zip`, a record with its source archive that links one request per URL.
/// `legal` is a fact read from the page. Without a URL there is no source archive and no request at all.
fn record(scratch: &Scratch, name: &str, parcel: &str, legal: &str, urls: &[&str]) {
    record_of(scratch, name, parcel, legal, urls, None);
}

/// As `record`, but with no URL and a `capture`, the only request is the one `transform` links to the source document of
/// that capture.
fn record_of(scratch: &Scratch, name: &str, parcel: &str, legal: &str, urls: &[&str], capture: Option<&str>) {
    let input = scratch.path("prepared");
    let _ = std::fs::remove_dir_all(&input);
    scratch.copy("transform/v2/input", "prepared");
    let write = |file: &str, bytes: String| std::fs::write(input.join(file), bytes).unwrap();
    write("parcel.json", json!({ "parcel_identifier": parcel }).to_string());
    write("captures/property-detail.html", format!("<html><body><div id=\"legal\">{legal}</div></body></html>"));
    let captures = json!({"version": 2, "sourceUrl": SITE, "captures": [
        { "name": "property-detail", "path": "captures/property-detail.html", "type": "html" }
    ]});
    write("captures.json", captures.to_string());
    if let Some(url) = capture {
        write("source_http_request.json", json!({ "method": "GET", "url": url }).to_string());
    }
    let handler = r#"export async function handler({ input, map, writeJson, writeRelationship }) {
        const legal = map('property-detail', '#legal', { entity: 'property', field: 'property_legal_description_text' });
        await writeJson('property', { ...input.parcel, property_type: 'SingleFamily', property_legal_description_text: legal });
        await writeJson('address', input.address);
        await writeRelationship({ type: 'property_has_address', name: 'rel_address', from: 'property', to: 'address' });
        for (const [at, url] of URLS.entries()) {
            await writeJson('source_http_request_' + at, { method: 'GET', url });
            await writeRelationship({ type: 'property_has_source_http_request', name: 'rel_request_' + at,
                                      from: 'property', to: 'source_http_request_' + at });
        }
    }"#
    .replace("URLS", &json!(urls).to_string());
    support::zip_dir(&input, &scratch.path("prepared.zip"));
    support::zip_of(&[("handler.js", &handler)], &scratch.path("handler.zip"));
    let out = format!("{name}.zip");
    std::fs::create_dir_all(scratch.path(&out).parent().unwrap()).unwrap();
    let mut args = vec!["transform", "--input-zip", "prepared.zip", "--transform-zip", "handler.zip", "--output-zip", &out];
    if capture.is_some() || !urls.is_empty() {
        args.push("--embed-captures");
    }
    let ran = scratch.run(&args);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
}

/// `hash <batch>` by parcel into `<out>.car`, over `<base>.car` when one is given.
fn hash(scratch: &Scratch, batch: &str, base: Option<&str>, out: &str, extra: &[&str]) -> Ran {
    let (csv, car) = (format!("{out}.csv"), format!("{out}.car"));
    let mut args = vec!["--json", "hash", batch, "--output-csv", &csv, "--output-car", &car];
    args.extend(["--identity-field", "parcel_identifier"]);
    let base = base.map(|name| (format!("{name}.car"), read_car_blocks(&scratch.path(&format!("{name}.car"))).0.to_string()));
    if let Some((car, root)) = &base {
        args.extend(["--base-car", car, "--base-cid", root]);
    }
    args.extend(extra);
    scratch.run_with(&args, &[("ELEPHANT_CLI_CONFIGURATIONS", "configurations")])
}

/// `hash` with the priority of FL/Lee County; the CAR has to pass `validate` with nothing left over.
fn merge(scratch: &Scratch, batch: &str, base: Option<&str>, out: &str) -> Value {
    let ran = hash(scratch, batch, base, out, &COUNTY);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    let summary = ran.json();
    let root = summary["car"]["root"].as_str().unwrap();
    let checked =
        scratch.run(&["--json", "validate", &format!("{out}.car"), "--expected-root", root, "--output-csv", "check.csv"]);
    assert_eq!(checked.code, 0, "{}", scratch.text("check.csv"));
    assert_eq!(checked.json()["data_groups"], summary["records"]["total"]);
    assert_eq!(checked.json()["errors"]["orphans"], json!(0));
    summary
}

fn car(scratch: &Scratch, name: &str) -> Vec<u8> {
    std::fs::read(scratch.path(&format!("{name}.car"))).unwrap()
}

#[test]
fn the_preferred_source_wins_in_any_order_and_the_record_keeps_its_cid() {
    let scratch = setup();
    record(&scratch, "site/p1", "P-1", "LOT 1 SITE", &[SITE, ASSETS]);
    record(&scratch, "roll/p1", "P-1", "LOT 1 ROLL", &[ROLL]);
    record(&scratch, "both/a", "P-1", "LOT 1 ROLL", &[ROLL]);
    record(&scratch, "both/b", "P-1", "LOT 1 SITE", &[SITE, ASSETS]);
    record(&scratch, "turned/a", "P-1", "LOT 1 SITE", &[SITE, ASSETS]);
    record(&scratch, "turned/b", "P-1", "LOT 1 ROLL", &[ROLL]);

    // What a build that never saw the roll writes, without a priority.
    let plain = hash(&scratch, "site", None, "expected", &[]);
    assert_eq!(plain.code, 0, "{}", plain.stderr);

    let counts = |summary: Value| {
        let names = ["total", "added", "updated", "unchanged", "preserved", "duplicates", "outranked", "protected"];
        names.map(|name| summary["records"][name].as_u64().unwrap())
    };
    assert_eq!(counts(merge(&scratch, "both", None, "one-build")), [1, 1, 0, 0, 0, 0, 1, 0]);
    assert_eq!(counts(merge(&scratch, "turned", None, "one-build-turned")), [1, 1, 0, 0, 0, 0, 1, 0]);
    assert_eq!(counts(merge(&scratch, "site", None, "site")), [1, 1, 0, 0, 0, 0, 0, 0]);
    assert_eq!(counts(merge(&scratch, "roll", None, "roll")), [1, 1, 0, 0, 0, 0, 0, 0]);
    assert_eq!(counts(merge(&scratch, "roll", Some("site"), "roll-last")), [1, 0, 0, 0, 1, 0, 1, 0]);
    assert_eq!(counts(merge(&scratch, "site", Some("roll"), "site-last")), [1, 0, 1, 0, 0, 0, 0, 0]);
    for built in ["one-build", "one-build-turned", "site", "roll-last", "site-last"] {
        assert!(car(&scratch, built) == car(&scratch, "expected"), "{built} differs from a build of the site alone");
    }
}

#[test]
fn later_updates_of_a_source_replace_its_own_record_and_never_a_preferred_one() {
    let scratch = setup();
    record(&scratch, "first/p1", "P-1", "LOT 1 ROLL", &[ROLL]);
    record(&scratch, "first/p2", "P-2", "LOT 2 SITE", &[SITE]);
    record(&scratch, "first/p3", "P-3", "LOT 3 ROLL", &[ROLL]);
    merge(&scratch, "first", None, "first");

    record(&scratch, "roll-again/p1", "P-1", "LOT 1 ROLL NEXT YEAR", &[ROLL]);
    record(&scratch, "roll-again/p2", "P-2", "LOT 2 ROLL NEXT YEAR", &[ROLL]);
    let roll = merge(&scratch, "roll-again", Some("first"), "second");
    assert_eq!(
        roll["records"],
        json!({"total": 3, "added": 0, "updated": 1, "unchanged": 0, "preserved": 2, "duplicates": 0, "outranked": 1, "protected": 0})
    );

    record(&scratch, "site-again/p1", "P-1", "LOT 1 SITE", &[ASSETS]);
    record(&scratch, "site-again/p2", "P-2", "LOT 2 SITE CORRECTED", &[SITE]);
    assert_eq!(merge(&scratch, "site-again", Some("second"), "third")["records"]["updated"], json!(2));

    // The end is a build of the winners alone, without any block of what they replaced.
    for (from, to) in [("site-again/p1", "p1"), ("site-again/p2", "p2"), ("first/p3", "p3")] {
        std::fs::create_dir_all(scratch.path("winners")).unwrap();
        std::fs::copy(scratch.path(&format!("{from}.zip")), scratch.path(&format!("winners/{to}.zip"))).unwrap();
    }
    merge(&scratch, "winners", None, "winners");
    assert!(car(&scratch, "third") == car(&scratch, "winners"));

    // The same roll again changes nothing.
    merge(&scratch, "roll-again", Some("third"), "fourth");
    assert!(car(&scratch, "fourth") == car(&scratch, "third"));
}

#[test]
fn conflicting_records_of_one_source_fail_in_any_order_even_when_outranked() {
    let scratch = setup();
    record(&scratch, "records/site", "P-1", "LOT 1 SITE", &[SITE]);
    record(&scratch, "records/roll", "P-1", "LOT 1 ROLL", &[ROLL]);
    record(&scratch, "records/other", "P-1", "LOT 1 OTHER ROLL", &[ROLL]);
    for (at, order) in [["site", "roll", "other"], ["roll", "site", "other"], ["other", "roll", "site"]].iter().enumerate() {
        let batch = format!("batch-{at}");
        std::fs::create_dir_all(scratch.path(&batch)).unwrap();
        for (place, name) in order.iter().enumerate() {
            let to = scratch.path(&format!("{batch}/{place}.zip"));
            std::fs::copy(scratch.path(&format!("records/{name}.zip")), to).unwrap();
        }
        let ran = hash(&scratch, &batch, None, &batch, &COUNTY);
        assert_eq!(ran.code, 2, "{order:?}: {}", ran.stdout);
        assert!(ran.stderr.contains("duplicate identity (\"P-1\") in input batch"), "{}", ran.stderr);
        assert!(!scratch.path(&format!("{batch}.car")).exists() && !scratch.path(&format!("{batch}.csv")).exists());
    }

    // Without a priority the two sources are such a conflict too.
    std::fs::remove_file(scratch.path("records/other.zip")).unwrap();
    let ran = hash(&scratch, "records", None, "plain", &[]);
    assert_eq!(ran.code, 2, "{}", ran.stdout);
    assert!(ran.stderr.contains("duplicate identity"), "{}", ran.stderr);
}

#[test]
fn input_whose_source_is_unknown_or_mixed_is_refused_without_touching_any_output() {
    let scratch = setup();
    record(&scratch, "base/p1", "P-1", "LOT 1 ROLL", &[ROLL]);
    merge(&scratch, "base", None, "base");
    let base = car(&scratch, "base");
    std::fs::write(scratch.path("out.csv"), "keep").unwrap();

    let unlisted = "does not list source ";
    let cases: [(&str, &[&str], &str); 9] = [
        ("none", &[], "no source_http_request is linked"),
        ("mixed", &[SITE, ROLL], "have different places"),
        ("partly unlisted", &[SITE, "https://county.example.com/detail"], unlisted),
        ("the scheduling host", &["https://www.leepa.org/detail"], unlisted),
        ("a subdomain", &["https://www.search.property-appraiser.org/detail"], unlisted),
        ("a parent domain", &["https://property-appraiser.org/detail"], unlisted),
        ("a longer name", &["https://search.property-appraiser.org.example.com/detail"], unlisted),
        ("a listed host in the path", &["https://example.com/search.property-appraiser.org"], unlisted),
        ("a trailing dot", &["https://search.property-appraiser.org./detail"], unlisted),
    ];
    for (at, (label, urls, expected)) in cases.iter().enumerate() {
        let batch = format!("case-{at}");
        record(&scratch, &format!("{batch}/p1"), "P-1", "LOT 1 SITE", urls);
        record(&scratch, &format!("{batch}/p2"), "P-2", "LOT 2 SITE", &[SITE]);
        let ran = hash(&scratch, &batch, Some("base"), "out", &COUNTY);
        assert_eq!(ran.code, 2, "{label}: {}", ran.stdout);
        assert!(ran.stderr.contains(expected) && ran.stderr.contains("p1: "), "{label}: {}", ran.stderr);
        assert!(!scratch.path("out.car").exists(), "{label}");
        assert_eq!(scratch.text("out.csv"), "keep", "{label}");
        assert!(car(&scratch, "base") == base, "{label}");
    }

    // A request linked only to a source document tells the source like any other.
    record_of(&scratch, "document-unlisted/p1", "P-1", "LOT 1 ROLL", &[], Some("https://county.example.com/detail"));
    let ran = hash(&scratch, "document-unlisted", Some("base"), "out", &COUNTY);
    assert!(ran.code == 2 && ran.stderr.contains("does not list source county.example.com/detail"), "{}", ran.stderr);
    record_of(&scratch, "document-site/p1", "P-1", "LOT 1 SITE", &[], Some(SITE));
    assert_eq!(merge(&scratch, "document-site", Some("base"), "document-site")["records"]["updated"], json!(1));

    // The case of a host and its port say nothing about the source.
    record(&scratch, "spelled/p1", "P-1", "LOT 1 SITE", &["http://Search.Property-Appraiser.ORG:8080/detail"]);
    assert_eq!(merge(&scratch, "spelled", Some("base"), "spelled")["records"]["updated"], json!(1));
}

#[test]
fn a_baseline_record_of_unknown_or_mixed_source_is_kept() {
    let scratch = setup();
    record(&scratch, "old/p1", "P-1", "LOT 1 OLD", &["https://old.example.com/detail"]);
    record(&scratch, "old/p2", "P-2", "LOT 2 OLD", &[SITE, ROLL]);
    record(&scratch, "old/p3", "P-3", "LOT 3 OLD", &[]);
    record(&scratch, "old/p4", "P-4", "LOT 4 ROLL", &[ROLL]);
    let old = hash(&scratch, "old", None, "old", &[]);
    assert_eq!(old.code, 0, "{}", old.stderr);

    for at in 1..=4 {
        record(&scratch, &format!("site/p{at}"), &format!("P-{at}"), &format!("LOT {at} SITE"), &[SITE]);
    }
    let merged = merge(&scratch, "site", Some("old"), "merged");
    assert_eq!(
        merged["records"],
        json!({"total": 4, "added": 0, "updated": 1, "unchanged": 0, "preserved": 3, "duplicates": 0, "outranked": 0, "protected": 3})
    );
    let groups = |name: &str| -> std::collections::BTreeSet<String> {
        let (_, blocks) = support::read_car(&scratch.path(&format!("{name}.car")));
        blocks.into_iter().filter(|(_, value)| value.get("entities").is_some()).map(|(cid, _)| cid).collect()
    };
    assert_eq!(groups("merged").intersection(&groups("old")).count(), 3);
}

#[test]
fn a_baseline_with_both_sources_keeps_the_preferred_one_and_refuses_what_it_cannot_compare() {
    let scratch = setup();
    record(&scratch, "full/a", "P-1", "LOT 1 ROLL", &[ROLL]);
    record(&scratch, "full/b", "P-1", "LOT 1 SITE", &[SITE]);
    // A build without identities keeps every record.
    let publish = |batch: &str| {
        let (csv, car) = (format!("{batch}.csv"), format!("{batch}.car"));
        let ran = scratch.run(&["hash", batch, "--output-csv", &csv, "--output-car", &car]);
        assert_eq!(ran.code, 0, "{}", ran.stderr);
    };
    publish("full");
    record(&scratch, "new/p2", "P-2", "LOT 2 ROLL", &[ROLL]);
    let merged = merge(&scratch, "new", Some("full"), "merged");
    assert_eq!((&merged["records"]["total"], &merged["records"]["outranked"]), (&json!(2), &json!(1)));
    std::fs::create_dir_all(scratch.path("clean")).unwrap();
    for (from, to) in [("full/b", "a"), ("new/p2", "b")] {
        std::fs::copy(scratch.path(&format!("{from}.zip")), scratch.path(&format!("clean/{to}.zip"))).unwrap();
    }
    merge(&scratch, "clean", None, "clean");
    assert!(car(&scratch, "merged") == car(&scratch, "clean"));

    record(&scratch, "full/c", "P-1", "LOT 1 OLD", &["https://old.example.com/detail"]);
    publish("full");
    let ran = hash(&scratch, "new", Some("full"), "refused", &COUNTY);
    assert_eq!(ran.code, 2, "{}", ran.stdout);
    assert!(ran.stderr.contains("duplicate identity (\"P-1\") in base CAR"), "{}", ran.stderr);
    assert!(!scratch.path("refused.car").exists());
}

#[test]
fn the_selected_group_has_to_match_the_records_and_the_identity_fields() {
    let scratch = setup();
    record(&scratch, "site/p1", "P-1", "LOT 1 SITE", &[SITE]);
    let county = merge(&scratch, "site", None, "site");
    assert_eq!(
        (&county["state"], &county["county"], &county["data_group"], &county["config_commit"]),
        (&json!("FL"), &json!("Lee"), &json!("County"), &Value::Null)
    );
    assert_eq!(county["publication_priority"][1], json!({"transform": "roll_county", "hosts": ["files.property-appraiser.org"]}));

    // A group without a priority hashes as before, and so does a run that names no group.
    let manifest = "configurations/states/FL/Lee/manifest.yaml";
    let ranked = scratch.text(manifest);
    let unranked = ranked.split("publication_priority:").next().unwrap();
    std::fs::write(scratch.path(manifest), unranked).unwrap();
    let plain = hash(&scratch, "site", None, "plain", &[]).json();
    let unranked =
        hash(&scratch, "site", None, "unranked", &["--state", "fl", "--county", "lee", "--data-group", "county"]).json();
    std::fs::write(scratch.path(manifest), &ranked).unwrap();
    assert_eq!(unranked["publication_priority"], Value::Null);
    assert_eq!(unranked["records"], plain["records"]);
    assert_eq!(plain["records"], json!({"total": 1, "added": 1, "updated": 0, "unchanged": 0, "preserved": 0, "duplicates": 0}));
    assert!(plain.get("publication_priority").is_none() && plain.get("state").is_none());
    assert!(car(&scratch, "plain") == car(&scratch, "unranked") && car(&scratch, "plain") == car(&scratch, "site"));

    let refused = |extra: &[&str], expected: &str| {
        let ran = hash(&scratch, "site", None, "refused", extra);
        assert_eq!(ran.code, 2, "{extra:?}: {}", ran.stdout);
        assert!(ran.stderr.contains(expected), "{extra:?}: {}", ran.stderr);
        assert!(!scratch.path("refused.car").exists());
    };
    refused(&["--state", "FL", "--county", "Lee"], "--data-group");
    refused(&["--data-group", "County"], "--state");
    refused(&["--state", "FL", "--county", "Lee", "--data-group", "Mortgage"], "no publication data group \"Mortgage\"");
    refused(&["--state", "FL", "--county", "Polk", "--data-group", "County"], "no manifest.yaml for FL/Polk");
    refused(&[&COUNTY[..], &["--identity-field", "request_identifier"]].concat(), "differs from the publication_identities");
    let without = [&["hash", "site", "--output-car", "refused.car"], &COUNTY[..]].concat();
    assert!(scratch.run(&without).stderr.contains("--identity-field"));

    // The priority of one group is not applied to the records of another, in the input or in the base.
    let tax = ranked
        .replace("County: [county, roll_county]\n  Tax: [tax]", "Tax: [county, roll_county]\n  County: [tax]")
        .replace("publication_priority:\n  County:", "publication_priority:\n  Tax:");
    std::fs::write(scratch.path(manifest), tax).unwrap();
    refused(&["--state", "FL", "--county", "Lee", "--data-group", "Tax"], "label \"County\" is not the data group Tax");
    let ran = hash(&scratch, "site", Some("site"), "refused", &["--state", "FL", "--county", "Lee", "--data-group", "Tax"]);
    assert_eq!(ran.code, 2, "{}", ran.stdout);
    assert!(ran.stderr.contains("base CAR record") && ran.stderr.contains("not the data group Tax"), "{}", ran.stderr);
}

#[test]
fn the_text_report_names_the_priority_and_what_it_left_out() {
    let scratch = setup();
    record(&scratch, "both/a", "P-1", "LOT 1 ROLL", &[ROLL]);
    record(&scratch, "both/b", "P-1", "LOT 1 SITE", &[SITE]);
    let args = ["hash", "both", "--output-csv", "a.csv", "--output-car", "a.car", "--identity-field", "parcel_identifier"];
    let ran = scratch.run_with(&[&args[..], &COUNTY].concat(), &[("ELEPHANT_CLI_CONFIGURATIONS", "configurations")]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert!(
        ran.stdout.contains(
            "Publication priority: county > roll_county (left out: 1 of a less preferred source, 0 for a baseline record of unknown \
             source)\n"
        ),
        "{}",
        ran.stdout
    );
}

#[test]
fn embedded_requests_count_as_evidence_for_older_records() {
    let scratch = Scratch::new();
    scratch.lexicon();
    support::priority_county(&scratch);
    for (batch, address, property) in [
        ("web", SITE, Some(ASSETS)),
        ("file", ROLL, Some(ROLL)),
        ("null", ROLL, None),
        ("mixed", SITE, Some(ROLL)),
        ("other", SITE, Some("https://other.example.org/data")),
    ] {
        let input = format!("{batch}/record");
        scratch.copy("hash/single/property", &input);
        for (file, url) in [("address", Some(address)), ("property", property)] {
            let name = format!("{input}/{file}.json");
            let mut entity: Value = serde_json::from_str(&scratch.text(&name)).unwrap();
            if file == "property" {
                entity["property_legal_description_text"] = Value::Null;
            }
            entity["source_http_request"] = url.map_or(Value::Null, |url| json!({"method": "GET", "url": url}));
            std::fs::write(scratch.path(&name), entity.to_string()).unwrap();
        }
    }
    for batch in ["web", "file", "null", "mixed", "other"] {
        let plain = hash(&scratch, batch, None, batch, &[]);
        assert_eq!(plain.code, 0, "{}", plain.stderr);
    }
    // A null request says nothing, on input or in the baseline.
    let null = hash(&scratch, "null", None, "null-ranked", &COUNTY);
    assert_eq!(null.code, 0, "{}", null.stderr);
    for base in ["file", "null"] {
        let upgraded = merge(&scratch, "web", Some(base), "upgraded");
        assert_eq!(upgraded["records"]["updated"], 1, "{base}");
        assert_eq!(car(&scratch, "upgraded"), car(&scratch, "web"), "{base}");
    }
    let kept = merge(&scratch, "file", Some("web"), "kept");
    assert_eq!(kept["records"]["outranked"], 1);
    assert_eq!(car(&scratch, "kept"), car(&scratch, "web"));
    for batch in ["mixed", "other"] {
        let ran = hash(&scratch, batch, None, "refused", &COUNTY);
        assert_eq!(ran.code, 2, "{}", ran.stdout);
        let protected = merge(&scratch, "web", Some(batch), "protected");
        assert_eq!(protected["records"]["protected"], 1);
        assert_eq!(car(&scratch, "protected"), car(&scratch, batch));
    }
}

#[test]
fn one_host_can_serve_both_detail_and_export_at_distinct_paths() {
    let scratch = setup();
    let path = scratch.path("configurations/states/FL/Lee/manifest.yaml");
    let manifest = std::fs::read_to_string(&path)
        .unwrap()
        .replace("search.property-appraiser.org, assets.property-appraiser.org]", "search.property-appraiser.org], path: /detail")
        .replace("files.property-appraiser.org]", "search.property-appraiser.org], path: /dal/download");
    std::fs::write(&path, &manifest).unwrap();
    record(&scratch, "website/p", "001", "DETAIL", &[SITE]);
    let export = "https://search.property-appraiser.org/dal/download";
    record(&scratch, "csv/p", "001", "EXPORT", &[export]);
    merge(&scratch, "website", None, "first");
    let next = merge(&scratch, "csv", Some("first"), "next");
    assert_eq!(next["records"]["outranked"], 1);
    assert!(car(&scratch, "first") == car(&scratch, "next"));
    let refused = |batch: &str, expected: &str| {
        let ran = hash(&scratch, batch, None, "bad", &COUNTY);
        assert!(ran.code == 2 && ran.stderr.contains(expected), "{expected}: {}", ran.stderr);
    };
    record(&scratch, "other/p", "001", "UNKNOWN", &["https://search.property-appraiser.org/detail/other"]);
    refused("other", "does not list source search.property-appraiser.org/detail/other");
    record(&scratch, "mixed/p", "001", "MIXED", &[SITE, export]);
    refused("mixed", "have different places");
    for (path_rule, expected) in [
        ("", "host \"search.property-appraiser.org\" twice"),
        (", path: /dal/download", "host \"search.property-appraiser.org\" twice"),
        (", path: /../detail", "invalid request path"),
        (", path: /detail?test", "invalid request path"),
    ] {
        std::fs::write(&path, manifest.replace(", path: /detail", path_rule)).unwrap();
        refused("website", expected);
    }
}
