//! Offline dataset assembly (`prepare assemble`) for county manifest v1 datasets with `assemble`.
//! Exercises real `elephant-cli` binary invocations against self-contained fixtures and
//! stages assembled archives directly into `transform --embed-captures --offline` and `validate`.

mod support;

use serde_json::{json, Value};
use std::io::Write;
use std::path::Path;
use support::{entries, write_file, zip_bytes, Scratch};

fn args(line: &str) -> Vec<&str> {
    line.split(' ').collect()
}

fn prepared_zip(to: &Path, request_identifier: Option<&str>, source_url: &str, captures: &[(&str, &str, &str, Value, &[u8])]) {
    let listed: Vec<Value> = captures
        .iter()
        .map(|(name, path, kind, request, _)| {
            json!({
                "name": name,
                "path": path,
                "type": kind,
                "request": request,
            })
        })
        .collect();
    let manifest = json!({
        "version": 2,
        "request_identifier": request_identifier,
        "sourceUrl": source_url,
        "captures": listed,
    });
    let manifest_bytes = serde_json::to_vec_pretty(&manifest).unwrap();
    let mut files: Vec<(&str, &[u8])> = vec![("captures.json", &manifest_bytes)];
    let first_req = captures.first().map(|(_, _, _, req, _)| serde_json::to_vec_pretty(req).unwrap());
    if let Some(req_bytes) = &first_req {
        if captures.len() == 1 {
            files.push(("source_http_request.json", req_bytes));
        }
    }
    for (_, path, _, _, bytes) in captures {
        files.push((path, bytes));
    }
    zip_bytes(&files, to);
}

#[test]
fn assembles_multi_source_records_with_colliding_names_preserves_leading_zeros_and_feeds_transform_offline() {
    let scratch = Scratch::new();
    scratch.lexicon_source_document();

    let conf = scratch.path("conf");
    write_file(
        &conf,
        "states/FL/Synthetic/manifest.yaml",
        "\
version: 1
sources:
  assessor: {mode: direct, host: assessor.example.org}
  tax_bill: {mode: direct, host: tax.example.org}
datasets:
  parcel_bundle: {sources: [assessor, tax_bill], assemble: merge_bundle}
transforms:
  county_record: {dataset: parcel_bundle}
publications:
  County: [county_record]
",
    );
    write_file(&conf, "states/FL/Synthetic/sources/assessor/prepare/handler.js", "export async function fetch() {}\n");
    write_file(&conf, "states/FL/Synthetic/sources/tax_bill/prepare/handler.js", "export async function fetch() {}\n");
    write_file(
        &conf,
        "states/FL/Synthetic/assemblers/merge_bundle/handler.js",
        r#"export async function assemble({ dataset, sources, emit, tools }) {
  if (dataset.state !== 'FL' || dataset.county !== 'Synthetic' || dataset.id !== 'parcel_bundle') {
    throw new Error('unexpected dataset metadata');
  }
  const byKey = new Map();
  for (const input of sources.assessor) {
    byKey.set(input.key, { assessor: input });
  }
  for (const input of sources.tax_bill) {
    const entry = byKey.get(input.key);
    if (!entry) continue;
    entry.tax = input;
  }
  for (const [key, pair] of Array.from(byKey.entries()).sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0))) {
    if (!pair.tax) continue;
    const assessorCap = pair.assessor.captures[0];
    const taxCap = pair.tax.captures[0];
    const parsed = JSON.parse(tools.readText(assessorCap));
    await emit({
      record_key: key,
      parcel: { parcel_identifier: parsed.parcel_id },
      captures: [
        { from: assessorCap },
        { from: taxCap },
      ],
    });
  }
}
"#,
    );
    write_file(
        &conf,
        "states/FL/Synthetic/transforms/county_record/handler.js",
        r#"export async function handler({ input, map, readCaptureBytes, writeJson, writeRelationship }) {
  const pid = map('assessor--detail', ['parcel_id'], { entity: 'property', field: 'parcel_identifier' });
  const pdf = readCaptureBytes('tax_bill--detail');
  if (pdf.subarray(0, 5).toString() !== '%PDF-') {
    throw new Error('expected raw PDF bytes in tax_bill--detail');
  }
  await writeJson('property', {
    parcel_identifier: pid,
    property_type: 'SingleFamily',
    property_legal_description_text: null,
  });
}
"#,
    );

    let pdf_bytes: &[u8] = include_bytes!("../examples/ocr/input/captures/document.pdf");
    let req_a1 = json!({ "method": "GET", "url": "https://assessor.example.org/p/0000060030R" });
    let req_b1 = json!({ "method": "GET", "url": "https://tax.example.org/bill/0000060030R" });
    let req_a2 = json!({ "method": "GET", "url": "https://assessor.example.org/p/unsafe" });
    let req_b2 = json!({ "method": "GET", "url": "https://tax.example.org/bill/unsafe" });

    // Both sources save colliding capture name "detail" and colliding path "captures/detail.*"
    prepared_zip(
        &scratch.path("in-a1.zip"),
        Some("0000060030R"),
        "https://assessor.example.org/p/0000060030R",
        &[("detail", "captures/detail.json", "json", req_a1.clone(), br#"{"parcel_id":"0000060030R"}"#)],
    );
    prepared_zip(
        &scratch.path("in-b1.zip"),
        Some("0000060030R"),
        "https://tax.example.org/bill/0000060030R",
        &[("detail", "captures/detail.pdf", "pdf", req_b1.clone(), pdf_bytes)],
    );
    // Record key with path traversal / separator characters must never be interpolated into filenames
    let weird_key = "../00/a:b";
    prepared_zip(
        &scratch.path("in-a2.zip"),
        Some(weird_key),
        "https://assessor.example.org/p/unsafe",
        &[("detail", "captures/detail.json", "json", req_a2.clone(), br#"{"parcel_id":"../00/a:b"}"#)],
    );
    prepared_zip(
        &scratch.path("in-b2.zip"),
        Some(weird_key),
        "https://tax.example.org/bill/unsafe",
        &[("detail", "captures/detail.pdf", "pdf", req_b2.clone(), pdf_bytes)],
    );

    let inputs_doc = json!({
        "version": 1,
        "inputs": [
            { "source_id": "assessor", "key": "0000060030R", "archive": "in-a1.zip", "ref": "s3://bucket/assessor/0000060030R.zip" },
            { "source_id": "tax_bill", "key": "0000060030R", "archive": "in-b1.zip", "ref": "s3://bucket/tax/0000060030R.zip" },
            { "source_id": "assessor", "key": weird_key, "archive": "in-a2.zip" },
            { "source_id": "tax_bill", "key": weird_key, "archive": "in-b2.zip" }
        ]
    });
    std::fs::write(scratch.path("inputs.json"), serde_json::to_vec_pretty(&inputs_doc).unwrap()).unwrap();

    let env = [("ELEPHANT_CLI_CONFIGURATIONS", conf.to_str().unwrap())];
    let ran = scratch.run_with(
        &args("prepare assemble --state fl --county synthetic --dataset parcel_bundle --inputs inputs.json --output out --offline --json"),
        &env,
    );
    assert_eq!(ran.code, 0, "stdout:\n{}\nstderr:\n{}", ran.stdout, ran.stderr);

    let report = ran.json();
    assert_eq!(report["command"], json!("prepare"));
    assert_eq!(report["operation"], json!("assemble"));
    assert_eq!(
        report["input"],
        json!({
            "state": "FL",
            "county": "Synthetic",
            "dataset": "parcel_bundle",
            "inputs": "inputs.json",
        })
    );
    assert_eq!(report["config_commit"], Value::Null);
    assert_eq!(report["count"], json!(2));
    assert_eq!(report["output_dir"], json!("out"));
    assert_eq!(report["index"], json!("out/index.jsonl"));
    assert_eq!(report["sources"], json!({ "assessor": 2, "tax_bill": 2 }));
    assert_eq!(
        (
            &report["script"]["assembler"],
            &report["script"]["step"],
            &report["script"]["state"],
            &report["script"]["county"],
            &report["script"]["path"],
            &report["script"]["commit"],
        ),
        (
            &json!("merge_bundle"),
            &json!("assemble"),
            &json!("FL"),
            &json!("Synthetic"),
            &json!("states/FL/Synthetic/assemblers/merge_bundle/handler.js"),
            &Value::Null,
        )
    );
    assert_eq!(report["script"]["sha256"].as_str().map(str::len), Some(64));
    // Stdout stays bounded (never lists per-record entries)
    assert!(report.get("records").is_none());

    // Machine-readable streaming index.jsonl
    let index_lines: Vec<Value> =
        scratch.text("out/index.jsonl").lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    assert_eq!(index_lines.len(), 2);

    let rec0 = index_lines.iter().find(|r| r["record_key"] == "0000060030R").expect("leading-zero key preserved");
    let rec_weird = index_lines.iter().find(|r| r["record_key"] == weird_key).expect("weird key preserved");

    // Stable safe relative archive path (never interpolates raw record_key)
    for rec in [rec0, rec_weird] {
        let rel = rec["archive"].as_str().unwrap();
        assert!(rel.starts_with("records/") && rel.ends_with(".zip"), "unexpected archive path: {rel}");
        assert!(!rel.contains(".."), "path traversal must never appear: {rel}");
        assert!(!rel.contains("0000060030R"), "raw key must not be interpolated: {rel}");
        assert_eq!(rec["archive_sha256"].as_str().map(str::len), Some(64));
        assert_eq!(rec["captures"], json!(2));
        assert!(scratch.path(&format!("out/{rel}")).is_file());
    }

    assert_eq!(
        rec0["sources"].as_array().unwrap().iter().map(|s| (&s["source_id"], &s["key"], &s["ref"])).collect::<Vec<_>>(),
        vec![
            (&json!("assessor"), &json!("0000060030R"), &json!("s3://bucket/assessor/0000060030R.zip")),
            (&json!("tax_bill"), &json!("0000060030R"), &json!("s3://bucket/tax/0000060030R.zip")),
        ]
    );

    // Inspect assembled prepared ZIP for 0000060030R
    let rec0_zip = scratch.path(&format!("out/{}", rec0["archive"].as_str().unwrap()));
    let files = entries(&rec0_zip);
    assert_eq!(files["captures/assessor--detail.json"], br#"{"parcel_id":"0000060030R"}"#);
    assert_eq!(files["captures/tax_bill--detail.pdf"], pdf_bytes, "exact binary bytes must be preserved");
    let cap_manifest: Value = serde_json::from_slice(&files["captures.json"]).unwrap();
    assert_eq!(cap_manifest["request_identifier"], json!("0000060030R"));
    assert_eq!(cap_manifest["captures"].as_array().unwrap().len(), 2);
    assert_eq!(cap_manifest["captures"][0]["name"], json!("assessor--detail"));
    assert_eq!(cap_manifest["captures"][0]["request"], req_a1);
    assert_eq!(cap_manifest["captures"][0]["provenance"]["kind"], json!("capture"));
    assert_eq!(cap_manifest["captures"][0]["provenance"]["source_id"], json!("assessor"));
    assert_eq!(cap_manifest["captures"][0]["provenance"]["original_name"], json!("detail"));
    assert_eq!(cap_manifest["captures"][0]["provenance"]["original_path"], json!("captures/detail.json"));
    assert_eq!(cap_manifest["captures"][1]["name"], json!("tax_bill--detail"));
    assert_eq!(cap_manifest["captures"][1]["request"], req_b1);
    assert_eq!(cap_manifest["captures"][1]["provenance"]["source_id"], json!("tax_bill"));
    assert_eq!(cap_manifest["captures"][1]["provenance"]["original_name"], json!("detail"));

    // Determinism: running again into out2 produces byte-identical archives and index
    let ran2 = scratch.run_with(
        &args(
            "prepare assemble --state FL --county Synthetic --dataset parcel_bundle --inputs inputs.json --output out2 --offline",
        ),
        &env,
    );
    assert_eq!(ran2.code, 0, "stdout:\n{}\nstderr:\n{}", ran2.stdout, ran2.stderr);
    assert!(ran2.stdout.contains("Assembled 2 records: out2\n"), "{}", ran2.stdout);
    assert!(ran2.stdout.contains("Script:         states/FL/Synthetic/assemblers/merge_bundle/handler.js"), "{}", ran2.stdout);
    assert_eq!(scratch.text("out/index.jsonl"), scratch.text("out2/index.jsonl"));
    let rec0_zip2 = scratch.path(&format!("out2/{}", rec0["archive"].as_str().unwrap()));
    assert_eq!(std::fs::read(&rec0_zip).unwrap(), std::fs::read(&rec0_zip2).unwrap(), "output ZIP must be byte-deterministic");

    // Stage assembled archive directly into real `transform --embed-captures --offline` + `validate`
    let transformed = scratch.run_with(
        &[
            "transform",
            "--state",
            "FL",
            "--county",
            "Synthetic",
            "--transform",
            "county_record",
            "--input-zip",
            rec0_zip.to_str().unwrap(),
            "--output-zip",
            "county.zip",
            "--embed-captures",
            "--offline",
            "--json",
        ],
        &env,
    );
    assert_eq!(transformed.code, 0, "transform failed:\n{}\n{}", transformed.stdout, transformed.stderr);
    let tf_files = entries(&scratch.path("county.zip"));
    // Both distinct source_documents and both distinct source_http_requests are embedded and linked
    assert!(tf_files.contains_key("data/source_document_assessor_detail.json"));
    assert!(tf_files.contains_key("data/source_document_tax_bill_detail.json"));
    let prop: Value = serde_json::from_slice(&tf_files["data/property.json"]).unwrap();
    assert_eq!(prop["parcel_identifier"], json!("0000060030R"));
    let validated = scratch.run(&args("validate county.zip --output-csv -"));
    assert_eq!(validated.code, 0, "validate failed:\n{}\n{}", validated.stdout, validated.stderr);
}

#[test]
fn rejects_passthrough_dataset_invalid_inputs_missing_or_foreign_sources_duplicates_pins_coercions_and_unsafe_paths() {
    let scratch = Scratch::new();
    let conf = scratch.path("conf");
    write_file(
        &conf,
        "states/AZ/Pinal/manifest.yaml",
        "\
version: 1
sources:
  assessor: {mode: direct, host: assessor.example.org}
  tax_bill: {mode: direct, host: tax.example.org}
datasets:
  passthrough_parcels: {sources: [assessor]}
  merged_parcels: {sources: [assessor, tax_bill], assemble: merge_all}
transforms:
  t_pass: {dataset: passthrough_parcels}
  t_merged: {dataset: merged_parcels}
publications:
  County: [t_pass]
  Tax: [t_merged]
",
    );
    write_file(&conf, "states/AZ/Pinal/sources/assessor/prepare/handler.js", "export async function fetch() {}\n");
    write_file(&conf, "states/AZ/Pinal/sources/tax_bill/prepare/handler.js", "export async function fetch() {}\n");
    write_file(&conf, "states/AZ/Pinal/transforms/t_pass/handler.js", "export async function handler() {}\n");
    write_file(&conf, "states/AZ/Pinal/transforms/t_merged/handler.js", "export async function handler() {}\n");
    write_file(&conf, "states/AZ/Pinal/assemblers/merge_all/handler.js", "export async function assemble() {}\n");

    let req = json!({ "method": "GET", "url": "https://assessor.example.org/p/1" });
    prepared_zip(
        &scratch.path("a.zip"),
        Some("1"),
        "https://assessor.example.org/p/1",
        &[("detail", "captures/detail.json", "json", req.clone(), br#"{"id":"1"}"#)],
    );
    prepared_zip(
        &scratch.path("b.zip"),
        Some("1"),
        "https://tax.example.org/t/1",
        &[("detail", "captures/detail.json", "json", req.clone(), br#"{"id":"1"}"#)],
    );
    prepared_zip(
        &scratch.path("a2.zip"),
        Some("2"),
        "https://assessor.example.org/p/2",
        &[("detail", "captures/detail.json", "json", req.clone(), br#"{"id":"2"}"#)],
    );
    let valid_inputs = json!({
        "version": 1,
        "inputs": [
            { "source_id": "assessor", "key": "1", "archive": "a.zip" },
            { "source_id": "tax_bill", "key": "1", "archive": "b.zip" }
        ]
    });
    std::fs::write(scratch.path("valid.json"), serde_json::to_vec(&valid_inputs).unwrap()).unwrap();
    let env = [("ELEPHANT_CLI_CONFIGURATIONS", conf.to_str().unwrap())];

    // 1. Passthrough dataset, malformed/unknown dataset id, --schema-cache, missing --inputs file -> exit 2
    for (label, cmd, expected) in [
        (
            "passthrough dataset",
            "prepare assemble --state AZ --county Pinal --dataset passthrough_parcels --inputs valid.json --output out --offline --json",
            "no assemble handler",
        ),
        (
            "malformed dataset id",
            "prepare assemble --state AZ --county Pinal --dataset ../evil --inputs valid.json --output out --offline --json",
            "invalid dataset id",
        ),
        (
            "unknown dataset id",
            "prepare assemble --state AZ --county Pinal --dataset missing_ds --inputs valid.json --output out --offline --json",
            "has no dataset",
        ),
        (
            "schema-cache rejected",
            "--schema-cache schemas prepare assemble --state AZ --county Pinal --dataset merged_parcels --inputs valid.json --output out --offline --json",
            "--schema-cache",
        ),
        (
            "unreadable inputs file",
            "prepare assemble --state AZ --county Pinal --dataset merged_parcels --inputs does-not-exist.json --output out --offline --json",
            "Cannot read",
        ),
    ] {
        let ran = scratch.run_with(&args(cmd), &env);
        assert_eq!(ran.code, 2, "{label}: stdout:\n{}\nstderr:\n{}", ran.stdout, ran.stderr);
        let doc = ran.json();
        assert!(
            doc["error"].as_str().unwrap_or_default().contains(expected),
            "{label}: expected {expected:?} in {doc}"
        );
        assert!(!scratch.path("out").exists(), "{label} must not create output dir");
    }

    // 2. Invalid --inputs JSON content -> exit 1 with error_kind: "invalid_input"
    let bad_zip_no_manifest = scratch.path("no-manifest.zip");
    zip_bytes(&[("hello.txt", b"hi")], &bad_zip_no_manifest);
    let bad_zip_unsafe_cap = scratch.path("unsafe-cap.zip");
    zip_bytes(
        &[("captures.json", br#"{"version":2,"captures":[{"name":"x","path":"../escape.txt","type":"txt"}]}"#)],
        &bad_zip_unsafe_cap,
    );

    let cases: Vec<(&str, String, &str)> = vec![
        ("string version", r#"{"version":"1","inputs":[{"source_id":"assessor","key":"1","archive":"a.zip"}]}"#.into(), "expected u64"),
        ("unknown root field", r#"{"version":1,"extra":true,"inputs":[{"source_id":"assessor","key":"1","archive":"a.zip"}]}"#.into(), "unknown field"),
        ("duplicate json key", r#"{"version":1,"inputs":[{"source_id":"assessor","key":"1","archive":"a.zip"}],"inputs":[{"source_id":"tax_bill","key":"1","archive":"b.zip"}]}"#.into(), "duplicate field"),
        ("missing declared source", json!({"version":1,"inputs":[{"source_id":"assessor","key":"1","archive":"a.zip"}]}).to_string(), "missing inputs for declared"),
        ("foreign source", json!({"version":1,"inputs":[{"source_id":"assessor","key":"1","archive":"a.zip"},{"source_id":"tax_bill","key":"1","archive":"b.zip"},{"source_id":"foreign","key":"1","archive":"a2.zip"}]}).to_string(), "not declared"),
        ("duplicate source_id+key", json!({"version":1,"inputs":[{"source_id":"assessor","key":"1","archive":"a.zip"},{"source_id":"assessor","key":"1","archive":"a2.zip"},{"source_id":"tax_bill","key":"1","archive":"b.zip"}]}).to_string(), "duplicate input key"),
        ("duplicate archive for source", json!({"version":1,"inputs":[{"source_id":"assessor","key":"1","archive":"a.zip"},{"source_id":"assessor","key":"2","archive":"a.zip"},{"source_id":"tax_bill","key":"1","archive":"b.zip"}]}).to_string(), "duplicate input archive"),
        ("numeric key coercion", r#"{"version":1,"inputs":[{"source_id":"assessor","key":123,"archive":"a.zip"},{"source_id":"tax_bill","key":"1","archive":"b.zip"}]}"#.into(), "expected a string"),
        ("numeric ref coercion", r#"{"version":1,"inputs":[{"source_id":"assessor","key":"1","archive":"a.zip","ref":99},{"source_id":"tax_bill","key":"1","archive":"b.zip"}]}"#.into(), "expected a string"),
        ("mismatched local config_commit pin", json!({"version":1,"config_commit":"1111111111111111111111111111111111111111","inputs":[{"source_id":"assessor","key":"1","archive":"a.zip"},{"source_id":"tax_bill","key":"1","archive":"b.zip"}]}).to_string(), "local checkout"),
        ("mismatched archive sha256", json!({"version":1,"inputs":[{"source_id":"assessor","key":"1","archive":"a.zip","sha256":"0000000000000000000000000000000000000000000000000000000000000000"},{"source_id":"tax_bill","key":"1","archive":"b.zip"}]}).to_string(), "sha256"),
        ("parent traversal archive path", json!({"version":1,"inputs":[{"source_id":"assessor","key":"1","archive":"../a.zip"},{"source_id":"tax_bill","key":"1","archive":"b.zip"}]}).to_string(), "parent traversal"),
        ("missing captures.json", json!({"version":1,"inputs":[{"source_id":"assessor","key":"1","archive":"no-manifest.zip"},{"source_id":"tax_bill","key":"1","archive":"b.zip"}]}).to_string(), "missing captures.json"),
        ("unsafe capture path in archive", json!({"version":1,"inputs":[{"source_id":"assessor","key":"1","archive":"unsafe-cap.zip"},{"source_id":"tax_bill","key":"1","archive":"b.zip"}]}).to_string(), "invalid path"),
    ];

    for (i, (label, body, expected)) in cases.iter().enumerate() {
        let file = format!("bad-{i}.json");
        std::fs::write(scratch.path(&file), body).unwrap();
        let cmd = format!(
            "prepare assemble --state AZ --county Pinal --dataset merged_parcels --inputs {file} --output out --offline --json"
        );
        let ran = scratch.run_with(&args(&cmd), &env);
        assert_eq!(ran.code, 1, "{label}: stdout:\n{}\nstderr:\n{}", ran.stdout, ran.stderr);
        let doc = ran.json();
        assert_eq!(doc["error_kind"], json!("invalid_input"), "{label}: {doc}");
        assert!(doc["error"].as_str().unwrap_or_default().contains(expected), "{label}: expected {expected:?} in {doc}");
        assert!(!scratch.path("out").exists(), "{label} must not create output dir");
    }

    // 3. Symlinked archive and symlinked/file --output rejected
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(scratch.path("a.zip"), scratch.path("link-a.zip")).unwrap();
        let sym_in = json!({
            "version": 1,
            "inputs": [
                { "source_id": "assessor", "key": "1", "archive": "link-a.zip" },
                { "source_id": "tax_bill", "key": "1", "archive": "b.zip" }
            ]
        });
        std::fs::write(scratch.path("sym-in.json"), serde_json::to_vec(&sym_in).unwrap()).unwrap();
        let ran = scratch.run_with(
            &args("prepare assemble --state AZ --county Pinal --dataset merged_parcels --inputs sym-in.json --output out --offline --json"),
            &env,
        );
        assert_eq!(ran.code, 1, "{}\n{}", ran.stdout, ran.stderr);
        assert!(ran.json()["error"].as_str().unwrap().contains("symlink"));

        std::fs::create_dir_all(scratch.path("real-out")).unwrap();
        std::os::unix::fs::symlink(scratch.path("real-out"), scratch.path("link-out")).unwrap();
        let ran_out = scratch.run_with(
            &args("prepare assemble --state AZ --county Pinal --dataset merged_parcels --inputs valid.json --output link-out --offline --json"),
            &env,
        );
        assert_eq!(ran_out.code, 2, "{}\n{}", ran_out.stdout, ran_out.stderr);
        assert!(ran_out.json()["error"].as_str().unwrap().contains("symlink"));
    }

    std::fs::write(scratch.path("file-out"), "occupied").unwrap();
    let ran_file = scratch.run_with(
        &args("prepare assemble --state AZ --county Pinal --dataset merged_parcels --inputs valid.json --output file-out --offline --json"),
        &env,
    );
    assert_eq!(ran_file.code, 2, "{}\n{}", ran_file.stdout, ran_file.stderr);
    assert_eq!(scratch.text("file-out"), "occupied");
}

#[test]
fn splits_single_bulk_and_merges_ordered_compressed_rolls_and_fixed_width_sales_with_raw_provenance() {
    let scratch = Scratch::new();
    scratch.lexicon_source_document();

    let conf = scratch.path("conf");
    write_file(
        &conf,
        "states/FL/Duval_Synth/manifest.yaml",
        "\
version: 1
sources:
  appraiser_roll: {mode: bulk, host: paopropertysearch.coj.net}
  appraiser_sales: {mode: bulk, host: paopropertysearch.coj.net}
datasets:
  roll_only: {sources: [appraiser_roll], assemble: split_roll}
  parcel_roll_sales: {sources: [appraiser_roll, appraiser_sales], assemble: merge_ordered}
transforms:
  county_roll: {dataset: roll_only}
  county_full: {dataset: parcel_roll_sales}
publications:
  Tax: [county_roll]
  County: [county_full]
",
    );
    write_file(&conf, "states/FL/Duval_Synth/sources/appraiser_roll/prepare/handler.js", "export async function fetch() {}\n");
    write_file(&conf, "states/FL/Duval_Synth/sources/appraiser_sales/prepare/handler.js", "export async function fetch() {}\n");
    write_file(&conf, "states/FL/Duval_Synth/transforms/county_roll/handler.js", "export async function handler() {}\n");
    write_file(
        &conf,
        "states/FL/Duval_Synth/transforms/county_full/handler.js",
        r#"export async function handler({ input, map, writeJson }) {
  const pid = map('roll-2026', ['parcel_identifier'], { entity: 'property', field: 'parcel_identifier' });
  await writeJson('property', {
    parcel_identifier: pid,
    property_type: 'SingleFamily',
    property_legal_description_text: null,
  });
}
"#,
    );

    // 1:N single-source bulk splitter using listZipMembers + openLines (latin1)
    write_file(
        &conf,
        "states/FL/Duval_Synth/assemblers/split_roll/handler.js",
        r#"export async function assemble({ sources, emit, tools }) {
  const rollInput = sources.appraiser_roll[0];
  const zipCap = rollInput.captures[0];
  const members = tools.listZipMembers(zipCap).filter((m) => !m.is_dir);
  if (members.length !== 1) throw new Error('expected 1 member');
  const member = members[0].name;
  const reader = tools.openLines({ capture: zipCap, member }, { encoding: 'latin1' });
  let curKey = null;
  let curLines = [];
  let curLineNums = [];
  let firstOffset = 0;
  let lastEnd = 0;
  const flush = async () => {
    if (curKey === null) return;
    await emit({
      record_key: curKey,
      captures: [{
        name: 'roll-2026',
        type: 'json',
        json: { parcel_identifier: curKey, lines: curLines },
        provenance: {
          from: zipCap,
          member,
          lines: curLineNums,
          byte_offset: firstOffset,
          byte_length: lastEnd - firstOffset,
        },
      }],
    });
  };
  try {
    for await (const item of reader) {
      if (!item.text.trim()) continue;
      const parts = item.text.split('|');
      const key = parts[1];
      if (key !== curKey) {
        await flush();
        curKey = key;
        curLines = [];
        curLineNums = [];
        firstOffset = item.offset;
      }
      curLines.push(item.text);
      curLineNums.push(item.line);
      lastEnd = item.offset + item.text.length + 1;
    }
    await flush();
  } finally {
    reader.close();
  }
}
"#,
    );

    // Ordered streaming merge across 2026 roll + 2025 roll + fixed-width sales with continuation lines
    write_file(
        &conf,
        "states/FL/Duval_Synth/assemblers/merge_ordered/handler.js",
        r#"async function* groupPipe(reader, label) {
  let cur = null, lines = [], nums = [], startOff = 0;
  for await (const item of reader) {
    if (!item.text.trim()) continue;
    const key = item.text.split('|')[1];
    if (cur !== null && key !== cur) {
      if (key < cur) throw new Error(`${label} unsorted: ${key} after ${cur}`);
      yield { key, lines: null, prev: { key: cur, lines, nums, startOff } }.prev;
      lines = []; nums = []; startOff = item.offset;
    }
    if (cur === null) startOff = item.offset;
    cur = key;
    lines.push(item.text);
    nums.push(item.line);
  }
  if (cur !== null) yield { key: cur, lines, nums, startOff };
}

async function* groupSales(reader) {
  let cur = null, lines = [], nums = [], startOff = 0;
  for await (const item of reader) {
    if (!item.text.trim()) continue;
    if (!/^\d{5}/.test(item.text)) {
      if (cur === null) throw new Error('continuation line before record');
      lines.push(item.text);
      nums.push(item.line);
      continue;
    }
    const key = item.text.slice(5, 16).trim();
    if (cur !== null && key !== cur) {
      if (key < cur) throw new Error(`sales unsorted: ${key} after ${cur}`);
      yield { key: cur, lines, nums, startOff };
      lines = []; nums = []; startOff = item.offset;
    }
    if (cur === null) startOff = item.offset;
    cur = key;
    lines.push(item.text);
    nums.push(item.line);
  }
  if (cur !== null) yield { key: cur, lines, nums, startOff };
}

export async function assemble({ sources, emit, tools }) {
  const roll2026 = sources.appraiser_roll.find((i) => i.key === 'roll-2026');
  const roll2025 = sources.appraiser_roll.find((i) => i.key === 'roll-2025');
  const salesIn = sources.appraiser_sales[0];

  const openFirst = (inp) => {
    const cap = inp.captures[0];
    const member = tools.listZipMembers(cap).find((m) => !m.is_dir).name;
    return { cap, member, reader: tools.openLines({ capture: cap, member }, { encoding: 'latin1' }) };
  };
  const r26 = openFirst(roll2026);
  const r25 = openFirst(roll2025);
  const sal = openFirst(salesIn);

  const it25 = groupPipe(r25.reader, 'roll-2025');
  const itSal = groupSales(sal.reader);
  let cur25 = (await it25.next()).value ?? null;
  let curSal = (await itSal.next()).value ?? null;

  try {
    for await (const rec26 of groupPipe(r26.reader, 'roll-2026')) {
      while (cur25 && cur25.key < rec26.key) cur25 = (await it25.next()).value ?? null;
      while (curSal && curSal.key < rec26.key) curSal = (await itSal.next()).value ?? null;

      const captures = [{
        name: 'roll-2026',
        type: 'json',
        json: { parcel_identifier: rec26.key, lines: rec26.lines },
        provenance: { from: r26.cap, member: r26.member, lines: rec26.nums, byte_offset: rec26.startOff },
      }];
      if (cur25 && cur25.key === rec26.key) {
        captures.push({
          name: 'roll-2025',
          type: 'json',
          json: { parcel_identifier: rec26.key, lines: cur25.lines },
          provenance: { from: r25.cap, member: r25.member, lines: cur25.nums, byte_offset: cur25.startOff },
        });
      }
      if (curSal && curSal.key === rec26.key) {
        captures.push({
          name: 'sales',
          type: 'text',
          text: curSal.lines.join('\n'),
          provenance: { from: sal.cap, member: sal.member, lines: curSal.nums, byte_offset: curSal.startOff },
        });
      }
      await emit({ record_key: rec26.key, captures });
    }
  } finally {
    r26.reader.close();
    r25.reader.close();
    sal.reader.close();
  }
}
"#,
    );

    // Build nested compressed bulk ZIP captures (including Latin-1 byte 0xe9 = é and large unrelated rows)
    let mut roll_2026_txt = Vec::new();
    roll_2026_txt.extend_from_slice(b"00001|0000060030R|123 MAIN ST|CAF");
    roll_2026_txt.push(0xe9); // latin1 é
    roll_2026_txt.extend_from_slice(b"\n00003|0000060030R|DOE JANE\n");
    roll_2026_txt.extend_from_slice(b"00001|0000060031R|456 OAK AVE|OWNER B\n");
    let mut inner_2026 = Vec::new();
    {
        let mut w = zip::ZipWriter::new(std::io::Cursor::new(&mut inner_2026));
        let opts = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        w.start_file("dcpao_2026.txt", opts).unwrap();
        w.write_all(&roll_2026_txt).unwrap();
        w.finish().unwrap();
    }

    let roll_2025_txt = b"00001|0000060029R|STALE ONLY IN 2025\n00001|0000060030R|PRIOR TAX 2025\n";
    let mut inner_2025 = Vec::new();
    {
        let mut w = zip::ZipWriter::new(std::io::Cursor::new(&mut inner_2025));
        let opts = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        w.start_file("dcpao_2025.txt", opts).unwrap();
        w.write_all(roll_2025_txt).unwrap();
        w.finish().unwrap();
    }

    // Fixed-width sales with a continuation line for 0000060030R and a retired parcel 0000060029R
    let sales_txt = concat!(
        "000030000060029R      RETIRED OWNER\n",
        "000030000060030R      SMITH JOHN\n",
        "JR & ASSOC\n",
        "000030000060030R      SECOND SALE\n"
    );
    let mut inner_sales = Vec::new();
    {
        let mut w = zip::ZipWriter::new(std::io::Cursor::new(&mut inner_sales));
        let opts = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        w.start_file("dcpao_sales.txt", opts).unwrap();
        w.write_all(sales_txt.as_bytes()).unwrap();
        w.finish().unwrap();
    }

    let req_2026 = json!({ "method": "GET", "url": "https://paopropertysearch.coj.net/bulk/2026.zip" });
    let req_2025 = json!({ "method": "GET", "url": "https://paopropertysearch.coj.net/bulk/2025.zip" });
    let req_sales = json!({ "method": "GET", "url": "https://paopropertysearch.coj.net/bulk/sales.zip" });

    prepared_zip(
        &scratch.path("roll-2026.zip"),
        Some("roll-2026"),
        "https://paopropertysearch.coj.net/bulk/2026.zip",
        &[("roll-2026", "captures/roll-2026.zip", "bin", req_2026.clone(), &inner_2026)],
    );
    prepared_zip(
        &scratch.path("roll-2025.zip"),
        Some("roll-2025"),
        "https://paopropertysearch.coj.net/bulk/2025.zip",
        &[("roll-2025", "captures/roll-2025.zip", "bin", req_2025.clone(), &inner_2025)],
    );
    prepared_zip(
        &scratch.path("sales.zip"),
        Some("sales-2026"),
        "https://paopropertysearch.coj.net/bulk/sales.zip",
        &[("sales", "captures/sales.zip", "bin", req_sales.clone(), &inner_sales)],
    );

    let env = [("ELEPHANT_CLI_CONFIGURATIONS", conf.to_str().unwrap())];

    // Part A: Single-source 1:N bulk split
    let split_inputs = json!({
        "version": 1,
        "inputs": [{ "source_id": "appraiser_roll", "key": "roll-2026", "archive": "roll-2026.zip" }]
    });
    std::fs::write(scratch.path("split-inputs.json"), serde_json::to_vec(&split_inputs).unwrap()).unwrap();
    let split_ran = scratch.run_with(
        &args("prepare assemble --state FL --county Duval_Synth --dataset roll_only --inputs split-inputs.json --output split-out --offline --json"),
        &env,
    );
    assert_eq!(split_ran.code, 0, "split failed:\n{}\n{}", split_ran.stdout, split_ran.stderr);
    assert_eq!(split_ran.json()["count"], json!(2));

    // Part B: Ordered multi-source bulk merge (2 archives on appraiser_roll + 1 on appraiser_sales)
    let merge_inputs = json!({
        "version": 1,
        "inputs": [
            { "source_id": "appraiser_roll", "key": "roll-2026", "archive": "roll-2026.zip" },
            { "source_id": "appraiser_roll", "key": "roll-2025", "archive": "roll-2025.zip" },
            { "source_id": "appraiser_sales", "key": "sales-2026", "archive": "sales.zip" }
        ]
    });
    std::fs::write(scratch.path("merge-inputs.json"), serde_json::to_vec(&merge_inputs).unwrap()).unwrap();
    let merge_ran = scratch.run_with(
        &args("prepare assemble --state FL --county Duval_Synth --dataset parcel_roll_sales --inputs merge-inputs.json --output merge-out --offline --json"),
        &env,
    );
    assert_eq!(merge_ran.code, 0, "merge failed:\n{}\n{}", merge_ran.stdout, merge_ran.stderr);
    assert_eq!(merge_ran.json()["count"], json!(2));
    assert_eq!(merge_ran.json()["sources"], json!({ "appraiser_roll": 2, "appraiser_sales": 1 }));

    let idx: Vec<Value> = scratch.text("merge-out/index.jsonl").lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(idx.len(), 2);
    // Retired key 0000060029R (only in 2025 + sales) must NOT be fabricated
    assert!(idx.iter().all(|r| r["record_key"] != "0000060029R"));

    let p30 = idx.iter().find(|r| r["record_key"] == "0000060030R").unwrap();
    let p31 = idx.iter().find(|r| r["record_key"] == "0000060031R").unwrap();
    assert_eq!(p30["captures"], json!(3));
    assert_eq!(p31["captures"], json!(1));

    // Inspect 0000060030R archive: extracted evidence only (no bulk .zip copied!), latin1 decoded, raw provenance preserved
    let p30_zip = scratch.path(&format!("merge-out/{}", p30["archive"].as_str().unwrap()));
    let p30_files = entries(&p30_zip);
    assert!(!p30_files.keys().any(|k| k.ends_with(".zip")), "bulk zip must not be copied into per-record output");
    let roll26_val: Value = serde_json::from_slice(&p30_files["captures/roll-2026.json"]).unwrap();
    assert_eq!(roll26_val["lines"], json!(["00001|0000060030R|123 MAIN ST|CAFé", "00003|0000060030R|DOE JANE"]));
    let sales_extracted = std::str::from_utf8(&p30_files["captures/sales.txt"]).unwrap();
    assert!(sales_extracted.contains("JR & ASSOC") && sales_extracted.contains("SECOND SALE"));
    assert!(!sales_extracted.contains("0000060029R"));

    let p30_manifest: Value = serde_json::from_slice(&p30_files["captures.json"]).unwrap();
    assert_eq!(p30_manifest["captures"][0]["provenance"]["kind"], json!("extract"));
    assert_eq!(p30_manifest["captures"][0]["provenance"]["member"], json!("dcpao_2026.txt"));
    assert_eq!(p30_manifest["captures"][0]["provenance"]["lines"], json!([1, 2]));
    assert_eq!(p30_manifest["captures"][0]["provenance"]["byte_offset"], json!(0));
    assert_eq!(p30_manifest["captures"][0]["request"], req_2026);
    assert_eq!(p30_manifest["captures"][1]["request"], req_2025);
    assert_eq!(p30_manifest["captures"][2]["request"], req_sales);
    assert_eq!(p30_manifest["captures"][2]["provenance"]["lines"], json!([2, 3, 4]));

    // Stage into real transform --embed-captures --offline + validate
    let tf = scratch.run_with(
        &[
            "transform",
            "--state",
            "FL",
            "--county",
            "Duval_Synth",
            "--transform",
            "county_full",
            "--input-zip",
            p30_zip.to_str().unwrap(),
            "--output-zip",
            "duval-county.zip",
            "--embed-captures",
            "--offline",
            "--json",
        ],
        &env,
    );
    assert_eq!(tf.code, 0, "transform failed:\n{}\n{}", tf.stdout, tf.stderr);
    let val = scratch.run(&args("validate duval-county.zip --output-csv -"));
    assert_eq!(val.code, 0, "validate failed:\n{}\n{}", val.stdout, val.stderr);
}

fn gzip_bytes(raw: &[u8]) -> Vec<u8> {
    let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    enc.write_all(raw).unwrap();
    enc.finish().unwrap()
}

/// Build a minimal valid dBASE III (.dbf) binary file with two character fields: FOLIO (10) and S_AMT (10).
fn build_dbf(rows: &[(bool, &str, &str)]) -> Vec<u8> {
    let record_count = rows.len() as u32;
    let header_len: u16 = 32 + 32 * 2 + 1; // 32 header + 2 fields + 0x0d terminator = 97
    let record_len: u16 = 1 + 10 + 10; // delete flag + FOLIO(10) + S_AMT(10) = 21
    let mut buf = vec![0u8; header_len as usize];
    buf[0] = 0x03; // dBASE III
    buf[4..8].copy_from_slice(&record_count.to_le_bytes());
    buf[8..10].copy_from_slice(&header_len.to_le_bytes());
    buf[10..12].copy_from_slice(&record_len.to_le_bytes());
    // Field 0: FOLIO, type C, len 10
    buf[32..37].copy_from_slice(b"FOLIO");
    buf[32 + 11] = b'C';
    buf[32 + 16] = 10;
    // Field 1: S_AMT, type C, len 10
    buf[64..69].copy_from_slice(b"S_AMT");
    buf[64 + 11] = b'C';
    buf[64 + 16] = 10;
    buf[96] = 0x0d; // field terminator

    for (deleted, folio, amt) in rows {
        buf.push(if *deleted { 0x2a } else { 0x20 });
        let mut f = [b' '; 10];
        let fb = folio.as_bytes();
        f[..fb.len().min(10)].copy_from_slice(&fb[..fb.len().min(10)]);
        buf.extend_from_slice(&f);
        let mut a = [b' '; 10];
        let ab = amt.as_bytes();
        a[..ab.len().min(10)].copy_from_slice(&ab[..ab.len().min(10)]);
        buf.extend_from_slice(&a);
    }
    buf.push(0x1a); // EOF marker
    buf
}

#[test]
fn joins_unsorted_gzipped_and_binary_dbf_bulk_sources_using_disk_spill_buckets() {
    let scratch = Scratch::new();
    scratch.lexicon_source_document();

    let conf = scratch.path("conf");
    write_file(
        &conf,
        "states/FL/Hillsborough_Synth/manifest.yaml",
        "\
version: 1
sources:
  hcpa_parcels: {mode: bulk, host: services.arcgis.com}
  hcpa_owners: {mode: bulk, host: services.arcgis.com}
  hcpa_exemptions: {mode: bulk, host: services.arcgis.com}
  hcpa_sales: {mode: bulk, host: downloads.hcpafl.org}
datasets:
  county_parcels:
    sources: [hcpa_parcels, hcpa_owners, hcpa_exemptions, hcpa_sales]
    assemble: join_hcpa
transforms:
  county_record: {dataset: county_parcels}
publications:
  County: [county_record]
",
    );
    for src in ["hcpa_parcels", "hcpa_owners", "hcpa_exemptions", "hcpa_sales"] {
        write_file(
            &conf,
            &format!("states/FL/Hillsborough_Synth/sources/{src}/prepare/handler.js"),
            "export async function fetch() {}\n",
        );
    }
    write_file(
        &conf,
        "states/FL/Hillsborough_Synth/transforms/county_record/handler.js",
        r#"export async function handler({ map, readCaptureBytes, writeJson }) {
  const strap = map('parcel-row', ['STRAP'], { entity: 'property', field: 'parcel_identifier' });
  const rawSale = readCaptureBytes('sales-raw-dbf');
  if (rawSale.length !== 21 || rawSale[0] !== 0x20) {
    throw new Error(`unexpected raw DBF slice length=${rawSale.length}`);
  }
  await writeJson('property', {
    parcel_identifier: strap,
    property_type: 'SingleFamily',
    property_legal_description_text: null,
  });
}
"#,
    );
    write_file(
        &conf,
        "states/FL/Hillsborough_Synth/assemblers/join_hcpa/handler.js",
        r#"function readU16LE(buf, off) { return buf[off] | (buf[off + 1] << 8); }
function readU32LE(buf, off) { return (buf[off] | (buf[off + 1] << 8) | (buf[off + 2] << 16) | (buf[off + 3] << 24)) >>> 0; }
function latin1(buf, start, end) {
  let s = '';
  for (let i = start; i < end; i++) s += String.fromCharCode(buf[i]);
  return s;
}

export async function assemble({ sources, emit, tools }) {
  const store = tools.createSpillStore({ buckets: 4 });
  const folioToStrap = new Map();
  try {
    // Pass 1: Unsorted gzipped parcel pages (establish STRAP universe + FOLIO -> STRAP)
    for (const inp of sources.hcpa_parcels) {
      for (const cap of inp.captures) {
        const page = JSON.parse(tools.readText(cap, { gunzip: true }));
        for (const [rowIdx, feat] of page.features.entries()) {
          const strap = String(feat.STRAP || '').trim();
          const folio = String(feat.FOLIO || '').trim();
          if (!strap) continue; // confidential / blank STRAP omitted
          folioToStrap.set(folio, strap);
          store.put(strap, { kind: 'parcel', capId: cap.id, row: rowIdx, data: feat });
        }
      }
    }
    // Pass 2: Unsorted gzipped owners (join by FOLIO -> STRAP)
    for (const inp of sources.hcpa_owners) {
      for (const cap of inp.captures) {
        const page = JSON.parse(tools.readText(cap, { gunzip: true }));
        for (const [rowIdx, feat] of page.features.entries()) {
          const strap = folioToStrap.get(String(feat.FOLIO || '').trim());
          if (!strap) continue; // retired FOLIO omitted
          store.put(strap, { kind: 'owner', capId: cap.id, row: rowIdx, data: feat });
        }
      }
    }
    // Pass 3: Unsorted gzipped exemptions (join by STRAP)
    for (const inp of sources.hcpa_exemptions) {
      for (const cap of inp.captures) {
        const page = JSON.parse(tools.readText(cap, { gunzip: true }));
        for (const [rowIdx, feat] of page.features.entries()) {
          const strap = String(feat.STRAP || '').trim();
          if (!strap) continue;
          store.put(strap, { kind: 'exemption', capId: cap.id, row: rowIdx, data: feat });
        }
      }
    }
    // Pass 4: Stream binary allsales.dbf inside nested zip using openChunks (small chunks!)
    const salesCap = sources.hcpa_sales[0].captures[0];
    const dbfMember = tools.listZipMembers(salesCap).find((m) => m.name === 'allsales.dbf').name;
    const chunks = tools.openChunks({ capture: salesCap, member: dbfMember }, { chunkBytes: 40 });
    try {
      let buf = new Uint8Array(0);
      let fields = null;
      let count = 0, headerLen = 0, recordLen = 0, seen = 0;
      let streamPos = 0;
      for await (const chunk of chunks) {
        const merged = new Uint8Array(buf.length + chunk.bytes.length);
        merged.set(buf, 0);
        merged.set(chunk.bytes, buf.length);
        buf = merged;
        if (!fields) {
          if (buf.length < 32) continue;
          count = readU32LE(buf, 4);
          headerLen = readU16LE(buf, 8);
          recordLen = readU16LE(buf, 10);
          if (buf.length < headerLen) continue;
          fields = [];
          for (let p = 32; p + 32 <= headerLen && buf[p] !== 0x0d; p += 32) {
            let end = p;
            while (end < p + 11 && buf[end] !== 0) end++;
            fields.push({ name: latin1(buf, p, end), len: buf[p + 16] });
          }
          buf = buf.subarray(headerLen);
          streamPos = headerLen;
        }
        let off = 0;
        while (off + recordLen <= buf.length && seen < count) {
          const recBytes = buf.subarray(off, off + recordLen);
          const recOffset = streamPos + off;
          const rowIdx = seen;
          seen += 1;
          off += recordLen;
          if (recBytes[0] === 0x2a) continue; // deleted DBF row
          let pos = 1;
          const row = {};
          for (const f of fields) {
            row[f.name] = latin1(recBytes, pos, pos + f.len).trim();
            pos += f.len;
          }
          const strap = folioToStrap.get(row.FOLIO);
          if (!strap) continue;
          store.put(strap, {
            kind: 'sale',
            capId: salesCap.id,
            member: dbfMember,
            row: rowIdx,
            offset: recOffset,
            length: recordLen,
            data: row,
            rawHex: Buffer.from(recBytes).toString('hex'),
          });
        }
        buf = buf.subarray(off);
        streamPos += off;
      }
    } finally {
      chunks.close();
    }

    // Emit bucket by bucket (bounded RAM!)
    for (let b = 0; b < store.bucketCount; b++) {
      const grouped = new Map();
      for (const { key, value } of store.readBucket(b)) {
        let g = grouped.get(key);
        if (!g) { g = { parcel: null, owners: [], exemptions: [], sales: [] }; grouped.set(key, g); }
        if (value.kind === 'parcel') g.parcel = value;
        else if (value.kind === 'owner') g.owners.push(value);
        else if (value.kind === 'exemption') g.exemptions.push(value);
        else if (value.kind === 'sale') g.sales.push(value);
      }
      for (const [strap, g] of Array.from(grouped.entries()).sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0))) {
        if (!g.parcel) continue;
        const captures = [{
          name: 'parcel-row',
          type: 'json',
          json: g.parcel.data,
          provenance: { from: g.parcel.capId, row: g.parcel.row },
        }];
        if (g.owners.length) {
          captures.push({
            name: 'owners',
            type: 'json',
            json: { rows: g.owners.map((o) => o.data) },
            provenance: { from: g.owners[0].capId, rows: g.owners.map((o) => o.row) },
          });
        }
        if (g.exemptions.length) {
          captures.push({
            name: 'exemptions',
            type: 'json',
            json: { rows: g.exemptions.map((e) => e.data) },
            provenance: { from: g.exemptions[0].capId, rows: g.exemptions.map((e) => e.row) },
          });
        }
        if (g.sales.length) {
          captures.push({
            name: 'sales-rows',
            type: 'json',
            json: { rows: g.sales.map((s) => s.data) },
            provenance: {
              from: g.sales[0].capId,
              member: g.sales[0].member,
              rows: g.sales.map((s) => s.row),
              byte_offset: g.sales[0].offset,
            },
          });
          // Also prove exact binary byte extraction from DBF
          const firstHex = g.sales[0].rawHex;
          const rawBytes = new Uint8Array(firstHex.length / 2);
          for (let i = 0; i < rawBytes.length; i++) rawBytes[i] = parseInt(firstHex.slice(i * 2, i * 2 + 2), 16);
          captures.push({
            name: 'sales-raw-dbf',
            type: 'bin',
            bytes: rawBytes,
            provenance: {
              from: g.sales[0].capId,
              member: g.sales[0].member,
              row: g.sales[0].row,
              byte_offset: g.sales[0].offset,
              byte_length: g.sales[0].length,
            },
          });
        }
        await emit({ record_key: strap, captures });
      }
    }
  } finally {
    store.close();
  }
}
"#,
    );

    let parcels_gz = gzip_bytes(
        br#"{"features":[
          {"STRAP":"192837ZZZ000000000200A","FOLIO":"0001234500"},
          {"STRAP":"   ","FOLIO":"0009999900"},
          {"STRAP":"153323AAA000000000100B","FOLIO":"0005432100"}
        ]}"#,
    );
    let owners_gz = gzip_bytes(
        br#"{"features":[
          {"FOLIO":"0005432100","OWNER_NAME":"DOE ALICE"},
          {"FOLIO":"0000000000","OWNER_NAME":"RETIRED FOLIO"},
          {"FOLIO":"0001234500","OWNER_NAME":"SMITH BOB"},
          {"FOLIO":"0001234500","OWNER_NAME":"SMITH CAROL"}
        ]}"#,
    );
    let exemptions_gz = gzip_bytes(
        br#"{"features":[
          {"STRAP":"192837ZZZ000000000200A","EX_CODE":"HX","EX_VALUE":50000},
          {"STRAP":"UNKNOWN_STRAP","EX_CODE":"AG","EX_VALUE":1000}
        ]}"#,
    );
    let dbf_bytes = build_dbf(&[
        (false, "0000000000", "999999"), // retired folio
        (true, "0001234500", "111111"),  // deleted row
        (false, "0001234500", "350000"), // active row 2 -> offset 97 + 2*21 = 139
        (false, "0005432100", "225000"), // active row 3
    ]);
    let mut sales_inner_zip = Vec::new();
    {
        let mut w = zip::ZipWriter::new(std::io::Cursor::new(&mut sales_inner_zip));
        let opts = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        w.start_file("allsales.dbf", opts).unwrap();
        w.write_all(&dbf_bytes).unwrap();
        w.finish().unwrap();
    }

    let p_req = json!({ "method": "GET", "url": "https://services.arcgis.com/parcels/page0" });
    let o_req = json!({ "method": "GET", "url": "https://services.arcgis.com/owners/page0" });
    let e_req = json!({ "method": "GET", "url": "https://services.arcgis.com/exemptions/page0" });
    let s_req = json!({ "method": "GET", "url": "https://downloads.hcpafl.org/allsales.zip" });

    prepared_zip(
        &scratch.path("p.zip"),
        Some("p0"),
        "https://services.arcgis.com/parcels/page0",
        &[("page-0", "captures/page-0.json.gz", "bin", p_req.clone(), &parcels_gz)],
    );
    prepared_zip(
        &scratch.path("o.zip"),
        Some("o0"),
        "https://services.arcgis.com/owners/page0",
        &[("page-0", "captures/page-0.json.gz", "bin", o_req.clone(), &owners_gz)],
    );
    prepared_zip(
        &scratch.path("e.zip"),
        Some("e0"),
        "https://services.arcgis.com/exemptions/page0",
        &[("page-0", "captures/page-0.json.gz", "bin", e_req.clone(), &exemptions_gz)],
    );
    prepared_zip(
        &scratch.path("s.zip"),
        Some("s0"),
        "https://downloads.hcpafl.org/allsales.zip",
        &[("allsales", "captures/allsales.zip", "bin", s_req.clone(), &sales_inner_zip)],
    );

    let inputs_doc = json!({
        "version": 1,
        "inputs": [
            { "source_id": "hcpa_parcels", "key": "page-0", "archive": "p.zip" },
            { "source_id": "hcpa_owners", "key": "page-0", "archive": "o.zip" },
            { "source_id": "hcpa_exemptions", "key": "page-0", "archive": "e.zip" },
            { "source_id": "hcpa_sales", "key": "allsales-2026", "archive": "s.zip" }
        ]
    });
    std::fs::write(scratch.path("hcpa-inputs.json"), serde_json::to_vec(&inputs_doc).unwrap()).unwrap();

    let env = [("ELEPHANT_CLI_CONFIGURATIONS", conf.to_str().unwrap())];
    let ran = scratch.run_with(
        &args("prepare assemble --state FL --county Hillsborough_Synth --dataset county_parcels --inputs hcpa-inputs.json --output hcpa-out --offline --json"),
        &env,
    );
    assert_eq!(ran.code, 0, "hcpa failed:\n{}\n{}", ran.stdout, ran.stderr);
    assert_eq!(ran.json()["count"], json!(2));

    let idx: Vec<Value> = scratch.text("hcpa-out/index.jsonl").lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(idx.len(), 2);
    let rec = idx.iter().find(|r| r["record_key"] == "192837ZZZ000000000200A").unwrap();
    let rec_zip = scratch.path(&format!("hcpa-out/{}", rec["archive"].as_str().unwrap()));
    let files = entries(&rec_zip);
    let owners: Value = serde_json::from_slice(&files["captures/owners.json"]).unwrap();
    assert_eq!(owners["rows"].as_array().unwrap().len(), 2);
    let sales: Value = serde_json::from_slice(&files["captures/sales-rows.json"]).unwrap();
    assert_eq!(sales["rows"], json!([{ "FOLIO": "0001234500", "S_AMT": "350000" }]));
    // Exact binary DBF slice matches bytes [139..160] of dbf_bytes
    assert_eq!(files["captures/sales-raw-dbf.bin"], &dbf_bytes[139..160]);
    let manifest: Value = serde_json::from_slice(&files["captures.json"]).unwrap();
    let raw_meta = manifest["captures"].as_array().unwrap().iter().find(|c| c["name"] == "sales-raw-dbf").unwrap();
    assert_eq!(raw_meta["provenance"]["member"], json!("allsales.dbf"));
    assert_eq!(raw_meta["provenance"]["row"], json!(2));
    assert_eq!(raw_meta["provenance"]["byte_offset"], json!(139));
    assert_eq!(raw_meta["provenance"]["byte_length"], json!(21));
    assert_eq!(raw_meta["request"], s_req);

    // Stage directly into real transform --embed-captures --offline + validate
    let tf = scratch.run_with(
        &[
            "transform",
            "--state",
            "FL",
            "--county",
            "Hillsborough_Synth",
            "--transform",
            "county_record",
            "--input-zip",
            rec_zip.to_str().unwrap(),
            "--output-zip",
            "hcpa-county.zip",
            "--embed-captures",
            "--offline",
            "--json",
        ],
        &env,
    );
    assert_eq!(tf.code, 0, "transform failed:\n{}\n{}", tf.stdout, tf.stderr);
    let val = scratch.run(&args("validate hcpa-county.zip --output-csv -"));
    assert_eq!(val.code, 0, "validate failed:\n{}\n{}", val.stdout, val.stderr);
}

#[test]
fn enforces_offline_sandbox_and_atomic_output_on_duplicate_malformed_or_failed_assembly() {
    let scratch = Scratch::new();
    let site = support::http::serve(|_| support::http::ok("should never be reached"));

    let conf = scratch.path("conf");
    write_file(
        &conf,
        "states/TX/Sandbox/manifest.yaml",
        "\
version: 1
sources:
  src_a: {mode: direct, host: a.example.org}
datasets:
  ds_a: {sources: [src_a], assemble: check_sandbox}
transforms:
  tf_a: {dataset: ds_a}
publications:
  County: [tf_a]
",
    );
    write_file(&conf, "states/TX/Sandbox/sources/src_a/prepare/handler.js", "export async function fetch() {}\n");
    write_file(&conf, "states/TX/Sandbox/transforms/tf_a/handler.js", "export async function handler() {}\n");

    let req = json!({ "method": "GET", "url": "https://a.example.org/r/1" });
    prepared_zip(
        &scratch.path("in.zip"),
        Some("1"),
        "https://a.example.org/r/1",
        &[("detail", "captures/detail.json", "json", req, br#"{"ok":true}"#)],
    );
    let inputs_doc = json!({
        "version": 1,
        "inputs": [{ "source_id": "src_a", "key": "k1", "archive": "in.zip" }]
    });
    std::fs::write(scratch.path("inputs.json"), serde_json::to_vec(&inputs_doc).unwrap()).unwrap();
    let outside_secret = scratch.path("secret.txt");
    std::fs::write(&outside_secret, "TOP_SECRET_OUTSIDE_FILE").unwrap();
    let outside_js = scratch.path("secret.js");
    std::fs::write(&outside_js, "export const secret = 'TOP_SECRET_JS';\n").unwrap();
    std::fs::write(
        scratch.path("params.json"),
        json!({ "url": site.url, "secret": outside_secret.to_str().unwrap(), "secret_js": outside_js.to_str().unwrap() })
            .to_string(),
    )
    .unwrap();
    let env = [("ELEPHANT_CLI_CONFIGURATIONS", conf.to_str().unwrap())];

    // 1. Seed a valid baseline output directory `out`
    write_file(
        &conf,
        "states/TX/Sandbox/assemblers/check_sandbox/handler.js",
        r#"export async function assemble({ inputs, emit }) {
  await emit({ record_key: 'R-OLD', captures: [{ from: inputs[0].captures[0] }] });
}
"#,
    );
    let initial = scratch.run_with(
        &args("prepare assemble --state TX --county Sandbox --dataset ds_a --inputs inputs.json --output out --json"),
        &env,
    );
    assert_eq!(initial.code, 0, "{}\n{}", initial.stdout, initial.stderr);
    let old_index = scratch.text("out/index.jsonl");
    let old_rel =
        serde_json::from_str::<Value>(old_index.lines().next().unwrap()).unwrap()["archive"].as_str().unwrap().to_string();
    assert!(scratch.path(&format!("out/{old_rel}")).is_file());

    // 2. Verify inside-handler sandbox audit: all unsafe ambient modules, host FS/net hooks, fetch, and external reads fail
    write_file(
        &conf,
        "states/TX/Sandbox/assemblers/check_sandbox/handler.js",
        r#"const blocked = ['fs', 'node:fs', 'fs/promises', 'node:fs/promises', 'http', 'node:http', 'https', 'node:https', 'vm', 'node:vm', 'ocr', 'child_process'];
module.exports = {
  async assemble({ inputs, params, emit }) {
    for (const mod of blocked) {
      let threw = false;
      try { require(mod); } catch { threw = true; }
      if (!threw) throw new Error(`ambient module ${mod} should be blocked`);
    }
    if (typeof globalThis.fetch !== 'undefined') throw new Error('fetch should not exist');
    for (const fn of ['request', 'readText', 'readBytes', 'writeText', 'writeBytes', 'exists', 'isFile', 'stat', 'list', 'mkdir', 'remove', 'ocr']) {
      if (globalThis.__host && fn in globalThis.__host) throw new Error(`host.${fn} should not exist`);
    }
    let readExternalThrew = false;
    try { globalThis.__host.readEntry(params.secret); } catch { readExternalThrew = true; }
    if (!readExternalThrew) throw new Error('readEntry must refuse external files');
    let importNodeAbsThrew = false;
    try { await import(`node:${params.secret_js}`); } catch { importNodeAbsThrew = true; }
    if (!importNodeAbsThrew) throw new Error('import(node:/abs/path) must refuse external files');
    // Safe built-ins (`path`, `crypto`) still work
    const crypto = require('crypto');
    const digest = crypto.createHash('sha256').update('ok').digest('hex');
    if (digest.length !== 64) throw new Error('crypto sha256 broken');
    await emit({ record_key: 'R-SAFE', captures: [{ from: inputs[0].captures[0] }] });
  }
};
"#,
    );
    let safe_run = scratch.run_with(
        &args("prepare assemble --state TX --county Sandbox --dataset ds_a --inputs inputs.json --params params.json --output out-safe --json"),
        &env,
    );
    assert_eq!(safe_run.code, 0, "sandbox audit failed:\n{}\n{}", safe_run.stdout, safe_run.stderr);
    assert_eq!(site.requests().len(), 0, "network must never be touched");

    // 3. ESM imports of blocked modules (`http`, `fs`) fail cleanly without hitting network
    for (label, code) in [
        ("esm import http", "import http from 'http'; export async function assemble() { http.get('http://127.0.0.1'); }\n"),
        ("esm import node:fs", "import fs from 'node:fs'; export async function assemble() { fs.readFileSync('/etc/hosts'); }\n"),
    ] {
        write_file(&conf, "states/TX/Sandbox/assemblers/check_sandbox/handler.js", code);
        let ran = scratch.run_with(
            &args("prepare assemble --state TX --county Sandbox --dataset ds_a --inputs inputs.json --output out --json"),
            &env,
        );
        assert_eq!(ran.code, 2, "{label}: {}\n{}", ran.stdout, ran.stderr);
        assert_eq!(scratch.text("out/index.jsonl"), old_index, "{label} must preserve existing out/");
    }
    assert_eq!(site.requests().len(), 0);

    // 4. Duplicate record keys, malformed/unattributed emits, partial failures, and timeouts must leave `out/` uncorrupted
    let fail_handlers: &[(&str, &str, &str)] = &[
        (
            "duplicate record_key",
            r#"export async function assemble({ inputs, emit }) {
              await emit({ record_key: 'DUP-1', captures: [{ from: inputs[0].captures[0] }] });
              await emit({ record_key: 'DUP-1', captures: [{ from: inputs[0].captures[0] }] });
            }"#,
            "duplicate emitted record_key",
        ),
        (
            "numeric record_key coercion",
            r#"export async function assemble({ inputs, emit }) {
              await emit({ record_key: 123, captures: [{ from: inputs[0].captures[0] }] });
            }"#,
            "string record_key",
        ),
        (
            "blank record_key",
            r#"export async function assemble({ inputs, emit }) {
              await emit({ record_key: '   ', captures: [{ from: inputs[0].captures[0] }] });
            }"#,
            "record_key",
        ),
        (
            "empty captures array",
            r#"export async function assemble({ emit }) { await emit({ record_key: 'K1', captures: [] }); }"#,
            "non-empty captures",
        ),
        (
            "empty 0-byte capture",
            r#"export async function assemble({ inputs, emit }) {
              await emit({ record_key: 'K1', captures: [{ name: 'empty', text: '', provenance: { from: inputs[0].captures[0] } }] });
            }"#,
            "is empty",
        ),
        (
            "unattributed capture without provenance",
            r#"export async function assemble({ emit }) {
              await emit({ record_key: 'K1', captures: [{ name: 'fake', text: 'made up' }] });
            }"#,
            "provenance",
        ),
        (
            "unknown capture reference",
            r#"export async function assemble({ emit }) {
              await emit({ record_key: 'K1', captures: [{ name: 'fake', text: 'made up', provenance: { from: 'cap_999' } }] });
            }"#,
            "unknown capture",
        ),
        (
            "colliding capture names in same record",
            r#"export async function assemble({ inputs, emit }) {
              await emit({ record_key: 'K1', captures: [
                { from: inputs[0].captures[0], name: 'same' },
                { from: inputs[0].captures[0], name: 'same' },
              ] });
            }"#,
            "duplicate capture name",
        ),
        ("unexpected return value", r#"export async function assemble() { return { records: [] }; }"#, "return undefined"),
        (
            "mid-run exception after partial emit",
            r#"export async function assemble({ inputs, emit }) {
              await emit({ record_key: 'PARTIAL-1', captures: [{ from: inputs[0].captures[0] }] });
              throw new Error('boom mid-stream');
            }"#,
            "boom mid-stream",
        ),
        (
            "caught bad emit must still fail run",
            r#"export async function assemble({ inputs, emit }) {
              await emit({ record_key: 'GOOD-1', captures: [{ from: inputs[0].captures[0] }] });
              try {
                await emit({ record_key: 'GOOD-1', captures: [{ from: inputs[0].captures[0] }] });
              } catch {}
            }"#,
            "duplicate emitted record_key",
        ),
        (
            "caught JS-side bad emit must still fail run",
            r#"export async function assemble({ inputs, emit }) {
              await emit({ record_key: 'GOOD-1', captures: [{ from: inputs[0].captures[0] }] });
              try {
                await emit({ record_key: 'GOOD-2', sourceHttpRequest: {}, captures: [{ from: inputs[0].captures[0] }] });
              } catch {}
            }"#,
            "unknown field",
        ),
        (
            "deferred caught JS-side bad emit after assemble returns must still fail run",
            r#"const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
            async function one(emit, cap, key, extra) {
              await sleep(5);
              try { await emit({ record_key: key, captures: [{ from: cap, ...extra }] }); } catch {}
            }
            export async function assemble({ inputs, emit }) {
              const cap = inputs[0].captures[0];
              one(emit, cap, 'K1', {});
              one(emit, cap, 'K2', { nmae: 'x' });
            }"#,
            "unknown field",
        ),
    ];

    for (label, handler, expected) in fail_handlers {
        write_file(&conf, "states/TX/Sandbox/assemblers/check_sandbox/handler.js", handler);
        let ran = scratch.run_with(
            &args("prepare assemble --state TX --county Sandbox --dataset ds_a --inputs inputs.json --output out --json"),
            &env,
        );
        assert_eq!(ran.code, 2, "{label}: stdout:\n{}\nstderr:\n{}", ran.stdout, ran.stderr);
        let doc = ran.json();
        assert_eq!(doc["error_kind"], json!("workflow_failed"), "{label}: {doc}");
        assert!(doc["error"].as_str().unwrap_or_default().contains(expected), "{label}: expected {expected:?} in {doc}");
        assert_eq!(scratch.text("out/index.jsonl"), old_index, "{label} corrupted out/index.jsonl");
        assert!(scratch.path(&format!("out/{old_rel}")).is_file(), "{label} damaged previous record archive");
    }

    // Timeout preserves prior output and reports error_kind: "timeout"
    write_file(
        &conf,
        "states/TX/Sandbox/assemblers/check_sandbox/handler.js",
        "export async function assemble() { await new Promise((r) => setTimeout(r, 1000)); }\n",
    );
    let timed = scratch.run_with(
        &args("prepare assemble --state TX --county Sandbox --dataset ds_a --inputs inputs.json --output out --timeout-ms 40 --json"),
        &env,
    );
    assert_eq!(timed.code, 2, "{}\n{}", timed.stdout, timed.stderr);
    assert_eq!(timed.json()["error_kind"], json!("timeout"));
    assert_eq!(scratch.text("out/index.jsonl"), old_index);

    // 5. Successful retry cleanly replaces old output (no stale R-OLD archive left behind!)
    write_file(
        &conf,
        "states/TX/Sandbox/assemblers/check_sandbox/handler.js",
        r#"export async function assemble({ inputs, emit }) {
  await emit({ record_key: 'R-NEW', captures: [{ from: inputs[0].captures[0] }] });
}
"#,
    );
    let retry = scratch.run_with(
        &args("prepare assemble --state TX --county Sandbox --dataset ds_a --inputs inputs.json --output out --json"),
        &env,
    );
    assert_eq!(retry.code, 0, "{}\n{}", retry.stdout, retry.stderr);
    assert_eq!(retry.json()["count"], json!(1));
    let new_idx: Vec<Value> = scratch.text("out/index.jsonl").lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(new_idx.len(), 1);
    assert_eq!(new_idx[0]["record_key"], json!("R-NEW"));
    assert!(!scratch.path(&format!("out/{old_rel}")).exists(), "stale record from prior run must not remain after retry");
    // No leaked .assemble-* staging dirs left behind in parent
    let leaked: Vec<_> = std::fs::read_dir(&scratch.0)
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with(".assemble-"))
        .collect();
    assert!(leaked.is_empty(), "staging temp dirs leaked: {leaked:?}");
}

#[test]
fn assembles_from_pinned_offline_cache_with_exact_commit_provenance_and_rejects_typo_fields() {
    let scratch = Scratch::new();
    let conf = scratch.path("remote-conf");
    write_file(
        &conf,
        "states/CA/San_Diego/manifest.yaml",
        "\
version: 1
sources:
  permits_a: {mode: list, host: services1.arcgis.com}
  permits_b: {mode: list, host: services5.arcgis.com}
datasets:
  permits_merged: {sources: [permits_a, permits_b], assemble: by_permit}
transforms:
  improvement: {dataset: permits_merged}
publications:
  Property Improvement: [improvement]
",
    );
    write_file(
        &conf,
        "states/CA/San_Diego/sources/permits_a/prepare/handler.js",
        "export async function list() { return []; } export async function fetch() {}\n",
    );
    write_file(
        &conf,
        "states/CA/San_Diego/sources/permits_b/prepare/handler.js",
        "export async function list() { return []; } export async function fetch() {}\n",
    );
    write_file(&conf, "states/CA/San_Diego/transforms/improvement/handler.js", "export async function handler() {}\n");
    write_file(
        &conf,
        "states/CA/San_Diego/assemblers/by_permit/handler.js",
        r#"export async function assemble({ sources, params, emit }) {
  if (params.typo) {
    await emit({ record_key: 'P-1', sourceHttpRequest: {}, captures: [{ from: sources.permits_a[0].captures[0] }] });
    return;
  }
  await emit({
    record_key: 'P-0001',
    captures: [
      { from: sources.permits_a[0].captures[0] },
      { from: sources.permits_b[0].captures[0] },
    ],
  });
}
"#,
    );

    let req_a = json!({ "method": "GET", "url": "https://services1.arcgis.com/p/1" });
    let req_b = json!({ "method": "GET", "url": "https://services5.arcgis.com/p/1" });
    prepared_zip(
        &scratch.path("pa.zip"),
        Some("P-0001"),
        "https://services1.arcgis.com/p/1",
        &[("permit", "captures/permit.json", "json", req_a, br#"{"a":1}"#)],
    );
    prepared_zip(
        &scratch.path("pb.zip"),
        Some("P-0001"),
        "https://services5.arcgis.com/p/1",
        &[("permit", "captures/permit.json", "json", req_b, br#"{"b":2}"#)],
    );

    let github = support::mock_github(support::FIRST, conf);
    let home = scratch.path("home");
    let pinned = |reference: &'static str, offline: &'static str| {
        [
            ("HOME", home.to_str().unwrap()),
            ("ELEPHANT_CLI_CONFIGURATIONS", ""),
            ("ELEPHANT_CLI_CONFIGURATIONS_REF", reference),
            ("ELEPHANT_OFFLINE", offline),
            ("ELEPHANT_GITHUB_URL", github.url.as_str()),
        ]
    };

    // Populate pinned commit FIRST cache via prepare --plan online once
    let planned = scratch.run_with(
        &args("prepare --plan --state CA --county San_Diego --data-group Property_Improvement --json"),
        &pinned(support::FIRST, "0"),
    );
    assert_eq!(planned.code, 0, "{}\n{}", planned.stdout, planned.stderr);
    assert_eq!(github.requests().len(), 1);

    // Run prepare assemble offline against pinned cache (both global --offline and trailing --offline)
    let matching_inputs = json!({
        "version": 1,
        "config_commit": support::FIRST,
        "inputs": [
            { "source_id": "permits_a", "key": "P-0001", "archive": "pa.zip" },
            { "source_id": "permits_b", "key": "P-0001", "archive": "pb.zip" }
        ]
    });
    std::fs::write(scratch.path("pinned-in.json"), serde_json::to_vec(&matching_inputs).unwrap()).unwrap();

    for (out, cmd) in [
        ("out-a", "--offline --json prepare assemble --state ca --county San_Diego --dataset permits_merged --inputs pinned-in.json --output out-a"),
        ("out-b", "prepare assemble --state CA --county San_Diego --dataset permits_merged --inputs pinned-in.json --output out-b --offline --json"),
    ] {
        let ran = scratch.run_with(&args(cmd), &pinned(support::FIRST, "0"));
        assert_eq!(ran.code, 0, "{cmd}\n{}\n{}", ran.stdout, ran.stderr);
        let doc = ran.json();
        assert_eq!(doc["config_commit"], json!(support::FIRST));
        assert_eq!(doc["script"]["commit"], json!(support::FIRST));
        assert_eq!(doc["script"]["repository"], json!(support::REPO));
        assert_eq!(doc["count"], json!(1));
        let idx: Value = serde_json::from_str(scratch.text(&format!("{out}/index.jsonl")).trim()).unwrap();
        let rec_zip = scratch.path(&format!("{out}/{}", idx["archive"].as_str().unwrap()));
        let cap_manifest: Value = serde_json::from_slice(&entries(&rec_zip)["captures.json"]).unwrap();
        assert_eq!(cap_manifest["assembly"]["config_commit"], json!(support::FIRST));
    }
    assert_eq!(github.requests().len(), 1, "offline pinned assemble must hit zero GitHub requests");

    // Text mode with pinned commit prints short 7-char commit in Script line and Config commit line
    let text_ran = scratch.run_with(
        &args("prepare assemble --state CA --county San_Diego --dataset permits_merged --inputs pinned-in.json --output out-text --offline"),
        &pinned(support::FIRST, "0"),
    );
    assert_eq!(text_ran.code, 0, "{}\n{}", text_ran.stdout, text_ran.stderr);
    assert!(text_ran.stdout.contains(&format!("Config commit:  {}", support::FIRST)), "{}", text_ran.stdout);
    assert!(text_ran.stdout.contains(&format!("({} {})", support::REPO, &support::FIRST[..7])), "{}", text_ran.stdout);

    // Mismatched config_commit in --inputs is rejected cleanly (exit 1, invalid_input)
    let bad_pin = json!({
        "version": 1,
        "config_commit": support::SECOND,
        "inputs": [
            { "source_id": "permits_a", "key": "P-0001", "archive": "pa.zip" },
            { "source_id": "permits_b", "key": "P-0001", "archive": "pb.zip" }
        ]
    });
    std::fs::write(scratch.path("bad-pin.json"), serde_json::to_vec(&bad_pin).unwrap()).unwrap();
    let mismatch = scratch.run_with(
        &args("prepare assemble --state CA --county San_Diego --dataset permits_merged --inputs bad-pin.json --output out-bad --offline --json"),
        &pinned(support::FIRST, "0"),
    );
    assert_eq!(mismatch.code, 1, "{}\n{}", mismatch.stdout, mismatch.stderr);
    assert_eq!(mismatch.json()["error_kind"], json!("invalid_input"));
    assert!(mismatch.json()["error"].as_str().unwrap().contains("does not match"));
    assert!(!scratch.path("out-bad").exists());

    // Explicit `"config_commit": null` against a pinned remote commit is also rejected (exit 1)
    let null_pin = json!({
        "version": 1,
        "config_commit": null,
        "inputs": [
            { "source_id": "permits_a", "key": "P-0001", "archive": "pa.zip" },
            { "source_id": "permits_b", "key": "P-0001", "archive": "pb.zip" }
        ]
    });
    std::fs::write(scratch.path("null-pin.json"), serde_json::to_vec(&null_pin).unwrap()).unwrap();
    let null_mismatch = scratch.run_with(
        &args("prepare assemble --state CA --county San_Diego --dataset permits_merged --inputs null-pin.json --output out-null-pin --offline --json"),
        &pinned(support::FIRST, "0"),
    );
    assert_eq!(null_mismatch.code, 1, "{}\n{}", null_mismatch.stdout, null_mismatch.stderr);
    assert_eq!(null_mismatch.json()["error_kind"], json!("invalid_input"));
    assert!(null_mismatch.json()["error"].as_str().unwrap().contains("config_commit is null"));
    assert!(!scratch.path("out-null-pin").exists());

    // Uncached pin SECOND offline refuses to fall back to FIRST (exit 2)
    let uncached = scratch.run_with(
        &args("prepare assemble --state CA --county San_Diego --dataset permits_merged --inputs bad-pin.json --output out-uncached --offline --json"),
        &pinned(support::SECOND, "0"),
    );
    assert_eq!(uncached.code, 2, "{}\n{}", uncached.stdout, uncached.stderr);
    assert!(uncached.json()["error"].as_str().unwrap().contains("refusing to fall back"));
    assert!(!scratch.path("out-uncached").exists());

    // Unknown/typo field in emit() is rejected cleanly (never silently dropped)
    std::fs::write(scratch.path("typo-params.json"), r#"{"typo":true}"#).unwrap();
    let typo = scratch.run_with(
        &args("prepare assemble --state CA --county San_Diego --dataset permits_merged --inputs pinned-in.json --params typo-params.json --output out-typo --offline --json"),
        &pinned(support::FIRST, "0"),
    );
    assert_eq!(typo.code, 2, "{}\n{}", typo.stdout, typo.stderr);
    assert!(typo.json()["error"].as_str().unwrap().contains("unknown field"), "{}", typo.stdout);
    assert!(!scratch.path("out-typo").exists());
}

#[test]
fn refuses_clobbering_unrelated_output_dir_bounds_spill_fds_and_checks_stream_crc() {
    let scratch = Scratch::new();
    let conf = scratch.path("conf");
    write_file(
        &conf,
        "states/FL/Safety/manifest.yaml",
        "\
version: 1
sources:
  bulk_src: {mode: bulk, host: bulk.example.org}
datasets:
  ds_bulk: {sources: [bulk_src], assemble: safe_asm}
transforms:
  tf_bulk: {dataset: ds_bulk}
publications:
  County: [tf_bulk]
",
    );
    write_file(&conf, "states/FL/Safety/sources/bulk_src/prepare/handler.js", "export async function fetch() {}\n");
    write_file(&conf, "states/FL/Safety/transforms/tf_bulk/handler.js", "export async function handler() {}\n");

    let req = json!({ "method": "GET", "url": "https://bulk.example.org/data.zip" });
    // Build a Stored nested ZIP member, then flip 1 byte in its payload for CRC test
    let mut inner_stored = Vec::new();
    {
        let mut w = zip::ZipWriter::new(std::io::Cursor::new(&mut inner_stored));
        let opts = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
        w.start_file("data.txt", opts).unwrap();
        w.write_all(b"GOOD_PAYLOAD_LINE\n").unwrap();
        w.finish().unwrap();
    }
    let good_pos = inner_stored.windows(4).position(|w| w == b"GOOD").unwrap();
    let mut inner_corrupt = inner_stored.clone();
    inner_corrupt[good_pos] = b'B'; // corrupt 1 byte without updating CRC

    let precious = scratch.path("precious");
    std::fs::create_dir_all(&precious).unwrap();
    std::fs::write(precious.join("thesis.txt"), "do not delete me").unwrap();
    prepared_zip(
        &precious.join("in.zip"),
        Some("1"),
        "https://bulk.example.org/data.zip",
        &[("raw", "captures/raw.zip", "bin", req.clone(), &inner_stored)],
    );
    prepared_zip(
        &scratch.path("corrupt.zip"),
        Some("2"),
        "https://bulk.example.org/data.zip",
        &[("raw", "captures/raw.zip", "bin", req, &inner_corrupt)],
    );

    let precious_inputs = json!({
        "version": 1,
        "inputs": [{ "source_id": "bulk_src", "key": "k1", "archive": "in.zip" }]
    });
    std::fs::write(precious.join("inputs.json"), serde_json::to_vec(&precious_inputs).unwrap()).unwrap();
    let env = [("ELEPHANT_CLI_CONFIGURATIONS", conf.to_str().unwrap())];

    // 1. Existing non-empty directory that is NOT an assembly output must be refused without deleting its files
    write_file(
        &conf,
        "states/FL/Safety/assemblers/safe_asm/handler.js",
        r#"export async function assemble({ inputs, emit }) {
  await emit({ record_key: 'K1', captures: [{ name: 'ok', text: 'ok', provenance: { from: inputs[0].captures[0] } }] });
}
"#,
    );
    let clobber = scratch.run_with(
        &args("prepare assemble --state FL --county Safety --dataset ds_bulk --inputs precious/inputs.json --output precious --offline --json"),
        &env,
    );
    assert_eq!(clobber.code, 2, "must refuse clobbering unrelated dir:\n{}\n{}", clobber.stdout, clobber.stderr);
    assert_eq!(std::fs::read_to_string(precious.join("thesis.txt")).unwrap(), "do not delete me");
    assert!(precious.join("inputs.json").is_file());

    // Pre-existing EMPTY output directory is still allowed
    std::fs::create_dir_all(scratch.path("empty-out")).unwrap();
    let empty_ok = scratch.run_with(
        &args("prepare assemble --state FL --county Safety --dataset ds_bulk --inputs precious/inputs.json --output empty-out --offline --json"),
        &env,
    );
    assert_eq!(empty_ok.code, 0, "{}\n{}", empty_ok.stdout, empty_ok.stderr);

    // 2. Corrupt Stored nested ZIP member fails streaming CRC check
    let corrupt_inputs = json!({
        "version": 1,
        "inputs": [{ "source_id": "bulk_src", "key": "k2", "archive": "corrupt.zip" }]
    });
    std::fs::write(scratch.path("corrupt-inputs.json"), serde_json::to_vec(&corrupt_inputs).unwrap()).unwrap();
    write_file(
        &conf,
        "states/FL/Safety/assemblers/safe_asm/handler.js",
        r#"export async function assemble({ inputs, tools }) {
  const cap = inputs[0].captures[0];
  const r = tools.openLines({ capture: cap, member: 'data.txt' });
  try { for await (const _ of r) {} } finally { r.close(); }
}
"#,
    );
    let crc_ran = scratch.run_with(
        &args("prepare assemble --state FL --county Safety --dataset ds_bulk --inputs corrupt-inputs.json --output crc-out --offline --json"),
        &env,
    );
    assert_eq!(crc_ran.code, 2, "corrupt stored ZIP member must fail CRC:\n{}\n{}", crc_ran.stdout, crc_ran.stderr);
    assert!(crc_ran.json()["error"].as_str().unwrap().contains("CRC"), "{}", crc_ran.stdout);

    // 3. Spill store with 512 buckets stays within bounded open FDs (even if touching all buckets)
    write_file(
        &conf,
        "states/FL/Safety/assemblers/safe_asm/handler.js",
        r#"export async function assemble({ inputs, emit, tools }) {
  const store = tools.createSpillStore({ buckets: 512 });
  try {
    for (let i = 0; i < 600; i++) store.put(`K-${String(i).padStart(4, '0')}`, i);
    let total = 0;
    for (let b = 0; b < store.bucketCount; b++) {
      for (const item of store.readBucket(b)) total += 1;
    }
    if (total !== 600) throw new Error(`expected 600 spilled items, got ${total}`);
    await emit({
      record_key: 'SPILL-OK',
      captures: [{ name: 'summary', type: 'json', json: { total }, provenance: { from: inputs[0].captures[0] } }],
    });
  } finally {
    store.close();
  }
}
"#,
    );
    let spill_ran = scratch.run_with(
        &args("prepare assemble --state FL --county Safety --dataset ds_bulk --inputs precious/inputs.json --output spill-out --offline --json"),
        &env,
    );
    assert_eq!(spill_ran.code, 0, "512-bucket spill failed:\n{}\n{}", spill_ran.stdout, spill_ran.stderr);
    assert_eq!(spill_ran.json()["count"], json!(1));
}
