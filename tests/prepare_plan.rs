//! `prepare --plan`: resolve a county manifest v1 into the minimal transitive dependency
//! subgraph for the requested publication data groups.

mod support;

use serde_json::json;
use support::{mock_github, write_file, Scratch, FIRST};

fn plan_args<'a>(state: &'a str, county: &'a str, groups: &[&'a str]) -> Vec<&'a str> {
    let mut args = vec!["--json", "prepare", "--plan", "--state", state, "--county", county];
    args.extend(groups.iter().flat_map(|group| ["--data-group", group]));
    args
}

#[test]
fn plans_shared_source_county_and_prunes_unselected_publications() {
    let scratch = Scratch::new();
    let root = support::fixtures().join("manifest-configurations");
    let env = [("ELEPHANT_CLI_CONFIGURATIONS", root.to_str().unwrap())];

    let ran = scratch.run_with(&plan_args("az", "pinal", &["County", "Tax"]), &env);
    assert_eq!(ran.code, 0, "{}\n{}", ran.stdout, ran.stderr);
    assert_eq!(
        ran.json(),
        json!({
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
                "assessor": { "mode": "direct", "host": "assessor.example.org" }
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
        })
    );
}

#[test]
fn plans_offline_pinned_cache_with_exact_commit_and_cli_offline_flag() {
    let scratch = Scratch::new();
    let server = mock_github(FIRST, support::fixtures().join("manifest-configurations"));
    let home = scratch.path("home");
    let pinned = [
        ("HOME", home.to_str().unwrap()),
        ("ELEPHANT_CLI_CONFIGURATIONS", ""),
        ("ELEPHANT_CLI_CONFIGURATIONS_REF", FIRST),
        ("ELEPHANT_OFFLINE", "0"),
        ("ELEPHANT_GITHUB_URL", server.url.as_str()),
    ];

    // Online fetch for pinned commit FIRST populates cache once
    let online = scratch.run_with(&plan_args("AZ", "Pinal", &["County", "Tax"]), &pinned);
    assert_eq!(online.code, 0, "{}\n{}", online.stdout, online.stderr);
    assert_eq!(online.json()["config_commit"], json!(FIRST));
    assert_eq!(server.requests().len(), 1);

    // Offline via --offline CLI flag (both global and trailing) uses cached commit without hitting network
    for args in [
        vec!["--offline", "--json", "prepare", "--plan", "--state", "AZ", "--county", "Pinal", "--data-group", "County"],
        vec!["prepare", "--plan", "--offline", "--state", "AZ", "--county", "Pinal", "--data-group", "County", "--json"],
    ] {
        let offline = scratch.run_with(&args, &pinned);
        assert_eq!(offline.code, 0, "{args:?}\n{}\n{}", offline.stdout, offline.stderr);
        let doc = offline.json();
        assert_eq!(doc["config_commit"], json!(FIRST));
        assert_eq!(doc["publications"], json!({ "County": ["property"] }));
    }
    assert_eq!(server.requests().len(), 1, "offline --plan must not touch the network");
}

#[test]
fn rejects_unknown_malformed_and_empty_groups_and_invalid_mixed_flags() {
    let scratch = Scratch::new();
    let root = support::fixtures().join("manifest-configurations");
    let env = [("ELEPHANT_CLI_CONFIGURATIONS", root.to_str().unwrap())];

    // Malformed / empty data groups (never blame manifest.yaml for bad CLI input)
    for bad in ["", "   ", " County", "County ", "County,Tax", "../County", "Seed", "Sales__History", "Sales  History"] {
        let ran = scratch.run_with(&plan_args("AZ", "Pinal", &[bad]), &env);
        assert_eq!(ran.code, 2, "bad group {bad:?} must exit 2: {}\n{}", ran.stdout, ran.stderr);
        assert!(ran.stderr.contains("invalid data group") && !ran.stderr.contains("manifest.yaml"), "{bad:?}: {}", ran.stderr);
        assert!(ran.json()["error"].as_str().unwrap().contains("invalid data group"));
    }

    // Unknown syntactically valid data group lists available groups
    let unknown = scratch.run_with(&plan_args("AZ", "Pinal", &["HOA"]), &env);
    assert_eq!(unknown.code, 2, "{}\n{}", unknown.stdout, unknown.stderr);
    assert!(
        unknown.stderr.contains("states/AZ/Pinal/manifest.yaml has no publication data group \"HOA\"; it has: County, Tax"),
        "{}",
        unknown.stderr
    );

    // Empty state or county
    for (flag, args) in [("--state", plan_args("   ", "Pinal", &["County"])), ("--county", plan_args("AZ", "", &["County"]))] {
        let ran = scratch.run_with(&args, &env);
        assert_eq!(ran.code, 2, "{args:?}: {}", ran.stderr);
        assert!(ran.stderr.contains(flag), "{args:?}: {}", ran.stderr);
    }

    // Invalid mixed execution flags and missing required flags
    let ok = plan_args("AZ", "Pinal", &["County"]);
    let invalid_invocations = [
        plan_args("AZ", "Pinal", &[]),
        vec!["--json", "prepare", "--state", "AZ", "--county", "Pinal", "--data-group", "County"],
        [&ok[..], &["--output-zip", "out.zip"]].concat(),
        [&ok[..], &["request.zip"]].concat(),
        [&ok[..], &["--multi-request-flow-file", "flow.json"]].concat(),
        [&ok[..], &["--schema-cache", "schemas"]].concat(),
        vec!["--json", "prepare", "--plan", "list", "--state", "AZ", "--county", "Pinal", "--data-group", "County"],
        vec!["--json", "prepare", "list", "--plan", "--state", "AZ", "--county", "Pinal", "--data-group", "County"],
    ];
    for args in &invalid_invocations {
        let ran = scratch.run_with(args, &env);
        assert_eq!(ran.code, 2, "{args:?} must exit 2:\n{}\n{}", ran.stdout, ran.stderr);
        assert!(ran.json()["error"].is_string(), "{args:?} must return JSON error: {}", ran.stdout);
    }

    // Legacy execution flags mixed with plan-only selectors (without --plan) must fail on --plan, never run legacy prepare
    let mixed_no_plan = scratch.run_with(&[&ok[..2], &["missing.zip", "--output-zip", "out.zip"], &ok[3..]].concat(), &env);
    assert_eq!(mixed_no_plan.code, 2, "{}\n{}", mixed_no_plan.stdout, mixed_no_plan.stderr);
    assert!(mixed_no_plan.stderr.contains("--plan"), "must reject missing --plan, got: {}", mixed_no_plan.stderr);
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
}

#[test]
fn plans_sacramento_independent_feeds_and_san_diego_mixed_assembler_graph() {
    let scratch = Scratch::new();

    // Sacramento pattern: two independent sources/datasets/transforms feeding one publication,
    // plus an unrelated publication that must be pruned. Handlers throw if ever executed.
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
    let bomb = "throw new Error('handler must not execute during prepare --plan');\n";
    for rel in [
        "sources/permits_services1/prepare/handler.js",
        "sources/permits_services5/prepare/handler.js",
        "sources/assessor/prepare/handler.js",
        "transforms/permits_services1/handler.js",
        "transforms/permits_services5/handler.js",
        "transforms/property/handler.js",
    ] {
        write_file(&sac, &format!("states/CA/Sacramento/{rel}"), bomb);
    }

    let sac_ran = scratch.run_with(
        &plan_args("ca", "sacramento", &["property_improvement"]),
        &[("ELEPHANT_CLI_CONFIGURATIONS", sac.to_str().unwrap())],
    );
    assert_eq!(sac_ran.code, 0, "{}\n{}", sac_ran.stdout, sac_ran.stderr);
    let sac_doc = sac_ran.json();
    assert_eq!(sac_doc["input"], json!({ "state": "CA", "county": "Sacramento", "data_groups": ["Property Improvement"] }));
    assert_eq!(
        sac_doc["sources"],
        json!({
            "permits_services1": { "mode": "list", "host": "services1.arcgis.com" },
            "permits_services5": { "mode": "list", "host": "services5.arcgis.com" }
        })
    );
    assert_eq!(
        sac_doc["datasets"],
        json!({
            "permits_services1": { "sources": ["permits_services1"] },
            "permits_services5": { "sources": ["permits_services5"] }
        })
    );
    assert_eq!(
        sac_doc["transforms"],
        json!({
            "permits_services1": { "dataset": "permits_services1" },
            "permits_services5": { "dataset": "permits_services5" }
        })
    );
    assert_eq!(sac_doc["publications"], json!({ "Property Improvement": ["permits_services1", "permits_services5"] }));

    // San Diego mixed graph: lowercase spaced county selector, multi-source assembler + direct passthrough vs bulk split
    let fixtures = support::fixtures().join("manifest-configurations");
    let env = [("ELEPHANT_CLI_CONFIGURATIONS", fixtures.to_str().unwrap())];

    let improvement = scratch.run_with(&plan_args("ca", "san diego", &["Property Improvement"]), &env);
    assert_eq!(improvement.code, 0, "{}\n{}", improvement.stdout, improvement.stderr);
    let imp = improvement.json();
    assert_eq!(imp["input"], json!({ "state": "CA", "county": "San_Diego", "data_groups": ["Property Improvement"] }));
    assert_eq!(
        imp["sources"],
        json!({
            "permits_a": { "mode": "list", "host": "services1.arcgis.com" },
            "permits_b": { "mode": "list", "host": "services5.arcgis.com" }
        })
    );
    assert_eq!(
        imp["datasets"],
        json!({
            "permits_direct": { "sources": ["permits_a"] },
            "permits_merged": { "sources": ["permits_a", "permits_b"], "assemble": "by_permit" }
        })
    );
    assert_eq!(
        imp["transforms"],
        json!({
            "improvement_a": { "dataset": "permits_merged" },
            "improvement_b": { "dataset": "permits_direct" }
        })
    );
    assert_eq!(imp["publications"], json!({ "Property Improvement": ["improvement_a", "improvement_b"] }));

    let county_only = scratch.run_with(&plan_args("ca", "san diego", &["County"]), &env);
    assert_eq!(county_only.code, 0, "{}\n{}", county_only.stdout, county_only.stderr);
    let co = county_only.json();
    assert_eq!(co["sources"], json!({ "roll_bulk": { "mode": "bulk", "host": "data.sandiegocounty.gov" } }));
    assert_eq!(co["datasets"], json!({ "roll_split": { "sources": ["roll_bulk"], "assemble": "split_roll" } }));
    assert_eq!(co["transforms"], json!({ "county_roll": { "dataset": "roll_split" } }));
    assert_eq!(co["publications"], json!({ "County": ["county_roll"] }));
}

#[test]
fn deduplicates_repeated_and_aliased_groups_deterministically() {
    let scratch = Scratch::new();
    let root = support::fixtures().join("manifest-configurations");
    let env = [("ELEPHANT_CLI_CONFIGURATIONS", root.to_str().unwrap())];

    let canonical = scratch.run_with(&plan_args("CA", "San_Diego", &["County", "Property Improvement"]), &env);
    let repeated_aliased = scratch
        .run_with(&plan_args("ca", "san diego", &["property_improvement", "Property Improvement", "county", "County"]), &env);
    assert_eq!(canonical.code, 0, "{}\n{}", canonical.stdout, canonical.stderr);
    assert_eq!(repeated_aliased.code, 0, "{}\n{}", repeated_aliased.stdout, repeated_aliased.stderr);
    assert_eq!(canonical.stdout, repeated_aliased.stdout, "plan JSON must be byte-for-byte deterministic");

    let tx_canonical = scratch.run_with(&plan_args("TX", "Travis", &["County", "Sales History"]), &env);
    let tx_aliased = scratch.run_with(&plan_args("tx", "travis", &["sales_history", "Sales History", "county", "County"]), &env);
    assert_eq!(tx_canonical.code, 0, "{}\n{}", tx_canonical.stdout, tx_canonical.stderr);
    assert_eq!(tx_aliased.code, 0, "{}\n{}", tx_aliased.stdout, tx_aliased.stderr);
    assert_eq!(tx_canonical.stdout, tx_aliased.stdout, "plan JSON with publication_identities must be deterministic");
}

#[test]
fn plans_publication_identities_for_selected_groups_only_and_omits_when_none() {
    let scratch = Scratch::new();
    let root = support::fixtures().join("manifest-configurations");
    let env = [("ELEPHANT_CLI_CONFIGURATIONS", root.to_str().unwrap())];

    // Selecting aliased spaced group exposes only its canonical publication_identities in exact declared field order
    let sales = scratch.run_with(&plan_args("tx", "travis", &["sales_history"]), &env);
    assert_eq!(sales.code, 0, "{}\n{}", sales.stdout, sales.stderr);
    assert_eq!(
        sales.json(),
        json!({
            "command": "prepare",
            "operation": "plan",
            "input": {
                "state": "TX",
                "county": "Travis",
                "data_groups": ["Sales History"]
            },
            "config_commit": null,
            "version": 1,
            "sources": {
                "clerk": { "mode": "list", "host": "clerk.travis.example.org" }
            },
            "datasets": {
                "deeds": { "sources": ["clerk"] }
            },
            "transforms": {
                "sales": { "dataset": "deeds" }
            },
            "publications": {
                "Sales History": ["sales"]
            },
            "publication_identities": {
                "Sales History": ["sale_date", "parcel_identifier", "instrument_number"]
            }
        })
    );

    // Mixed selection: County has identity, Tax does not, Sales History is pruned
    let mixed = scratch.run_with(&plan_args("TX", "Travis", &["County", "Tax"]), &env);
    assert_eq!(mixed.code, 0, "{}\n{}", mixed.stdout, mixed.stderr);
    assert_eq!(mixed.json()["publication_identities"], json!({ "County": ["parcel_identifier"] }));

    // Selecting only a group without an identity entry omits publication_identities entirely
    let tax_only = scratch.run_with(&plan_args("TX", "Travis", &["Tax"]), &env);
    assert_eq!(tax_only.code, 0, "{}\n{}", tax_only.stdout, tax_only.stderr);
    let tax_doc = tax_only.json();
    assert!(tax_doc.get("publication_identities").is_none(), "expected publication_identities omitted: {tax_doc}");

    // Human-readable report shows selected publication identities and omits pruned or absent ones
    let text_sales =
        scratch.run_with(&["prepare", "--plan", "--state", "TX", "--county", "Travis", "--data-group", "Sales History"], &env);
    assert_eq!(text_sales.code, 0, "{}\n{}", text_sales.stdout, text_sales.stderr);
    assert!(text_sales.stdout.contains("Publication identities (1):"), "{}", text_sales.stdout);
    assert!(
        text_sales.stdout.contains("Sales History: sale_date, parcel_identifier, instrument_number"),
        "{}",
        text_sales.stdout
    );
    assert!(!text_sales.stdout.contains("County"), "{}", text_sales.stdout);

    let text_tax = scratch.run_with(&["prepare", "--plan", "--state", "TX", "--county", "Travis", "--data-group", "Tax"], &env);
    assert_eq!(text_tax.code, 0, "{}\n{}", text_tax.stdout, text_tax.stderr);
    assert!(!text_tax.stdout.contains("Publication identities"), "{}", text_tax.stdout);

    // Invalid publication_identities in manifest fails prepare --plan cleanly with exit 2
    let bad = scratch.path("bad");
    write_file(
        &bad,
        "states/AZ/Pinal/manifest.yaml",
        "\
version: 1
sources:
  assessor: {mode: direct, host: assessor.example.org}
datasets:
  parcels: {sources: [assessor]}
transforms:
  property: {dataset: parcels}
publications:
  County: [property]
publication_identities: {}
",
    );
    write_file(&bad, "states/AZ/Pinal/sources/assessor/prepare/handler.js", "export async function fetch() {}\n");
    write_file(&bad, "states/AZ/Pinal/transforms/property/handler.js", "export async function handler() {}\n");
    let failed =
        scratch.run_with(&plan_args("AZ", "Pinal", &["County"]), &[("ELEPHANT_CLI_CONFIGURATIONS", bad.to_str().unwrap())]);
    assert_eq!(failed.code, 2, "{}\n{}", failed.stdout, failed.stderr);
    assert!(failed.stderr.contains("states/AZ/Pinal/manifest.yaml"), "{}", failed.stderr);
    assert!(failed.json()["error"].as_str().unwrap().contains("publication_identities"), "{}", failed.stdout);
}

#[test]
fn plans_publication_priority_for_selected_groups_only_and_omits_when_none() {
    let scratch = Scratch::new();
    support::priority_county(&scratch);
    let env = [("ELEPHANT_CLI_CONFIGURATIONS", "configurations")];

    let ranked = scratch.run_with(&plan_args("fl", "lee", &["county", "Tax"]), &env);
    assert_eq!(ranked.code, 0, "{}\n{}", ranked.stdout, ranked.stderr);
    assert_eq!(
        ranked.json()["publication_priority"],
        json!({ "County": [
            { "transform": "county", "hosts": ["search.property-appraiser.org", "assets.property-appraiser.org"] },
            { "transform": "roll_county", "hosts": ["files.property-appraiser.org"] },
        ] })
    );
    let plain = scratch.run_with(&plan_args("FL", "Lee", &["Tax"]), &env);
    assert_eq!(plain.code, 0, "{}\n{}", plain.stdout, plain.stderr);
    assert!(plain.json().get("publication_priority").is_none(), "{}", plain.stdout);

    let text = scratch.run_with(&["prepare", "--plan", "--state", "FL", "--county", "Lee", "--data-group", "County"], &env);
    assert_eq!(text.code, 0, "{}\n{}", text.stdout, text.stderr);
    assert!(text.stdout.contains("  Publication priority (1):\n    County: county > roll_county\n"), "{}", text.stdout);
}
