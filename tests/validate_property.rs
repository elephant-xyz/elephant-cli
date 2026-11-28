//! `elephant-cli validate <property>`: property outputs against the lexicon.
//!
//! Fixtures and expected rows were produced by elephant-cli 1.58.1 on the
//! same inputs (see tests/fixtures/validate/*.errors.csv).

mod support;

use serde_json::json;
use support::{csv, fixtures, Scratch};

/// The row elephant-cli 1.58.1 wrote for a fixture, without the file path and timestamp.
fn golden(name: &str) -> Vec<Vec<String>> {
    let text = std::fs::read_to_string(fixtures().join("validate").join(format!("{name}.errors.csv"))).unwrap();
    csv(&text).into_iter().map(|row| [&row[..2], &row[3..6]].concat()).collect()
}

fn found(scratch: &Scratch) -> Vec<Vec<String>> {
    scratch.rows("errors.csv").into_iter().map(|row| [&row[..2], &row[3..6]].concat()).collect()
}

fn prepared(fixture: &str) -> Scratch {
    let scratch = Scratch::new();
    scratch.lexicon();
    scratch.copy(&format!("validate/{fixture}"), fixture);
    scratch
}

#[test]
fn passes_a_property_whose_data_groups_match_the_lexicon() {
    let scratch = prepared("clean");
    let ran = scratch.run(&["--json", "validate", "clean", "--output-csv", "errors.csv"]);
    let summary = ran.json();
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert_eq!((&summary["kind"], &summary["valid"]), (&json!("property"), &json!(true)));
    assert_eq!((&summary["data_groups"], &summary["error_count"]), (&json!(2), &json!(0)));
    assert!(scratch.rows("errors.csv").is_empty());
}

#[test]
fn reports_a_value_outside_its_enum_as_elephant_cli_1_did() {
    let scratch = prepared("bad-value");
    let ran = scratch.run(&["--json", "validate", "bad-value", "--output-csv", "errors.csv"]);
    assert_eq!((ran.code, &ran.json()["error_count"]), (1, &json!(1)));
    assert_eq!(found(&scratch), golden("bad-value"));
    let rows = scratch.rows("errors.csv");
    assert!(rows[0][2].ends_with("/bad-value/property_management.json"), "{}", rows[0][2]);
}

#[test]
fn reports_a_json_file_no_data_group_reaches() {
    let scratch = prepared("unused-file");
    let ran = scratch.run(&["--json", "validate", "unused-file", "--output-csv", "errors.csv"]);
    assert_eq!((ran.code, &ran.json()["data_groups"]), (1, &json!(2)));
    assert_eq!(found(&scratch), golden("unused-file"));
    assert!(scratch.rows("errors.csv")[0][2].ends_with("/unused-file/orphan.json"));
}

#[test]
fn validates_every_property_of_a_directory_and_summarises() {
    let scratch = prepared("batch");
    let ran = scratch.run(&["validate", "batch", "--output-csv", "errors.csv"]);
    assert_eq!(ran.code, 1);
    // the summary line elephant-cli 1 printed, which the publication workflow records
    assert!(ran.stdout.starts_with("Properties processed: 2, succeeded: 1, failed: 1\n"), "{}", ran.stdout);
    assert!(ran.stderr.contains("1 of 2 properties failed: beta"), "{}", ran.stderr);
    assert_eq!(found(&scratch), golden("batch"));
    let ran = scratch.run(&["--json", "validate", "batch", "--output-csv", "errors.csv"]);
    let summary = ran.json();
    assert_eq!((&summary["kind"], &summary["properties"], &summary["failed"]), (&json!("batch"), &json!(2), &json!(["beta"])));
}

#[test]
fn validates_a_property_zip() {
    let scratch = prepared("batch");
    let ran = scratch.run(&["--json", "validate", "batch/alpha.zip", "--output-csv", "errors.csv"]);
    assert_eq!((ran.code, &ran.json()["data_groups"]), (0, &json!(2)), "{}", ran.stderr);
}

#[test]
fn reports_a_linked_file_that_is_missing() {
    let scratch = prepared("clean");
    std::fs::remove_file(scratch.path("clean/company.json")).unwrap();
    let ran = scratch.run(&["validate", "clean", "--output-csv", "errors.csv"]);
    assert_eq!(ran.code, 1);
    let rows = scratch.rows("errors.csv");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0][3], "root");
    assert_eq!(
        rows[0][4],
        "Validation error: Failed to resolve pointer - not a valid CID or accessible file path: ./company.json"
    );
    assert!(rows[0][5].starts_with("{\"label\":\"Property Management\""), "{}", rows[0][5]);
}

#[test]
fn says_why_an_input_cannot_be_checked() {
    let scratch = Scratch::new();
    scratch.lexicon();
    std::fs::create_dir(scratch.path("empty")).unwrap();
    std::fs::create_dir(scratch.path("other")).unwrap();
    std::fs::write(scratch.path("other/note.json"), "{\"note\": 1}").unwrap();
    std::fs::write(scratch.path("notes.txt"), "not a zip").unwrap();
    for (input, reason) in [
        ("missing", "is not a readable file"),
        ("empty", "No data group JSON files found in the property directory"),
        ("other", "No files found to validate"),
        ("notes.txt", "is not a directory or a ZIP file"),
    ] {
        let ran = scratch.run(&["--json", "validate", input, "--output-csv", "errors.csv"]);
        assert_eq!(ran.code, 2, "{input}");
        assert!(ran.stderr.contains(reason), "{input}: {}", ran.stderr);
        // with --json the reason is also on stdout, as one document
        assert!(ran.json()["error"].as_str().unwrap().contains(reason), "{input}");
        assert!(!scratch.path("errors.csv").exists(), "{input}");
    }
}

#[test]
fn refuses_a_batch_with_two_properties_of_the_same_name() {
    let scratch = prepared("batch");
    scratch.copy("validate/clean", "batch/alpha");
    let ran = scratch.run(&["validate", "batch", "--output-csv", "errors.csv"]);
    assert_eq!(ran.code, 2);
    assert!(ran.stderr.contains("Duplicate property names in batch: alpha"), "{}", ran.stderr);
}

#[test]
fn fails_a_data_group_whose_schema_cannot_be_loaded_offline() {
    let scratch = prepared("clean");
    // the Property Management data group schema
    std::fs::remove_file(scratch.path("schemas/bafkreigqszh64fy5ra7lrkjytsaefr5iauv36fta2vkscniom4echf2v4y.json")).unwrap();
    let ran = scratch.run(&["validate", "clean", "--output-csv", "errors.csv"]);
    assert_eq!(ran.code, 1);
    let rows = scratch.rows("errors.csv");
    assert_eq!(rows.len(), 1);
    assert!(
        rows[0][4].starts_with("Processing error: schema bafkreigqszh64fy5ra7lrkjytsaefr5iauv36fta2vkscniom4echf2v4y is not in "),
        "{}",
        rows[0][4]
    );
}

#[test]
fn fetches_the_manifest_and_missing_schemas_then_works_offline() {
    use support::http::{ok, serve, status};
    let scratch = Scratch::new();
    scratch.copy("validate/clean", "clean");
    let lexicon = fixtures().join("lexicon");
    // The first gateway serves bytes that do not hash to the CID; the second serves the schema.
    let wrong = serve(|_| ok("{\"type\":\"object\"}"));
    let good = serve(move |request| {
        if request.path == "/manifest" {
            return ok(std::fs::read(lexicon.join("manifest.json")).unwrap());
        }
        let cid = request.path.trim_start_matches("/ipfs/").trim_end_matches("?format=raw");
        match std::fs::read(lexicon.join(format!("{cid}.json"))) {
            Ok(bytes) if request.path.ends_with("?format=raw") => ok(bytes),
            _ => status(404),
        }
    });
    let gateways = format!("{}, {}/", wrong.url, good.url);
    let manifest = format!("{}/manifest", good.url);
    let online = [
        ("ELEPHANT_OFFLINE", "0"),
        ("ELEPHANT_IPFS_GATEWAYS", gateways.as_str()),
        ("ELEPHANT_SCHEMA_MANIFEST_URL", manifest.as_str()),
    ];
    let ran = scratch.run_with(&["--json", "validate", "clean", "--output-csv", "errors.csv"], &online);
    assert_eq!((ran.code, &ran.json()["data_groups"]), (0, &json!(2)), "{}", ran.stderr);
    let asked = good.requests();
    assert!(asked
        .iter()
        .all(|request| request.path == "/manifest" || request.header("accept") == Some("application/vnd.ipld.raw")));
    assert_eq!(asked.len(), 16, "the manifest and 15 schemas, once each");
    // everything fetched was kept: the same run now passes without the network
    let ran = scratch.run(&["--json", "validate", "clean", "--output-csv", "errors.csv"]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
}

/// The rows of a fixture, ours and those of elephant-cli 1.58.1, in one order.
fn sorted(mut rows: Vec<Vec<String>>) -> Vec<Vec<String>> {
    rows.sort();
    rows
}

#[test]
fn reports_a_failed_then_branch_where_elephant_cli_1_did() {
    // `method` is missing from the seed's request: each `if`/`then` it fails gets a row of its own
    let scratch = prepared("then-branch");
    let ran = scratch.run(&["validate", "then-branch", "--output-csv", "errors.csv"]);
    assert_eq!(ran.code, 1, "{}", ran.stderr);
    assert_eq!(sorted(found(&scratch)), sorted(golden("then-branch")));
}

#[test]
fn names_the_types_a_value_may_have_in_the_order_the_schema_does() {
    let scratch = prepared("type-list");
    let ran = scratch.run(&["validate", "type-list", "--output-csv", "errors.csv"]);
    assert_eq!(ran.code, 1, "{}", ran.stderr);
    assert_eq!(sorted(found(&scratch)), sorted(golden("type-list")));
}

/// A manifest server that counts requests to `/manifest`, answering each with `reply` after a short wait.
fn lexicon_server(reply: fn(usize) -> u16) -> (support::http::Server, String) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use support::http::{ok, serve, status};
    let manifest = std::fs::read(fixtures().join("lexicon/manifest.json")).unwrap();
    let count = AtomicUsize::new(0);
    let server = serve(move |request| {
        if request.path != "/manifest" {
            return status(404);
        }
        // slow enough that concurrent runs overlap
        std::thread::sleep(std::time::Duration::from_millis(200));
        match reply(count.fetch_add(1, Ordering::Relaxed)) {
            200 => ok(manifest.clone()),
            code => status(code),
        }
    });
    let url = format!("{}/manifest", server.url);
    (server, url)
}

fn manifest_requests(server: &support::http::Server) -> usize {
    server.requests().iter().filter(|request| request.path == "/manifest").count()
}

#[test]
fn fifty_concurrent_runs_fetch_the_manifest_once() {
    let scratch = prepared("clean");
    let (server, url) = lexicon_server(|_| 200);
    let online = [("ELEPHANT_OFFLINE", "0"), ("ELEPHANT_SCHEMA_MANIFEST_URL", url.as_str())];
    let codes: Vec<(i32, String)> = std::thread::scope(|scope| {
        let runs: Vec<_> = (0..50)
            .map(|at| {
                let (scratch, online) = (&scratch, &online);
                scope.spawn(move || {
                    let csv = format!("errors-{at}.csv");
                    let ran = scratch.run_with(&["validate", "clean", "--output-csv", &csv], online);
                    (ran.code, ran.stderr)
                })
            })
            .collect();
        runs.into_iter().map(|run| run.join().unwrap()).collect()
    });
    assert!(codes.iter().all(|(code, _)| *code == 0), "{codes:?}");
    assert_eq!(manifest_requests(&server), 1);
    assert!(scratch.path("schemas/manifest.fetched").is_file());
}

#[test]
fn does_not_wait_for_a_lock_left_by_a_run_that_is_gone() {
    let scratch = prepared("clean");
    let lock = std::fs::File::create(scratch.path("schemas/manifest.lock")).unwrap();
    lock.set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(600)).unwrap();
    let (server, url) = lexicon_server(|_| 200);
    let online = [("ELEPHANT_OFFLINE", "0"), ("ELEPHANT_SCHEMA_MANIFEST_URL", url.as_str())];
    let start = std::time::Instant::now();
    let ran = scratch.run_with(&["validate", "clean", "--output-csv", "errors.csv"], &online);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert!(start.elapsed() < std::time::Duration::from_secs(30), "waited {:?}", start.elapsed());
    assert_eq!(manifest_requests(&server), 1);
    assert!(!scratch.path("schemas/manifest.lock").exists());
}

#[test]
fn falls_back_to_the_cached_manifest_when_the_lexicon_answers_502() {
    // a manifest from an earlier run in the cache, and the lexicon failing
    let scratch = prepared("clean");
    let (server, url) = lexicon_server(|_| 502);
    let online = [("ELEPHANT_OFFLINE", "0"), ("ELEPHANT_SCHEMA_MANIFEST_URL", url.as_str())];
    let ran = scratch.run_with(&["validate", "clean", "--output-csv", "errors.csv"], &online);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert_eq!(manifest_requests(&server), 4, "one request and three retries");
    assert_eq!(ran.stderr.matches("warning:").count(), 1, "{}", ran.stderr);
    assert!(ran.stderr.contains("using the copy in"), "{}", ran.stderr);
}

#[test]
fn retries_a_502_and_uses_the_manifest_that_follows() {
    let scratch = prepared("clean");
    std::fs::remove_file(scratch.path("schemas/manifest.json")).unwrap();
    let (server, url) = lexicon_server(|count| if count < 2 { 502 } else { 200 });
    let online = [("ELEPHANT_OFFLINE", "0"), ("ELEPHANT_SCHEMA_MANIFEST_URL", url.as_str())];
    let ran = scratch.run_with(&["validate", "clean", "--output-csv", "errors.csv"], &online);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert_eq!(manifest_requests(&server), 3);
    assert!(!ran.stderr.contains("warning:"), "{}", ran.stderr);
}

#[test]
fn fails_when_the_lexicon_is_unreachable_and_nothing_is_cached() {
    let scratch = prepared("clean");
    std::fs::remove_file(scratch.path("schemas/manifest.json")).unwrap();
    let (server, url) = lexicon_server(|_| 502);
    let online = [("ELEPHANT_OFFLINE", "0"), ("ELEPHANT_SCHEMA_MANIFEST_URL", url.as_str())];
    let ran = scratch.run_with(&["validate", "clean", "--output-csv", "errors.csv"], &online);
    assert_eq!(ran.code, 2, "{}", ran.stdout);
    assert!(ran.stderr.contains("Failed to load schema manifest from Elephant Network"), "{}", ran.stderr);
    assert_eq!(manifest_requests(&server), 4);
}

#[test]
fn does_not_retry_a_manifest_the_lexicon_says_is_not_there() {
    let scratch = prepared("clean");
    std::fs::remove_file(scratch.path("schemas/manifest.json")).unwrap();
    let (server, url) = lexicon_server(|_| 404);
    let online = [("ELEPHANT_OFFLINE", "0"), ("ELEPHANT_SCHEMA_MANIFEST_URL", url.as_str())];
    let ran = scratch.run_with(&["validate", "clean", "--output-csv", "errors.csv"], &online);
    assert_eq!(ran.code, 2, "{}", ran.stdout);
    assert_eq!(manifest_requests(&server), 1);
}

#[test]
fn reuses_the_cached_manifest_until_its_ttl_expires() {
    let scratch = prepared("clean");
    let (server, url) = lexicon_server(|_| 200);
    let online = [("ELEPHANT_OFFLINE", "0"), ("ELEPHANT_SCHEMA_MANIFEST_URL", url.as_str())];
    let validate = |env: &[(&str, &str)]| {
        let ran = scratch.run_with(&["validate", "clean", "--output-csv", "errors.csv"], env);
        assert_eq!(ran.code, 0, "{}", ran.stderr);
    };
    // the copy left by an earlier run says nothing of when it was fetched: it is fetched again
    validate(&online);
    assert_eq!(manifest_requests(&server), 1);
    // within the hour: the cache
    validate(&online);
    assert_eq!(manifest_requests(&server), 1);
    // fetched more than an hour ago: fetched again
    let fetched = scratch.path("schemas/manifest.fetched");
    let kept: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&fetched).unwrap()).unwrap();
    let old = json!({ "url": kept["url"], "fetched_at": kept["fetched_at"].as_u64().unwrap() - 3601 });
    std::fs::write(&fetched, old.to_string()).unwrap();
    validate(&online);
    assert_eq!(manifest_requests(&server), 2);
    // a TTL of 0 seconds fetches every run
    let zero = [online[0], online[1], ("ELEPHANT_MANIFEST_TTL_SECONDS", "0")];
    validate(&zero);
    assert_eq!(manifest_requests(&server), 3);
    // a copy fetched from another URL is not this URL's manifest
    let (other, url) = lexicon_server(|_| 200);
    validate(&[online[0], ("ELEPHANT_SCHEMA_MANIFEST_URL", url.as_str())]);
    assert_eq!(manifest_requests(&other), 1);
}

#[test]
fn offline_reads_the_cached_manifest_and_never_the_network() {
    let scratch = prepared("clean");
    let (server, url) = lexicon_server(|_| 200);
    let env = [("ELEPHANT_SCHEMA_MANIFEST_URL", url.as_str())];
    // however old the copy, offline uses it, and records no fetch
    let ran = scratch.run_with(&["validate", "clean", "--output-csv", "errors.csv"], &env);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert!(!ran.stderr.contains("warning:"), "{}", ran.stderr);
    assert!(!scratch.path("schemas/manifest.fetched").exists());
    // without a copy, offline fails as it did
    std::fs::remove_file(scratch.path("schemas/manifest.json")).unwrap();
    let ran = scratch.run_with(&["--offline", "validate", "clean", "--output-csv", "errors.csv"], &env);
    assert_eq!(ran.code, 2, "{}", ran.stdout);
    assert!(ran.stderr.contains("--offline is set; no copy in"), "{}", ran.stderr);
    assert_eq!(server.requests().len(), 0);
}
