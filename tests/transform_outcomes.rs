//! Structured manifest transform outcome contract (`skip`, `reject`, `block`, `retry`).
//! Exercises real `elephant-cli transform` invocations against self-contained offline fixtures.

mod support;

use serde_json::{json, Value};
use std::collections::BTreeSet;
use support::{entries, mock_github, write_file, zip_of, Scratch, FIRST, REPO};

fn args(line: &str) -> Vec<&str> {
    line.split(' ').collect()
}

fn manifest_fixture(scratch: &Scratch, handler_js: &str) -> std::path::PathBuf {
    let root = scratch.path("outcome-conf");
    write_file(
        &root,
        "states/FL/Example/manifest.yaml",
        "\
version: 1
sources:
  assessor: {mode: direct, host: assessor.example.org}
datasets:
  parcels: {sources: [assessor]}
transforms:
  sales: {dataset: parcels}
publications:
  Sales History: [sales]
",
    );
    write_file(&root, "states/FL/Example/sources/assessor/prepare/handler.js", "export async function fetch() {}\n");
    write_file(&root, "states/FL/Example/transforms/sales/handler.js", handler_js);
    root
}

fn prepared_zip(scratch: &Scratch, name: &str) {
    let captures = json!({
        "version": 2,
        "request_identifier": "PARCEL-001",
        "captures": [{
            "name": "parcel-detail",
            "path": "captures/parcel-detail.json",
            "type": "json",
            "request": { "method": "GET", "url": "https://assessor.example.org/parcel/PARCEL-001" }
        }]
    })
    .to_string();
    let payload = json!({
        "parcel_id": "PARCEL-001",
        "sales": [],
        "house_number": null
    })
    .to_string();
    zip_of(&[("captures.json", &captures), ("captures/parcel-detail.json", &payload)], &scratch.path(name));
}

fn keys(value: &Value) -> BTreeSet<&str> {
    value.as_object().expect("JSON report must be an object").keys().map(String::as_str).collect()
}

#[test]
fn manifest_transform_skip_emits_exit_1_json_and_preserves_existing_output() {
    let scratch = Scratch::new();
    scratch.lexicon_source_document();
    prepared_zip(&scratch, "prepared.zip");
    let conf = manifest_fixture(
        &scratch,
        r#"export async function handler({ readCapture, skip }) {
  const detail = JSON.parse(await readCapture('parcel-detail'));
  if (detail.sales.length === 0) return skip('NO_QUALIFYING_SALE');
}
"#,
    );
    let sentinel = b"existing-output-sentinel";
    std::fs::write(scratch.path("out.zip"), sentinel).unwrap();
    let env = [("ELEPHANT_CLI_CONFIGURATIONS", conf.to_str().unwrap())];

    let ran = scratch.run_with(
        &args("transform --state FL --county Example --transform sales --input-zip prepared.zip --output-zip out.zip --offline --json"),
        &env,
    );
    assert_eq!(ran.code, 1, "stdout:\n{}\nstderr:\n{}", ran.stdout, ran.stderr);
    let doc = ran.json();
    assert_eq!(
        keys(&doc),
        BTreeSet::from(["command", "input_zip", "mode", "outcome", "reason", "script"]),
        "unexpected keys in outcome report: {doc}"
    );
    assert_eq!(doc["command"], json!("transform"));
    assert_eq!(doc["mode"], json!("handler"));
    assert_eq!(doc["input_zip"], json!("prepared.zip"));
    assert_eq!(doc["outcome"], json!("skipped"));
    assert_eq!(doc["reason"], json!("NO_QUALIFYING_SALE"));
    assert_eq!(
        (
            &doc["script"]["state"],
            &doc["script"]["county"],
            &doc["script"]["transform"],
            &doc["script"]["dataset"],
            &doc["script"]["data_group"],
            &doc["script"]["step"],
            &doc["script"]["path"],
            &doc["script"]["commit"],
        ),
        (
            &json!("FL"),
            &json!("Example"),
            &json!("sales"),
            &json!("parcels"),
            &json!("Sales History"),
            &json!("transform"),
            &json!("states/FL/Example/transforms/sales/handler.js"),
            &Value::Null,
        )
    );
    assert_eq!(doc["script"]["sha256"].as_str().map(str::len), Some(64));
    assert_eq!(std::fs::read(scratch.path("out.zip")).unwrap(), sentinel);
    assert!(!scratch.path("never-created.zip").exists());
}

#[test]
fn all_four_manifest_outcomes_work_with_leading_trailing_json_and_text() {
    let scratch = Scratch::new();
    scratch.lexicon_source_document();
    prepared_zip(&scratch, "prepared.zip");
    let max_reason = format!("A{}", "0_B".repeat(21));
    assert_eq!(max_reason.len(), 64);

    let cases: [(&str, &str, &str, &str); 4] = [
        ("skip", "skipped", "NO_QUALIFYING_SALE", "return skip('NO_QUALIFYING_SALE');"),
        ("reject", "rejected", "NO_HOUSE_NUMBER", "reject('NO_HOUSE_NUMBER'); return;"),
        ("block", "blocked", "INCOMPATIBLE_HANDLER", "const d = block('INCOMPATIBLE_HANDLER'); if (d) return d;"),
        ("retry", "retryable", max_reason.as_str(), &format!("return await retry('{max_reason}');")),
    ];

    for (js_fn, expected_outcome, expected_reason, body) in cases {
        let handler_js =
            format!("export async function handler({{ {js_fn}, logger }}) {{\n  logger.info('checking record');\n  {body}\n}}\n");
        let conf = manifest_fixture(&scratch, &handler_js);
        let env = [("ELEPHANT_CLI_CONFIGURATIONS", conf.to_str().unwrap())];

        // Existing output must stay untouched, and a non-existent output path must not be created.
        let existing = format!("{js_fn}-existing.zip");
        let sentinel = format!("sentinel-{js_fn}");
        std::fs::write(scratch.path(&existing), sentinel.as_bytes()).unwrap();
        let fresh = format!("{js_fn}-fresh.zip");

        // Leading --json
        let leading = scratch.run_with(
            &args(&format!(
                "--json transform --state fl --county example --transform sales --input-zip prepared.zip --output-zip {existing} --offline"
            )),
            &env,
        );
        assert_eq!(leading.code, 1, "{js_fn} leading: {}\n{}", leading.stdout, leading.stderr);
        assert!(leading.stderr.contains("checking record"), "{js_fn} logs must go to stderr: {}", leading.stderr);
        let doc = leading.json();
        assert_eq!(
            keys(&doc),
            BTreeSet::from(["command", "input_zip", "mode", "outcome", "reason", "script"]),
            "{js_fn} leading keys: {doc}"
        );
        assert_eq!(
            (&doc["command"], &doc["mode"], &doc["input_zip"], &doc["outcome"], &doc["reason"]),
            (&json!("transform"), &json!("handler"), &json!("prepared.zip"), &json!(expected_outcome), &json!(expected_reason))
        );
        assert_eq!(std::fs::read(scratch.path(&existing)).unwrap(), sentinel.as_bytes());

        // Trailing --json (output path does not exist and must not be created)
        let trailing = scratch.run_with(
            &args(&format!(
                "transform --state FL --county Example --transform sales --input-zip prepared.zip --output-zip {fresh} --offline --json"
            )),
            &env,
        );
        assert_eq!(trailing.code, 1, "{js_fn} trailing: {}\n{}", trailing.stdout, trailing.stderr);
        assert_eq!(trailing.json(), doc, "{js_fn}: leading and trailing --json must match");
        assert!(!scratch.path(&fresh).exists(), "{js_fn} must not create output zip");

        // Text mode
        let text = scratch.run_with(
            &args(&format!(
                "transform --state FL --county Example --transform sales --input-zip prepared.zip --output-zip {existing} --offline"
            )),
            &env,
        );
        assert_eq!(text.code, 1, "{js_fn} text: {}\n{}", text.stdout, text.stderr);
        assert!(text.stdout.contains(&format!("Transform {expected_outcome} (handler mode)\n")), "{}", text.stdout);
        assert!(text.stdout.contains(&format!("  Outcome:        {expected_outcome}\n")), "{}", text.stdout);
        assert!(text.stdout.contains(&format!("  Reason:         {expected_reason}\n")), "{}", text.stdout);
        assert!(text.stdout.contains("  Script:         states/FL/Example/transforms/sales/handler.js"), "{}", text.stdout);
        assert!(!text.stdout.contains("Output ZIP:"), "{}", text.stdout);
        assert!(!text.stdout.contains("Files written:"), "{}", text.stdout);
        assert!(text.stderr.contains("checking record"), "{}", text.stderr);
        assert_eq!(std::fs::read(scratch.path(&existing)).unwrap(), sentinel.as_bytes());
    }

    // CommonJS synchronous handler + single-letter minimum reason "A"
    let cjs_conf = manifest_fixture(&scratch, "exports.handler = ({ skip }) => skip('A');\n");
    let cjs = scratch.run_with(
        &args("--json transform --state FL --county Example --transform sales --input-zip prepared.zip --output-zip cjs.zip --offline"),
        &[("ELEPHANT_CLI_CONFIGURATIONS", cjs_conf.to_str().unwrap())],
    );
    assert_eq!(cjs.code, 1, "{}\n{}", cjs.stdout, cjs.stderr);
    assert_eq!((&cjs.json()["outcome"], &cjs.json()["reason"]), (&json!("skipped"), &json!("A")));
    assert!(!scratch.path("cjs.zip").exists());
}

#[test]
fn pinned_provenance_and_embed_captures_work_for_outcome_and_producing_paths() {
    let scratch = Scratch::new();
    scratch.lexicon_source_document();

    let conf = scratch.path("pinned-conf");
    write_file(
        &conf,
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
",
    );
    write_file(&conf, "states/AZ/Pinal/sources/assessor/prepare/handler.js", "export async function fetch() {}\n");
    write_file(
        &conf,
        "states/AZ/Pinal/transforms/property/handler.js",
        r#"export async function handler({ input, map, writeJson, writeRelationship, skip, reject }) {
  const parcel = map('parcel-detail', ['parcel'], { entity: 'property', field: 'parcel_identifier' });
  const status = map('parcel-detail', ['status'], { entity: 'property', field: 'property_type' });
  if (status === 'NO_SALE') return skip('NO_QUALIFYING_SALE');
  if (!parcel) return reject('NO_PARCEL_ID');
  await writeJson('property', {
    parcel_identifier: parcel,
    property_type: 'SingleFamily',
    property_legal_description_text: null,
  });
  await writeJson('source_http_request', input.captures.captures[0].request);
  await writeRelationship({
    type: 'property_has_source_http_request',
    name: 'rel_req',
    from: 'property',
    to: 'source_http_request',
  });
}
"#,
    );

    let make_input = |filename: &str, body: Value| {
        let captures = json!({
            "version": 2,
            "request_identifier": "100-01-001",
            "captures": [{
                "name": "parcel-detail",
                "path": "captures/parcel-detail.json",
                "type": "json",
                "request": { "method": "GET", "url": "https://assessor.example.org/parcel/100-01-001" }
            }]
        })
        .to_string();
        zip_of(&[("captures.json", &captures), ("captures/parcel-detail.json", &body.to_string())], &scratch.path(filename));
    };
    make_input("skip-input.zip", json!({ "parcel": "100-01-001", "status": "NO_SALE" }));
    make_input("reject-input.zip", json!({ "parcel": "", "status": "ACTIVE" }));
    make_input("good-input.zip", json!({ "parcel": "100-01-001", "status": "ACTIVE" }));

    let github = mock_github(FIRST, conf);
    let home = scratch.path("home");
    let pinned = |offline| {
        [
            ("HOME", home.to_str().unwrap()),
            ("ELEPHANT_CLI_CONFIGURATIONS", ""),
            ("ELEPHANT_CLI_CONFIGURATIONS_REF", FIRST),
            ("ELEPHANT_OFFLINE", offline),
            ("ELEPHANT_GITHUB_URL", github.url.as_str()),
        ]
    };

    // Populate pinned cache once online via prepare --plan
    let planned = scratch.run_with(&args("prepare --plan --state AZ --county Pinal --data-group County --json"), &pinned("0"));
    assert_eq!(planned.code, 0, "{}\n{}", planned.stdout, planned.stderr);
    let github_calls = github.requests().len();
    assert_eq!(github_calls, 1);

    // Offline --embed-captures skip after map() reads: exit 1, exact pinned provenance, existing output preserved
    let sentinel = b"keep-me-intact";
    std::fs::write(scratch.path("skip-out.zip"), sentinel).unwrap();
    let skipped = scratch.run_with(
        &args("--json transform --state AZ --county Pinal --transform property --input-zip skip-input.zip --output-zip skip-out.zip --embed-captures --offline"),
        &pinned("1"),
    );
    assert_eq!(skipped.code, 1, "{}\n{}", skipped.stdout, skipped.stderr);
    let sdoc = skipped.json();
    assert_eq!(keys(&sdoc), BTreeSet::from(["command", "input_zip", "mode", "outcome", "reason", "script"]));
    assert_eq!(
        (
            &sdoc["outcome"],
            &sdoc["reason"],
            &sdoc["script"]["repository"],
            &sdoc["script"]["commit"],
            &sdoc["script"]["transform"],
            &sdoc["script"]["dataset"],
            &sdoc["script"]["data_group"],
            &sdoc["script"]["path"],
        ),
        (
            &json!("skipped"),
            &json!("NO_QUALIFYING_SALE"),
            &json!(REPO),
            &json!(FIRST),
            &json!("property"),
            &json!("parcels"),
            &json!("County"),
            &json!("states/AZ/Pinal/transforms/property/handler.js"),
        )
    );
    assert_eq!(sdoc["script"]["sha256"].as_str().map(str::len), Some(64));
    assert_eq!(std::fs::read(scratch.path("skip-out.zip")).unwrap(), sentinel);

    // Offline text mode on pinned reject prints short 7-char commit and writes nothing
    let rejected_text = scratch.run_with(
        &args("transform --state AZ --county Pinal --transform property --input-zip reject-input.zip --output-zip reject-out.zip --embed-captures --offline"),
        &pinned("1"),
    );
    assert_eq!(rejected_text.code, 1, "{}\n{}", rejected_text.stdout, rejected_text.stderr);
    assert!(rejected_text.stdout.contains("Transform rejected (handler mode)\n"), "{}", rejected_text.stdout);
    assert!(rejected_text.stdout.contains("  Outcome:        rejected\n"), "{}", rejected_text.stdout);
    assert!(rejected_text.stdout.contains("  Reason:         NO_PARCEL_ID\n"), "{}", rejected_text.stdout);
    assert!(rejected_text.stdout.contains(&format!("({REPO} {})", &FIRST[..7])), "{}", rejected_text.stdout);
    assert!(!scratch.path("reject-out.zip").exists());

    // Normal producing path with --embed-captures preserves exit 0, embedded evidence, work ledger, and no outcome field
    let good = scratch.run_with(
        &args("transform --state AZ --county Pinal --transform property --input-zip good-input.zip --output-zip good-out.zip --embed-captures --offline --json"),
        &pinned("1"),
    );
    assert_eq!(good.code, 0, "{}\n{}", good.stdout, good.stderr);
    let gdoc = good.json();
    assert_eq!(keys(&gdoc), BTreeSet::from(["command", "files", "input_zip", "mode", "output_zip", "script"]));
    assert_eq!(gdoc["script"]["commit"], json!(FIRST));
    let out_files = entries(&scratch.path("good-out.zip"));
    assert!(out_files.keys().any(|k| k.ends_with(".tar.gz")), "embedded capture archive missing");
    assert!(out_files.keys().any(|k| k.contains("work_ledger_")), "work ledger missing");
    let validated = scratch.run(&args("validate good-out.zip --output-csv -"));
    assert_eq!(validated.code, 0, "{}\n{}", validated.stdout, validated.stderr);

    assert_eq!(github.requests().len(), github_calls, "offline pinned transforms must not hit GitHub");
}

#[test]
fn fails_closed_on_malformed_reasons_misuse_conflicts_mixed_writes_and_errors() {
    let scratch = Scratch::new();
    scratch.lexicon_source_document();
    prepared_zip(&scratch, "prepared.zip");
    let too_long = format!("A{}", "B".repeat(64));
    assert_eq!(too_long.len(), 65);

    let cases: Vec<(&str, String)> = vec![
        // Malformed reason codes
        ("empty reason", "return skip('');".into()),
        ("lowercase reason", "return skip('no_sale');".into()),
        ("mixed case reason", "return reject('No_House_Number');".into()),
        ("hyphen reason", "return block('NO-SALE');".into()),
        ("leading digit", "return retry('1TEMPORARY');".into()),
        ("leading underscore", "return skip('_NO_SALE');".into()),
        ("space in reason", "return skip('NO SALE');".into()),
        ("newline in reason", "return skip('NO_SALE\\n');".into()),
        ("non-ascii uppercase", "return skip('ÄBC');".into()),
        ("65-char reason", format!("return skip('{too_long}');")),
        ("pii/secret reason must not echo", "return reject('SECRET_PII_john@example.com');".into()),
        // Wrong arity / non-string values
        ("zero args", "return skip();".into()),
        ("extra diagnostic arg", "return skip('NO_QUALIFYING_SALE', 'parcel belongs to Jane Doe');".into()),
        ("extra undefined arg", "return skip('NO_QUALIFYING_SALE', undefined);".into()),
        ("null reason", "return reject(null);".into()),
        ("undefined reason", "return block(undefined);".into()),
        ("numeric reason", "return retry(42);".into()),
        ("array reason", "return skip(['NO_QUALIFYING_SALE']);".into()),
        ("toJSON spoof object", "return skip({ toJSON: () => 'NO_QUALIFYING_SALE' });".into()),
        ("boxed String object", "return skip(new String('NO_QUALIFYING_SALE'));".into()),
        // Conflicting / duplicate outcomes (uncaught and try/catch swallowed)
        ("conflicting outcomes", "skip('NO_QUALIFYING_SALE'); reject('NO_HOUSE_NUMBER');".into()),
        ("duplicate same outcome", "skip('NO_QUALIFYING_SALE'); skip('NO_QUALIFYING_SALE');".into()),
        ("swallowed conflict", "skip('NO_QUALIFYING_SALE'); try { reject('NO_HOUSE_NUMBER'); } catch (_) {}".into()),
        ("swallowed bad reason then valid skip", "try { skip('bad-reason'); } catch (_) {} return skip('NO_QUALIFYING_SALE');".into()),
        (
            "swallowed bad reason then writeJson",
            "try { skip('bad-reason'); } catch (_) {} await writeJson('property', { parcel_identifier: '1' });".into(),
        ),
        // Mixed writes with outcomes
        ("writeJson then skip", "await writeJson('property', { parcel_identifier: '1' }); return skip('NO_QUALIFYING_SALE');".into()),
        ("skip then writeJson", "skip('NO_QUALIFYING_SALE'); await writeJson('property', { parcel_identifier: '1' });".into()),
        ("writeJson then swallowed skip", "await writeJson('property', { parcel_identifier: '1' }); try { skip('NO_QUALIFYING_SALE'); } catch (_) {}".into()),
        ("skip then swallowed writeJson", "skip('NO_QUALIFYING_SALE'); try { await writeJson('property', { parcel_identifier: '1' }); } catch (_) {}".into()),
        ("swallowed invalid writeJson then skip", "try { await writeJson('property', null); } catch (_) {} return skip('NO_QUALIFYING_SALE');".into()),
        ("skip then swallowed invalid writeJson", "skip('NO_QUALIFYING_SALE'); try { await writeJson('property', []); } catch (_) {}".into()),
        ("swallowed bad-name writeJson then skip", "try { await writeJson('BadName', {}); } catch (_) {} return skip('NO_QUALIFYING_SALE');".into()),
        ("swallowed writeRelationship then skip", "try { await writeRelationship({ type: 'x', name: 'r', from: 'a', to: 'b' }); } catch (_) {} return skip('NO_QUALIFYING_SALE');".into()),
        ("skip then swallowed writeRelationship", "skip('NO_QUALIFYING_SALE'); try { await writeRelationship({ type: 'x', name: 'r', from: 'a', to: 'b' }); } catch (_) {}".into()),
        ("strip_work writeJson then skip", "await writeJson('strip_work_extracted_1', { stage: 'extracted', source_units: [] }); return skip('NO_QUALIFYING_SALE');".into()),
        ("deferred timer writeJson after skip", "setTimeout(() => { try { writeJson('property', { parcel_identifier: '1' }); } catch (_) {} }, 5); return skip('NO_QUALIFYING_SALE');".into()),
        ("direct fs write into data dir then skip", "const fs = await import('node:fs'); fs.writeFileSync('../data/sneaky.json', '{}'); return skip('NO_QUALIFYING_SALE');".into()),
        ("direct fs mkdir in data dir then skip", "const fs = await import('node:fs'); fs.mkdirSync('../data/sub'); return skip('NO_QUALIFYING_SALE');".into()),
        // Outcome followed by genuine failure
        ("skip then throw", "skip('NO_QUALIFYING_SALE'); throw new Error('unexpected crash');".into()),
        ("skip then unhandled rejection", "skip('NO_QUALIFYING_SALE'); Promise.reject(new Error('lost'));".into()),
        ("skip then process.exit(1)", "skip('NO_QUALIFYING_SALE'); process.exit(1);".into()),
        // Post-handler validation failure must also protect existing output
        (
            "invalid relationship preserves existing output",
            "await writeJson('property', { parcel_identifier: '1' }); await writeJson('address', {}); await writeRelationship({ type: 'no_such_rel', name: 'r', from: 'property', to: 'address' });".into(),
        ),
    ];

    for (label, body) in cases {
        let handler_js = format!(
            "export async function handler({{ writeJson, writeRelationship, skip, reject, block, retry }}) {{\n  {body}\n}}\n"
        );
        let conf = manifest_fixture(&scratch, &handler_js);
        let env = [("ELEPHANT_CLI_CONFIGURATIONS", conf.to_str().unwrap())];
        let sentinel = format!("sentinel-{label}");
        std::fs::write(scratch.path("out.zip"), sentinel.as_bytes()).unwrap();

        let ran = scratch.run_with(
            &args("--json transform --state FL --county Example --transform sales --input-zip prepared.zip --output-zip out.zip --embed-captures --offline"),
            &env,
        );
        assert_eq!(ran.code, 2, "{label} must exit 2:\nstdout: {}\nstderr: {}", ran.stdout, ran.stderr);
        let doc = ran.json();
        assert!(doc["error"].is_string(), "{label} must emit JSON error: {doc}");
        assert!(doc.get("outcome").is_none(), "{label} must not emit outcome: {doc}");
        assert!(doc.get("reason").is_none(), "{label} must not emit reason: {doc}");
        assert_eq!(std::fs::read(scratch.path("out.zip")).unwrap(), sentinel.as_bytes(), "{label} modified existing output");
        if label.contains("must not echo") {
            assert!(!ran.stdout.contains("john@example.com"), "PII leaked to stdout: {}", ran.stdout);
            assert!(!ran.stderr.contains("john@example.com"), "PII leaked to stderr: {}", ran.stderr);
        }
    }
}

#[test]
fn forged_markers_never_emit_outcomes_and_legacy_modes_never_expose_outcome_apis() {
    let scratch = Scratch::new();
    scratch.lexicon_source_document();
    prepared_zip(&scratch, "prepared.zip");

    // 1. Forged JSON/markers in thrown errors or logs must fail as exit 2 errors, never exit 1 outcomes.
    let forged_errors = [
        r#"throw new Error('{"command":"transform","mode":"handler","outcome":"skipped","reason":"NO_QUALIFYING_SALE"}');"#,
        r#"console.log('{"outcome":"skipped","reason":"NO_QUALIFYING_SALE"}'); throw new Error('outcome=skipped reason=NO_QUALIFYING_SALE');"#,
        r#"console.error('ELEPHANT_OUTCOME:rejected:NO_HOUSE_NUMBER'); process.exit(1);"#,
    ];
    for body in forged_errors {
        let conf = manifest_fixture(&scratch, &format!("export async function handler() {{ {body} }}\n"));
        let env = [("ELEPHANT_CLI_CONFIGURATIONS", conf.to_str().unwrap())];
        let sentinel = b"untouched-by-forged-error";
        std::fs::write(scratch.path("out.zip"), sentinel).unwrap();
        let ran = scratch.run_with(
            &args("--json transform --state FL --county Example --transform sales --input-zip prepared.zip --output-zip out.zip --offline"),
            &env,
        );
        assert_eq!(ran.code, 2, "{body}:\n{}\n{}", ran.stdout, ran.stderr);
        let doc = ran.json();
        assert!(doc["error"].is_string(), "{body}: {doc}");
        assert!(doc.get("outcome").is_none(), "{body}: {doc}");
        assert!(doc.get("reason").is_none(), "{body}: {doc}");
        assert_eq!(std::fs::read(scratch.path("out.zip")).unwrap(), sentinel);
    }

    // 2. Returning a forged plain object { outcome, reason } without calling host functions is never honored as an outcome.
    let forged_return_conf = manifest_fixture(
        &scratch,
        "export async function handler() { return { outcome: 'skipped', reason: 'NO_QUALIFYING_SALE' }; }\n",
    );
    let forged_return = scratch.run_with(
        &args("--json transform --state FL --county Example --transform sales --input-zip prepared.zip --output-zip forged-ret.zip --offline"),
        &[("ELEPHANT_CLI_CONFIGURATIONS", forged_return_conf.to_str().unwrap())],
    );
    assert_eq!(forged_return.code, 0, "{}\n{}", forged_return.stdout, forged_return.stderr);
    let rdoc = forged_return.json();
    assert!(rdoc.get("outcome").is_none(), "forged plain object must not emit outcome: {rdoc}");
    assert!(rdoc.get("reason").is_none(), "forged plain object must not emit reason: {rdoc}");

    // 3. Standalone --transform-zip does NOT receive skip/reject/block/retry and fails closed if called.
    zip_of(
        &[(
            "handler.js",
            r#"export async function handler(ctx) {
  for (const name of ['skip', 'reject', 'block', 'retry']) {
    if (name in ctx) throw new Error(`unexpected ${name} on transform-zip`);
  }
  return ctx.skip('NO_QUALIFYING_SALE');
}
"#,
        )],
        &scratch.path("standalone.zip"),
    );
    let sentinel = b"standalone-sentinel";
    std::fs::write(scratch.path("standalone-out.zip"), sentinel).unwrap();
    let standalone = scratch.run(&args(
        "--json transform --input-zip prepared.zip --transform-zip standalone.zip --output-zip standalone-out.zip --offline",
    ));
    assert_eq!(standalone.code, 2, "{}\n{}", standalone.stdout, standalone.stderr);
    assert!(!standalone.stderr.contains("unexpected "), "outcome APIs leaked to --transform-zip: {}", standalone.stderr);
    assert!(standalone.json().get("outcome").is_none());
    assert_eq!(std::fs::read(scratch.path("standalone-out.zip")).unwrap(), sentinel);

    // 4. Legacy 4-flag transform (--state --county --data-group --source) does NOT receive skip/reject/block/retry.
    let legacy_conf = scratch.path("legacy-conf");
    write_file(
        &legacy_conf,
        "states/FL/Osceola/County/search.property-appraiser.org/transform/handler.js",
        r#"export async function handler(ctx) {
  for (const name of ['skip', 'reject', 'block', 'retry']) {
    if (name in ctx) throw new Error(`unexpected ${name} on legacy 4-flag`);
  }
  return ctx.reject('NO_HOUSE_NUMBER');
}
"#,
    );
    let legacy_sentinel = b"legacy-sentinel";
    std::fs::write(scratch.path("legacy-out.zip"), legacy_sentinel).unwrap();
    let legacy = scratch.run_with(
        &args("--json transform --state FL --county Osceola --data-group County --source search.property-appraiser.org --input-zip prepared.zip --output-zip legacy-out.zip --offline"),
        &[("ELEPHANT_CLI_CONFIGURATIONS", legacy_conf.to_str().unwrap())],
    );
    assert_eq!(legacy.code, 2, "{}\n{}", legacy.stdout, legacy.stderr);
    assert!(!legacy.stderr.contains("unexpected "), "outcome APIs leaked to legacy 4-flag: {}", legacy.stderr);
    assert!(legacy.json().get("outcome").is_none());
    assert_eq!(std::fs::read(scratch.path("legacy-out.zip")).unwrap(), legacy_sentinel);

    // 5. Direct host bridge bypass attempt on legacy mode fails closed even when caught.
    zip_of(
        &[(
            "handler.js",
            r#"export async function handler() {
  try { globalThis.__host.call('outcome', JSON.stringify(['skipped', 1, 'NO_QUALIFYING_SALE'])); } catch (_) {}
}
"#,
        )],
        &scratch.path("bypass.zip"),
    );
    let bypass_sentinel = b"bypass-sentinel";
    std::fs::write(scratch.path("bypass-out.zip"), bypass_sentinel).unwrap();
    let bypass = scratch
        .run(&args("--json transform --input-zip prepared.zip --transform-zip bypass.zip --output-zip bypass-out.zip --offline"));
    assert_eq!(bypass.code, 2, "{}\n{}", bypass.stdout, bypass.stderr);
    assert!(bypass.json().get("outcome").is_none());
    assert_eq!(std::fs::read(scratch.path("bypass-out.zip")).unwrap(), bypass_sentinel);

    // 6. Help text documents the manifest transform outcome contract.
    let help = scratch.run(&["transform", "--help"]);
    assert_eq!(help.code, 0, "{}", help.stderr);
    for token in ["skip(reason)", "reject(reason)", "block(reason)", "retry(reason)", "^[A-Z][A-Z0-9_]{0,63}$"] {
        assert!(help.stdout.contains(token), "transform --help missing {token}:\n{}", help.stdout);
    }
}
