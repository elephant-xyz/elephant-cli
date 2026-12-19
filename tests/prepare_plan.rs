//! `prepare --plan`: resolve a county manifest v1 into the minimal transitive dependency
//! subgraph for the requested publication data groups.

mod support;

use serde_json::json;
use std::path::Path;
use support::http::{ok, serve, status, Reply, Request, Server};
use support::Scratch;

const REPO: &str = "elephant-xyz/cli-configurations";
const FIRST: &str = "1111111111111111111111111111111111111111";
const SECOND: &str = "2222222222222222222222222222222222222222";

fn tar_gz_from_dir(commit: &str, dir: &Path) -> Vec<u8> {
    let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    let mut tar = tar::Builder::new(gz);
    tar.append_dir_all(format!("cli-configurations-{commit}"), dir).unwrap();
    tar.into_inner().unwrap().finish().unwrap()
}

fn mock_github(dir: std::path::PathBuf) -> Server {
    serve(move |request: &Request| -> Reply {
        for commit in [FIRST, SECOND] {
            if request.path == format!("/{REPO}/tar.gz/{commit}") {
                return ok(tar_gz_from_dir(commit, &dir));
            }
        }
        status(404)
    })
}

fn write_file(base: &Path, rel: &str, contents: &str) {
    let path = base.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, contents).unwrap();
}

fn pinal_fixture(scratch: &Scratch) -> std::path::PathBuf {
    let root = scratch.path("conf");
    write_file(
        &root,
        "states/AZ/Pinal/manifest.yaml",
        "\
version: 1
sources:
  assessor: {mode: direct, host: app1.pinal.gov}
datasets:
  parcels: {sources: [assessor]}
transforms:
  property: {dataset: parcels}
  taxes: {dataset: parcels}
  sales: {dataset: parcels}
publications:
  County: [property]
  Tax: [taxes]
  Sales History: [sales]
",
    );
    write_file(&root, "states/AZ/Pinal/sources/assessor/prepare/handler.js", "export async function fetch() {}\n");
    write_file(&root, "states/AZ/Pinal/transforms/property/handler.js", "export async function handler() {}\n");
    write_file(&root, "states/AZ/Pinal/transforms/taxes/handler.js", "export async function handler() {}\n");
    write_file(&root, "states/AZ/Pinal/transforms/sales/handler.js", "export async function handler() {}\n");
    root
}

#[test]
fn plans_shared_source_county_and_prunes_unselected_publications() {
    let scratch = Scratch::new();
    let root = pinal_fixture(&scratch);
    let env = [("ELEPHANT_CLI_CONFIGURATIONS", root.to_str().unwrap())];

    let global_json = scratch.run_with(
        &["--json", "prepare", "--plan", "--state", "az", "--county", "pinal", "--data-group", "County", "--data-group", "Tax"],
        &env,
    );
    assert_eq!(global_json.code, 0, "{}\n{}", global_json.stdout, global_json.stderr);

    let expected = json!({
        "command": "prepare",
        "operation": "plan",
        "input": {
            "state": "AZ",
            "county": "Pinal",
            "data_groups": ["County", "Tax"]
        },
        "config_commit": null,
        "version": 1,
        "sources": {
            "assessor": { "mode": "direct", "host": "app1.pinal.gov" }
        },
        "datasets": {
            "parcels": { "sources": ["assessor"] }
        },
        "transforms": {
            "property": { "dataset": "parcels" },
            "taxes": { "dataset": "parcels" }
        },
        "publications": {
            "County": ["property"],
            "Tax": ["taxes"]
        }
    });
    assert_eq!(global_json.json(), expected);

    let trailing_json = scratch.run_with(
        &["prepare", "--plan", "--state", "AZ", "--county", "Pinal", "--data-group", "County", "--data-group", "Tax", "--json"],
        &env,
    );
    assert_eq!(trailing_json.code, 0, "{}\n{}", trailing_json.stdout, trailing_json.stderr);
    assert_eq!(trailing_json.json(), expected);
}

#[test]
fn plans_offline_pinned_cache_with_exact_commit_and_cli_offline_flag() {
    let scratch = Scratch::new();
    let server = mock_github(support::fixtures().join("manifest-configurations"));
    let home = scratch.path("home");
    let home_str = home.to_str().unwrap();

    // Online fetch for pinned commit FIRST populates cache once
    let online = scratch.run_with(
        &["--json", "prepare", "--plan", "--state", "AZ", "--county", "Pinal", "--data-group", "County", "--data-group", "Tax"],
        &[
            ("HOME", home_str),
            ("ELEPHANT_CLI_CONFIGURATIONS", ""),
            ("ELEPHANT_CLI_CONFIGURATIONS_REF", FIRST),
            ("ELEPHANT_OFFLINE", "0"),
            ("ELEPHANT_GITHUB_URL", server.url.as_str()),
        ],
    );
    assert_eq!(online.code, 0, "{}\n{}", online.stdout, online.stderr);
    assert_eq!(online.json()["config_commit"], json!(FIRST));
    let requests_after_prime = server.requests().len();
    assert_eq!(requests_after_prime, 1);

    // Offline via --offline CLI flag (both global and trailing) uses cached commit without hitting network
    for args in [
        vec!["--offline", "--json", "prepare", "--plan", "--state", "AZ", "--county", "Pinal", "--data-group", "County"],
        vec!["prepare", "--plan", "--offline", "--state", "AZ", "--county", "Pinal", "--data-group", "County", "--json"],
    ] {
        let offline = scratch.run_with(
            &args,
            &[
                ("HOME", home_str),
                ("ELEPHANT_CLI_CONFIGURATIONS", ""),
                ("ELEPHANT_CLI_CONFIGURATIONS_REF", FIRST),
                ("ELEPHANT_OFFLINE", "0"),
                ("ELEPHANT_GITHUB_URL", server.url.as_str()),
            ],
        );
        assert_eq!(offline.code, 0, "{args:?}\n{}\n{}", offline.stdout, offline.stderr);
        let doc = offline.json();
        assert_eq!(doc["config_commit"], json!(FIRST));
        assert_eq!(doc["publications"], json!({ "County": ["property"] }));
    }
    assert_eq!(server.requests().len(), requests_after_prime, "offline --plan must not touch the network");

    // Offline pinned to uncached SECOND fails with exit 2 and never falls back to FIRST
    let missing_pin = scratch.run_with(
        &["--offline", "--json", "prepare", "--plan", "--state", "AZ", "--county", "Pinal", "--data-group", "County"],
        &[
            ("HOME", home_str),
            ("ELEPHANT_CLI_CONFIGURATIONS", ""),
            ("ELEPHANT_CLI_CONFIGURATIONS_REF", SECOND),
            ("ELEPHANT_OFFLINE", "0"),
            ("ELEPHANT_GITHUB_URL", server.url.as_str()),
        ],
    );
    assert_eq!(missing_pin.code, 2, "{}\n{}", missing_pin.stdout, missing_pin.stderr);
    assert!(
        missing_pin.stderr.contains(SECOND) && missing_pin.stderr.contains("refusing to fall back"),
        "{}",
        missing_pin.stderr
    );
    assert!(missing_pin.json()["error"].as_str().unwrap().contains(SECOND));
}

#[test]
fn rejects_unknown_malformed_and_empty_groups_and_invalid_mixed_flags() {
    let scratch = Scratch::new();
    let root = pinal_fixture(&scratch);
    let env = [("ELEPHANT_CLI_CONFIGURATIONS", root.to_str().unwrap())];

    // Malformed / empty data groups (including leading/trailing whitespace that trim would hide)
    for bad in ["", "   ", " County", "County ", "County,Tax", "../County", "Seed", "Sales__History", "Sales  History"] {
        let ran =
            scratch.run_with(&["--json", "prepare", "--plan", "--state", "AZ", "--county", "Pinal", "--data-group", bad], &env);
        assert_eq!(ran.code, 2, "bad group {bad:?} must exit 2: {}\n{}", ran.stdout, ran.stderr);
        assert!(ran.stderr.contains("invalid data group"), "bad group {bad:?}: {}", ran.stderr);
        assert!(ran.json()["error"].as_str().unwrap().contains("invalid data group"));
    }

    // Unknown syntactically valid data group lists available groups
    let unknown =
        scratch.run_with(&["--json", "prepare", "--plan", "--state", "AZ", "--county", "Pinal", "--data-group", "HOA"], &env);
    assert_eq!(unknown.code, 2, "{}\n{}", unknown.stdout, unknown.stderr);
    assert!(
        unknown.stderr.contains("has no publication data group \"HOA\"")
            && unknown.stderr.contains("County")
            && unknown.stderr.contains("Sales History")
            && unknown.stderr.contains("Tax"),
        "{}",
        unknown.stderr
    );

    // Empty state or county
    for (flag, args) in [
        ("--state", vec!["prepare", "--plan", "--state", "   ", "--county", "Pinal", "--data-group", "County"]),
        ("--county", vec!["prepare", "--plan", "--state", "AZ", "--county", "", "--data-group", "County"]),
    ] {
        let ran = scratch.run_with(&args, &env);
        assert_eq!(ran.code, 2, "{args:?}: {}", ran.stderr);
        assert!(ran.stderr.contains(flag), "{args:?}: {}", ran.stderr);
    }

    // Invalid mixed execution flags and missing required flags
    let invalid_invocations: &[&[&str]] = &[
        &["prepare", "--plan"],
        &["prepare", "--plan", "--state", "AZ", "--county", "Pinal"],
        &["prepare", "--state", "AZ", "--county", "Pinal", "--data-group", "County"],
        &["prepare", "--plan", "--state", "AZ", "--county", "Pinal", "--data-group", "County", "--source", "assessor"],
        &["prepare", "--plan", "--state", "AZ", "--county", "Pinal", "--data-group", "County", "--output-zip", "out.zip"],
        &["prepare", "--plan", "--state", "AZ", "--county", "Pinal", "--data-group", "County", "request.zip"],
        &["prepare", "--plan", "--state", "AZ", "--county", "Pinal", "--data-group", "County", "--use-browser"],
        &[
            "prepare",
            "--plan",
            "--state",
            "AZ",
            "--county",
            "Pinal",
            "--data-group",
            "County",
            "--cdp-url",
            "ws://127.0.0.1:9222",
        ],
        &["prepare", "--plan", "--state", "AZ", "--county", "Pinal", "--data-group", "County", "--browser", "/usr/bin/obscura"],
        &["prepare", "--plan", "--state", "AZ", "--county", "Pinal", "--data-group", "County", "--schema-cache", "schemas"],
        &["prepare", "--plan", "list", "--state", "AZ", "--county", "Pinal", "--data-group", "County"],
        &["prepare", "list", "--plan", "--state", "AZ", "--county", "Pinal", "--data-group", "County"],
        &["prepare", "fetch", "--plan", "--state", "AZ", "--county", "Pinal", "--data-group", "County"],
    ];
    for args in invalid_invocations {
        let mut with_json = vec!["--json"];
        with_json.extend_from_slice(args);
        let ran = scratch.run_with(&with_json, &env);
        assert_eq!(ran.code, 2, "{args:?} must exit 2:\n{}\n{}", ran.stdout, ran.stderr);
        assert!(ran.json()["error"].is_string(), "{args:?} must return JSON error: {}", ran.stdout);
    }

    // Ambient OBSCURA_BIN and ELEPHANT_CDP_URL env vars do NOT break prepare --plan
    let ambient = scratch.run_with(
        &["--json", "prepare", "--plan", "--state", "AZ", "--county", "Pinal", "--data-group", "County"],
        &[
            ("ELEPHANT_CLI_CONFIGURATIONS", root.to_str().unwrap()),
            ("OBSCURA_BIN", "/usr/bin/obscura"),
            ("ELEPHANT_CDP_URL", "ws://127.0.0.1:9222"),
        ],
    );
    assert_eq!(ambient.code, 0, "{}\n{}", ambient.stdout, ambient.stderr);
}

#[test]
fn prints_human_readable_plan_report_without_json() {
    let scratch = Scratch::new();
    let root = support::fixtures().join("manifest-configurations");

    let local = scratch.run_with(
        &["prepare", "--plan", "--state", "ca", "--county", "san diego", "--data-group", "Property Improvement"],
        &[("ELEPHANT_CLI_CONFIGURATIONS", root.to_str().unwrap())],
    );
    assert_eq!(local.code, 0, "{}\n{}", local.stdout, local.stderr);
    assert!(local.stderr.is_empty(), "unexpected stderr: {}", local.stderr);
    for expected in [
        "Prepare plan (CA/San_Diego)",
        "Config commit:  local",
        "Manifest:       states/CA/San_Diego/manifest.yaml",
        "Data groups:    Property Improvement",
        "permits_a (list, services1.arcgis.com)",
        "permits_b (list, services5.arcgis.com)",
        "permits_merged <- permits_a, permits_b (assemble: by_permit)",
        "permits_direct <- permits_a",
        "improvement_a <- permits_merged",
        "improvement_b <- permits_direct",
        "Property Improvement -> improvement_a, improvement_b",
    ] {
        assert!(local.stdout.contains(expected), "missing {expected:?} in:\n{}", local.stdout);
    }
    for pruned in ["roll_bulk", "roll_split", "split_roll", "county_roll", "County"] {
        assert!(!local.stdout.contains(pruned), "pruned {pruned:?} leaked into:\n{}", local.stdout);
    }

    // Remote cached commit prints full 40-hex config commit in text output
    let server = mock_github(root);
    let home = scratch.path("home");
    let remote = scratch.run_with(
        &["prepare", "--plan", "--state", "AZ", "--county", "Pinal", "--data-group", "County"],
        &[
            ("HOME", home.to_str().unwrap()),
            ("ELEPHANT_CLI_CONFIGURATIONS", ""),
            ("ELEPHANT_CLI_CONFIGURATIONS_REF", FIRST),
            ("ELEPHANT_OFFLINE", "0"),
            ("ELEPHANT_GITHUB_URL", server.url.as_str()),
        ],
    );
    assert_eq!(remote.code, 0, "{}\n{}", remote.stdout, remote.stderr);
    assert!(remote.stdout.contains(&format!("Config commit:  {FIRST}")), "{}", remote.stdout);
}

#[test]
fn plans_sacramento_independent_feeds_and_san_diego_mixed_assembler_graph() {
    let scratch = Scratch::new();

    // Sacramento pattern: two independent sources/datasets/transforms feeding one publication,
    // plus an unrelated publication that must be pruned.
    let sac = scratch.path("sac");
    write_file(
        &sac,
        "states/CA/Sacramento/manifest.yaml",
        "\
version: 1
sources:
  permits_services1: {mode: list, host: services1.arcgis.com}
  permits_services5: {mode: list, host: services5.arcgis.com}
  assessor: {mode: direct, host: assessor.saccounty.gov}
datasets:
  permits_services1: {sources: [permits_services1]}
  permits_services5: {sources: [permits_services5]}
  parcels: {sources: [assessor]}
transforms:
  permits_services1: {dataset: permits_services1}
  permits_services5: {dataset: permits_services5}
  property: {dataset: parcels}
publications:
  Property Improvement: [permits_services1, permits_services5]
  County: [property]
",
    );
    // Handlers throw if ever executed — prepare --plan must never execute JS handlers.
    let bomb = "throw new Error('handler must not execute during prepare --plan');\n";
    write_file(&sac, "states/CA/Sacramento/sources/permits_services1/prepare/handler.js", bomb);
    write_file(&sac, "states/CA/Sacramento/sources/permits_services5/prepare/handler.js", bomb);
    write_file(&sac, "states/CA/Sacramento/sources/assessor/prepare/handler.js", bomb);
    write_file(&sac, "states/CA/Sacramento/transforms/permits_services1/handler.js", bomb);
    write_file(&sac, "states/CA/Sacramento/transforms/permits_services5/handler.js", bomb);
    write_file(&sac, "states/CA/Sacramento/transforms/property/handler.js", bomb);

    let sac_ran = scratch.run_with(
        &["--json", "prepare", "--plan", "--state", "ca", "--county", "sacramento", "--data-group", "property_improvement"],
        &[("ELEPHANT_CLI_CONFIGURATIONS", sac.to_str().unwrap())],
    );
    assert_eq!(sac_ran.code, 0, "{}\n{}", sac_ran.stdout, sac_ran.stderr);
    assert_eq!(
        sac_ran.json(),
        json!({
            "command": "prepare",
            "operation": "plan",
            "input": {
                "state": "CA",
                "county": "Sacramento",
                "data_groups": ["Property Improvement"]
            },
            "config_commit": null,
            "version": 1,
            "sources": {
                "permits_services1": { "mode": "list", "host": "services1.arcgis.com" },
                "permits_services5": { "mode": "list", "host": "services5.arcgis.com" }
            },
            "datasets": {
                "permits_services1": { "sources": ["permits_services1"] },
                "permits_services5": { "sources": ["permits_services5"] }
            },
            "transforms": {
                "permits_services1": { "dataset": "permits_services1" },
                "permits_services5": { "dataset": "permits_services5" }
            },
            "publications": {
                "Property Improvement": ["permits_services1", "permits_services5"]
            }
        })
    );

    // San Diego mixed graph: lowercase spaced county selector, multi-source assembler + direct passthrough vs bulk split
    let fixtures = support::fixtures().join("manifest-configurations");
    let env = [("ELEPHANT_CLI_CONFIGURATIONS", fixtures.to_str().unwrap())];

    let improvement = scratch.run_with(
        &["--json", "prepare", "--plan", "--state", "ca", "--county", "san diego", "--data-group", "Property Improvement"],
        &env,
    );
    assert_eq!(improvement.code, 0, "{}\n{}", improvement.stdout, improvement.stderr);
    assert_eq!(
        improvement.json(),
        json!({
            "command": "prepare",
            "operation": "plan",
            "input": {
                "state": "CA",
                "county": "San_Diego",
                "data_groups": ["Property Improvement"]
            },
            "config_commit": null,
            "version": 1,
            "sources": {
                "permits_a": { "mode": "list", "host": "services1.arcgis.com" },
                "permits_b": { "mode": "list", "host": "services5.arcgis.com" }
            },
            "datasets": {
                "permits_direct": { "sources": ["permits_a"] },
                "permits_merged": { "sources": ["permits_a", "permits_b"], "assemble": "by_permit" }
            },
            "transforms": {
                "improvement_a": { "dataset": "permits_merged" },
                "improvement_b": { "dataset": "permits_direct" }
            },
            "publications": {
                "Property Improvement": ["improvement_a", "improvement_b"]
            }
        })
    );

    let county_only = scratch
        .run_with(&["--json", "prepare", "--plan", "--state", "ca", "--county", "san diego", "--data-group", "County"], &env);
    assert_eq!(county_only.code, 0, "{}\n{}", county_only.stdout, county_only.stderr);
    assert_eq!(
        county_only.json(),
        json!({
            "command": "prepare",
            "operation": "plan",
            "input": {
                "state": "CA",
                "county": "San_Diego",
                "data_groups": ["County"]
            },
            "config_commit": null,
            "version": 1,
            "sources": {
                "roll_bulk": { "mode": "bulk", "host": "data.sandiegocounty.gov" }
            },
            "datasets": {
                "roll_split": { "sources": ["roll_bulk"], "assemble": "split_roll" }
            },
            "transforms": {
                "county_roll": { "dataset": "roll_split" }
            },
            "publications": {
                "County": ["county_roll"]
            }
        })
    );
}

#[test]
fn deduplicates_repeated_and_aliased_groups_deterministically_and_preserves_legacy_selectors() {
    let scratch = Scratch::new();
    let root = pinal_fixture(&scratch);
    let env = [("ELEPHANT_CLI_CONFIGURATIONS", root.to_str().unwrap())];

    let canonical = scratch.run_with(
        &[
            "--json",
            "prepare",
            "--plan",
            "--state",
            "AZ",
            "--county",
            "Pinal",
            "--data-group",
            "County",
            "--data-group",
            "Sales History",
            "--data-group",
            "Tax",
        ],
        &env,
    );
    let repeated_aliased = scratch.run_with(
        &[
            "--json",
            "prepare",
            "--plan",
            "--state",
            "az",
            "--county",
            "pinal",
            "--data-group",
            "tax",
            "--data-group",
            "sales_history",
            "--data-group",
            "Sales History",
            "--data-group",
            "Tax",
            "--data-group",
            "county",
        ],
        &env,
    );
    assert_eq!(canonical.code, 0, "{}\n{}", canonical.stdout, canonical.stderr);
    assert_eq!(repeated_aliased.code, 0, "{}\n{}", repeated_aliased.stdout, repeated_aliased.stderr);
    assert_eq!(canonical.stdout, repeated_aliased.stdout, "plan JSON must be byte-for-byte deterministic");

    // Missing manifest (legacy-only county) fails cleanly on --plan, while legacy prepare list still works
    let legacy_root = support::fixtures().join("cli-configurations");
    let legacy_env = [("ELEPHANT_CLI_CONFIGURATIONS", legacy_root.to_str().unwrap())];
    let no_manifest = scratch.run_with(
        &["--json", "prepare", "--plan", "--state", "FL", "--county", "Osceola", "--data-group", "County"],
        &legacy_env,
    );
    assert_eq!(no_manifest.code, 2, "{}\n{}", no_manifest.stdout, no_manifest.stderr);
    assert!(no_manifest.stderr.contains("has no manifest.yaml for FL/Osceola"), "{}", no_manifest.stderr);

    // Repeatable --data-group stays disallowed on legacy prepare list
    std::fs::write(scratch.path("params.json"), r#"{"parcel_ids":["012345678900000010"]}"#).unwrap();
    let repeated_legacy = scratch.run_with(
        &[
            "prepare",
            "list",
            "--state",
            "FL",
            "--county",
            "Osceola",
            "--data-group",
            "County",
            "--data-group",
            "Tax",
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
        &legacy_env,
    );
    assert_eq!(repeated_legacy.code, 2, "{}\n{}", repeated_legacy.stdout, repeated_legacy.stderr);
    assert!(repeated_legacy.stderr.contains("--data-group"), "{}", repeated_legacy.stderr);

    // Setting both ELEPHANT_CLI_CONFIGURATIONS and ELEPHANT_CLI_CONFIGURATIONS_REF is rejected
    let conflict = scratch.run_with(
        &["--json", "prepare", "--plan", "--state", "AZ", "--county", "Pinal", "--data-group", "County"],
        &[("ELEPHANT_CLI_CONFIGURATIONS", root.to_str().unwrap()), ("ELEPHANT_CLI_CONFIGURATIONS_REF", FIRST)],
    );
    assert_eq!(conflict.code, 2, "{}\n{}", conflict.stdout, conflict.stderr);
    assert!(conflict.stderr.contains("ELEPHANT_CLI_CONFIGURATIONS_REF"), "{}", conflict.stderr);

    // Path traversal state/county fails cleanly
    let traversal = scratch
        .run_with(&["--json", "prepare", "--plan", "--state", "../AZ", "--county", "Pinal", "--data-group", "County"], &env);
    assert_eq!(traversal.code, 2, "{}\n{}", traversal.stdout, traversal.stderr);
    assert!(traversal.stderr.contains("has no manifest.yaml"), "{}", traversal.stderr);
}
