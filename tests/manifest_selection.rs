//! Source and transform selection for county manifest v1 counties.
//! Exercises real `elephant-cli` invocations for `prepare list`, `prepare fetch`,
//! and `transform` against self-contained fixtures and temporary pinned caches.

mod support;

use serde_json::{json, Value};
use support::browser::endpoint;
use support::http::{ok, serve, status, Reply, Request};
use support::{entries, mock_github, pack, write_file, zip_of, Scratch, FIRST, REPO};

fn args(line: &str) -> Vec<&str> {
    line.split(' ').collect()
}

fn json_reply(body: &str) -> Reply {
    Reply { status: 200, headers: vec![("Content-Type".into(), "application/json".into())], body: body.as_bytes().to_vec() }
}

fn root_label(zip_path: &std::path::Path) -> String {
    entries(zip_path)
        .iter()
        .filter(|(name, _)| name.starts_with("data/bafk") && name.ends_with(".json"))
        .find_map(|(_, bytes)| serde_json::from_slice::<Value>(bytes).ok()?.get("label")?.as_str().map(str::to_string))
        .expect("data-group root missing in transformed ZIP")
}

fn pinal_fixture(scratch: &Scratch) -> std::path::PathBuf {
    scratch.copy("manifest-configurations/states/AZ/Pinal", "pinal-conf/states/AZ/Pinal");
    let root = scratch.path("pinal-conf");
    write_file(
        &root,
        "states/AZ/Pinal/sources/assessor/prepare/handler.js",
        r#"export async function fetch({ input, tools }) {
  const response = await tools.http.get(input.url);
  if (response.status !== 200) throw new Error(`HTTP ${response.status}`);
  await tools.capture.save('parcel-detail', response);
}
"#,
    );
    write_file(
        &root,
        "states/AZ/Pinal/transforms/property/handler.js",
        r#"export async function handler({ input, map, writeJson, writeRelationship }) {
  const parcel = map('parcel-detail', ['parcel'], { entity: 'property', field: 'parcel_identifier' });
  await writeJson('property', { parcel_identifier: parcel, property_type: 'SingleFamily', property_legal_description_text: null });
  await writeJson('source_http_request', input.captures.captures[0].request);
  await writeRelationship({ type: 'property_has_source_http_request', name: 'rel_req', from: 'property', to: 'source_http_request' });
}
"#,
    );
    write_file(
        &root,
        "states/AZ/Pinal/transforms/taxes/handler.js",
        r#"export async function handler({ input, map, writeJson, writeRelationship }) {
  const parcel = map('parcel-detail', ['parcel'], { entity: 'property', field: 'parcel_identifier' });
  const amount = map('parcel-detail', ['tax'], { entity: 'tax', field: 'property_building_amount' });
  await writeJson('property', { parcel_identifier: parcel, property_type: 'SingleFamily', property_legal_description_text: null });
  await writeJson('tax', {
    tax_year: 2025, property_building_amount: amount, monthly_tax_amount: null,
    period_start_date: '2025-01-01', period_end_date: '2025-12-31',
  });
  await writeJson('file', {});
  await writeJson('source_http_request', input.captures.captures[0].request);
  await writeRelationship({ type: 'property_has_tax', name: 'rel_tax', from: 'property', to: 'tax' });
  await writeRelationship({ type: 'property_has_file', name: 'rel_pfile', from: 'property', to: 'file' });
  await writeRelationship({ type: 'tax_has_file', name: 'rel_tfile', from: 'tax', to: 'file' });
  await writeRelationship({ type: 'property_has_source_http_request', name: 'rel_req', from: 'property', to: 'source_http_request' });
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
            status(404)
        }
    });
    let row = json!({ "request_identifier": "100-01-001", "url": format!("{}/parcel/100-01-001", site.url) });
    std::fs::write(scratch.path("row.json"), row.to_string()).unwrap();
    let env = [("ELEPHANT_CLI_CONFIGURATIONS", conf.to_str().unwrap())];

    // Trailing --json
    let ran = scratch.run_with(
        &args("prepare fetch --state az --county pinal --source assessor --input row.json --output-zip prepared.zip --json"),
        &env,
    );
    assert_eq!(ran.code, 0, "{}\n{}", ran.stdout, ran.stderr);
    let report = ran.json();
    assert_eq!(report["command"], json!("prepare"));
    assert_eq!(report["operation"], json!("fetch"));
    assert_eq!(report["input"], json!("row.json"));
    assert_eq!(report["output_zip"], json!("prepared.zip"));
    assert_eq!(
        (
            &report["script"]["state"],
            &report["script"]["county"],
            &report["script"]["source"],
            &report["script"]["mode"],
            &report["script"]["host"],
            &report["script"]["step"],
            &report["script"]["path"],
            &report["script"]["repository"],
            &report["script"]["commit"],
        ),
        (
            &json!("AZ"),
            &json!("Pinal"),
            &json!("assessor"),
            &json!("direct"),
            &json!("assessor.example.org"),
            &json!("prepare"),
            &json!("states/AZ/Pinal/sources/assessor/prepare/handler.js"),
            &json!(conf.to_str().unwrap()),
            &Value::Null,
        )
    );
    assert_eq!(report["script"]["sha256"].as_str().map(str::len), Some(64));

    let files = entries(&scratch.path("prepared.zip"));
    let manifest: Value = serde_json::from_slice(&files["captures.json"]).unwrap();
    assert_eq!(manifest["request_identifier"], json!("100-01-001"));
    assert_eq!(manifest["captures"][0]["name"], json!("parcel-detail"));
    assert!(files.contains_key("source_http_request.json"));

    // Text mode preserves report format and Script line
    let text = scratch.run_with(
        &args("prepare fetch --state AZ --county Pinal --source assessor --input row.json --output-zip text.zip"),
        &env,
    );
    assert_eq!(text.code, 0, "{}\n{}", text.stdout, text.stderr);
    assert!(text.stdout.contains("Prepared ZIP: text.zip\n"), "{}", text.stdout);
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
  if (tools.page) { await tools.capture.html('browser-detail'); return; }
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
    portal_total: 2, listed_count: 2, truncated: false, gaps: [],
  };
}
export async function fetch({ input, tools }) { await tools.capture.save('permit-detail', await tools.http.get(input.url)); }
"#,
    );
    write_file(
        &root,
        "states/CA/San_Diego/sources/bulk_src/prepare/handler.js",
        r#"export async function list() { throw new Error('bulk list must never execute'); }
export async function fetch({ input, tools }) { await tools.capture.save('bulk-file', await tools.http.get(input.url)); }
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

    // prepare list succeeds on list-mode source (including spaced county name) and preserves rows, coverage, params, provenance
    let mut list_args =
        args("--json prepare list --state ca --source list_src --from 2026-01-01 --to 2026-01-31 --params params.json --timeout-ms 30000 --output-jsonl rows.jsonl");
    list_args.extend(["--county", "san diego"]);
    let listed = scratch.run_with(&list_args, &env);
    assert_eq!(listed.code, 0, "{}\n{}", listed.stdout, listed.stderr);
    let report = listed.json();
    assert_eq!(
        (
            &report["command"],
            &report["operation"],
            &report["count"],
            &report["portal_total"],
            &report["listed_count"],
            &report["truncated"],
            &report["gaps"]
        ),
        (&json!("prepare"), &json!("list"), &json!(2), &json!(2), &json!(2), &json!(false), &json!([]))
    );
    assert_eq!(
        (
            &report["script"]["source"],
            &report["script"]["mode"],
            &report["script"]["host"],
            &report["script"]["path"],
            &report["script"]["commit"]
        ),
        (
            &json!("list_src"),
            &json!("list"),
            &json!("list.example.org"),
            &json!("states/CA/San_Diego/sources/list_src/prepare/handler.js"),
            &Value::Null
        )
    );
    let rows: Vec<Value> = scratch.text("rows.jsonl").lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    assert_eq!(
        rows,
        vec![
            json!({"request_identifier":"PERMIT-001","permit_no":"PERMIT-001","window":"2026-01-01..2026-01-31","extra":"v42"}),
            json!({"request_identifier":"PERMIT-002","permit_no":"PERMIT-002","window":"2026-01-01..2026-01-31","extra":"v42"}),
        ]
    );

    // prepare list rejects direct and bulk sources before executing handler and without writing output
    for (source, mode) in [("direct_src", "direct"), ("bulk_src", "bulk")] {
        let out = format!("{source}-rows.jsonl");
        let cmd = format!("prepare list --state CA --county San_Diego --source {source} --from 2026-01-01 --to 2026-01-31 --output-jsonl {out} --json");
        let denied = scratch.run_with(&args(&cmd), &env);
        assert_eq!(denied.code, 2, "{source}: {}\n{}", denied.stdout, denied.stderr);
        assert!(!scratch.path(&out).exists(), "{source} must not create output_jsonl");
        assert!(!denied.stderr.contains("must never execute"), "handler must not execute for {source}: {}", denied.stderr);
        let doc = denied.json();
        assert_eq!(
            (&doc["command"], &doc["operation"], &doc["script"]["source"], &doc["script"]["mode"]),
            (&json!("prepare"), &json!("list"), &json!(source), &json!(mode))
        );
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
        let cmd = format!("prepare fetch --state CA --county San_Diego --source {source} --input {input_name} --params params.json --timeout-ms 30000 --output-zip {output_name} --json");
        let fetched = scratch.run_with(&args(&cmd), &env);
        assert_eq!(fetched.code, 0, "{source}: {}\n{}", fetched.stdout, fetched.stderr);
        let doc = fetched.json();
        assert_eq!((&doc["script"]["source"], &doc["script"]["mode"]), (&json!(source), &json!(expected_mode)));
        let files = entries(&scratch.path(&output_name));
        let captures: Value = serde_json::from_slice(&files["captures.json"]).unwrap();
        assert_eq!(captures["captures"][0]["name"], json!(capture_name));
        if source == "direct_src" {
            let path = captures["captures"][0]["path"].as_str().unwrap();
            assert_eq!(serde_json::from_slice::<Value>(&files[path]).unwrap()["path"], json!("/direct_src?tag=v42"));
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
    std::fs::write(scratch.path("browser-row.json"), r#"{"request_identifier":"B-1"}"#).unwrap();
    let cmd = format!("--json prepare fetch --state CA --county San_Diego --source direct_src --input browser-row.json --cdp-url {ws_url} --target-id tab-1 --timeout-ms 5000 --output-zip browser.zip");
    let browser_run = scratch.run_with(&args(&cmd), &env);
    assert_eq!(browser_run.code, 0, "{}\n{}", browser_run.stdout, browser_run.stderr);
    assert_eq!(entries(&scratch.path("browser.zip"))["captures/browser-detail.html"], b"<main>parcel</main>");
    assert!(calls.join().unwrap().iter().any(|c| c["method"] == "Target.attachToTarget"));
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
            status(404)
        }
    });
    std::fs::write(
        scratch.path("pinal-row.json"),
        json!({"request_identifier":"100-01-001","url":format!("{}/parcel/100-01-001", site.url)}).to_string(),
    )
    .unwrap();
    let pinal_env = [("ELEPHANT_CLI_CONFIGURATIONS", pinal.to_str().unwrap())];
    let fetched = scratch.run_with(
        &args("prepare fetch --state AZ --county Pinal --source assessor --input pinal-row.json --output-zip pinal-prepared.zip --json"),
        &pinal_env,
    );
    assert_eq!(fetched.code, 0, "{}\n{}", fetched.stdout, fetched.stderr);
    assert_eq!(site.requests().len(), 1, "shared source fetched once");

    // Global --json, manifest transform `property` -> County
    let county_tf = scratch.run_with(
        &args("--json transform --state az --county pinal --transform property --input-zip pinal-prepared.zip --output-zip pinal-county.zip --embed-captures --offline"),
        &pinal_env,
    );
    assert_eq!(county_tf.code, 0, "{}\n{}", county_tf.stdout, county_tf.stderr);
    let cdoc = county_tf.json();
    assert_eq!(
        (
            &cdoc["command"],
            &cdoc["mode"],
            &cdoc["script"]["state"],
            &cdoc["script"]["county"],
            &cdoc["script"]["transform"],
            &cdoc["script"]["dataset"],
            &cdoc["script"]["data_group"],
            &cdoc["script"]["step"],
            &cdoc["script"]["path"],
            &cdoc["script"]["commit"],
        ),
        (
            &json!("transform"),
            &json!("handler"),
            &json!("AZ"),
            &json!("Pinal"),
            &json!("property"),
            &json!("parcels"),
            &json!("County"),
            &json!("transform"),
            &json!("states/AZ/Pinal/transforms/property/handler.js"),
            &Value::Null,
        )
    );
    assert_eq!(cdoc["script"]["sha256"].as_str().map(str::len), Some(64));
    assert_eq!(root_label(&scratch.path("pinal-county.zip")), "County");
    let cfiles = entries(&scratch.path("pinal-county.zip"));
    assert!(cfiles.keys().any(|k| k.ends_with(".tar.gz")), "embedded capture archive missing");
    assert!(cfiles.keys().any(|k| k.contains("work_ledger_")), "work ledger missing");
    let cval = scratch.run(&args("validate pinal-county.zip --output-csv -"));
    assert_eq!(cval.code, 0, "{}\n{}", cval.stdout, cval.stderr);

    // Trailing --json, manifest transform `taxes` -> Tax (same prepared ZIP, no extra fetch)
    let tax_tf = scratch.run_with(
        &args("transform --state AZ --county Pinal --transform taxes --input-zip pinal-prepared.zip --output-zip pinal-tax.zip --embed-captures --offline --json"),
        &pinal_env,
    );
    assert_eq!(tax_tf.code, 0, "{}\n{}", tax_tf.stdout, tax_tf.stderr);
    let tdoc = tax_tf.json();
    assert_eq!(
        (&tdoc["script"]["transform"], &tdoc["script"]["data_group"], &tdoc["script"]["path"], &tdoc["script"]["commit"]),
        (&json!("taxes"), &json!("Tax"), &json!("states/AZ/Pinal/transforms/taxes/handler.js"), &Value::Null)
    );
    assert_eq!(root_label(&scratch.path("pinal-tax.zip")), "Tax");
    let tval = scratch.run(&args("validate pinal-tax.zip --output-csv -"));
    assert_eq!(tval.code, 0, "{}\n{}", tval.stdout, tval.stderr);
    assert_eq!(site.requests().len(), 1, "transform must never trigger extra source fetches");

    // Part B: Independent permit parsers (CA/Sacramento) -> single spaced publication "Property Improvement"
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
        _ => status(404),
    });
    for (src, path, id_val, (p_key, t_key, d_key), contractor) in [
        ("permits_services1", "/s1/P-100", "P-100", ("apn", "kind", "done"), "GeneralContractor"),
        ("permits_services5", "/s5/P-200", "P-200", ("parcel_id", "work", "completed"), "Specialist"),
    ] {
        write_file(
            &sac,
            &format!("states/CA/Sacramento/sources/{src}/prepare/handler.js"),
            &format!(
                r#"export async function list() {{ return [{{ request_identifier: "{id_val}", url: "{}{path}" }}]; }}
export async function fetch({{ input, tools }}) {{ await tools.capture.save("permit", await tools.http.get(input.url)); }}
"#,
                permit_site.url
            ),
        );
        write_file(
            &sac,
            &format!("states/CA/Sacramento/transforms/{src}/handler.js"),
            &format!(
                r#"export async function handler({{ input, map, writeJson, writeRelationship }}) {{
  const pid = map('permit', ['{p_key}'], {{ entity: 'property', field: 'parcel_identifier' }});
  const kind = map('permit', ['{t_key}'], {{ entity: 'property_improvement', field: 'improvement_type' }});
  const done = map('permit', ['{d_key}'], {{ entity: 'property_improvement', field: 'completion_date' }});
  await writeJson('property', {{ parcel_identifier: pid, property_type: 'SingleFamily', property_legal_description_text: null }});
  await writeJson('property_improvement', {{ improvement_type: kind, improvement_status: 'Completed', completion_date: done, contractor_type: '{contractor}' }});
  await writeJson('source_http_request', input.captures.captures[0].request);
  await writeRelationship({{ type: 'property_has_property_improvement', name: 'rel_imp', from: 'property', to: 'property_improvement' }});
  await writeRelationship({{ type: 'property_has_source_http_request', name: 'rel_req', from: 'property', to: 'source_http_request' }});
}}
"#
            ),
        );
    }
    let sac_env = [("ELEPHANT_CLI_CONFIGURATIONS", sac.to_str().unwrap())];
    for (id, expected_type) in [("permits_services1", "Roofing"), ("permits_services5", "Solar")] {
        let l = scratch.run_with(
            &args(&format!("prepare list --state CA --county Sacramento --source {id} --from 2026-01-01 --to 2026-01-31 --output-jsonl {id}-rows.jsonl --json")),
            &sac_env,
        );
        assert_eq!(l.code, 0, "{id}: {}\n{}", l.stdout, l.stderr);
        std::fs::write(
            scratch.path(&format!("{id}-row.json")),
            scratch.text(&format!("{id}-rows.jsonl")).lines().next().unwrap(),
        )
        .unwrap();

        let f = scratch.run_with(
            &args(&format!("prepare fetch --state CA --county Sacramento --source {id} --input {id}-row.json --output-zip {id}-prep.zip --json")),
            &sac_env,
        );
        assert_eq!(f.code, 0, "{id}: {}\n{}", f.stdout, f.stderr);

        let t = scratch.run_with(
            &args(&format!("transform --state ca --county sacramento --transform {id} --input-zip {id}-prep.zip --output-zip {id}-out.zip --embed-captures --offline --json")),
            &sac_env,
        );
        assert_eq!(t.code, 0, "{id}: {}\n{}", t.stdout, t.stderr);
        let tdoc = t.json();
        assert_eq!(
            (&tdoc["script"]["transform"], &tdoc["script"]["data_group"], &tdoc["script"]["path"]),
            (&json!(id), &json!("Property Improvement"), &json!(format!("states/CA/Sacramento/transforms/{id}/handler.js")))
        );
        assert_eq!(root_label(&scratch.path(&format!("{id}-out.zip"))), "Property Improvement");
        let imp: Value =
            serde_json::from_slice(&entries(&scratch.path(&format!("{id}-out.zip")))["data/property_improvement.json"]).unwrap();
        assert_eq!(imp["improvement_type"], json!(expected_type));
        let v = scratch.run(&args(&format!("validate {id}-out.zip --output-csv -")));
        assert_eq!(v.code, 0, "{id}: {}\n{}", v.stdout, v.stderr);
    }
}

#[test]
fn manifest_prepare_and_transform_use_pinned_offline_cache_with_exact_commit_provenance() {
    let scratch = Scratch::new();
    scratch.lexicon_source_document();
    let conf = pinal_fixture(&scratch);
    scratch.copy("manifest-configurations/states/CA/San_Diego", "pinal-conf/states/CA/San_Diego");

    let github = mock_github(FIRST, conf);
    let home = scratch.path("home");
    let site = serve(|_| json_reply(r#"{"parcel":"100-01-001","tax":999}"#));
    std::fs::write(
        scratch.path("row.json"),
        json!({"request_identifier":"100-01-001","url":format!("{}/p", site.url)}).to_string(),
    )
    .unwrap();

    let pinned = |reference, offline| {
        [
            ("HOME", home.to_str().unwrap()),
            ("ELEPHANT_CLI_CONFIGURATIONS", ""),
            ("ELEPHANT_CLI_CONFIGURATIONS_REF", reference),
            ("ELEPHANT_OFFLINE", offline),
            ("ELEPHANT_GITHUB_URL", github.url.as_str()),
        ]
    };

    // Online exact 40-hex commit pin populates cache once
    let listed_online = scratch.run_with(
        &args("--json prepare list --state CA --county San_Diego --source permits_a --from 2026-01-01 --to 2026-01-01 --output-jsonl rows-online.jsonl"),
        &pinned(FIRST, "0"),
    );
    assert_eq!(listed_online.code, 0, "{}\n{}", listed_online.stdout, listed_online.stderr);
    assert_eq!(
        (&listed_online.json()["script"]["commit"], &listed_online.json()["script"]["repository"]),
        (&json!(FIRST), &json!(REPO))
    );
    let before = github.requests().len();
    assert_eq!(before, 1, "exact 40-hex pin downloads archive once without querying commits/main");

    // Subsequent offline prepare fetch and CLI --offline transform hit zero GitHub calls
    let fetched_offline = scratch.run_with(
        &args("--json prepare fetch --state AZ --county Pinal --source assessor --input row.json --output-zip prepared.zip"),
        &pinned(FIRST, "1"),
    );
    assert_eq!(fetched_offline.code, 0, "{}\n{}", fetched_offline.stdout, fetched_offline.stderr);
    assert_eq!(fetched_offline.json()["script"]["commit"], json!(FIRST));

    let tf = scratch.run_with(
        &args("transform --state AZ --county Pinal --transform property --input-zip prepared.zip --output-zip county-offline.zip --embed-captures --offline --json"),
        &pinned(FIRST, "0"),
    );
    assert_eq!(tf.code, 0, "{}\n{}", tf.stdout, tf.stderr);
    let doc = tf.json();
    assert_eq!(
        (&doc["script"]["commit"], &doc["script"]["repository"], &doc["script"]["transform"], &doc["script"]["data_group"]),
        (&json!(FIRST), &json!(REPO), &json!("property"), &json!("County"))
    );
    assert_eq!(github.requests().len(), before, "offline pinned prepare and transform must not hit GitHub");

    // Text mode with pinned remote commit prints short 7-char commit in Script line
    let tf_text = scratch.run_with(
        &args("transform --state AZ --county Pinal --transform property --input-zip prepared.zip --output-zip county-text.zip --embed-captures --offline"),
        &pinned(FIRST, "0"),
    );
    assert_eq!(tf_text.code, 0, "{}\n{}", tf_text.stdout, tf_text.stderr);
    assert!(tf_text.stdout.contains(&format!("({REPO} {})", &FIRST[..7])), "{}", tf_text.stdout);
}

#[test]
fn rejects_invalid_mixed_flags_unknown_or_malformed_ids_without_fallback() {
    let scratch = Scratch::new();
    let conf = pinal_fixture(&scratch);
    write_file(
        &conf,
        "states/FL/Osceola/County/search.property-appraiser.org/prepare/handler.js",
        "export async function list() { return [{ request_identifier: 'LEG-1' }]; }\n",
    );
    std::fs::write(scratch.path("row.json"), r#"{"request_identifier":"1"}"#).unwrap();
    zip_of(&[("captures.json", r#"{"version":2,"captures":[]}"#)], &scratch.path("prep.zip"));
    zip_of(&[("handler.js", "export async function handler() {}")], &scratch.path("handler.zip"));
    let env = [("ELEPHANT_CLI_CONFIGURATIONS", conf.to_str().unwrap())];

    // Malformed logical source IDs (including legacy hostname without --data-group)
    for bad_id in ["", "   ", "../assessor", "Assessor", "assessor.example.org"] {
        let mut cmd = args("--json prepare fetch --state AZ --county Pinal --input row.json --output-zip out.zip");
        cmd.extend(["--source", bad_id]);
        let ran = scratch.run_with(&cmd, &env);
        assert_eq!(ran.code, 2, "bad source {bad_id:?}: {}\n{}", ran.stdout, ran.stderr);
        assert!(ran.stderr.contains("invalid source id"), "bad source {bad_id:?}: {}", ran.stderr);
        assert!(ran.json()["error"].is_string());
    }

    // Malformed logical transform IDs
    for bad_id in ["", "   ", "../property", "Property", "property.js"] {
        let mut cmd = args("--json transform --state AZ --county Pinal --input-zip prep.zip --output-zip out.zip --offline");
        cmd.extend(["--transform", bad_id]);
        let ran = scratch.run_with(&cmd, &env);
        assert_eq!(ran.code, 2, "bad transform {bad_id:?}: {}\n{}", ran.stdout, ran.stderr);
        assert!(ran.stderr.contains("invalid transform id"), "bad transform {bad_id:?}: {}", ran.stderr);
        assert!(ran.json()["error"].is_string());
    }

    // Empty state / county rejected cleanly on manifest prepare and transform
    let mut blank_state = args("--json prepare fetch --county Pinal --source assessor --input row.json --output-zip out.zip");
    blank_state.extend(["--state", "  "]);
    let mut blank_county =
        args("--json transform --state AZ --transform property --input-zip prep.zip --output-zip out.zip --offline");
    blank_county.extend(["--county", ""]);
    for (flag, cmd) in [("--state", blank_state), ("--county", blank_county)] {
        let ran = scratch.run_with(&cmd, &env);
        assert_eq!(ran.code, 2, "{cmd:?}: {}", ran.stderr);
        assert!(ran.stderr.contains(flag), "{cmd:?}: {}", ran.stderr);
    }

    // Unknown syntactically valid IDs list available IDs; cross-fallback between manifest and legacy is refused
    for (cmd, expected) in [
        (
            "--json prepare fetch --state AZ --county Pinal --source unknown_src --input row.json --output-zip out.zip",
            "has no source \"unknown_src\"; it has: assessor",
        ),
        (
            "--json transform --state AZ --county Pinal --transform unknown_tf --input-zip prep.zip --output-zip out.zip --offline",
            "has no transform \"unknown_tf\"; it has: property, taxes",
        ),
        (
            "--json prepare list --state FL --county Osceola --source assessor --from 2026-01-01 --to 2026-01-01 --output-jsonl rows.jsonl",
            "has no manifest.yaml",
        ),
        (
            "--json prepare fetch --state AZ --county Pinal --data-group County --source assessor --input row.json --output-zip out.zip",
            "has no state \"AZ\"",
        ),
        (
            "--json transform --state AZ --county Pinal --data-group County --source assessor.example.org --input-zip prep.zip --output-zip out.zip --offline",
            "has no state \"AZ\"",
        ),
    ] {
        let ran = scratch.run_with(&args(cmd), &env);
        assert_eq!(ran.code, 2, "{cmd}: {}", ran.stderr);
        assert!(ran.stderr.contains(expected), "{cmd}: {}", ran.stderr);
    }

    // Invalid mixed / incomplete flag combinations and multi-archive rejection
    for cmd in [
        "--json prepare --state AZ --county Pinal --source assessor",
        "--json prepare fetch --state AZ --county Pinal --input row.json --output-zip o.zip",
        "--json prepare fetch --source assessor --input row.json --output-zip o.zip",
        "--json prepare fetch --prepare-zip handler.zip --state AZ --county Pinal --source assessor --input row.json --output-zip o.zip",
        "--json transform --state AZ --county Pinal --transform property --data-group County --input-zip prep.zip --output-zip o.zip",
        "--json transform --state AZ --county Pinal --transform property --source assessor --input-zip prep.zip --output-zip o.zip",
        "--json transform --state AZ --county Pinal --transform property --transform-zip handler.zip --input-zip prep.zip --output-zip o.zip",
        "--json transform --state AZ --county Pinal --transform property --transform-version 2 --input-zip prep.zip --output-zip o.zip",
        "--json transform --transform property --input-zip prep.zip --output-zip o.zip",
        "--json transform --state AZ --county Pinal --input-zip prep.zip --output-zip o.zip",
        "--json transform --state FL --county Osceola --data-group County --input-zip prep.zip --output-zip o.zip",
        "--json transform --state FL --county Osceola --source search.property-appraiser.org --input-zip prep.zip --output-zip o.zip",
        "--json transform --state AZ --county Pinal --transform property --input-zip prep.zip --input-zip prep.zip --output-zip o.zip",
    ] {
        let ran = scratch.run_with(&args(cmd), &env);
        assert_eq!(ran.code, 2, "{cmd} must exit 2:\n{}\n{}", ran.stdout, ran.stderr);
        assert!(ran.json()["error"].is_string(), "{cmd} must emit JSON error: {}", ran.stdout);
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

    // Legacy 4-flag and manifest 3-flag prepare list select their respective handlers
    let legacy_list = scratch.run_with(
        &args("--json prepare list --state FL --county Osceola --data-group County --source search.property-appraiser.org --from 2026-01-01 --to 2026-01-01 --output-jsonl legacy-rows.jsonl"),
        &env,
    );
    assert_eq!(legacy_list.code, 0, "{}\n{}", legacy_list.stdout, legacy_list.stderr);
    assert_eq!(
        legacy_list.json()["script"]["path"],
        json!("states/FL/Osceola/County/search.property-appraiser.org/prepare/handler.js")
    );
    assert!(scratch.text("legacy-rows.jsonl").contains("LEGACY-ROW"));

    let manifest_list = scratch.run_with(
        &args("--json prepare list --state FL --county Osceola --source assessor --from 2026-01-01 --to 2026-01-01 --output-jsonl manifest-rows.jsonl"),
        &env,
    );
    assert_eq!(manifest_list.code, 0, "{}\n{}", manifest_list.stdout, manifest_list.stderr);
    assert_eq!(manifest_list.json()["script"]["path"], json!("states/FL/Osceola/sources/assessor/prepare/handler.js"));
    assert!(scratch.text("manifest-rows.jsonl").contains("MANIFEST-ROW"));

    // Legacy 4-flag and manifest transform stay isolated in the same county
    zip_of(&[("captures.json", r#"{"version":2,"captures":[]}"#)], &scratch.path("empty-prep.zip"));
    for (cmd, out, expected_pid) in [
        ("--json transform --state FL --county Osceola --data-group County --source search.property-appraiser.org --input-zip empty-prep.zip --output-zip legacy-out.zip --offline", "legacy-out.zip", "LEGACY-P"),
        ("--json transform --state FL --county Osceola --transform property --input-zip empty-prep.zip --output-zip manifest-out.zip --offline", "manifest-out.zip", "MANIFEST-P"),
    ] {
        let ran = scratch.run_with(&args(cmd), &env);
        assert_eq!(ran.code, 0, "{cmd}\n{}\n{}", ran.stdout, ran.stderr);
        assert_eq!(
            serde_json::from_slice::<Value>(&entries(&scratch.path(out))["data/property.json"]).unwrap()["parcel_identifier"],
            json!(expected_pid)
        );
    }

    // Manifest failure reports preserve error_kind and script provenance
    std::fs::write(scratch.path("fail-params.json"), r#"{"fail":true}"#).unwrap();
    let failed = scratch.run_with(
        &args("--json prepare list --state FL --county Osceola --source assessor --from 2026-01-01 --to 2026-01-01 --params fail-params.json --output-jsonl fail.jsonl"),
        &env,
    );
    assert_eq!(failed.code, 2, "{}", failed.stdout);
    let fdoc = failed.json();
    assert_eq!(
        (&fdoc["error_kind"], &fdoc["script"]["source"], &fdoc["script"]["commit"]),
        (&json!("workflow_failed"), &json!("assessor"), &Value::Null)
    );
}

fn assert_rejected(scratch: &Scratch, env: &[(&str, &str)], cmd: &str, forbidden_output: &str) {
    let ran = scratch.run_with(&args(cmd), env);
    assert_eq!(ran.code, 2, "{cmd} must exit 2:\n{}\n{}", ran.stdout, ran.stderr);
    assert!(!ran.stderr.is_empty(), "{cmd} must report error on stderr");
    if cmd.contains("--json") {
        assert!(ran.json()["error"].is_string(), "{cmd} must emit JSON error: {}", ran.stdout);
    } else {
        assert!(ran.stdout.is_empty(), "{cmd} must not write stdout on error: {}", ran.stdout);
    }
    assert!(!scratch.path(forbidden_output).exists(), "{cmd} must not write {forbidden_output}");
}

#[test]
fn prepare_rejects_package_mixed_with_partial_county_selectors() {
    let scratch = Scratch::new();
    let conf = pinal_fixture(&scratch);
    let env = [("ELEPHANT_CLI_CONFIGURATIONS", conf.to_str().unwrap())];
    let site = serve(|_| json_reply(r#"{"from":"wrong-handler"}"#));
    zip_of(
        &[(
            "handler.js",
            r#"export async function list() { return [{ request_identifier: 'wrong-handler' }]; }
export async function fetch({ input, tools }) {
  await tools.capture.save('wrong-handler', await tools.http.get(input.url));
}
"#,
        )],
        &scratch.path("legacy.zip"),
    );
    std::fs::write(scratch.path("row.json"), json!({"request_identifier":"1","url":format!("{}/p", site.url)}).to_string())
        .unwrap();

    // Sanity check: standalone --prepare-zip genuinely executes on both list and fetch
    let ok_list = scratch.run_with(
        &args("--json prepare list --prepare-zip legacy.zip --from 2026-01-01 --to 2026-01-02 --output-jsonl ok.jsonl"),
        &env,
    );
    assert_eq!(ok_list.code, 0, "{}\n{}", ok_list.stdout, ok_list.stderr);
    assert!(scratch.text("ok.jsonl").contains("wrong-handler"));
    let ok_fetch =
        scratch.run_with(&args("--json prepare fetch --prepare-zip legacy.zip --input row.json --output-zip ok.zip"), &env);
    assert_eq!(ok_fetch.code, 0, "{}\n{}", ok_fetch.stdout, ok_fetch.stderr);
    assert!(entries(&scratch.path("ok.zip")).contains_key("captures/wrong-handler.json"));
    assert_eq!(site.requests().len(), 1);

    let list_base = "prepare list --from 2026-01-01 --to 2026-01-02 --output-jsonl bad.jsonl";
    let fetch_base = "prepare fetch --input row.json --output-zip bad.zip";
    let combinations = [
        "--json {base} --prepare-zip legacy.zip --county Pinal --source assessor",
        "--json {base} --prepare-zip legacy.zip --county Pinal --source assessor --data-group County",
        "--json {base} --county Pinal --source assessor --prepare-zip legacy.zip",
        "{base} --prepare-zip legacy.zip --county Pinal --json",
        "--json {base} --prepare-zip legacy.zip --source assessor",
        "--json {base} --prepare-zip legacy.zip --data-group County",
        "{base} --prepare-zip legacy.zip --county Pinal --source assessor",
        "--json {base} --county Pinal --source assessor --data-group County",
        "--json {base} --county Pinal",
        "--json {base} --data-group County",
    ];
    for pattern in combinations {
        assert_rejected(&scratch, &env, &pattern.replace("{base}", list_base), "bad.jsonl");
        assert_rejected(&scratch, &env, &pattern.replace("{base}", fetch_base), "bad.zip");
    }
    assert_eq!(site.requests().len(), 1, "rejected prepare fetch must never execute handler");
}

#[test]
fn transform_rejects_package_or_version_mixed_with_partial_county_selectors() {
    let scratch = Scratch::new();
    scratch.lexicon_source_document();
    let conf = pinal_fixture(&scratch);
    let env = [("ELEPHANT_CLI_CONFIGURATIONS", conf.to_str().unwrap())];
    pack("transform/seed/input", &scratch.path("seed.zip"));
    zip_of(&[("captures.json", r#"{"version":2,"captures":[]}"#)], &scratch.path("prepared.zip"));
    zip_of(
        &[(
            "handler.js",
            r#"export async function handler({ writeJson, writeRelationship }) {
  await writeJson('property', { parcel_identifier: 'wrong-handler', property_type: 'SingleFamily', property_legal_description_text: null });
  await writeJson('source_http_request', { method: 'GET', url: 'https://wrong.example.org/p/1' });
  await writeRelationship({ type: 'property_has_source_http_request', name: 'rel_req', from: 'property', to: 'source_http_request' });
}
"#,
        )],
        &scratch.path("package.zip"),
    );

    // Sanity checks: legitimate package (+ --transform-version 2 + --data-group) and seed mode execute cleanly
    let ok_pkg = scratch.run_with(
        &args("--json transform --transform-zip package.zip --transform-version 2 --data-group County --input-zip prepared.zip --output-zip ok.zip --offline"),
        &env,
    );
    assert_eq!(ok_pkg.code, 0, "{}\n{}", ok_pkg.stdout, ok_pkg.stderr);
    assert_eq!(root_label(&scratch.path("ok.zip")), "County");

    let ok_seed = scratch.run_with(&args("--json transform --input-zip seed.zip --output-zip ok-seed.zip --offline"), &env);
    assert_eq!((ok_seed.code, &ok_seed.json()["mode"]), (0, &json!("seed")), "{}\n{}", ok_seed.stdout, ok_seed.stderr);

    let cases = [
        "--json transform --transform-zip package.zip --county Pinal --input-zip prepared.zip --output-zip bad.zip --offline",
        "--json transform --county Pinal --transform-zip package.zip --input-zip prepared.zip --output-zip bad.zip --offline",
        "--json transform --transform-zip package.zip --county Pinal --source app1.pinal.gov --data-group Tax --input-zip prepared.zip --output-zip bad.zip --offline",
        "--json transform --county Pinal --source app1.pinal.gov --data-group Tax --transform-zip package.zip --input-zip prepared.zip --output-zip bad.zip --offline",
        "--json transform --transform-zip package.zip --source app1.pinal.gov --data-group Tax --input-zip prepared.zip --output-zip bad.zip --offline",
        "--json transform --transform-zip package.zip --transform property --input-zip prepared.zip --output-zip bad.zip --offline",
        "--json transform --transform-zip package.zip --transform-version 2 --county Pinal --input-zip prepared.zip --output-zip bad.zip --offline",
        "--json transform --transform-zip package.zip --transform-version 2 --source app1.pinal.gov --data-group Tax --input-zip prepared.zip --output-zip bad.zip --offline",
        "--json transform --transform-version 2 --county Pinal --input-zip prepared.zip --output-zip bad.zip --offline",
        "--json transform --transform-version 2 --source app1.pinal.gov --data-group Tax --input-zip prepared.zip --output-zip bad.zip --offline",
        "--json transform --state AZ --county Pinal --source app1.pinal.gov --transform property --input-zip prepared.zip --output-zip bad.zip --offline",
        "--json transform --state AZ --county Pinal --data-group Tax --transform property --input-zip prepared.zip --output-zip bad.zip --offline",
        "transform --transform-zip package.zip --county Pinal --input-zip prepared.zip --output-zip bad.zip --offline --json",
        "transform --transform-zip package.zip --county Pinal --input-zip prepared.zip --output-zip bad.zip --offline",
        "--json transform --county Pinal --input-zip seed.zip --output-zip bad.zip --offline",
        "--json transform --county Pinal --source app1.pinal.gov --data-group Tax --input-zip seed.zip --output-zip bad.zip --offline",
        "--json transform --source app1.pinal.gov --data-group Tax --input-zip seed.zip --output-zip bad.zip --offline",
    ];
    for cmd in cases {
        assert_rejected(&scratch, &env, cmd, "bad.zip");
    }
}
