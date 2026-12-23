//! The Lexicon manifest is shared by independent CLI processes.
mod support;

use serde_json::{json, Value};
use support::http::{ok, serve, status, Reply};
use support::{fixtures, pack, Scratch};

const VALIDATE: &[&str] = &["--json", "validate", "clean", "--output-csv", "errors.csv"];

fn prepared() -> Scratch {
    let scratch = Scratch::new();
    scratch.lexicon();
    std::fs::remove_file(scratch.path("schemas/manifest.json")).unwrap();
    scratch.copy("validate/clean", "clean");
    scratch
}

fn manifest() -> Vec<u8> {
    std::fs::read(fixtures().join("lexicon/manifest.json")).unwrap()
}

fn online(url: &str) -> [(&str, &str); 3] {
    [("ELEPHANT_OFFLINE", "0"), ("ELEPHANT_SCHEMA_MANIFEST_URL", url), ("ELEPHANT_IPFS_GATEWAYS", url)]
}

#[test]
fn transform_validate_and_hash_share_one_manifest_and_cars_need_no_lookup() {
    let scratch = prepared();
    pack("transform/seed/input", &scratch.path("seed.zip"));
    let server = serve(|_| ok(manifest()));
    let env = online(&server.url);
    for args in [
        &["transform", "--input-zip", "seed.zip", "--output-zip", "seed-records.zip"][..],
        VALIDATE,
        &["hash", "clean", "--output-car", "county.car"],
    ] {
        let ran = scratch.run_with(args, &env);
        assert_eq!(ran.code, 0, "{args:?}: {}", ran.stderr);
    }
    assert_eq!(server.requests().len(), 1);
    std::fs::remove_file(scratch.path("schemas/manifest.json")).unwrap();
    for args in [&["validate", "county.car"][..], &["export-tables", "county.car", "--output", "tables"]] {
        let ran = scratch.run_with(args, &env);
        assert_eq!(ran.code, 0, "{args:?}: {}", ran.stderr);
    }
    assert_eq!(server.requests().len(), 1);
}

#[test]
fn concurrent_cold_processes_fetch_only_once() {
    let scratch = prepared();
    let server = serve(|_| ok(manifest()));
    let env = online(&server.url);
    let start = std::sync::Barrier::new(8);
    std::thread::scope(|scope| {
        for i in 0..8 {
            let (scratch, start) = (&scratch, &start);
            scope.spawn(move || {
                start.wait();
                let ran = scratch.run_with(&["validate", "clean", "--output-csv", &format!("errors-{i}.csv")], &env);
                assert_eq!(ran.code, 0, "{}", ran.stderr);
            });
        }
    });
    assert_eq!(server.requests().len(), 1);
}

const META: &str = "schemas/manifest.meta.json";

fn metadata(scratch: &Scratch) -> Value {
    serde_json::from_str(&scratch.text(META)).unwrap()
}

/// Move checks into the past without sleeping or changing the system clock.
fn age(scratch: &Scratch, success: u64, attempt: u64) {
    let mut check = metadata(scratch);
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    check["last_success"] = json!(now - success);
    check["last_attempt"] = json!(now - attempt);
    if check["retry_after"].is_u64() {
        check["retry_after"] = json!(now - attempt + 60);
    }
    std::fs::write(scratch.path(META), check.to_string()).unwrap();
}

fn tagged(mut reply: Reply, tag: &str) -> Reply {
    reply.headers.push(("ETag".into(), tag.into()));
    reply
}

#[test]
fn expiry_revalidates_and_304_renews_the_manifest() {
    let scratch = prepared();
    let first = "W/\"first\"";
    let server = replies(vec![tagged(ok(manifest()), first), tagged(status(304), first), ok(manifest()), ok(manifest())]);
    let env = online(&server.url);
    let check = |minutes: Option<&str>| {
        let mut vars = env.to_vec();
        if let Some(minutes) = minutes {
            vars.push(("ELEPHANT_SCHEMA_REFRESH_MINUTES", minutes));
        }
        let ran = scratch.run_with(VALIDATE, &vars);
        assert_eq!(ran.code, 0, "{}", ran.stderr);
    };
    check(None);
    age(&scratch, 14 * 60, 14 * 60);
    check(None);
    assert_eq!(server.requests().len(), 1);
    check(Some("10"));
    assert_eq!(server.requests().len(), 2);
    assert_eq!(server.requests()[1].header("if-none-match"), Some(first));
    check(Some("10"));
    assert_eq!(server.requests().len(), 2, "304 should restore freshness");
    age(&scratch, 15 * 60, 15 * 60);
    check(None);
    assert_eq!(server.requests()[2].header("if-none-match"), Some(first));
    check(Some("0"));
    assert_eq!(server.requests().len(), 4);
    assert_eq!(server.requests()[3].header("if-none-match"), None, "200 without ETag clears it");
}

fn replies(replies: Vec<Reply>) -> support::http::Server {
    let next = std::sync::Mutex::new(replies.into_iter());
    serve(move |_| next.lock().unwrap().next().unwrap_or_else(|| status(500)))
}

#[test]
fn a_transient_failure_warns_and_backs_off_then_revalidates() {
    let scratch = prepared();
    let server = replies(vec![tagged(ok(manifest()), "\"good\""), status(502), status(304)]);
    let env = online(&server.url);
    assert_eq!(scratch.run_with(VALIDATE, &env).code, 0);
    age(&scratch, 3600, 3600);
    let old = metadata(&scratch);
    for i in 0..2 {
        let ran = scratch.run_with(VALIDATE, &env);
        assert_eq!(ran.code, 0, "{}", ran.stderr);
        assert_eq!(ran.json()["valid"], true);
        assert!(ran.stderr.contains("warning") && ran.stderr.contains("cached"), "{}", ran.stderr);
        if i == 0 {
            assert!(ran.stderr.contains("502"), "{}", ran.stderr);
        }
        assert_eq!(server.requests().len(), 2);
        assert_eq!(metadata(&scratch)["last_success"], old["last_success"]);
        assert_ne!(metadata(&scratch)["last_attempt"], old["last_attempt"]);
    }
    age(&scratch, 3660, 60);
    for _ in 0..2 {
        let ran = scratch.run_with(VALIDATE, &env);
        assert_eq!(ran.code, 0, "{}", ran.stderr);
        assert!(ran.stderr.is_empty(), "{}", ran.stderr);
    }
    assert_eq!(server.requests().len(), 3);
    assert_eq!(server.requests()[2].header("if-none-match"), Some("\"good\""));
    assert_ne!(metadata(&scratch)["last_success"], old["last_success"]);
}

#[test]
fn the_age_limit_overrides_backoff_and_long_refresh_intervals_but_not_offline() {
    let scratch = prepared();
    let server = replies(vec![ok(manifest()), status(502), status(502), status(502), ok(manifest())]);
    let mut env = online(&server.url).to_vec();
    assert_eq!(scratch.run_with(VALIDATE, &env).code, 0);
    age(&scratch, 23 * 3600, 23 * 3600);
    assert_eq!(scratch.run_with(VALIDATE, &env).code, 0);
    age(&scratch, 24 * 3600, 0);
    let old = metadata(&scratch);
    env.push(("ELEPHANT_SCHEMA_REFRESH_MINUTES", "2000"));
    for _ in 0..2 {
        let ran = scratch.run_with(VALIDATE, &env);
        assert_eq!(ran.code, 2, "{}", ran.stderr);
        assert!(ran.stderr.contains("502") && ran.stderr.contains("24 hours"), "{}", ran.stderr);
        assert_eq!(metadata(&scratch)["last_success"], old["last_success"]);
    }
    let before = metadata(&scratch);
    let ran = scratch.run_with(&["--offline", "validate", "clean"], &env);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert_eq!(metadata(&scratch), before);
    assert_eq!(server.requests().len(), 4);
    assert_eq!(scratch.run_with(VALIDATE, &env).code, 0);
    assert_eq!(server.requests().len(), 5);
}

#[test]
fn bad_responses_never_replace_or_renew_a_good_manifest() {
    let scratch = prepared();
    let server = replies(vec![
        tagged(ok(manifest()), "\"good\""),
        status(404),
        ok("not json"),
        ok("[]"),
        ok("{}"),
        ok(r#"{"Seed":{"type":"dataGroup","ipfsCid":"broken"}}"#),
        status(304),
    ]);
    let env = online(&server.url);
    assert_eq!(scratch.run_with(VALIDATE, &env).code, 0);
    for _ in 0..5 {
        age(&scratch, 3600, 3600);
        let old = metadata(&scratch);
        let ran = scratch.run_with(VALIDATE, &env);
        assert_eq!(ran.code, 2, "{}", ran.stderr);
        assert!(ran.stderr.contains("Failed to load schema manifest"), "{}", ran.stderr);
        assert_ne!(metadata(&scratch)["last_attempt"], old["last_attempt"]);
        assert_eq!(metadata(&scratch)["last_success"], old["last_success"]);
        assert_eq!(std::fs::read(scratch.path("schemas/manifest.json")).unwrap(), manifest());
    }
    let ran = scratch.run_with(VALIDATE, &env);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert_eq!(server.requests()[6].header("if-none-match"), Some("\"good\""));
}

#[test]
fn a_cold_cache_ignores_backoff_and_rejects_an_unsolicited_304() {
    let scratch = prepared();
    let server = replies(vec![status(502), status(304), ok(manifest())]);
    let env = online(&server.url);
    let ran = scratch.run_with(&["--offline", "validate", "clean"], &env);
    assert_eq!(ran.code, 2);
    assert!(ran.stderr.contains("--offline"), "{}", ran.stderr);
    assert!(server.requests().is_empty());
    assert!(!scratch.path("schemas/manifest.lock").exists());
    for status in ["502", "304"] {
        let ran = scratch.run_with(VALIDATE, &env);
        assert_eq!(ran.code, 2, "{}", ran.stderr);
        assert!(ran.json()["error"].as_str().unwrap().contains(status), "{}", ran.stderr);
        assert!(metadata(&scratch)["last_attempt"].is_u64());
        assert!(metadata(&scratch)["last_success"].is_null());
        assert!(!scratch.path("schemas/manifest.json").exists());
    }
    assert_eq!(scratch.run_with(VALIDATE, &env).code, 0);
    assert_eq!(server.requests().len(), 3);
}

#[test]
fn altered_bytes_and_corrupt_metadata_force_unconditional_requests() {
    let scratch = prepared();
    let server = serve(|_| tagged(ok(manifest()), "\"test\""));
    let env = online(&server.url);
    assert_eq!(scratch.run_with(VALIDATE, &env).code, 0);
    let changed = [manifest(), vec![b' ']].concat();
    for (path, bytes) in [("schemas/manifest.json", changed.as_slice()), ("schemas/manifest.json", b"{"), (META, b"bad")] {
        std::fs::write(scratch.path(path), bytes).unwrap();
        let ran = scratch.run_with(VALIDATE, &env);
        assert_eq!(ran.code, 0, "{}", ran.stderr);
    }
    assert_eq!(server.requests().len(), 4);
    assert!(server.requests().iter().all(|request| request.header("if-none-match").is_none()));
}

#[test]
fn a_manifest_url_or_cache_directory_never_inherits_another_sources_etag_or_backoff() {
    let scratch = prepared();
    scratch.copy("lexicon", "second");
    let first = replies(vec![tagged(ok(manifest()), "\"first\""), status(502), ok(manifest())]);
    let other = replies(vec![status(502), ok(manifest())]);
    let env = online(&first.url);
    assert_eq!(scratch.run_with(VALIDATE, &env).code, 0);
    age(&scratch, 3600, 3600);
    assert_eq!(scratch.run_with(VALIDATE, &env).code, 0);
    let ran = scratch.run_with(&["--schema-cache", "second", "validate", "clean"], &env);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert!(scratch.path("second/manifest.meta.json").is_file());
    assert_eq!(first.requests().len(), 3);
    assert_eq!(first.requests()[2].header("if-none-match"), None);
    assert_eq!(scratch.run_with(VALIDATE, &online(&other.url)).code, 2);
    assert_eq!(scratch.run_with(VALIDATE, &online(&other.url)).code, 0);
    assert_eq!(other.requests().len(), 2);
    assert!(other.requests().iter().all(|request| request.header("if-none-match").is_none()));
}

#[test]
fn local_overrides_are_read_each_time_and_are_not_http_verifications() {
    let scratch = prepared();
    let server = replies(vec![tagged(ok(manifest()), "\"remote\""), ok(manifest())]);
    let env = online(&server.url);
    assert_eq!(scratch.run_with(VALIDATE, &env).code, 0);
    std::fs::write(scratch.path("local.json"), [manifest(), vec![b' ']].concat()).unwrap();
    let local = online("local.json");
    assert_eq!(scratch.run_with(VALIDATE, &local).code, 0);
    std::fs::write(scratch.path("local.json"), "broken").unwrap();
    assert_eq!(scratch.run_with(VALIDATE, &local).code, 2);
    assert_eq!(scratch.run(VALIDATE).code, 0);
    assert_eq!(scratch.run_with(VALIDATE, &env).code, 0);
    assert_eq!(server.requests().len(), 2);
    assert_eq!(server.requests()[1].header("if-none-match"), None);
}

#[test]
fn failure_at_a_different_url_preserves_the_verified_copy() {
    let scratch = prepared();
    let first = replies(vec![tagged(ok(manifest()), "\"first\""), status(502)]);
    let other = replies(vec![status(502)]);
    assert_eq!(scratch.run_with(VALIDATE, &online(&first.url)).code, 0);
    assert_eq!(scratch.run_with(VALIDATE, &online(&other.url)).code, 2);
    assert_eq!(scratch.run_with(VALIDATE, &online(&first.url)).code, 0);
    assert_eq!(first.requests().len(), 1);
    assert_eq!(other.requests()[0].header("if-none-match"), None);
}

#[test]
fn a_cold_outage_is_checked_once_per_batch() {
    let scratch = prepared();
    scratch.copy("validate/batch", "batch");
    let server = serve(|_| status(502));
    let ran = scratch.run_with(&["--json", "validate", "batch"], &online(&server.url));
    assert_eq!(ran.code, 2, "{}", ran.stderr);
    assert_eq!(ran.json()["error_kind"], "dependency_unavailable");
    assert_eq!(server.requests().len(), 1);
}

#[test]
fn a_wildcard_cannot_verify_the_cached_bytes() {
    let scratch = prepared();
    let server = replies(vec![tagged(ok(manifest()), "*"), status(304)]);
    let env = online(&server.url);
    assert_eq!(scratch.run_with(VALIDATE, &env).code, 0);
    age(&scratch, 3600, 3600);
    assert_eq!(scratch.run_with(VALIDATE, &env).code, 2);
    assert_eq!(server.requests()[1].header("if-none-match"), None);
}

#[test]
fn a_changed_manifest_without_an_etag_replaces_the_copy_used_offline() {
    let scratch = prepared();
    pack("transform/seed/input", &scratch.path("seed.zip"));
    let mut next: Value = serde_json::from_slice(&manifest()).unwrap();
    let cid = next["County"]["ipfsCid"].as_str().unwrap().to_string();
    next["Seed"]["ipfsCid"] = json!(cid);
    let server = replies(vec![ok(manifest()), ok(next.to_string())]);
    let env = online(&server.url);
    assert_eq!(scratch.run_with(VALIDATE, &env).code, 0);
    age(&scratch, 3600, 3600);
    let args = ["transform", "--input-zip", "seed.zip", "--output-zip", "out.zip"];
    for vars in [&env[..], &[]] {
        let ran = scratch.run_with(&args, vars);
        assert_eq!(ran.code, 0, "{}", ran.stderr);
        assert!(support::entries(&scratch.path("out.zip")).contains_key(&format!("data/{cid}.json")));
        std::fs::remove_file(scratch.path("out.zip")).unwrap();
    }
    assert_eq!(server.requests().len(), 2);
    assert_eq!(server.requests()[1].header("if-none-match"), None);
}

#[test]
fn an_invalid_interval_stops_an_online_lookup_before_it_contacts_the_server() {
    let scratch = prepared();
    let server = serve(|_| ok(manifest()));
    let mut env = online(&server.url).to_vec();
    env.push(("ELEPHANT_SCHEMA_REFRESH_MINUTES", "-1"));
    let ran = scratch.run_with(VALIDATE, &env);
    assert_eq!(ran.code, 2);
    assert!(ran.stderr.contains("ELEPHANT_SCHEMA_REFRESH_MINUTES"), "{}", ran.stderr);
    assert!(server.requests().is_empty());
}

#[test]
fn cache_write_failures_never_hide_the_lookup_result() {
    let scratch = prepared();
    let server = replies(vec![ok(manifest()), ok(manifest()), status(502)]);
    let env = online(&server.url);
    // Blocking each path with a directory also works when tests run as root.
    let lock = scratch.path("schemas/manifest.lock");
    let file = scratch.path("schemas/manifest.json");
    std::fs::create_dir(&lock).unwrap();
    let ran = scratch.run_with(VALIDATE, &env);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert!(ran.stderr.contains("warning") && ran.stderr.contains("manifest.lock"), "{}", ran.stderr);
    assert!(!file.exists());
    std::fs::remove_dir(lock).unwrap();

    std::fs::create_dir(&file).unwrap();
    std::fs::create_dir(scratch.path(META)).unwrap();
    std::fs::write(scratch.path("local.json"), manifest()).unwrap();
    for vars in [online("local.json"), env] {
        let ran = scratch.run_with(VALIDATE, &vars);
        assert_eq!(ran.code, 0, "{}", ran.stderr);
        assert!(ran.stderr.contains("warning") && ran.stderr.contains("manifest.json"), "{}", ran.stderr);
        assert!(file.is_dir());
    }
    let ran = scratch.run_with(VALIDATE, &env);
    assert_eq!(ran.code, 2);
    assert!(ran.stderr.contains("502") && ran.stderr.contains("manifest.meta.json"), "{}", ran.stderr);
}

#[cfg(unix)]
#[test]
fn atomic_writes_respect_the_umask_and_existing_private_permissions() {
    use std::os::unix::fs::PermissionsExt;
    let scratch = prepared();
    let server = serve(|_| ok(manifest()));
    let env = online(&server.url);
    let file = scratch.path("schemas/manifest.json");
    let reference = scratch.path("regular");
    std::fs::write(&reference, "").unwrap();
    let mode = |path: &std::path::Path| path.metadata().unwrap().permissions().mode() & 0o666;
    assert_eq!(scratch.run_with(VALIDATE, &env).code, 0);
    assert_eq!(mode(&file), mode(&reference));
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
    age(&scratch, 3600, 3600);
    assert_eq!(scratch.run_with(VALIDATE, &env).code, 0);
    assert_eq!(mode(&file), 0o600);
}

#[test]
fn label_lookups_ignore_unrelated_manifest_entry_types() {
    let scratch = prepared();
    let mut next: Value = serde_json::from_slice(&manifest()).unwrap();
    next["extra"] = json!({"type": "newType"});
    next["unrelated"] = json!({"type": "class", "ipfsCid": "broken"});
    let server = replies(vec![ok(next.to_string())]);
    let ran = scratch.run_with(VALIDATE, &online(&server.url));
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert_eq!(scratch.run(VALIDATE).code, 0);
}

#[test]
fn conflicting_etag_on_304_requires_a_full_response() {
    let scratch = prepared();
    let server = replies(vec![tagged(ok(manifest()), "\"first\""), tagged(status(304), "\"second\""), ok(manifest())]);
    let env = online(&server.url);
    assert_eq!(scratch.run_with(VALIDATE, &env).code, 0);
    age(&scratch, 3600, 3600);
    assert_eq!(scratch.run_with(VALIDATE, &env).code, 0);
    let requests = server.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[1].header("if-none-match"), Some("\"first\""));
    assert_eq!(requests[2].header("if-none-match"), None);
    assert!(metadata(&scratch)["etag"].is_null());
}
