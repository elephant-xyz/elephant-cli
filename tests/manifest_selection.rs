//! CLI 2.4: source and transform selection for manifest v1 counties.
//! Exercises real `elephant-cli` invocations for `prepare list`, `prepare fetch`,
//! and `transform` against self-contained fixtures and temporary pinned caches.

mod support;

use serde_json::{json, Value};
use support::browser::endpoint;
use support::http::{ok, serve, status, Reply, Request};
use support::{entries, mock_github, write_file, zip_of, Scratch, FIRST, REPO, SECOND};

fn pinal_fixture(scratch: &Scratch) -> std::path::PathBuf {
    let root = scratch.path("pinal-conf");
    write_file(
        &root,
        "states/AZ/Pinal/manifest.yaml",
        "\
version: 1
sources:
  assessor: {mode: direct, host: assessor.example.org}
datasets:
  parcels: {sources: [assessor]}
transforms:
  property: {dataset: parcels}
  taxes: {dataset: parcels}
publications:
  County: [property]
  Tax: [taxes]
",
    );
    write_file(
        &root,
        "states/AZ/Pinal/sources/assessor/prepare/handler.js",
        r#"export async function fetch({ input, params, tools }) {
  const response = await tools.http.get(input.url);
  if (response.status !== 200) throw new Error(`HTTP ${response.status}`);
  await tools.capture.save('parcel-detail', response);
  if (params && params.extra) {
    await tools.capture.save('extra-note', await tools.http.get(`${input.url}?extra=${params.extra}`));
  }
}
"#,
    );
    write_file(
        &root,
        "states/AZ/Pinal/transforms/property/handler.js",
        r#"export async function handler({ input, map, writeJson, writeRelationship }) {
  const parcel = map('parcel-detail', ['parcel'], { entity: 'property', field: 'parcel_identifier' });
  await writeJson('property', {
    parcel_identifier: parcel,
    property_type: 'SingleFamily',
    property_legal_description_text: null,
  });
  await writeJson('source_http_request', input.captures.captures[0].request);
  await writeRelationship({
    type: 'property_has_source_http_request',
    name: 'rel_property_request',
    from: 'property',
    to: 'source_http_request',
  });
}
"#,
    );
    write_file(
        &root,
        "states/AZ/Pinal/transforms/taxes/handler.js",
        r#"export async function handler({ input, map, writeJson, writeRelationship }) {
  const parcel = map('parcel-detail', ['parcel'], { entity: 'property', field: 'parcel_identifier' });
  const amount = map('parcel-detail', ['tax'], { entity: 'tax', field: 'property_building_amount' });
  await writeJson('property', {
    parcel_identifier: parcel,
    property_type: 'SingleFamily',
    property_legal_description_text: null,
  });
  await writeJson('tax', {
    tax_year: 2025,
    property_building_amount: amount,
    monthly_tax_amount: null,
    period_start_date: '2025-01-01',
    period_end_date: '2025-12-31',
  });
  await writeJson('file', {});
  await writeJson('source_http_request', input.captures.captures[0].request);
  await writeRelationship({ type: 'property_has_tax', name: 'rel_property_tax', from: 'property', to: 'tax' });
  await writeRelationship({ type: 'property_has_file', name: 'rel_property_file', from: 'property', to: 'file' });
  await writeRelationship({ type: 'tax_has_file', name: 'rel_tax_file', from: 'tax', to: 'file' });
  await writeRelationship({
    type: 'property_has_source_http_request',
    name: 'rel_property_request',
    from: 'property',
    to: 'source_http_request',
  });
}
"#,
    );
    root
}

#[test]
fn prepare_fetch_runs_manifest_direct_source_with_provenance() {
    let scratch = Scratch::new();
    let conf = pinal_fixture(&scratch);
    let site = serve(|request: &Request| {
        if request.path.starts_with("/parcel/100-01-001") {
            ok(r#"{"parcel":"100-01-001","owner":"A. Smith","tax":1234}"#)
        } else {
            support::http::status(404)
        }
    });
    let row = json!({
        "request_identifier": "100-01-001",
        "url": format!("{}/parcel/100-01-001", site.url),
        "raw_parcel_code": "100-01-001"
    });
    std::fs::write(scratch.path("row.json"), row.to_string()).unwrap();
    let env = [("ELEPHANT_CLI_CONFIGURATIONS", conf.to_str().unwrap())];

    // Trailing --json
    let ran = scratch.run_with(
        &[
            "prepare",
            "fetch",
            "--state",
            "az",
            "--county",
            "pinal",
            "--source",
            "assessor",
            "--input",
            "row.json",
            "--output-zip",
            "prepared.zip",
            "--json",
        ],
        &env,
    );
    assert_eq!(ran.code, 0, "{}\n{}", ran.stdout, ran.stderr);
    let report = ran.json();
    assert_eq!(report["command"], json!("prepare"));
    assert_eq!(report["operation"], json!("fetch"));
    assert_eq!(report["input"], json!("row.json"));
    assert_eq!(report["output_zip"], json!("prepared.zip"));
    assert_eq!(report["script"]["state"], json!("AZ"));
    assert_eq!(report["script"]["county"], json!("Pinal"));
    assert_eq!(report["script"]["source"], json!("assessor"));
    assert_eq!(report["script"]["mode"], json!("direct"));
    assert_eq!(report["script"]["host"], json!("assessor.example.org"));
    assert_eq!(report["script"]["step"], json!("prepare"));
    assert_eq!(report["script"]["path"], json!("states/AZ/Pinal/sources/assessor/prepare/handler.js"));
    assert_eq!(report["script"]["repository"], json!(conf.to_str().unwrap()));
    assert_eq!(report["script"]["commit"], Value::Null, "local checkout must not claim a fake SHA");
    assert_eq!(report["script"]["sha256"].as_str().map(str::len), Some(64));

    let files = entries(&scratch.path("prepared.zip"));
    let manifest: Value = serde_json::from_slice(&files["captures.json"]).unwrap();
    assert_eq!(manifest["request_identifier"], json!("100-01-001"));
    assert_eq!(manifest["captures"][0]["name"], json!("parcel-detail"));
    assert!(files.contains_key("source_http_request.json"));

    // Global --json before command
    let global = scratch.run_with(
        &[
            "--json",
            "prepare",
            "fetch",
            "--state",
            "AZ",
            "--county",
            "Pinal",
            "--source",
            "assessor",
            "--input",
            "row.json",
            "--output-zip",
            "prepared-global.zip",
        ],
        &env,
    );
    assert_eq!(global.code, 0, "{}\n{}", global.stdout, global.stderr);
    assert_eq!(global.json()["script"]["path"], json!("states/AZ/Pinal/sources/assessor/prepare/handler.js"));

    // Text mode without --json preserves CLI report format and Script line
    let text = scratch.run_with(
        &[
            "prepare",
            "fetch",
            "--state",
            "AZ",
            "--county",
            "Pinal",
            "--source",
            "assessor",
            "--input",
            "row.json",
            "--output-zip",
            "prepared-text.zip",
        ],
        &env,
    );
    assert_eq!(text.code, 0, "{}\n{}", text.stdout, text.stderr);
    assert!(text.stdout.contains("Prepared ZIP: prepared-text.zip\n"), "{}", text.stdout);
    assert!(text.stdout.contains("Script:         states/AZ/Pinal/sources/assessor/prepare/handler.js"), "{}", text.stdout);
}

fn multi_mode_fixture(scratch: &Scratch) -> std::path::PathBuf {
    let root = scratch.path("modes-conf");
    write_file(
        &root,
        "states/CA/San_Diego/manifest.yaml",
        "\
version: 1
sources:
  direct_src: {mode: direct, host: direct.example.org}
  list_src: {mode: list, host: list.example.org}
  bulk_src: {mode: bulk, host: bulk.example.org}
datasets:
  ds_direct: {sources: [direct_src]}
  ds_list: {sources: [list_src]}
  ds_bulk: {sources: [bulk_src]}
transforms:
  tf_direct: {dataset: ds_direct}
  tf_list: {dataset: ds_list}
  tf_bulk: {dataset: ds_bulk}
publications:
  County: [tf_direct, tf_bulk]
  Property Improvement: [tf_list]
",
    );
    write_file(
        &root,
        "states/CA/San_Diego/sources/direct_src/prepare/handler.js",
        r#"export async function list() { throw new Error('direct list must never execute'); }
export async function fetch({ input, params, tools }) {
  if (tools.page) {
    await tools.capture.html('browser-detail');
    return;
  }
  const suffix = params && params.tag ? `?tag=${params.tag}` : '';
  await tools.capture.save('direct-capture', await tools.http.get(`${input.url}${suffix}`));
}
"#,
    );
    write_file(
        &root,
        "states/CA/San_Diego/sources/list_src/prepare/handler.js",
        r#"export async function list({ from, to, params }) {
  return {
    rows: [
      { request_identifier: 'PERMIT-001', permit_no: 'PERMIT-001', window: `${from}..${to}`, extra: params.tag ?? null },
      { request_identifier: 'PERMIT-002', permit_no: 'PERMIT-002', window: `${from}..${to}`, extra: params.tag ?? null },
    ],
    portal_total: 2,
    listed_count: 2,
    truncated: false,
    gaps: [],
  };
}
export async function fetch({ input, tools }) {
  await tools.capture.save('permit-detail', await tools.http.get(input.url));
}
"#,
    );
    write_file(
        &root,
        "states/CA/San_Diego/sources/bulk_src/prepare/handler.js",
        r#"export async function list() { throw new Error('bulk list must never execute'); }
export async function fetch({ input, tools }) {
  await tools.capture.save('bulk-file', await tools.http.get(input.url));
}
"#,
    );
    for tf in ["tf_direct", "tf_list", "tf_bulk"] {
        write_file(&root, &format!("states/CA/San_Diego/transforms/{tf}/handler.js"), "export async function handler() {}\n");
    }
    root
}

#[test]
fn prepare_list_requires_list_mode_and_fetch_allows_direct_list_bulk() {
    let scratch = Scratch::new();
    let conf = multi_mode_fixture(&scratch);
    let env = [("ELEPHANT_CLI_CONFIGURATIONS", conf.to_str().unwrap())];
    std::fs::write(scratch.path("params.json"), r#"{"tag":"v42"}"#).unwrap();

    // prepare list succeeds on list-mode source and preserves rows, coverage, params, and provenance
    let listed = scratch.run_with(
        &[
            "--json",
            "prepare",
            "list",
            "--state",
            "ca",
            "--county",
            "san diego",
            "--source",
            "list_src",
            "--from",
            "2026-01-01",
            "--to",
            "2026-01-31",
            "--params",
            "params.json",
            "--timeout-ms",
            "30000",
            "--output-jsonl",
            "rows.jsonl",
        ],
        &env,
    );
    assert_eq!(listed.code, 0, "{}\n{}", listed.stdout, listed.stderr);
    let report = listed.json();
    assert_eq!(report["command"], json!("prepare"));
    assert_eq!(report["operation"], json!("list"));
    assert_eq!(report["count"], json!(2));
    assert_eq!(report["portal_total"], json!(2));
    assert_eq!(report["listed_count"], json!(2));
    assert_eq!(report["truncated"], json!(false));
    assert_eq!(report["gaps"], json!([]));
    assert_eq!(report["script"]["source"], json!("list_src"));
    assert_eq!(report["script"]["mode"], json!("list"));
    assert_eq!(report["script"]["host"], json!("list.example.org"));
    assert_eq!(report["script"]["path"], json!("states/CA/San_Diego/sources/list_src/prepare/handler.js"));
    assert_eq!(report["script"]["commit"], Value::Null);
    let rows: Vec<Value> = scratch.text("rows.jsonl").lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    assert_eq!(
        rows,
        vec![
            json!({"request_identifier":"PERMIT-001","permit_no":"PERMIT-001","window":"2026-01-01..2026-01-31","extra":"v42"}),
            json!({"request_identifier":"PERMIT-002","permit_no":"PERMIT-002","window":"2026-01-01..2026-01-31","extra":"v42"}),
        ]
    );

    // prepare list MUST reject direct and bulk sources before executing handler and without writing output
    for (source, mode) in [("direct_src", "direct"), ("bulk_src", "bulk")] {
        let out = format!("{source}-rows.jsonl");
        let denied = scratch.run_with(
            &[
                "prepare",
                "list",
                "--state",
                "CA",
                "--county",
                "San Diego",
                "--source",
                source,
                "--from",
                "2026-01-01",
                "--to",
                "2026-01-31",
                "--output-jsonl",
                &out,
                "--json",
            ],
            &env,
        );
        assert_eq!(denied.code, 2, "{source}: {}\n{}", denied.stdout, denied.stderr);
        assert!(!scratch.path(&out).exists(), "{source} must not create output_jsonl");
        assert!(!denied.stderr.contains("must never execute"), "handler must not execute for {source}: {}", denied.stderr);
        let doc = denied.json();
        assert_eq!(doc["command"], json!("prepare"));
        assert_eq!(doc["operation"], json!("list"));
        assert_eq!(doc["script"]["source"], json!(source));
        assert_eq!(doc["script"]["mode"], json!(mode));
        assert!(
            doc["error"].as_str().unwrap().contains(mode) && doc["error"].as_str().unwrap().contains("list"),
            "{source}: {doc}"
        );
    }

    // prepare fetch succeeds on direct, list, and bulk sources (with --params and --timeout-ms)
    let site = serve(|request: &Request| ok(format!(r#"{{"path":"{}"}}"#, request.path)));
    for (source, expected_mode, capture_name) in
        [("direct_src", "direct", "direct-capture"), ("list_src", "list", "permit-detail"), ("bulk_src", "bulk", "bulk-file")]
    {
        let input_name = format!("{source}-row.json");
        let output_name = format!("{source}.zip");
        std::fs::write(
            scratch.path(&input_name),
            json!({"request_identifier": format!("id-{source}"), "url": format!("{}/{source}", site.url)}).to_string(),
        )
        .unwrap();
        let fetched = scratch.run_with(
            &[
                "prepare",
                "fetch",
                "--state",
                "CA",
                "--county",
                "San_Diego",
                "--source",
                source,
                "--input",
                &input_name,
                "--params",
                "params.json",
                "--timeout-ms",
                "30000",
                "--output-zip",
                &output_name,
                "--json",
            ],
            &env,
        );
        assert_eq!(fetched.code, 0, "{source}: {}\n{}", fetched.stdout, fetched.stderr);
        let doc = fetched.json();
        assert_eq!(doc["script"]["source"], json!(source));
        assert_eq!(doc["script"]["mode"], json!(expected_mode));
        let files = entries(&scratch.path(&output_name));
        let captures: Value = serde_json::from_slice(&files["captures.json"]).unwrap();
        assert_eq!(captures["captures"][0]["name"], json!(capture_name));
        if source == "direct_src" {
            let path = captures["captures"][0]["path"].as_str().unwrap();
            let body: Value = serde_json::from_slice(&files[path]).unwrap();
            assert_eq!(body["path"], json!("/direct_src?tag=v42"));
        }
    }

    // Browser attachment flags (--cdp-url, --target-id, --timeout-ms) work with manifest source
    let (ws_url, calls) = endpoint(|call| match call["method"].as_str().unwrap() {
        "Target.attachToTarget" => json!({"sessionId":"sid"}),
        "Runtime.evaluate" => {
            let expr = call["params"]["expression"].as_str().unwrap();
            let val = if expr.contains("outerHTML") { "<main>parcel</main>" } else { "https://direct.example.org/p/1" };
            json!({"result":{"type":"string","value":val}})
        }
        _ => json!({}),
    });
    std::fs::write(scratch.path("browser-row.json"), json!({"request_identifier": "B-1"}).to_string()).unwrap();
    let browser_run = scratch.run_with(
        &[
            "--json",
            "prepare",
            "fetch",
            "--state",
            "CA",
            "--county",
            "San Diego",
            "--source",
            "direct_src",
            "--input",
            "browser-row.json",
            "--cdp-url",
            &ws_url,
            "--target-id",
            "tab-1",
            "--timeout-ms",
            "5000",
            "--output-zip",
            "browser.zip",
        ],
        &env,
    );
    assert_eq!(browser_run.code, 0, "{}\n{}", browser_run.stdout, browser_run.stderr);
    assert_eq!(entries(&scratch.path("browser.zip"))["captures/browser-detail.html"], b"<main>parcel</main>");
    assert!(calls.join().unwrap().iter().any(|c| c["method"] == "Target.attachToTarget"));
}

fn json_reply(body: &str) -> support::http::Reply {
    support::http::Reply {
        status: 200,
        headers: vec![("Content-Type".into(), "application/json".into())],
        body: body.as_bytes().to_vec(),
    }
}

fn root_label(zip_path: &std::path::Path) -> String {
    let files = entries(zip_path);
    files
        .iter()
        .filter(|(name, _)| name.starts_with("data/bafk") && name.ends_with(".json"))
        .find_map(|(_, bytes)| serde_json::from_slice::<Value>(bytes).ok()?.get("label")?.as_str().map(str::to_string))
        .expect("data-group root missing in transformed ZIP")
}

#[test]
fn transform_runs_manifest_handlers_with_bound_publication_labels_and_embed_captures_offline() {
    let scratch = Scratch::new();
    scratch.lexicon_source_document();

    // Part A: Shared-source multi-transform (AZ/Pinal: one prepared ZIP -> County and Tax)
    let pinal = pinal_fixture(&scratch);
    let site = serve(|request: &Request| {
        if request.path == "/parcel/100-01-001" {
            json_reply(r#"{"parcel":"100-01-001","tax":1250}"#)
        } else {
            support::http::status(404)
        }
    });
    std::fs::write(
        scratch.path("pinal-row.json"),
        json!({"request_identifier":"100-01-001","url":format!("{}/parcel/100-01-001", site.url)}).to_string(),
    )
    .unwrap();
    let pinal_env = [("ELEPHANT_CLI_CONFIGURATIONS", pinal.to_str().unwrap())];
    let fetched = scratch.run_with(
        &[
            "prepare",
            "fetch",
            "--state",
            "AZ",
            "--county",
            "Pinal",
            "--source",
            "assessor",
            "--input",
            "pinal-row.json",
            "--output-zip",
            "pinal-prepared.zip",
            "--json",
        ],
        &pinal_env,
    );
    assert_eq!(fetched.code, 0, "{}\n{}", fetched.stdout, fetched.stderr);
    assert_eq!(site.requests().len(), 1, "shared source fetched once");

    // Global --json, manifest transform `property` -> County
    let county_tf = scratch.run_with(
        &[
            "--json",
            "transform",
            "--state",
            "az",
            "--county",
            "pinal",
            "--transform",
            "property",
            "--input-zip",
            "pinal-prepared.zip",
            "--output-zip",
            "pinal-county.zip",
            "--embed-captures",
            "--offline",
        ],
        &pinal_env,
    );
    assert_eq!(county_tf.code, 0, "{}\n{}", county_tf.stdout, county_tf.stderr);
    let cdoc = county_tf.json();
    assert_eq!(cdoc["command"], json!("transform"));
    assert_eq!(cdoc["mode"], json!("handler"));
    assert_eq!(cdoc["script"]["state"], json!("AZ"));
    assert_eq!(cdoc["script"]["county"], json!("Pinal"));
    assert_eq!(cdoc["script"]["transform"], json!("property"));
    assert_eq!(cdoc["script"]["dataset"], json!("parcels"));
    assert_eq!(cdoc["script"]["data_group"], json!("County"));
    assert_eq!(cdoc["script"]["step"], json!("transform"));
    assert_eq!(cdoc["script"]["path"], json!("states/AZ/Pinal/transforms/property/handler.js"));
    assert_eq!(cdoc["script"]["commit"], Value::Null);
    assert_eq!(cdoc["script"]["sha256"].as_str().map(str::len), Some(64));
    assert_eq!(root_label(&scratch.path("pinal-county.zip")), "County");
    let cfiles = entries(&scratch.path("pinal-county.zip"));
    assert!(cfiles.keys().any(|k| k.ends_with(".tar.gz")), "embedded capture archive missing");
    assert!(cfiles.keys().any(|k| k.contains("work_ledger_")), "work ledger missing");
    let cval = scratch.run(&["validate", "pinal-county.zip", "--output-csv", "-"]);
    assert_eq!(cval.code, 0, "{}\n{}", cval.stdout, cval.stderr);

    // Trailing --json, manifest transform `taxes` -> Tax (same prepared ZIP, no extra fetch)
    let tax_tf = scratch.run_with(
        &[
            "transform",
            "--state",
            "AZ",
            "--county",
            "Pinal",
            "--transform",
            "taxes",
            "--input-zip",
            "pinal-prepared.zip",
            "--output-zip",
            "pinal-tax.zip",
            "--embed-captures",
            "--offline",
            "--json",
        ],
        &pinal_env,
    );
    assert_eq!(tax_tf.code, 0, "{}\n{}", tax_tf.stdout, tax_tf.stderr);
    let tdoc = tax_tf.json();
    assert_eq!(tdoc["script"]["transform"], json!("taxes"));
    assert_eq!(tdoc["script"]["data_group"], json!("Tax"));
    assert_eq!(tdoc["script"]["path"], json!("states/AZ/Pinal/transforms/taxes/handler.js"));
    assert_eq!(tdoc["script"]["commit"], Value::Null);
    assert_eq!(root_label(&scratch.path("pinal-tax.zip")), "Tax");
    let tval = scratch.run(&["validate", "pinal-tax.zip", "--output-csv", "-"]);
    assert_eq!(tval.code, 0, "{}\n{}", tval.stdout, tval.stderr);
    assert_eq!(site.requests().len(), 1, "transform must never trigger extra source fetches");

    // Text output without --json includes Script line
    let text_tf = scratch.run_with(
        &[
            "transform",
            "--state",
            "AZ",
            "--county",
            "Pinal",
            "--transform",
            "property",
            "--input-zip",
            "pinal-prepared.zip",
            "--output-zip",
            "pinal-county-text.zip",
            "--embed-captures",
            "--offline",
        ],
        &pinal_env,
    );
    assert_eq!(text_tf.code, 0, "{}\n{}", text_tf.stdout, text_tf.stderr);
    assert!(text_tf.stdout.contains("Transform finished (handler mode)\n"), "{}", text_tf.stdout);
    assert!(text_tf.stdout.contains("Script:         states/AZ/Pinal/transforms/property/handler.js"), "{}", text_tf.stdout);

    // Part B: Independent permit feeds (CA/Sacramento) -> single spaced publication "Property Improvement"
    let sac = scratch.path("sac-conf");
    write_file(
        &sac,
        "states/CA/Sacramento/manifest.yaml",
        "\
version: 1
sources:
  permits_services1: {mode: list, host: services1.arcgis.com}
  permits_services5: {mode: list, host: services5.arcgis.com}
datasets:
  permits_services1: {sources: [permits_services1]}
  permits_services5: {sources: [permits_services5]}
transforms:
  permits_services1: {dataset: permits_services1}
  permits_services5: {dataset: permits_services5}
publications:
  Property Improvement: [permits_services1, permits_services5]
",
    );
    let permit_site = serve(|request: &Request| match request.path.as_str() {
        "/s1/P-100" => json_reply(r#"{"apn":"001-002-003","kind":"Roofing","done":"2026-01-10"}"#),
        "/s5/P-200" => json_reply(r#"{"parcel_id":"009-008-007","work":"Solar","completed":"2026-01-15"}"#),
        _ => support::http::status(404),
    });
    for (src, endpoint_path, id_val) in [
        ("permits_services1", format!("{}/s1/P-100", permit_site.url), "P-100"),
        ("permits_services5", format!("{}/s5/P-200", permit_site.url), "P-200"),
    ] {
        write_file(
            &sac,
            &format!("states/CA/Sacramento/sources/{src}/prepare/handler.js"),
            &format!(
                r#"export async function list() {{
  return [{{ request_identifier: "{id_val}", url: "{endpoint_path}" }}];
}}
export async function fetch({{ input, tools }}) {{
  await tools.capture.save("permit", await tools.http.get(input.url));
}}
"#
            ),
        );
    }
    write_file(
        &sac,
        "states/CA/Sacramento/transforms/permits_services1/handler.js",
        r#"export async function handler({ input, map, writeJson, writeRelationship }) {
  const apn = map('permit', ['apn'], { entity: 'property', field: 'parcel_identifier' });
  const kind = map('permit', ['kind'], { entity: 'property_improvement', field: 'improvement_type' });
  const done = map('permit', ['done'], { entity: 'property_improvement', field: 'completion_date' });
  await writeJson('property', { parcel_identifier: apn, property_type: 'SingleFamily', property_legal_description_text: null });
  await writeJson('property_improvement', {
    improvement_type: kind,
    improvement_status: 'Completed',
    completion_date: done,
    contractor_type: 'GeneralContractor',
  });
  await writeJson('source_http_request', input.captures.captures[0].request);
  await writeRelationship({ type: 'property_has_property_improvement', name: 'rel_prop_imp', from: 'property', to: 'property_improvement' });
  await writeRelationship({ type: 'property_has_source_http_request', name: 'rel_prop_req', from: 'property', to: 'source_http_request' });
}
"#,
    );
    write_file(
        &sac,
        "states/CA/Sacramento/transforms/permits_services5/handler.js",
        r#"export async function handler({ input, map, writeJson, writeRelationship }) {
  const pid = map('permit', ['parcel_id'], { entity: 'property', field: 'parcel_identifier' });
  const work = map('permit', ['work'], { entity: 'property_improvement', field: 'improvement_type' });
  const completed = map('permit', ['completed'], { entity: 'property_improvement', field: 'completion_date' });
  await writeJson('property', { parcel_identifier: pid, property_type: 'SingleFamily', property_legal_description_text: null });
  await writeJson('property_improvement', {
    improvement_type: work,
    improvement_status: 'Completed',
    completion_date: completed,
    contractor_type: 'Specialist',
  });
  await writeJson('source_http_request', input.captures.captures[0].request);
  await writeRelationship({ type: 'property_has_property_improvement', name: 'rel_prop_imp', from: 'property', to: 'property_improvement' });
  await writeRelationship({ type: 'property_has_source_http_request', name: 'rel_prop_req', from: 'property', to: 'source_http_request' });
}
"#,
    );
    let sac_env = [("ELEPHANT_CLI_CONFIGURATIONS", sac.to_str().unwrap())];
    for (id, expected_type) in [("permits_services1", "Roofing"), ("permits_services5", "Solar")] {
        let rows_file = format!("{id}-rows.jsonl");
        let row_file = format!("{id}-row.json");
        let prep_zip = format!("{id}-prep.zip");
        let out_zip = format!("{id}-out.zip");

        let l = scratch.run_with(
            &[
                "prepare",
                "list",
                "--state",
                "CA",
                "--county",
                "Sacramento",
                "--source",
                id,
                "--from",
                "2026-01-01",
                "--to",
                "2026-01-31",
                "--output-jsonl",
                &rows_file,
                "--json",
            ],
            &sac_env,
        );
        assert_eq!(l.code, 0, "{id}: {}\n{}", l.stdout, l.stderr);
        std::fs::write(scratch.path(&row_file), scratch.text(&rows_file).lines().next().unwrap()).unwrap();

        let f = scratch.run_with(
            &[
                "prepare",
                "fetch",
                "--state",
                "CA",
                "--county",
                "Sacramento",
                "--source",
                id,
                "--input",
                &row_file,
                "--output-zip",
                &prep_zip,
                "--json",
            ],
            &sac_env,
        );
        assert_eq!(f.code, 0, "{id}: {}\n{}", f.stdout, f.stderr);

        let t = scratch.run_with(
            &[
                "transform",
                "--state",
                "ca",
                "--county",
                "sacramento",
                "--transform",
                id,
                "--input-zip",
                &prep_zip,
                "--output-zip",
                &out_zip,
                "--embed-captures",
                "--offline",
                "--json",
            ],
            &sac_env,
        );
        assert_eq!(t.code, 0, "{id}: {}\n{}", t.stdout, t.stderr);
        let tdoc = t.json();
        assert_eq!(tdoc["script"]["transform"], json!(id));
        assert_eq!(tdoc["script"]["data_group"], json!("Property Improvement"));
        assert_eq!(tdoc["script"]["path"], json!(format!("states/CA/Sacramento/transforms/{id}/handler.js")));
        assert_eq!(root_label(&scratch.path(&out_zip)), "Property Improvement");
        let out_files = entries(&scratch.path(&out_zip));
        let imp: Value = serde_json::from_slice(&out_files["data/property_improvement.json"]).unwrap();
        assert_eq!(imp["improvement_type"], json!(expected_type));
        let v = scratch.run(&["validate", &out_zip, "--output-csv", "-"]);
        assert_eq!(v.code, 0, "{id}: {}\n{}", v.stdout, v.stderr);
    }
}

#[test]
fn manifest_prepare_and_transform_use_pinned_offline_cache_with_exact_commit_provenance() {
    let scratch = Scratch::new();
    scratch.lexicon_source_document();
    let conf = pinal_fixture(&scratch);
    // Add a list-mode county alongside AZ/Pinal so one pinned archive exercises list, fetch, and transform
    write_file(
        &conf,
        "states/CA/San_Diego/manifest.yaml",
        "\
version: 1
sources:
  permits: {mode: list, host: permits.example.org}
datasets:
  permits: {sources: [permits]}
transforms:
  improvement: {dataset: permits}
publications:
  Property Improvement: [improvement]
",
    );
    write_file(
        &conf,
        "states/CA/San_Diego/sources/permits/prepare/handler.js",
        r#"export async function list() { return [{ request_identifier: 'P-1' }]; }
export async function fetch({ input, tools }) {
  await tools.capture.save('permit', await tools.http.get(input.url));
}
"#,
    );
    write_file(&conf, "states/CA/San_Diego/transforms/improvement/handler.js", "export async function handler() {}\n");

    let github = mock_github(FIRST, conf.clone());
    let home = scratch.path("home");
    let site = serve(|_| json_reply(r#"{"parcel":"100-01-001","tax":999}"#));
    std::fs::write(
        scratch.path("row.json"),
        json!({"request_identifier":"100-01-001","url":format!("{}/p", site.url)}).to_string(),
    )
    .unwrap();

    // Online run with exact 40-hex commit pin populates cache once
    let online_env = [
        ("HOME", home.to_str().unwrap()),
        ("ELEPHANT_CLI_CONFIGURATIONS", ""),
        ("ELEPHANT_CLI_CONFIGURATIONS_REF", FIRST),
        ("ELEPHANT_OFFLINE", "0"),
        ("ELEPHANT_GITHUB_URL", github.url.as_str()),
    ];
    let listed_online = scratch.run_with(
        &[
            "--json",
            "prepare",
            "list",
            "--state",
            "CA",
            "--county",
            "San Diego",
            "--source",
            "permits",
            "--from",
            "2026-01-01",
            "--to",
            "2026-01-01",
            "--output-jsonl",
            "rows-online.jsonl",
        ],
        &online_env,
    );
    assert_eq!(listed_online.code, 0, "{}\n{}", listed_online.stdout, listed_online.stderr);
    assert_eq!(listed_online.json()["script"]["commit"], json!(FIRST));
    assert_eq!(listed_online.json()["script"]["repository"], json!(REPO));
    let before = github.requests().len();
    assert_eq!(before, 1, "exact 40-hex pin downloads archive once without querying commits/main");

    // Subsequent offline runs (ELEPHANT_OFFLINE=1 for prepare, --offline CLI flag for transform) hit zero GitHub calls
    let offline_env = [
        ("HOME", home.to_str().unwrap()),
        ("ELEPHANT_CLI_CONFIGURATIONS", ""),
        ("ELEPHANT_CLI_CONFIGURATIONS_REF", FIRST),
        ("ELEPHANT_OFFLINE", "1"),
        ("ELEPHANT_GITHUB_URL", github.url.as_str()),
    ];
    let listed_offline = scratch.run_with(
        &[
            "prepare",
            "list",
            "--state",
            "CA",
            "--county",
            "San Diego",
            "--source",
            "permits",
            "--from",
            "2026-01-01",
            "--to",
            "2026-01-01",
            "--output-jsonl",
            "rows-offline.jsonl",
            "--json",
        ],
        &offline_env,
    );
    assert_eq!(listed_offline.code, 0, "{}\n{}", listed_offline.stdout, listed_offline.stderr);
    assert_eq!(listed_offline.json()["script"]["commit"], json!(FIRST));

    let fetched_offline = scratch.run_with(
        &[
            "--json",
            "prepare",
            "fetch",
            "--state",
            "AZ",
            "--county",
            "Pinal",
            "--source",
            "assessor",
            "--input",
            "row.json",
            "--output-zip",
            "prepared.zip",
        ],
        &offline_env,
    );
    assert_eq!(fetched_offline.code, 0, "{}\n{}", fetched_offline.stdout, fetched_offline.stderr);
    assert_eq!(fetched_offline.json()["script"]["commit"], json!(FIRST));

    // Transform with CLI --offline (both global and trailing), even when ELEPHANT_OFFLINE=0
    for args in [
        vec![
            "--offline",
            "--json",
            "transform",
            "--state",
            "AZ",
            "--county",
            "Pinal",
            "--transform",
            "property",
            "--input-zip",
            "prepared.zip",
            "--output-zip",
            "county-global.zip",
            "--embed-captures",
        ],
        vec![
            "transform",
            "--state",
            "AZ",
            "--county",
            "Pinal",
            "--transform",
            "property",
            "--input-zip",
            "prepared.zip",
            "--output-zip",
            "county-trailing.zip",
            "--embed-captures",
            "--offline",
            "--json",
        ],
    ] {
        let tf = scratch.run_with(&args, &online_env);
        assert_eq!(tf.code, 0, "{args:?}\n{}\n{}", tf.stdout, tf.stderr);
        let doc = tf.json();
        assert_eq!(doc["script"]["commit"], json!(FIRST));
        assert_eq!(doc["script"]["repository"], json!(REPO));
        assert_eq!(doc["script"]["transform"], json!("property"));
        assert_eq!(doc["script"]["data_group"], json!("County"));
    }
    assert_eq!(github.requests().len(), before, "offline pinned prepare and transform must not hit GitHub");

    // Text mode with pinned remote commit prints short 7-char commit in Script line
    let tf_text = scratch.run_with(
        &[
            "transform",
            "--state",
            "AZ",
            "--county",
            "Pinal",
            "--transform",
            "property",
            "--input-zip",
            "prepared.zip",
            "--output-zip",
            "county-text.zip",
            "--embed-captures",
            "--offline",
        ],
        &online_env,
    );
    assert_eq!(tf_text.code, 0, "{}\n{}", tf_text.stdout, tf_text.stderr);
    assert!(tf_text.stdout.contains(&format!("({REPO} {})", &FIRST[..7])), "{}", tf_text.stdout);

    // Exact pin to uncached SECOND offline refuses to fall back to cached FIRST
    let uncached_env = [
        ("HOME", home.to_str().unwrap()),
        ("ELEPHANT_CLI_CONFIGURATIONS", ""),
        ("ELEPHANT_CLI_CONFIGURATIONS_REF", SECOND),
        ("ELEPHANT_OFFLINE", "1"),
        ("ELEPHANT_GITHUB_URL", github.url.as_str()),
    ];
    for args in [
        vec![
            "--json",
            "prepare",
            "list",
            "--state",
            "CA",
            "--county",
            "San Diego",
            "--source",
            "permits",
            "--from",
            "2026-01-01",
            "--to",
            "2026-01-01",
            "--output-jsonl",
            "nope.jsonl",
        ],
        vec![
            "--json",
            "prepare",
            "fetch",
            "--state",
            "AZ",
            "--county",
            "Pinal",
            "--source",
            "assessor",
            "--input",
            "row.json",
            "--output-zip",
            "nope.zip",
        ],
        vec![
            "--json",
            "transform",
            "--state",
            "AZ",
            "--county",
            "Pinal",
            "--transform",
            "property",
            "--input-zip",
            "prepared.zip",
            "--output-zip",
            "nope-tf.zip",
            "--offline",
        ],
    ] {
        let ran = scratch.run_with(&args, &uncached_env);
        assert_eq!(ran.code, 2, "{args:?}\n{}\n{}", ran.stdout, ran.stderr);
        assert!(ran.stderr.contains(SECOND) && ran.stderr.contains("refusing to fall back"), "{args:?}: {}", ran.stderr);
        assert!(ran.json()["error"].is_string(), "{args:?}: {}", ran.stdout);
    }

    // Setting both ELEPHANT_CLI_CONFIGURATIONS and ELEPHANT_CLI_CONFIGURATIONS_REF exits 2
    let conflict_env = [("ELEPHANT_CLI_CONFIGURATIONS", conf.to_str().unwrap()), ("ELEPHANT_CLI_CONFIGURATIONS_REF", FIRST)];
    let conflict = scratch.run_with(
        &[
            "--json",
            "transform",
            "--state",
            "AZ",
            "--county",
            "Pinal",
            "--transform",
            "property",
            "--input-zip",
            "prepared.zip",
            "--output-zip",
            "conflict.zip",
            "--offline",
        ],
        &conflict_env,
    );
    assert_eq!(conflict.code, 2, "{}\n{}", conflict.stdout, conflict.stderr);
    assert!(
        conflict.stderr.contains("ELEPHANT_CLI_CONFIGURATIONS") && conflict.stderr.contains("ELEPHANT_CLI_CONFIGURATIONS_REF"),
        "{}",
        conflict.stderr
    );
}

#[test]
fn rejects_invalid_mixed_flags_unknown_or_malformed_ids_without_fallback() {
    let scratch = Scratch::new();
    let conf = pinal_fixture(&scratch);
    // Add a legacy-only county (FL/Osceola) in the same tree to verify zero cross-fallback
    write_file(
        &conf,
        "states/FL/Osceola/County/search.property-appraiser.org/prepare/handler.js",
        "export async function list() { return [{ request_identifier: 'LEG-1' }]; }\n",
    );
    write_file(
        &conf,
        "states/FL/Osceola/County/search.property-appraiser.org/transform/handler.js",
        "export async function handler() {}\n",
    );
    std::fs::write(scratch.path("row.json"), r#"{"request_identifier":"1"}"#).unwrap();
    zip_of(&[("captures.json", r#"{"version":2,"captures":[]}"#)], &scratch.path("prep.zip"));
    zip_of(&[("handler.js", "export async function handler() {}")], &scratch.path("handler.zip"));
    let env = [("ELEPHANT_CLI_CONFIGURATIONS", conf.to_str().unwrap())];

    // Malformed logical source IDs (empty, whitespace, traversal, uppercase, legacy hostname without --data-group)
    for bad_id in ["", "   ", "../assessor", "Assessor", "assessor.example.org"] {
        let ran = scratch.run_with(
            &[
                "--json",
                "prepare",
                "fetch",
                "--state",
                "AZ",
                "--county",
                "Pinal",
                "--source",
                bad_id,
                "--input",
                "row.json",
                "--output-zip",
                "out.zip",
            ],
            &env,
        );
        assert_eq!(ran.code, 2, "bad source {bad_id:?}: {}\n{}", ran.stdout, ran.stderr);
        assert!(ran.stderr.contains("invalid source id"), "bad source {bad_id:?}: {}", ran.stderr);
        assert!(ran.json()["error"].is_string());
    }

    // Malformed logical transform IDs
    for bad_id in ["", "   ", "../property", "Property", "property.js"] {
        let ran = scratch.run_with(
            &[
                "--json",
                "transform",
                "--state",
                "AZ",
                "--county",
                "Pinal",
                "--transform",
                bad_id,
                "--input-zip",
                "prep.zip",
                "--output-zip",
                "out.zip",
                "--offline",
            ],
            &env,
        );
        assert_eq!(ran.code, 2, "bad transform {bad_id:?}: {}\n{}", ran.stdout, ran.stderr);
        assert!(ran.stderr.contains("invalid transform id"), "bad transform {bad_id:?}: {}", ran.stderr);
        assert!(ran.json()["error"].is_string());
    }

    // Empty state / county rejected cleanly on manifest prepare and transform
    for (flag, args) in [
        (
            "--state",
            vec![
                "--json",
                "prepare",
                "fetch",
                "--state",
                "  ",
                "--county",
                "Pinal",
                "--source",
                "assessor",
                "--input",
                "row.json",
                "--output-zip",
                "out.zip",
            ],
        ),
        (
            "--county",
            vec![
                "--json",
                "transform",
                "--state",
                "AZ",
                "--county",
                "",
                "--transform",
                "property",
                "--input-zip",
                "prep.zip",
                "--output-zip",
                "out.zip",
                "--offline",
            ],
        ),
    ] {
        let ran = scratch.run_with(&args, &env);
        assert_eq!(ran.code, 2, "{args:?}: {}", ran.stderr);
        assert!(ran.stderr.contains(flag), "{args:?}: {}", ran.stderr);
    }

    // Unknown syntactically valid source / transform IDs list available IDs without falling back
    let unknown_src = scratch.run_with(
        &[
            "--json",
            "prepare",
            "fetch",
            "--state",
            "AZ",
            "--county",
            "Pinal",
            "--source",
            "unknown_src",
            "--input",
            "row.json",
            "--output-zip",
            "out.zip",
        ],
        &env,
    );
    assert_eq!(unknown_src.code, 2, "{}", unknown_src.stderr);
    assert!(
        unknown_src.stderr.contains("has no source \"unknown_src\"") && unknown_src.stderr.contains("assessor"),
        "{}",
        unknown_src.stderr
    );

    let unknown_tf = scratch.run_with(
        &[
            "--json",
            "transform",
            "--state",
            "AZ",
            "--county",
            "Pinal",
            "--transform",
            "unknown_tf",
            "--input-zip",
            "prep.zip",
            "--output-zip",
            "out.zip",
            "--offline",
        ],
        &env,
    );
    assert_eq!(unknown_tf.code, 2, "{}", unknown_tf.stderr);
    assert!(
        unknown_tf.stderr.contains("has no transform \"unknown_tf\"")
            && unknown_tf.stderr.contains("property")
            && unknown_tf.stderr.contains("taxes"),
        "{}",
        unknown_tf.stderr
    );

    // No cross-fallback: manifest selector on legacy-only county fails; legacy 4-flag on manifest-only county fails
    let manifest_on_legacy = scratch.run_with(
        &[
            "--json",
            "prepare",
            "list",
            "--state",
            "FL",
            "--county",
            "Osceola",
            "--source",
            "assessor",
            "--from",
            "2026-01-01",
            "--to",
            "2026-01-01",
            "--output-jsonl",
            "rows.jsonl",
        ],
        &env,
    );
    assert_eq!(manifest_on_legacy.code, 2, "{}", manifest_on_legacy.stderr);
    assert!(manifest_on_legacy.stderr.contains("has no manifest.yaml"), "{}", manifest_on_legacy.stderr);

    let legacy_on_manifest = scratch.run_with(
        &[
            "--json",
            "prepare",
            "fetch",
            "--state",
            "AZ",
            "--county",
            "Pinal",
            "--data-group",
            "County",
            "--source",
            "assessor",
            "--input",
            "row.json",
            "--output-zip",
            "out.zip",
        ],
        &env,
    );
    assert_eq!(legacy_on_manifest.code, 2, "{}", legacy_on_manifest.stderr);
    assert!(legacy_on_manifest.stderr.contains("has no state \"AZ\""), "{}", legacy_on_manifest.stderr);

    let legacy_tf_on_manifest = scratch.run_with(
        &[
            "--json",
            "transform",
            "--state",
            "AZ",
            "--county",
            "Pinal",
            "--data-group",
            "County",
            "--source",
            "assessor.example.org",
            "--input-zip",
            "prep.zip",
            "--output-zip",
            "out.zip",
            "--offline",
        ],
        &env,
    );
    assert_eq!(legacy_tf_on_manifest.code, 2, "{}", legacy_tf_on_manifest.stderr);
    assert!(legacy_tf_on_manifest.stderr.contains("has no state \"AZ\""), "{}", legacy_tf_on_manifest.stderr);

    // Invalid mixed / incomplete flag combinations on prepare and transform
    let invalid_invocations: &[&[&str]] = &[
        // prepare missing required partner flags or mixing --prepare-zip
        &["--json", "prepare", "--state", "AZ", "--county", "Pinal", "--source", "assessor"],
        &["--json", "prepare", "fetch", "--state", "AZ", "--county", "Pinal", "--input", "row.json", "--output-zip", "o.zip"],
        &["--json", "prepare", "fetch", "--source", "assessor", "--input", "row.json", "--output-zip", "o.zip"],
        &[
            "--json",
            "prepare",
            "fetch",
            "--prepare-zip",
            "handler.zip",
            "--state",
            "AZ",
            "--county",
            "Pinal",
            "--source",
            "assessor",
            "--input",
            "row.json",
            "--output-zip",
            "o.zip",
        ],
        // transform mixing --transform with --data-group / --source / --transform-zip / --transform-version
        &[
            "--json",
            "transform",
            "--state",
            "AZ",
            "--county",
            "Pinal",
            "--transform",
            "property",
            "--data-group",
            "County",
            "--input-zip",
            "prep.zip",
            "--output-zip",
            "o.zip",
        ],
        &[
            "--json",
            "transform",
            "--state",
            "AZ",
            "--county",
            "Pinal",
            "--transform",
            "property",
            "--source",
            "assessor",
            "--input-zip",
            "prep.zip",
            "--output-zip",
            "o.zip",
        ],
        &[
            "--json",
            "transform",
            "--state",
            "AZ",
            "--county",
            "Pinal",
            "--transform",
            "property",
            "--transform-zip",
            "handler.zip",
            "--input-zip",
            "prep.zip",
            "--output-zip",
            "o.zip",
        ],
        &[
            "--json",
            "transform",
            "--state",
            "AZ",
            "--county",
            "Pinal",
            "--transform",
            "property",
            "--transform-version",
            "2",
            "--input-zip",
            "prep.zip",
            "--output-zip",
            "o.zip",
        ],
        // transform incomplete selector combinations & multi-archive rejection
        &["--json", "transform", "--transform", "property", "--input-zip", "prep.zip", "--output-zip", "o.zip"],
        &["--json", "transform", "--state", "AZ", "--county", "Pinal", "--input-zip", "prep.zip", "--output-zip", "o.zip"],
        &[
            "--json",
            "transform",
            "--state",
            "FL",
            "--county",
            "Osceola",
            "--data-group",
            "County",
            "--input-zip",
            "prep.zip",
            "--output-zip",
            "o.zip",
        ],
        &[
            "--json",
            "transform",
            "--state",
            "FL",
            "--county",
            "Osceola",
            "--source",
            "search.property-appraiser.org",
            "--input-zip",
            "prep.zip",
            "--output-zip",
            "o.zip",
        ],
        &[
            "--json",
            "transform",
            "--state",
            "AZ",
            "--county",
            "Pinal",
            "--transform",
            "property",
            "--input-zip",
            "prep.zip",
            "--input-zip",
            "prep.zip",
            "--output-zip",
            "o.zip",
        ],
    ];
    for args in invalid_invocations {
        let ran = scratch.run_with(args, &env);
        assert_eq!(ran.code, 2, "{args:?} must exit 2:\n{}\n{}", ran.stdout, ran.stderr);
        assert!(ran.json()["error"].is_string(), "{args:?} must emit JSON error: {}", ran.stdout);
    }
    assert!(!scratch.path("o.zip").exists());
}

#[test]
fn preserves_mixed_county_legacy_paths_and_manifest_failure_provenance() {
    let scratch = Scratch::new();
    scratch.lexicon_source_document();
    let conf = scratch.path("mixed-conf");

    // One county with BOTH legacy 4-flag scripts and v1 manifest handlers
    write_file(
        &conf,
        "states/FL/Osceola/County/search.property-appraiser.org/prepare/handler.js",
        "export async function list() { return [{ request_identifier: 'LEGACY-ROW' }]; }\n",
    );
    write_file(
        &conf,
        "states/FL/Osceola/County/search.property-appraiser.org/transform/handler.js",
        r#"export async function handler({ writeJson, writeRelationship }) {
  await writeJson('property', { parcel_identifier: 'LEGACY-P', property_type: 'SingleFamily', property_legal_description_text: null });
  await writeJson('source_http_request', { method: 'GET', url: 'https://search.property-appraiser.org/p/1' });
  await writeRelationship({ type: 'property_has_source_http_request', name: 'rel_req', from: 'property', to: 'source_http_request' });
}
"#,
    );
    write_file(
        &conf,
        "states/FL/Osceola/manifest.yaml",
        "\
version: 1
sources:
  assessor: {mode: list, host: search.property-appraiser.org}
datasets:
  parcels: {sources: [assessor]}
transforms:
  property: {dataset: parcels}
publications:
  County: [property]
",
    );
    write_file(
        &conf,
        "states/FL/Osceola/sources/assessor/prepare/handler.js",
        r#"export async function list({ params }) {
  if (params.fail) throw new Error('boom from manifest list');
  return [{ request_identifier: 'MANIFEST-ROW' }];
}
export async function fetch({ input, params, tools }) {
  if (params.sleepMs) {
    await new Promise((resolve) => setTimeout(resolve, params.sleepMs));
  }
  await tools.capture.save('page', await tools.http.get(input.url));
}
"#,
    );
    write_file(
        &conf,
        "states/FL/Osceola/transforms/property/handler.js",
        r#"export async function handler({ writeJson, writeRelationship }) {
  await writeJson('property', { parcel_identifier: 'MANIFEST-P', property_type: 'SingleFamily', property_legal_description_text: null });
  await writeJson('source_http_request', { method: 'GET', url: 'https://search.property-appraiser.org/p/2' });
  await writeRelationship({ type: 'property_has_source_http_request', name: 'rel_req', from: 'property', to: 'source_http_request' });
}
"#,
    );
    let env = [("ELEPHANT_CLI_CONFIGURATIONS", conf.to_str().unwrap())];

    // Legacy 4-flag prepare list stays unchanged
    let legacy_list = scratch.run_with(
        &[
            "--json",
            "prepare",
            "list",
            "--state",
            "FL",
            "--county",
            "Osceola",
            "--data-group",
            "County",
            "--source",
            "search.property-appraiser.org",
            "--from",
            "2026-01-01",
            "--to",
            "2026-01-01",
            "--output-jsonl",
            "legacy-rows.jsonl",
        ],
        &env,
    );
    assert_eq!(legacy_list.code, 0, "{}\n{}", legacy_list.stdout, legacy_list.stderr);
    assert_eq!(
        legacy_list.json()["script"]["path"],
        json!("states/FL/Osceola/County/search.property-appraiser.org/prepare/handler.js")
    );
    assert!(scratch.text("legacy-rows.jsonl").contains("LEGACY-ROW"));

    // Manifest 3-flag prepare list selects manifest handler in the same county
    let manifest_list = scratch.run_with(
        &[
            "--json",
            "prepare",
            "list",
            "--state",
            "FL",
            "--county",
            "Osceola",
            "--source",
            "assessor",
            "--from",
            "2026-01-01",
            "--to",
            "2026-01-01",
            "--output-jsonl",
            "manifest-rows.jsonl",
        ],
        &env,
    );
    assert_eq!(manifest_list.code, 0, "{}\n{}", manifest_list.stdout, manifest_list.stderr);
    assert_eq!(manifest_list.json()["script"]["path"], json!("states/FL/Osceola/sources/assessor/prepare/handler.js"));
    assert!(scratch.text("manifest-rows.jsonl").contains("MANIFEST-ROW"));

    // Legacy positional archive prepare path stays unchanged
    let site = serve(|request: &Request| match request.path.as_str() {
        "/legacy" => ok("<html><body>ok</body></html>"),
        "/rate" => Reply { status: 429, headers: vec![("Retry-After".into(), "7".into())], body: b"slow down".to_vec() },
        _ => status(404),
    });
    zip_of(
        &[("source_http_request.json", &json!({"method":"GET","url":format!("{}/legacy", site.url)}).to_string())],
        &scratch.path("req.zip"),
    );
    let legacy_pos = scratch.run(&["--json", "prepare", "req.zip", "--output-zip", "legacy-prep.zip"]);
    assert_eq!(legacy_pos.code, 0, "{}\n{}", legacy_pos.stdout, legacy_pos.stderr);
    assert_eq!(legacy_pos.json()["command"], json!("prepare"));

    // Legacy 4-flag transform and manifest transform stay isolated in the same county
    zip_of(&[("captures.json", r#"{"version":2,"captures":[]}"#)], &scratch.path("empty-prep.zip"));
    let legacy_tf = scratch.run_with(
        &[
            "--json",
            "transform",
            "--state",
            "FL",
            "--county",
            "Osceola",
            "--data-group",
            "County",
            "--source",
            "search.property-appraiser.org",
            "--input-zip",
            "empty-prep.zip",
            "--output-zip",
            "legacy-out.zip",
            "--offline",
        ],
        &env,
    );
    assert_eq!(legacy_tf.code, 0, "{}\n{}", legacy_tf.stdout, legacy_tf.stderr);
    assert_eq!(
        serde_json::from_slice::<Value>(&entries(&scratch.path("legacy-out.zip"))["data/property.json"]).unwrap()
            ["parcel_identifier"],
        json!("LEGACY-P")
    );

    let manifest_tf = scratch.run_with(
        &[
            "--json",
            "transform",
            "--state",
            "FL",
            "--county",
            "Osceola",
            "--transform",
            "property",
            "--input-zip",
            "empty-prep.zip",
            "--output-zip",
            "manifest-out.zip",
            "--offline",
        ],
        &env,
    );
    assert_eq!(manifest_tf.code, 0, "{}\n{}", manifest_tf.stdout, manifest_tf.stderr);
    assert_eq!(
        serde_json::from_slice::<Value>(&entries(&scratch.path("manifest-out.zip"))["data/property.json"]).unwrap()
            ["parcel_identifier"],
        json!("MANIFEST-P")
    );

    // Manifest failure reports preserve error_kind (workflow_failed, rate_limited, timeout) and script provenance
    std::fs::write(scratch.path("fail-params.json"), r#"{"fail":true}"#).unwrap();
    let failed = scratch.run_with(
        &[
            "--json",
            "prepare",
            "list",
            "--state",
            "FL",
            "--county",
            "Osceola",
            "--source",
            "assessor",
            "--from",
            "2026-01-01",
            "--to",
            "2026-01-01",
            "--params",
            "fail-params.json",
            "--output-jsonl",
            "fail.jsonl",
        ],
        &env,
    );
    assert_eq!(failed.code, 2, "{}", failed.stdout);
    let fdoc = failed.json();
    assert_eq!(fdoc["error_kind"], json!("workflow_failed"));
    assert_eq!(fdoc["script"]["source"], json!("assessor"));
    assert_eq!(fdoc["script"]["commit"], Value::Null);

    std::fs::write(scratch.path("rate-row.json"), json!({"url": format!("{}/rate", site.url)}).to_string()).unwrap();
    let rated = scratch.run_with(
        &[
            "--json",
            "prepare",
            "fetch",
            "--state",
            "FL",
            "--county",
            "Osceola",
            "--source",
            "assessor",
            "--input",
            "rate-row.json",
            "--output-zip",
            "rate.zip",
        ],
        &env,
    );
    assert_eq!(rated.code, 2, "{}", rated.stdout);
    let rdoc = rated.json();
    assert_eq!(rdoc["error_kind"], json!("rate_limited"));
    assert_eq!(rdoc["retry_after_seconds"], json!(7));
    assert_eq!(rdoc["script"]["source"], json!("assessor"));

    std::fs::write(scratch.path("sleep-params.json"), r#"{"sleepMs":5000}"#).unwrap();
    let timed = scratch.run_with(
        &[
            "--json",
            "prepare",
            "fetch",
            "--state",
            "FL",
            "--county",
            "Osceola",
            "--source",
            "assessor",
            "--input",
            "rate-row.json",
            "--params",
            "sleep-params.json",
            "--timeout-ms",
            "100",
            "--output-zip",
            "timed.zip",
        ],
        &env,
    );
    assert_eq!(timed.code, 2, "{}", timed.stdout);
    let tdoc = timed.json();
    assert_eq!(tdoc["error_kind"], json!("timeout"));
    assert_eq!(tdoc["script"]["source"], json!("assessor"));
}
