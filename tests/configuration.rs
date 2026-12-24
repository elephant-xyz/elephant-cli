//! A county's configuration as the lexicon's Configuration data group: `transform --export-configuration` writes
//! it, `hash` packs it with its scripts as UnixFS files, and `--configuration <cid>` runs those exact scripts and
//! records the CID in every work ledger.

mod support;

use serde_json::{json, Value};
use std::collections::BTreeMap;
use support::http::{ok, serve, status};
use support::{entries, Scratch};

/// The County group read through `map`, so `--embed-captures` writes work ledgers.
const HANDLER: &str = r#"
const LOT = Object.fromEntries(['lot_type', 'lot_length_feet', 'lot_width_feet', 'landscaping_features', 'view', 'fencing_type',
  'fence_height', 'fence_length', 'driveway_material', 'driveway_condition', 'lot_condition_issues'].map((key) => [key, null]));

export async function handler({ input, map, writeJson, writeRelationship }) {
  const legal = map('property-detail', '#legal', { entity: 'property', field: 'property_legal_description_text' });
  const zoning = map('account', ['zoning'], { entity: 'property', field: 'zoning' });
  const lot = map('account', ['lot'], { entity: 'lot', field: 'lot_area_sqft' });
  await writeJson('property', {
    parcel_identifier: input.parcel.parcel_identifier,
    property_legal_description_text: legal,
    property_type: 'SingleFamily',
    zoning,
  });
  await writeJson('lot', { ...LOT, lot_area_sqft: lot.sqft });
  await writeRelationship({ type: 'property_has_lot', name: 'rel_lot', from: 'property', to: 'lot' });
}
"#;

const MANIFEST: &str = "\
version: 1
sources:
  assessor: {mode: direct, host: assessor.example.org}
datasets:
  parcels: {sources: [assessor]}
transforms:
  property: {dataset: parcels}
publications:
  County: [property]
";

const DATE: &str = "2026-12-23T15:00:00Z";

/// A scratch directory with the linked source_document lexicon, the Configuration schemas laid over it, a
/// prepared capture, and a local configurations checkout holding FL/Lee.
fn county() -> Scratch {
    let scratch = Scratch::new();
    scratch.lexicon_source_document();
    overlay(&scratch);
    scratch.copy("transform/v2/input", "prepared");
    std::fs::write(scratch.path("prepared/captures/account.json"), r#"{"zoning":"R-1","lot":{"sqft":5000,"unit":"SF"}}"#)
        .unwrap();
    std::fs::write(
        scratch.path("prepared/captures.json"),
        json!({
            "version": 2,
            "sourceUrl": "https://county.example.com/detail?parcel=12345",
            "captures": [
                { "name": "property-detail", "path": "captures/property-detail.html", "type": "html" },
                { "name": "account", "path": "captures/account.json", "type": "json" }
            ]
        })
        .to_string(),
    )
    .unwrap();
    support::zip_dir(&scratch.path("prepared"), &scratch.path("prepared.zip"));
    let lee = "configurations/states/FL/Lee";
    support::write_file(&scratch.0, &format!("{lee}/manifest.yaml"), MANIFEST);
    support::write_file(&scratch.0, &format!("{lee}/transforms/property/handler.js"), HANDLER);
    support::write_file(&scratch.0, &format!("{lee}/sources/assessor/prepare/handler.js"), "export async function fetch() {}\n");
    scratch
}

/// Lay the Configuration schemas, and the work schema that has `configuration`, over the scratch schema cache.
fn overlay(scratch: &Scratch) {
    let from = support::fixtures().join("lexicon-configuration");
    let mut manifest: Value = serde_json::from_str(&scratch.text("schemas/manifest.json")).unwrap();
    let added: Value = serde_json::from_slice(&std::fs::read(from.join("manifest.json")).unwrap()).unwrap();
    for (key, entry) in added.as_object().unwrap() {
        let cid = entry["ipfsCid"].as_str().unwrap();
        std::fs::copy(from.join(format!("{cid}.json")), scratch.path(&format!("schemas/{cid}.json"))).unwrap();
        manifest[key] = entry.clone();
    }
    let work = manifest["work"]["ipfsCid"].as_str().unwrap().to_string();
    std::fs::copy(from.join("work.json"), scratch.path(&format!("schemas/{work}.json"))).unwrap();
    std::fs::write(scratch.path("schemas/manifest.json"), manifest.to_string()).unwrap();
    std::fs::write(scratch.path("manifest.json"), manifest.to_string()).unwrap();
}

/// Online only for the local gateway: the schema manifest stays the scratch one, read from a file.
fn online(scratch: &Scratch, gateway: &str, offline: &str) -> Vec<(String, String)> {
    let path = |name: &str| scratch.path(name).to_string_lossy().into_owned();
    vec![
        ("HOME".into(), path("home")),
        ("ELEPHANT_CAR_GATEWAY".into(), gateway.into()),
        ("ELEPHANT_OFFLINE".into(), offline.into()),
        ("ELEPHANT_SCHEMA_MANIFEST_URL".into(), path("manifest.json")),
    ]
}

fn with(env: &[(String, String)]) -> Vec<(&str, &str)> {
    env.iter().map(|(key, value)| (key.as_str(), value.as_str())).collect()
}

fn local(scratch: &Scratch) -> String {
    scratch.path("configurations").to_string_lossy().into_owned()
}

fn export(scratch: &Scratch, extra: &[&str]) -> support::Ran {
    let mut args = vec![
        "transform",
        "--export-configuration",
        "--state",
        "fl",
        "--county",
        "lee",
        "--fips",
        "12071",
        "--configuration-date",
        DATE,
        "--output-zip",
        "configuration/lee.zip",
    ];
    args.extend_from_slice(extra);
    scratch.run_with(&args, &[("ELEPHANT_CLI_CONFIGURATIONS", &local(scratch))])
}

/// Export and hash FL/Lee: the packed group's CID, its block, and every linked file by CID.
fn uploaded(scratch: &Scratch) -> (String, Vec<u8>, BTreeMap<String, Vec<u8>>) {
    let ran = export(scratch, &[]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    let ran = scratch.run(&[
        "hash",
        "configuration",
        "--output-zip",
        "hashed.zip",
        "--output-csv",
        "hashed.csv",
        "--output-car",
        "lee-configuration.car",
    ]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    let row = scratch.text("hashed.csv").lines().nth(1).unwrap().to_string();
    let group = row.split(',').nth(2).unwrap().to_string();
    // A folder of inputs gives a folder of hashed ZIPs, here one.
    let zipped = std::fs::read_dir(scratch.path("hashed.zip")).unwrap().next().unwrap().unwrap().path();
    let files = entries(&zipped);
    let block = files.iter().find(|(name, _)| name.ends_with(&format!("{group}.json"))).unwrap().1.clone();
    let stored = files
        .into_iter()
        .filter_map(|(name, bytes)| Some((name.rsplit('/').next()?.strip_suffix(".file")?.to_string(), bytes)))
        .collect();
    (group, block, stored)
}

/// An IPFS gateway that serves the group block and the linked files.
fn gateway(group: &str, block: &[u8], files: &BTreeMap<String, Vec<u8>>) -> support::http::Server {
    let (group, block, files) = (group.to_string(), block.to_vec(), files.clone());
    serve(move |request| {
        let path = request.path.split('?').next().unwrap_or_default();
        match path.strip_prefix("/ipfs/") {
            Some(cid) if cid == group => ok(block.clone()),
            Some(cid) => files.get(cid).map_or_else(|| status(404), |bytes| ok(bytes.clone())),
            None => status(404),
        }
    })
}

#[test]
fn exports_the_files_a_county_runs_as_its_configuration_data_group() {
    let scratch = county();
    let ran = export(&scratch, &["--description", "Lee County"]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert!(ran.stdout.contains("Configuration:  states/FL/Lee"), "{}", ran.stdout);
    assert!(ran.stdout.contains("Scripts:        3"), "{}", ran.stdout);
    let files = entries(&scratch.path("configuration/lee.zip"));
    let read = |name: &str| -> Value { serde_json::from_slice(&files[&format!("data/{name}")]).unwrap() };
    assert_eq!(read("county_reference.json"), json!({ "county_identifier": "12071" }));
    let configuration = read("county_configuration.json");
    assert_eq!(configuration["configuration_identifier"], "states/FL/Lee");
    assert_eq!(configuration["configuration_date"], DATE);
    assert_eq!(configuration["description"], "Lee County");
    assert!(configuration["merkle_cid"].as_str().unwrap().starts_with("bafkrei"));
    // One script per file, in path order, each pointing to its bytes.
    let paths: Vec<Value> = (1..=3).map(|at| read(&format!("script_{at}.json"))["path"].clone()).collect();
    assert_eq!(
        paths,
        [json!("manifest.yaml"), json!("sources/assessor/prepare/handler.js"), json!("transforms/property/handler.js")]
    );
    assert_eq!(read("script_3.json")["block_cid"], json!({ "/": "./scripts/transforms/property/handler.js" }));
    assert_eq!(files["data/scripts/transforms/property/handler.js"], HANDLER.as_bytes());
    let root = files.keys().find(|name| name.starts_with("data/bafkrei")).unwrap();
    let root: Value = serde_json::from_slice(&files[root]).unwrap();
    assert_eq!(root["label"], "Configuration");
    assert_eq!(root["relationships"]["county_configuration_has_script"].as_array().unwrap().len(), 3);

    // The same scripts give the same configuration; a changed script gives another.
    let again = export(&scratch, &["--description", "Lee County"]);
    assert_eq!(again.code, 0, "{}", again.stderr);
    assert_eq!(entries(&scratch.path("configuration/lee.zip")), files);
    support::write_file(&scratch.0, "configurations/states/FL/Lee/transforms/property/handler.js", "// changed\n");
    let changed = export(&scratch, &["--description", "Lee County"]);
    assert_eq!(changed.code, 0, "{}", changed.stderr);
    let changed: Value =
        serde_json::from_slice(&entries(&scratch.path("configuration/lee.zip"))["data/county_configuration.json"]).unwrap();
    assert_ne!(changed["merkle_cid"], configuration["merkle_cid"]);
}

#[test]
fn validate_and_hash_take_the_configuration_like_any_data_group() {
    let scratch = county();
    assert_eq!(export(&scratch, &[]).code, 0);
    let ran = scratch.run(&["validate", "configuration", "--output-csv", "errors.csv"]);
    assert_eq!(ran.code, 0, "{}\n{}", ran.stdout, scratch.text("errors.csv"));
    let (group, block, files) = uploaded(&scratch);
    // The packed group links each script's UnixFS file, and the CAR holds those files.
    let packed: Value = serde_json::from_slice(&block).unwrap();
    assert_eq!(packed["label"], "Configuration");
    let links: Vec<&str> =
        packed["entities"].as_object().unwrap().values().filter_map(|entity| entity["block_cid"]["/"].as_str()).collect();
    assert_eq!(links.len(), 3);
    for link in &links {
        assert!(files.contains_key(*link), "{link} is not in the hashed ZIP");
    }
    let ran = scratch.run(&["validate", "lee-configuration.car", "--output-csv", "car-errors.csv"]);
    assert_eq!(ran.code, 0, "{}\n{}", ran.stdout, scratch.text("car-errors.csv"));
    // Hashing the hashed ZIP again finds every file and gives the same group.
    std::fs::create_dir_all(scratch.path("rehash")).unwrap();
    let zipped = std::fs::read_dir(scratch.path("hashed.zip")).unwrap().next().unwrap().unwrap().path();
    std::fs::copy(zipped, scratch.path("rehash/hashed.zip")).unwrap();
    let ran = scratch.run(&["hash", "rehash", "--output-zip", "again.zip", "--output-csv", "again.csv"]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert!(scratch.text("again.csv").contains(&group), "{}", scratch.text("again.csv"));
}

#[test]
fn transform_runs_an_uploaded_configuration_and_records_it_in_every_work_ledger() {
    let scratch = county();
    let (group, block, files) = uploaded(&scratch);
    let server = gateway(&group, &block, &files);
    let run = |gateway: &str, offline: &str| {
        scratch.run_with(
            &[
                "--json",
                "transform",
                "--configuration",
                &group,
                "--state",
                "FL",
                "--county",
                "Lee",
                "--transform",
                "property",
                "--input-zip",
                "prepared.zip",
                "--embed-captures",
                "--output-zip",
                "out.zip",
            ],
            &with(&online(&scratch, gateway, offline)),
        )
    };
    let ran = run(&server.url, "0");
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    let report: Value = serde_json::from_str(&ran.stdout).unwrap();
    assert_eq!(report["script"]["configuration"], group.as_str());
    assert_eq!(report["script"]["repository"], format!("ipfs://{group}"));
    assert_eq!(report["script"]["commit"], Value::Null);
    let out = entries(&scratch.path("out.zip"));
    let ledgers: Vec<Value> = out
        .iter()
        .filter(|(name, _)| name.starts_with("data/work_ledger_") && !name.contains("_has_"))
        .map(|(_, bytes)| serde_json::from_slice(bytes).unwrap())
        .collect();
    assert!(!ledgers.is_empty(), "no work ledger in {:?}", out.keys());
    for ledger in &ledgers {
        assert_eq!(ledger["configuration"], group.as_str());
    }
    std::fs::create_dir_all(scratch.path("outputs")).unwrap();
    std::fs::copy(scratch.path("out.zip"), scratch.path("outputs/out.zip")).unwrap();
    let ran = scratch.run(&["validate", "outputs", "--output-csv", "out-errors.csv"]);
    let errors = std::fs::read_to_string(scratch.path("out-errors.csv")).unwrap_or_default();
    assert_eq!(ran.code, 0, "{}\n{}\n{errors}", ran.stdout, ran.stderr);

    // The county CAR's v3 index records the same configuration.
    let ran = scratch.run_with(
        &[
            "--json",
            "hash",
            "outputs",
            "--configuration",
            &group,
            "--format-version",
            "3",
            "--output-csv",
            "county.csv",
            "--output-car",
            "county.car",
        ],
        &with(&online(&scratch, &server.url, "1")),
    );
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    let (root, _) = support::read_car(&scratch.path("county.car"));
    let index = root["relationships"]["data_group_index_has_data_group_index_shard"][0]["from"].as_str().unwrap();
    assert_eq!(root["entities"][index]["configuration"], group.as_str());
    let ran = scratch.run(&["hash", "outputs", "--configuration", &group, "--output-car", "v2.car"]);
    assert_eq!(ran.code, 2, "{}", ran.stderr);

    // A configuration checked once runs again offline, without the gateway.
    let fetched = server.requests().len();
    let ran = run("http://127.0.0.1:9", "1");
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert_eq!(server.requests().len(), fetched);
}

#[test]
fn refuses_a_configuration_whose_files_do_not_match() {
    let scratch = county();
    let (group, block, mut files) = uploaded(&scratch);
    for bytes in files.values_mut() {
        bytes.extend_from_slice(b"\n// tampered\n");
    }
    let server = gateway(&group, &block, &files);
    let ran = scratch.run_with(
        &[
            "transform",
            "--configuration",
            &group,
            "--state",
            "FL",
            "--county",
            "Lee",
            "--transform",
            "property",
            "--input-zip",
            "prepared.zip",
        ],
        &with(&online(&scratch, &server.url, "0")),
    );
    assert_eq!(ran.code, 2, "{}", ran.stderr);
    assert!(ran.stderr.contains("expected"), "{}", ran.stderr);
    assert!(!scratch.path(&format!("home/.elephant-cli/configurations/{group}")).exists());
}

#[test]
fn refuses_a_configuration_for_another_county() {
    let scratch = county();
    let (group, block, files) = uploaded(&scratch);
    let server = gateway(&group, &block, &files);
    let ran = scratch.run_with(
        &[
            "transform",
            "--configuration",
            &group,
            "--state",
            "AZ",
            "--county",
            "Pinal",
            "--transform",
            "property",
            "--input-zip",
            "prepared.zip",
        ],
        &with(&online(&scratch, &server.url, "0")),
    );
    assert_eq!(ran.code, 2, "{}", ran.stderr);
    assert!(ran.stderr.contains("is for states/FL/Lee, not AZ/Pinal"), "{}", ran.stderr);
}

#[test]
fn configuration_applies_to_prepare_and_transform_only() {
    let scratch = county();
    let ran = scratch.run(&[
        "validate",
        "configuration",
        "--configuration",
        "bafkreigh2akiscaildcqabsyg3dfr6chu3fgpregiymsck7e7aqa4s52zy",
    ]);
    assert_eq!(ran.code, 2, "{}", ran.stderr);
    assert!(
        ran.stderr.contains("--configuration applies to prepare, transform and hash --format-version 3 only"),
        "{}",
        ran.stderr
    );
    let ran = scratch.run(&[
        "transform",
        "--configuration",
        "bafkreigh2akiscaildcqabsyg3dfr6chu3fgpregiymsck7e7aqa4s52zy",
        "--state",
        "FL",
        "--county",
        "Lee",
        "--transform",
        "property",
        "--input-zip",
        "prepared.zip",
    ]);
    assert_eq!(ran.code, 2, "{}", ran.stderr);
    assert!(ran.stderr.contains("not cached and --offline is set"), "{}", ran.stderr);
}

#[test]
fn export_needs_a_fips_code_and_a_date() {
    let scratch = county();
    let ran = scratch.run_with(
        &[
            "transform",
            "--export-configuration",
            "--state",
            "FL",
            "--county",
            "Lee",
            "--fips",
            "1207",
            "--configuration-date",
            DATE,
        ],
        &[("ELEPHANT_CLI_CONFIGURATIONS", &local(&scratch))],
    );
    assert_eq!(ran.code, 2, "{}", ran.stderr);
    assert!(ran.stderr.contains("5-digit FIPS"), "{}", ran.stderr);
    let ran = scratch.run_with(
        &[
            "transform",
            "--export-configuration",
            "--state",
            "FL",
            "--county",
            "Lee",
            "--fips",
            "12071",
            "--configuration-date",
            "today",
        ],
        &[("ELEPHANT_CLI_CONFIGURATIONS", &local(&scratch))],
    );
    assert_eq!(ran.code, 2, "{}", ran.stderr);
    assert!(ran.stderr.contains("RFC 3339"), "{}", ran.stderr);
    // Without --configuration-date, a checkout that is not a git repository cannot say when the folder changed.
    let ran = scratch.run_with(
        &["transform", "--export-configuration", "--state", "FL", "--county", "Lee", "--fips", "12071"],
        &[("ELEPHANT_CLI_CONFIGURATIONS", &local(&scratch))],
    );
    assert_eq!(ran.code, 2, "{}", ran.stderr);
    assert!(ran.stderr.contains("pass --configuration-date"), "{}", ran.stderr);
}

#[test]
fn prepare_plans_from_an_uploaded_configuration() {
    let scratch = county();
    let (group, block, files) = uploaded(&scratch);
    let server = gateway(&group, &block, &files);
    let ran = scratch.run_with(
        &["--json", "prepare", "--plan", "--configuration", &group, "--state", "FL", "--county", "Lee", "--data-group", "County"],
        &with(&online(&scratch, &server.url, "0")),
    );
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    let plan: Value = serde_json::from_str(&ran.stdout).unwrap();
    assert_eq!(plan["configuration"], group.as_str());
    assert_eq!(plan["config_commit"], Value::Null);
    assert_eq!(plan["transforms"]["property"]["dataset"], "parcels");
    let text = scratch.run_with(
        &["prepare", "--plan", "--configuration", &group, "--state", "FL", "--county", "Lee", "--data-group", "County"],
        &with(&online(&scratch, &server.url, "1")),
    );
    assert!(text.stdout.contains(&format!("Configuration:  {group}")), "{}", text.stdout);
}
