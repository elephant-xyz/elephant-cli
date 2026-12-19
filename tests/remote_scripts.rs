//! `--state --county --data-group --source` read the scripts from elephant-xyz/cli-configurations when the
//! CLI runs: the commit `main` points to (or `ELEPHANT_CLI_CONFIGURATIONS_REF`), downloaded once per commit
//! into `~/.elephant-cli/cli-configurations/<commit>/`. A merge there reaches the next run with no rebuild.
//!
//! GitHub is a local server here (`ELEPHANT_GITHUB_URL`) serving tests/fixtures/cli-configurations as the
//! repository's archive, and HOME is the scratch directory, so the cache starts empty.

mod support;

use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use support::http::{ok, serve, status, Reply, Request, Server};
use support::Scratch;

const REPO: &str = "elephant-xyz/cli-configurations";
const FIRST: &str = "1111111111111111111111111111111111111111";
const SECOND: &str = "2222222222222222222222222222222222222222";
const PARCEL: &str = "012345678900000010";

/// tests/fixtures/cli-configurations as GitHub's tar.gz of a commit: every file under one top folder.
fn archive(commit: &str) -> Vec<u8> {
    let fixtures = support::fixtures().join("cli-configurations");
    let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    let mut tar = tar::Builder::new(gz);
    tar.append_dir_all(format!("cli-configurations-{commit}"), &fixtures).unwrap();
    tar.into_inner().unwrap().finish().unwrap()
}

/// A GitHub whose `main` is the commit in `head`, which a test may move.
fn github(head: Arc<Mutex<String>>) -> Server {
    serve(move |request: &Request| -> Reply {
        let main = format!("/repos/{REPO}/commits/main");
        if request.path == main {
            return ok(head.lock().unwrap().clone());
        }
        for commit in [FIRST, SECOND] {
            if request.path == format!("/repos/{REPO}/commits/{commit}") {
                return ok(commit);
            }
            if request.path == format!("/{REPO}/tar.gz/{commit}") {
                return ok(archive(commit));
            }
        }
        status(404)
    })
}

/// `prepare list` of Osceola's County workflow, which needs no network: it turns `params.parcel_ids` into rows.
fn list(scratch: &Scratch, env: &[(&str, &str)]) -> support::Ran {
    std::fs::write(scratch.path("params.json"), json!({ "parcel_ids": [PARCEL] }).to_string()).unwrap();
    let home = scratch.path("home");
    let home = home.to_str().unwrap();
    let mut all = vec![("HOME", home), ("ELEPHANT_CLI_CONFIGURATIONS", "")];
    all.extend(env);
    scratch.run_with(
        &[
            "prepare",
            "list",
            "--json",
            "--state",
            "FL",
            "--county",
            "Osceola",
            "--data-group",
            "County",
            "--source",
            "search.property-appraiser.org",
            "--from",
            "2026-01-02",
            "--to",
            "2026-01-02",
            "--params",
            "params.json",
            "--output-jsonl",
            "rows.jsonl",
        ],
        &all,
    )
}

fn commit(ran: &support::Ran) -> Value {
    assert_eq!(ran.code, 0, "{}\n{}", ran.stdout, ran.stderr);
    let script = &ran.json()["script"];
    assert_eq!(script["repository"], json!(REPO), "{script}");
    script["commit"].clone()
}

#[test]
fn runs_the_script_at_the_commit_main_points_to_and_downloads_each_commit_once() {
    let scratch = Scratch::new();
    let head = Arc::new(Mutex::new(FIRST.to_string()));
    let server = github(head.clone());
    let online = [("ELEPHANT_OFFLINE", "0"), ("ELEPHANT_GITHUB_URL", server.url.as_str())];
    assert_eq!(commit(&list(&scratch, &online)), json!(FIRST));
    assert_eq!(commit(&list(&scratch, &online)), json!(FIRST));
    let downloads = |server: &Server| server.requests().iter().filter(|request| request.path.contains("/tar.gz/")).count();
    assert_eq!(downloads(&server), 1, "a commit already cached is not downloaded again");
    assert!(scratch.path(&format!("home/.elephant-cli/cli-configurations/{FIRST}/states")).is_dir());
    // a merge moves main: the next run uses it, with no rebuild
    *head.lock().unwrap() = SECOND.to_string();
    assert_eq!(commit(&list(&scratch, &online)), json!(SECOND));
    assert_eq!(downloads(&server), 2);
    let asked = server.requests();
    assert!(asked.iter().all(|request| request.header("authorization").is_none()), "no token, no header");
}

#[test]
fn offline_runs_the_newest_commit_already_downloaded() {
    let scratch = Scratch::new();
    let server = github(Arc::new(Mutex::new(FIRST.to_string())));
    let ran = list(&scratch, &[("ELEPHANT_OFFLINE", "1")]);
    assert_eq!(ran.code, 2, "{}", ran.stdout);
    assert!(ran.stderr.contains("no cli-configurations downloaded yet"), "{}", ran.stderr);
    commit(&list(&scratch, &[("ELEPHANT_OFFLINE", "0"), ("ELEPHANT_GITHUB_URL", server.url.as_str())]));
    let before = server.requests().len();
    assert_eq!(commit(&list(&scratch, &[("ELEPHANT_OFFLINE", "1")])), json!(FIRST));
    assert_eq!(server.requests().len(), before, "offline asks nothing");
    // an older commit run on purpose is downloaded later, but offline still runs what main last was
    let pinned =
        [("ELEPHANT_OFFLINE", "0"), ("ELEPHANT_GITHUB_URL", server.url.as_str()), ("ELEPHANT_CLI_CONFIGURATIONS_REF", SECOND)];
    assert_eq!(commit(&list(&scratch, &pinned)), json!(SECOND));
    assert_eq!(commit(&list(&scratch, &[("ELEPHANT_OFFLINE", "1")])), json!(FIRST));
}

#[test]
fn falls_back_to_the_newest_download_when_github_does_not_answer() {
    let scratch = Scratch::new();
    let server = github(Arc::new(Mutex::new(FIRST.to_string())));
    commit(&list(&scratch, &[("ELEPHANT_OFFLINE", "0"), ("ELEPHANT_GITHUB_URL", server.url.as_str())]));
    let down = serve(|_: &Request| status(403));
    let ran = list(&scratch, &[("ELEPHANT_OFFLINE", "0"), ("ELEPHANT_GITHUB_URL", down.url.as_str())]);
    assert_eq!(commit(&ran), json!(FIRST));
    assert!(ran.stderr.contains(&format!("using cli-configurations {} downloaded earlier", &FIRST[..7])), "{}", ran.stderr);
}

#[test]
fn runs_the_commit_the_ref_names_and_sends_the_token() {
    let scratch = Scratch::new();
    let server = github(Arc::new(Mutex::new(FIRST.to_string())));
    let env = [
        ("ELEPHANT_OFFLINE", "0"),
        ("ELEPHANT_GITHUB_URL", server.url.as_str()),
        ("ELEPHANT_CLI_CONFIGURATIONS_REF", SECOND),
        ("GITHUB_TOKEN", "test-token"),
    ];
    assert_eq!(commit(&list(&scratch, &env)), json!(SECOND));
    let asked = server.requests();
    assert!(asked.iter().all(|request| !request.path.ends_with("/commits/main")), "main is not asked");
    assert!(asked.iter().any(|request| request.header("authorization") == Some("Bearer test-token")));
}

#[test]
fn names_the_commit_when_nothing_matches() {
    let scratch = Scratch::new();
    let server = github(Arc::new(Mutex::new(FIRST.to_string())));
    let home = scratch.path("home");
    let ran = scratch.run_with(
        &[
            "prepare",
            "list",
            "--state",
            "FL",
            "--county",
            "Harris",
            "--data-group",
            "County",
            "--source",
            "x.example.gov",
            "--from",
            "2026-01-02",
            "--to",
            "2026-01-02",
            "--output-jsonl",
            "rows.jsonl",
        ],
        &[("HOME", home.to_str().unwrap()), ("ELEPHANT_OFFLINE", "0"), ("ELEPHANT_GITHUB_URL", server.url.as_str())],
    );
    assert_eq!(ran.code, 2, "{}", ran.stderr);
    let expected = format!("{REPO} {} has no county \"Harris\" in FL; it has: Osceola, Pasco", &FIRST[..7]);
    assert!(ran.stderr.contains(&expected), "{}", ran.stderr);
}

#[test]
fn pinned_commit_ref_cannot_fall_back_to_a_different_cached_commit() {
    let scratch = Scratch::new();
    let server = github(Arc::new(Mutex::new(FIRST.to_string())));
    // Cache FIRST via main
    assert_eq!(commit(&list(&scratch, &[("ELEPHANT_OFFLINE", "0"), ("ELEPHANT_GITHUB_URL", server.url.as_str())])), json!(FIRST));
    // Offline pinned to uncached SECOND must fail (exit 2) and never run FIRST
    let offline_pinned = list(&scratch, &[("ELEPHANT_OFFLINE", "1"), ("ELEPHANT_CLI_CONFIGURATIONS_REF", SECOND)]);
    assert_eq!(offline_pinned.code, 2, "{}", offline_pinned.stdout);
    assert!(offline_pinned.stderr.contains(SECOND), "{}", offline_pinned.stderr);

    // Online pinned to uncached SECOND when GitHub is down must also fail and never run FIRST
    let down = serve(|_: &Request| status(503));
    let down_pinned = list(
        &scratch,
        &[("ELEPHANT_OFFLINE", "0"), ("ELEPHANT_GITHUB_URL", down.url.as_str()), ("ELEPHANT_CLI_CONFIGURATIONS_REF", SECOND)],
    );
    assert_eq!(down_pinned.code, 2, "{}", down_pinned.stdout);

    // Setting both ELEPHANT_CLI_CONFIGURATIONS and ELEPHANT_CLI_CONFIGURATIONS_REF is refused
    let local = support::fixtures().join("cli-configurations");
    let conflict =
        list(&scratch, &[("ELEPHANT_CLI_CONFIGURATIONS", local.to_str().unwrap()), ("ELEPHANT_CLI_CONFIGURATIONS_REF", SECOND)]);
    assert_eq!(conflict.code, 2, "{}", conflict.stdout);
    assert!(
        conflict.stderr.contains("ELEPHANT_CLI_CONFIGURATIONS") && conflict.stderr.contains("ELEPHANT_CLI_CONFIGURATIONS_REF"),
        "{}",
        conflict.stderr
    );
}
