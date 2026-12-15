//! `elephant-cli package`: single-process strict-sandbox transform -> validate -> packed hash -> CAR verify.

mod support;

use serde_json::{json, Value};
use std::io::Write;
use support::http::{self, Reply};
use support::{entries, pack, zip_of, Scratch};

const CHEERIO_COUNTY_HANDLER: &str = r#"
import * as cheerio from 'cheerio';
import { createHash } from 'node:crypto';

export const config = { timeoutMs: 30000 };

const types = { 'Single Family': 'SingleFamily' };

export async function handler({ input, readCapture, writeJson, writeRelationship, logger }) {
  const html = await readCapture('property-detail');
  console.log('STDOUT_POLLUTION_MUST_NOT_LEAK');
  console.error('STDERR_POLLUTION_MUST_NOT_LEAK');
  logger.info(`capture sha256 ${createHash('sha256').update(html).digest('hex')}`);

  const $ = cheerio.load(html);
  await writeJson('property', {
    parcel_identifier: input.parcel.parcel_identifier,
    property_legal_description_text: $('#legal').text().trim(),
    property_type: types[$('#use').text().trim()],
  });
  await writeRelationship({
    type: 'property_has_address',
    name: 'relationship_property_address',
    from: 'property',
    to: 'address',
  });
}
"#;

const SEED_GROUP_CID: &str = "bafkreibvbfvy4kp3isu76fy7n63rlrqqb3xskyf2iv5lxzvy7ntlexbw3m";
const COUNTY_GROUP_CID: &str = "bafkreigmlappl7ccyadumjaij2yfy72ryxa66mo6ffjszb5yxk7hyytgzm";
const PROPERTY_IMPROVEMENT_GROUP_CID: &str = "bafkreibwswmjhlr7sqdeyeshur2bp5hknktnlu4fjw5e2ims6aqmmeompe";

#[test]
fn packages_input_zip_and_input_dir_deterministically_with_cheerio() {
    let scratch = Scratch::new();
    scratch.lexicon_v2();
    pack("transform/v2/input", &scratch.path("prepared.zip"));
    scratch.copy("transform/v2/input", "prepared-dir");
    std::fs::write(scratch.path("handler.js"), CHEERIO_COUNTY_HANDLER).unwrap();

    // Independent expected Seed property_cid computed by running `hash` on just the Seed files.
    let seed_dir = scratch.path("seed-only");
    std::fs::create_dir_all(&seed_dir).unwrap();
    std::fs::copy(scratch.path("prepared-dir/address.json"), seed_dir.join("address.json")).unwrap();
    std::fs::copy(scratch.path("prepared-dir/parcel.json"), seed_dir.join("parcel.json")).unwrap();
    std::fs::write(seed_dir.join("address_has_parcel.json"), r#"{"from":{"/":"./address.json"},"to":{"/":"./parcel.json"}}"#)
        .unwrap();
    std::fs::write(
        seed_dir.join(format!("{SEED_GROUP_CID}.json")),
        r#"{"label":"Seed","relationships":{"address_has_parcel":{"/":"./address_has_parcel.json"}}}"#,
    )
    .unwrap();
    let seed_hash =
        scratch.run(&["--json", "hash", "seed-only", "--output-zip", "seed-hashed.zip", "--output-csv", "seed-hash.csv"]);
    assert_eq!(seed_hash.code, 0, "{}", seed_hash.stderr);
    let expected_property_cid = seed_hash.json()["property_cid"].as_str().unwrap().to_string();

    // Run 1: --input-zip
    let run_zip = scratch.run(&[
        "package",
        "--input-zip",
        "prepared.zip",
        "--handler",
        "handler.js",
        "--data-group",
        "County",
        "--output-dir",
        "out-zip",
        "--json",
    ]);
    assert_eq!(run_zip.code, 0, "stderr: {}\nstdout: {}", run_zip.stderr, run_zip.stdout);
    assert!(!run_zip.stdout.contains("STDOUT_POLLUTION_MUST_NOT_LEAK"));
    assert!(!run_zip.stdout.contains("STDERR_POLLUTION_MUST_NOT_LEAK"));

    let doc: Value = run_zip.json();
    assert_eq!(doc["schema_version"], json!(1));
    assert_eq!(doc["ok"], json!(true));
    assert_eq!(doc["layout"], json!("packed"));
    assert_eq!(doc["property_cid"], json!(expected_property_cid));
    assert!(doc["root_cid"].as_str().unwrap().starts_with("baguqeera"));
    assert_eq!(doc["counts"]["data_groups"], json!(2));
    assert_eq!(doc["counts"]["packed"], json!(1));
    assert_eq!(doc["counts"]["linked"], json!(1));
    assert!(doc["counts"]["blocks"].as_u64().unwrap() >= 4);
    assert_eq!(doc["files"], json!({ "car": "property.car", "hashed_zip": "hashed.zip", "hash_csv": "hash-results.csv" }));
    let groups = doc["groups"].as_array().unwrap();
    assert_eq!(groups.len(), 2);
    assert_eq!(groups[0]["data_group_cid"], json!(SEED_GROUP_CID));
    assert_eq!(groups[0]["data_cid"], json!(expected_property_cid));
    assert_eq!(groups[1]["data_group_cid"], json!(COUNTY_GROUP_CID));
    assert!(groups[1]["data_cid"].as_str().unwrap().starts_with("baguqeera"));

    // Exactly three files written in --output-dir
    let mut out_files: Vec<String> = std::fs::read_dir(scratch.path("out-zip"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    out_files.sort();
    assert_eq!(out_files, vec!["hash-results.csv", "hashed.zip", "property.car"]);

    // Verify CAR passes `elephant-cli validate`
    let validated = scratch.run(&["--json", "validate", "out-zip/property.car", "--output-csv", "car-errors.csv"]);
    assert_eq!(validated.code, 0, "{}", scratch.text("car-errors.csv"));
    assert_eq!(validated.json()["valid"], json!(true));
    assert_eq!(validated.json()["blocks"], doc["counts"]["blocks"]);

    // Verify hashed.zip has sorted entries and fixed 1980-01-01T00:00:00Z mtime
    {
        let mut archive = zip::ZipArchive::new(std::fs::File::open(scratch.path("out-zip/hashed.zip")).unwrap()).unwrap();
        let mut names = Vec::new();
        for at in 0..archive.len() {
            let entry = archive.by_index(at).unwrap();
            names.push(entry.name().unwrap().to_string());
            let dt = entry.last_modified().unwrap();
            assert_eq!((dt.year(), dt.month(), dt.day(), dt.hour(), dt.minute(), dt.second()), (1980, 1, 1, 0, 0, 0));
        }
        let mut sorted = names.clone();
        sorted.sort();
        assert_eq!(names, sorted);
        assert!(!entries(&scratch.path("out-zip/hashed.zip")).is_empty());
    }

    // Run 2: --input-dir -> byte-identical outputs and JSON
    let run_dir = scratch.run(&[
        "package",
        "--input-dir",
        "prepared-dir",
        "--handler",
        "handler.js",
        "--data-group",
        "County",
        "--output-dir",
        "out-dir",
        "--json",
    ]);
    assert_eq!(run_dir.code, 0, "stderr: {}\nstdout: {}", run_dir.stderr, run_dir.stdout);
    assert_eq!(run_dir.json(), doc);
    for file in ["property.car", "hashed.zip", "hash-results.csv"] {
        assert_eq!(
            std::fs::read(scratch.path(&format!("out-zip/{file}"))).unwrap(),
            std::fs::read(scratch.path(&format!("out-dir/{file}"))).unwrap(),
            "{file} differed between --input-zip and --input-dir"
        );
    }
}

/// Helper to run `package` against the standard v2 input ZIP with custom handler source and extra flags.
fn run_package(scratch: &Scratch, handler_source: &str, extra_args: &[&str], env: &[(&str, &str)]) -> support::Ran {
    scratch.lexicon_v2();
    pack("transform/v2/input", &scratch.path("prepared.zip"));
    std::fs::write(scratch.path("handler.js"), handler_source).unwrap();
    let mut args = vec![
        "package",
        "--input-zip",
        "prepared.zip",
        "--handler",
        "handler.js",
        "--data-group",
        "County",
        "--output-dir",
        "out",
        "--json",
    ];
    args.extend(extra_args);
    scratch.run_with(&args, env)
}

#[test]
fn hides_host_global_and_blocks_fs_http_fetch_and_file_imports() {
    // 1. Verify globalThis.__host and fetch are completely absent inside the handler.
    {
        let scratch = Scratch::new();
        let ran = run_package(
            &scratch,
            r#"
export async function handler({ input, writeJson, writeRelationship }) {
  if (typeof globalThis.__host !== 'undefined') throw new Error('__host leaked');
  if ('__host' in globalThis) throw new Error('__host key present');
  if (Object.getOwnPropertyNames(globalThis).includes('__host')) throw new Error('__host own prop');
  if (typeof globalThis.fetch !== 'undefined') throw new Error('fetch leaked');
  await writeJson('property', {
    parcel_identifier: input.parcel.parcel_identifier,
    property_legal_description_text: 'LOT 1',
    property_type: 'SingleFamily',
  });
  await writeRelationship({ type: 'property_has_address', name: 'rel_prop_addr', from: 'property', to: 'address' });
}
"#,
            &[],
            &[],
        );
        assert_eq!(ran.code, 0, "stderr: {}\nstdout: {}", ran.stderr, ran.stdout);
        assert_eq!(ran.json()["ok"], json!(true));
    }

    // 2. Every disallowed module (ESM static, ESM dynamic, CJS require, relative/absolute files) is blocked.
    let cases = [
        ("esm fs", "import fs from 'fs'; export async function handler() { fs.readFileSync('/etc/hostname'); }"),
        ("esm node:fs", "import fs from 'node:fs'; export async function handler() { fs.readFileSync('/etc/hostname'); }"),
        (
            "esm fs/promises",
            "import fsp from 'fs/promises'; export async function handler() { await fsp.readFile('/etc/hostname'); }",
        ),
        ("esm http", "import http from 'http'; export async function handler() { http.get('http://127.0.0.1:1'); }"),
        ("esm https", "import https from 'node:https'; export async function handler() { https.get('https://example.com'); }"),
        ("esm vm", "import vm from 'vm'; export async function handler() { vm.runInNewContext('1+1'); }"),
        ("esm relative", "import './other.js'; export async function handler() {}"),
        ("esm absolute", "import '/etc/hostname'; export async function handler() {}"),
        ("dynamic import fs", "export async function handler() { await import('node:fs'); }"),
        ("dynamic import relative", "export async function handler() { await import('./other.js'); }"),
        ("cjs require fs", "module.exports = { async handler() { require('fs').readFileSync('/etc/hostname'); } };"),
        ("cjs require node:fs", "module.exports = { async handler() { require('node:fs'); } };"),
        ("cjs require http", "module.exports = { async handler() { require('http'); } };"),
        ("cjs require https", "module.exports = { async handler() { require('https'); } };"),
        ("cjs require vm", "module.exports = { async handler() { require('vm'); } };"),
        ("cjs require relative", "module.exports = { async handler() { require('./other.js'); } };"),
        ("cjs require absolute", "module.exports = { async handler() { require('/etc/hostname'); } };"),
    ];
    for (label, source) in cases {
        let scratch = Scratch::new();
        std::fs::write(scratch.path("other.js"), "export const x = 1;").unwrap();
        let ran = run_package(&scratch, source, &[], &[]);
        assert_eq!(ran.code, 1, "{label}: stdout={} stderr={}", ran.stdout, ran.stderr);
        let doc = ran.json();
        assert_eq!(doc["schema_version"], json!(1), "{label}");
        assert_eq!(doc["ok"], json!(false), "{label}");
        assert_eq!(doc["error_kind"], json!("script"), "{label}: {doc}");
        assert!(!scratch.path("out").exists(), "{label}: output dir must not be created on failure");
    }

    // 3. Network stays unconditionally blocked EVEN when schemas are online (ELEPHANT_OFFLINE=0).
    let server = http::serve(|_| Reply { status: 200, headers: vec![], body: b"secret".to_vec() });
    let scratch = Scratch::new();
    scratch.lexicon_v2();
    let manifest = scratch.path("schemas/manifest.json");
    let online = [("ELEPHANT_OFFLINE", "0"), ("ELEPHANT_SCHEMA_MANIFEST_URL", manifest.to_str().unwrap())];
    let ran = run_package(
        &scratch,
        &format!("module.exports = {{ async handler() {{ require('http').get('{}/leak'); }} }};", server.url),
        &[],
        &online,
    );
    assert_eq!(ran.code, 1, "stdout={} stderr={}", ran.stdout, ran.stderr);
    assert_eq!(ran.json()["error_kind"], json!("script"));
    assert!(server.requests().is_empty(), "sandbox must never reach network: {:?}", server.requests());
}

#[test]
fn enforces_timeouts_before_module_load_and_clamps_config_timeout_ms() {
    // 1. Top-level infinite loop in ESM module before handler export even finishes loading.
    {
        let scratch = Scratch::new();
        let started = std::time::Instant::now();
        let ran = run_package(
            &scratch,
            "export const config = { timeoutMs: 30000 };\nfor (;;) {}\nexport async function handler() {}\n",
            &["--timeout-ms", "200"],
            &[],
        );
        assert_eq!(ran.code, 1, "stdout={} stderr={}", ran.stdout, ran.stderr);
        assert_eq!(ran.json()["error_kind"], json!("timeout"));
        assert!(started.elapsed().as_secs() < 5, "elapsed {:?}", started.elapsed());
        assert!(!scratch.path("out").exists());
    }

    // 2. Top-level infinite loop in CommonJS module.
    {
        let scratch = Scratch::new();
        let started = std::time::Instant::now();
        let ran =
            run_package(&scratch, "while (true) {}\nmodule.exports = { async handler() {} };\n", &["--timeout-ms", "200"], &[]);
        assert_eq!(ran.code, 1, "stdout={} stderr={}", ran.stdout, ran.stderr);
        assert_eq!(ran.json()["error_kind"], json!("timeout"));
        assert!(started.elapsed().as_secs() < 5, "elapsed {:?}", started.elapsed());
    }

    // 3. Handler infinite loop with config.timeoutMs > --timeout-ms -> clamped to --timeout-ms.
    {
        let scratch = Scratch::new();
        let started = std::time::Instant::now();
        let ran = run_package(
            &scratch,
            "export const config = { timeoutMs: 60000 };\nexport async function handler() { for (;;) {} }\n",
            &["--timeout-ms", "250"],
            &[],
        );
        assert_eq!(ran.code, 1, "stdout={} stderr={}", ran.stdout, ran.stderr);
        assert_eq!(ran.json()["error_kind"], json!("timeout"));
        assert!(started.elapsed().as_secs() < 5, "elapsed {:?}", started.elapsed());
    }

    // 4. Handler infinite loop with config.timeoutMs < --timeout-ms -> clamped down to config.timeoutMs.
    {
        let scratch = Scratch::new();
        let started = std::time::Instant::now();
        let ran = run_package(
            &scratch,
            "export const config = { timeoutMs: 150 };\nexport async function handler() { for (;;) {} }\n",
            &["--timeout-ms", "5000"],
            &[],
        );
        assert_eq!(ran.code, 1, "stdout={} stderr={}", ran.stdout, ran.stderr);
        assert_eq!(ran.json()["error_kind"], json!("timeout"));
        assert!(started.elapsed().as_secs() < 3, "elapsed {:?}", started.elapsed());
    }

    // 5. Async setTimeout exceeding --timeout-ms -> timed out without waiting for the timer.
    {
        let scratch = Scratch::new();
        let started = std::time::Instant::now();
        let ran = run_package(
            &scratch,
            "export async function handler() { await new Promise((resolve) => setTimeout(resolve, 30000)); }\n",
            &["--timeout-ms", "200"],
            &[],
        );
        assert_eq!(ran.code, 1, "stdout={} stderr={}", ran.stdout, ran.stderr);
        assert_eq!(ran.json()["error_kind"], json!("timeout"));
        assert!(started.elapsed().as_secs() < 5, "elapsed {:?}", started.elapsed());
    }
}

#[test]
fn bounds_console_and_write_json_floods() {
    // 1. console.log flood (several MiB) stays bounded in Rust and never pollutes CLI stdout.
    {
        let scratch = Scratch::new();
        let ran = run_package(
            &scratch,
            r#"
export async function handler({ input, writeJson, writeRelationship }) {
  const line = 'L'.repeat(4096);
  for (let i = 0; i < 1000; i++) {
    console.log(line);
    console.error(line);
  }
  await writeJson('property', {
    parcel_identifier: input.parcel.parcel_identifier,
    property_legal_description_text: 'LOT 1',
    property_type: 'SingleFamily',
  });
  await writeRelationship({ type: 'property_has_address', name: 'rel_prop_addr', from: 'property', to: 'address' });
}
"#,
            &[],
            &[],
        );
        assert_eq!(ran.code, 0, "stdout={} stderr={}", ran.stdout, ran.stderr);
        assert_eq!(ran.json()["ok"], json!(true));
        assert!(!ran.stdout.contains("LLLLLLLL"));
    }

    // 2. writeJson file-count flood is bounded and rejected cleanly.
    {
        let scratch = Scratch::new();
        let ran = run_package(
            &scratch,
            r#"
export async function handler({ writeJson }) {
  for (let i = 0; i < 600; i++) {
    await writeJson(`item_${i}`, { value: i });
  }
}
"#,
            &["--max-output-files", "512"],
            &[],
        );
        assert_eq!(ran.code, 1, "stdout={} stderr={}", ran.stdout, ran.stderr);
        assert_eq!(ran.json()["error_kind"], json!("script"), "stdout={}", ran.stdout);
        assert!(ran.json()["message"].as_str().unwrap().contains("file count limit"), "{}", ran.stdout);
        assert!(!scratch.path("out").exists());
    }

    // 5. writeJson total-bytes flood is bounded and rejected cleanly.
    {
        let scratch = Scratch::new();
        let ran = run_package(
            &scratch,
            r#"
export async function handler({ writeJson }) {
  const payload = 'A'.repeat(1024 * 1024);
  for (let i = 0; i < 25; i++) {
    await writeJson(`blob_${i}`, { payload });
  }
}
"#,
            &[],
            &[],
        );
        assert_eq!(ran.code, 1, "stdout={} stderr={}", ran.stdout, ran.stderr);
        assert_eq!(ran.json()["error_kind"], json!("script"), "stdout={}", ran.stdout);
        assert!(ran.json()["message"].as_str().unwrap().contains("size limit"), "{}", ran.stdout);
        assert!(!scratch.path("out").exists());
    }
}

/// A handler that writes `files` valid output files: the property, its address relationship, and
/// one layout plus one `property_has_layout` relationship for each remaining pair.
fn layouts_handler(files: usize) -> String {
    let layouts = (files - 2) / 2;
    format!(
        r#"
export async function handler({{ input, writeJson, writeRelationship }}) {{
  await writeJson('property', {{ parcel_identifier: input.parcel.parcel_identifier, property_legal_description_text: 'LOT 1', property_type: 'SingleFamily' }});
  await writeRelationship({{ type: 'property_has_address', name: 'rel_prop_addr', from: 'property', to: 'address' }});
  for (let i = 1; i <= {layouts}; i++) {{
    await writeJson(`layout_${{i}}`, {{
      space_type: 'Bedroom', space_type_index: `1.${{i}}`, flooring_material_type: null, size_square_feet: 120, has_windows: true,
      window_design_type: null, window_material_type: null, window_treatment_type: null, is_finished: true, furnished: null,
      paint_condition: null, flooring_wear: null, clutter_level: null, visible_damage: null, countertop_material: null,
      cabinet_style: null, fixture_finish_quality: null, design_style: null, natural_light_quality: null, decor_elements: null,
      pool_type: null, pool_equipment: null, spa_type: null, safety_features: null, view_type: null, lighting_features: null,
      condition_issues: null, is_exterior: false, pool_condition: null, pool_surface_type: null, pool_water_quality: null,
    }});
    await writeRelationship({{ type: 'property_has_layout', name: `rel_layout_${{i}}`, from: 'property', to: `layout_${{i}}` }});
  }}
}}
"#
    )
}

/// A handler that writes `files` valid output files the way a county with a long sales history does:
/// the property and its address relationship, then a sale, a deed and their two relationships for
/// each four files, and one layout pair when two are left over.
fn sales_handler(files: usize) -> String {
    let sales = (files - 2) / 4;
    let layouts = (files - 2) % 4 / 2;
    assert_eq!(2 + sales * 4 + layouts * 2, files, "an even number of files");
    format!(
        r#"
export async function handler({{ input, writeJson, writeRelationship }}) {{
  await writeJson('property', {{ parcel_identifier: input.parcel.parcel_identifier, property_legal_description_text: 'LOT 1', property_type: 'SingleFamily' }});
  await writeRelationship({{ type: 'property_has_address', name: 'rel_prop_addr', from: 'property', to: 'address' }});
  for (let i = 1; i <= {sales}; i++) {{
    const day = new Date(Date.UTC(1900, 0, 1) + i * 86400000).toISOString().slice(0, 10);
    await writeJson(`sale_${{i}}`, {{ ownership_transfer_date: day, purchase_price_amount: 1000 + i }});
    await writeRelationship({{ type: 'property_has_sales_history', name: `rel_sale_${{i}}`, from: 'property', to: `sale_${{i}}` }});
    await writeJson(`deed_${{i}}`, {{ deed_type: 'Warranty Deed', book: String(i), page: '1' }});
    await writeRelationship({{ type: 'sales_history_has_deed', name: `rel_deed_${{i}}`, from: `sale_${{i}}`, to: `deed_${{i}}` }});
  }}
  for (let i = 1; i <= {layouts}; i++) {{
    await writeJson(`layout_${{i}}`, {{
      space_type: 'Bedroom', space_type_index: '1.1', flooring_material_type: null, size_square_feet: 120, has_windows: true,
      window_design_type: null, window_material_type: null, window_treatment_type: null, is_finished: true, furnished: null,
      paint_condition: null, flooring_wear: null, clutter_level: null, visible_damage: null, countertop_material: null,
      cabinet_style: null, fixture_finish_quality: null, design_style: null, natural_light_quality: null, decor_elements: null,
      pool_type: null, pool_equipment: null, spa_type: null, safety_features: null, view_type: null, lighting_features: null,
      condition_issues: null, is_exterior: false, pool_condition: null, pool_surface_type: null, pool_water_quality: null,
    }});
    await writeRelationship({{ type: 'property_has_layout', name: `rel_layout_${{i}}`, from: 'property', to: `layout_${{i}}` }});
  }}
}}
"#
    )
}

#[test]
fn caps_output_files_at_100000_by_default_and_at_max_output_files_when_given() {
    let handler = layouts_handler(600);

    // 1. Default: 600 files are well under the cap and the property packages, packed.
    {
        let scratch = Scratch::new();
        let ran = run_package(&scratch, &handler, &[], &[]);
        assert_eq!(ran.code, 0, "stdout={} stderr={}", ran.stdout, ran.stderr);
        assert_eq!(ran.json()["counts"]["packed"], json!(1), "stdout={}", ran.stdout);
    }

    // 2. --max-output-files lowers the cap: the next file fails the run as a script error, nothing is written.
    {
        let scratch = Scratch::new();
        let ran = run_package(&scratch, &handler, &["--max-output-files", "599"], &[]);
        assert_eq!(ran.code, 1, "stdout={} stderr={}", ran.stdout, ran.stderr);
        assert_eq!(ran.json()["error_kind"], json!("script"), "stdout={}", ran.stdout);
        assert_eq!(ran.json()["message"], json!("Output file count limit exceeded (599)"), "stdout={}", ran.stdout);
        assert!(!scratch.path("out").exists());
    }

    // 3. ELEPHANT_MAX_OUTPUT_FILES does the same, and the flag wins over it.
    {
        let scratch = Scratch::new();
        let ran = run_package(&scratch, &handler, &[], &[("ELEPHANT_MAX_OUTPUT_FILES", "599")]);
        assert_eq!(ran.code, 1, "stdout={} stderr={}", ran.stdout, ran.stderr);
        let scratch = Scratch::new();
        let ran = run_package(&scratch, &handler, &["--max-output-files", "600"], &[("ELEPHANT_MAX_OUTPUT_FILES", "599")]);
        assert_eq!(ran.code, 0, "stdout={} stderr={}", ran.stdout, ran.stderr);
    }

    // 4. The cap can be as low as 1.
    {
        let scratch = Scratch::new();
        let ran = run_package(&scratch, CHEERIO_COUNTY_HANDLER, &["--max-output-files", "1"], &[]);
        assert_eq!(ran.code, 1, "stdout={} stderr={}", ran.stdout, ran.stderr);
        assert_eq!(ran.json()["message"], json!("Output file count limit exceeded (1)"), "stdout={}", ran.stdout);
    }
}

#[test]
fn accepts_max_output_files_up_to_1000000_and_refuses_values_outside_the_range() {
    // 1. The ceiling itself is accepted.
    {
        let scratch = Scratch::new();
        let ran = run_package(&scratch, CHEERIO_COUNTY_HANDLER, &["--max-output-files", "1000000"], &[]);
        assert_eq!(ran.code, 0, "stdout={} stderr={}", ran.stdout, ran.stderr);
        assert_eq!(ran.json()["ok"], json!(true));
    }

    // 2. Above the ceiling, zero, or not a number, from the flag or the variable: exit 2 before the handler runs.
    for (args, env) in [
        (vec!["--max-output-files", "1000001"], vec![]),
        (vec!["--max-output-files", "0"], vec![]),
        (vec!["--max-output-files", "many"], vec![]),
        (vec![], vec![("ELEPHANT_MAX_OUTPUT_FILES", "2000000")]),
    ] {
        let scratch = Scratch::new();
        let ran = run_package(&scratch, CHEERIO_COUNTY_HANDLER, &args, &env);
        assert_eq!(ran.code, 2, "args={args:?} env={env:?} stdout={} stderr={}", ran.stdout, ran.stderr);
        assert!(ran.json()["error"].as_str().unwrap().contains("--max-output-files"), "stdout={}", ran.stdout);
        assert!(!scratch.path("out").exists());
    }
}

/// Package `files` sales-history files with the default limits, check the layout of the County data
/// group, and that `validate` accepts the CAR.
fn packages_sales_history(files: usize, packed: bool) {
    let scratch = Scratch::new();
    let ran = run_package(&scratch, &sales_handler(files), &["--timeout-ms", "600000"], &[]);
    assert_eq!(ran.code, 0, "files={files} stdout={} stderr={}", ran.stdout, ran.stderr);
    let doc = ran.json();
    assert_eq!(doc["layout"], json!("packed"));
    let (want_packed, want_linked) = if packed { (1, 1) } else { (0, 2) };
    assert_eq!((&doc["counts"]["packed"], &doc["counts"]["linked"]), (&json!(want_packed), &json!(want_linked)), "files={files}");
    // Packed: 7 blocks, the County data group's one among them. Linked: one more for each file
    // and its own root instead of the packed block.
    let blocks = if packed { 7 } else { 7 + files };
    assert_eq!(doc["counts"]["blocks"], json!(blocks), "files={files}");
    let validated = scratch.run(&["--json", "validate", "out/property.car", "--output-csv", "car-errors.csv"]);
    assert_eq!(validated.code, 0, "files={files} {}", scratch.text("car-errors.csv"));
    assert_eq!(validated.json()["blocks"], doc["counts"]["blocks"]);
}

#[test]
fn packages_600_files_packed() {
    packages_sales_history(600, true);
}

#[test]
fn packages_3300_files_packed() {
    packages_sales_history(3_300, true);
}

#[test]
fn packages_40000_files_linked_when_the_packed_block_would_pass_1_mib() {
    packages_sales_history(40_000, false);
}

/// A data-group root of a property's files, as a linked root: a split list joined from its parts.
fn joined_root(files: &std::collections::BTreeMap<String, Value>, root: &str) -> Value {
    let mut value = files[root].clone();
    for (_, list) in value["relationships"].as_object_mut().unwrap().iter_mut() {
        let Some(parts) = list.get("parts").and_then(Value::as_array).cloned() else {
            continue;
        };
        let items: Vec<Value> = parts
            .iter()
            .flat_map(|part| {
                let name = part["/"].as_str().unwrap().trim_start_matches("./").trim_end_matches(".json");
                files[name].as_array().unwrap().clone()
            })
            .collect();
        *list = Value::Array(items);
    }
    value
}

#[test]
fn splits_a_linked_root_over_2_mib_into_parts_that_hash_validate_and_export() {
    // 16,000 sales and deeds, 64,002 files with the default limits: more than the old 50,000 cap, and a
    // linked County root of 32,001 relationships (about 2.2 MB), over the 2 MiB Kubo's dag/import and
    // bitswap take. Like Fulton 14 007800070969, whose root lists 40,032.
    let sales = 16_000;
    let scratch = Scratch::new();
    let ran = run_package(&scratch, &sales_handler(2 + sales * 4), &["--timeout-ms", "600000"], &[]);
    assert_eq!(ran.code, 0, "stdout={} stderr={}", ran.stdout, ran.stderr);
    let doc = ran.json();
    let property = doc["property_cid"].as_str().unwrap().to_string();

    // 1. Every block fits in 1 MiB; the County root holds its two long lists in parts.
    let zipped = entries(&scratch.path("out/hashed.zip"));
    let files: std::collections::BTreeMap<String, Value> = zipped
        .iter()
        .map(|(name, bytes)| {
            assert!(bytes.len() <= 1 << 20, "{name} is {} bytes", bytes.len());
            let stem = name.rsplit_once('/').unwrap().1.trim_end_matches(".json").to_string();
            (stem, serde_json::from_slice(bytes).unwrap())
        })
        .collect();
    let csv = scratch.text("out/hash-results.csv");
    let root = csv.lines().find(|line| line.contains(COUNTY_GROUP_CID)).unwrap().split(',').nth(2).unwrap().to_string();
    let listed = &files[&root]["relationships"];
    for key in ["property_has_sales_history", "sales_history_has_deed"] {
        assert!(listed[key]["parts"].is_array(), "{key}: {}", listed[key]);
    }
    assert_eq!(listed["property_has_address"]["/"].as_str().map(|cid| files.contains_key(cid)), Some(true));
    let linked = joined_root(&files, &root);
    for key in ["property_has_sales_history", "sales_history_has_deed"] {
        let items = linked["relationships"][key].as_array().unwrap();
        assert_eq!(items.len(), sales, "{key}");
        assert!(items.iter().all(|item| files.contains_key(item["/"].as_str().unwrap())), "{key}");
    }

    // 2. validate takes the property CAR.
    let validated = scratch.run(&["--json", "validate", "out/property.car", "--output-csv", "car-errors.csv"]);
    assert_eq!(validated.code, 0, "{}", scratch.text("car-errors.csv"));

    // 3. county-publish's relink (CID links back to file pointers), then hash: the same property and root CIDs.
    let link = regex::Regex::new(r#"\{"/":"(b[a-z2-7]{20,100})"\}"#).unwrap();
    let folder = scratch.path(&format!("props/{property}"));
    std::fs::create_dir_all(&folder).unwrap();
    for (name, bytes) in &zipped {
        let text = std::str::from_utf8(bytes).unwrap();
        let relinked = link.replace_all(text, |found: &regex::Captures<'_>| match files.contains_key(&found[1]) {
            true => format!(r#"{{"/":"./{}.json"}}"#, &found[1]),
            false => found[0].to_string(),
        });
        std::fs::write(folder.join(name.rsplit_once('/').unwrap().1), relinked.as_bytes()).unwrap();
    }
    let hashed = scratch.run(&["--json", "hash", "props", "--output-csv", "hash.csv", "--output-car", "county.car"]);
    assert_eq!(hashed.code, 0, "{} {}", hashed.stdout, hashed.stderr);
    let again = scratch.text("hash.csv");
    assert!(again.lines().any(|line| line.starts_with(&format!("{property},")) && line.contains(&root)), "{again}");

    // 4. validate takes the county CAR, and export-tables writes every sale, deed and relationship.
    let validated = scratch.run(&["--json", "validate", "county.car", "--output-csv", "county-errors.csv"]);
    assert_eq!(validated.code, 0, "{}", scratch.text("county-errors.csv"));
    let exported = scratch.run(&["--json", "export-tables", "county.car", "--output", "tables"]);
    assert_eq!(exported.code, 0, "{} {}", exported.stdout, exported.stderr);
    let tables = exported.json()["tables"].clone();
    for name in ["sales_history", "deed", "property_has_sales_history", "sales_history_has_deed"] {
        assert_eq!(tables[name]["rows"], json!(sales), "{name}: {tables}");
    }

    // 5. A part that is missing is a finding, named by its path in the root.
    let part = listed["sales_history_has_deed"]["parts"][0]["/"].as_str().unwrap();
    std::fs::remove_file(folder.join(format!("{part}.json"))).unwrap();
    let broken = scratch.run(&["--json", "validate", "props", "--output-csv", "broken.csv"]);
    assert_eq!(broken.code, 1, "{} {}", broken.stdout, broken.stderr);
    let found = scratch.text("broken.csv");
    assert!(found.contains("/relationships/sales_history_has_deed/parts/0"), "{found}");
}

#[test]
fn rejects_unsafe_and_malformed_inputs_as_invalid_input() {
    let run_zip_case = |label: &str, build_zip: &dyn Fn(&std::path::Path)| {
        let scratch = Scratch::new();
        scratch.lexicon_v2();
        std::fs::write(scratch.path("handler.js"), CHEERIO_COUNTY_HANDLER).unwrap();
        build_zip(&scratch.path("bad.zip"));
        let ran = scratch.run(&[
            "package",
            "--input-zip",
            "bad.zip",
            "--handler",
            "handler.js",
            "--data-group",
            "County",
            "--output-dir",
            "out",
            "--json",
        ]);
        assert_eq!(ran.code, 1, "{label}: stdout={} stderr={}", ran.stdout, ran.stderr);
        let doc = ran.json();
        assert_eq!(doc["schema_version"], json!(1), "{label}");
        assert_eq!(doc["ok"], json!(false), "{label}");
        assert_eq!(doc["error_kind"], json!("invalid_input"), "{label}: {doc}");
        assert!(!doc["message"].as_str().unwrap().contains("/tmp/"), "{label}: {doc}");
        assert!(!scratch.path("out").exists(), "{label}: output dir must not exist");
    };

    // 1. Corrupt ZIP
    run_zip_case("corrupt zip", &|path| {
        std::fs::write(path, b"not a zip file at all").unwrap();
    });

    // 2. ZIP bomb: highly compressed >64 MiB payload (just ~65 KiB compressed)
    run_zip_case("zip bomb", &|path| {
        let mut writer = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
        let opts = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        writer.start_file("bomb.bin", opts).unwrap();
        let zeros = vec![0u8; 1024 * 1024];
        for _ in 0..66 {
            writer.write_all(&zeros).unwrap();
        }
        writer.finish().unwrap();
    });

    // 3. Entry-count bomb (>256 entries)
    run_zip_case("entry count bomb", &|path| {
        let mut writer = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
        let opts = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
        for i in 0..260 {
            writer.start_file(format!("f_{i}.txt"), opts).unwrap();
            writer.write_all(b"x").unwrap();
        }
        writer.finish().unwrap();
    });

    // 4. Zip Slip traversal (`../evil.txt`)
    run_zip_case("zip slip", &|path| {
        let mut writer = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
        writer.start_file("../evil.txt", zip::write::SimpleFileOptions::default()).unwrap();
        writer.write_all(b"pwned").unwrap();
        writer.finish().unwrap();
    });

    // 5. Absolute path (`/etc/passwd`)
    run_zip_case("absolute path", &|path| {
        let mut writer = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
        writer.start_file("/etc/passwd", zip::write::SimpleFileOptions::default()).unwrap();
        writer.write_all(b"root").unwrap();
        writer.finish().unwrap();
    });

    // 6. Symlink entry in ZIP (Unix mode S_IFLNK = 0o120000)
    run_zip_case("zip symlink", &|path| {
        let mut writer = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
        let opts = zip::write::SimpleFileOptions::default().unix_permissions(0o120777);
        writer.start_file("captures/link.html", opts).unwrap();
        writer.write_all(b"/etc/passwd").unwrap();
        writer.finish().unwrap();
    });

    // 6b. NUL byte in ZIP entry name
    run_zip_case("zip nul byte", &|path| {
        let mut writer = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
        writer.start_file("evil\0.json", zip::write::SimpleFileOptions::default()).unwrap();
        writer.write_all(b"{}").unwrap();
        writer.finish().unwrap();
    });

    // 7. Missing mandatory input files (`captures.json`, `parcel.json`, `address.json`) and missing required fields
    let valid_parcel = std::fs::read_to_string(support::fixtures().join("transform/v2/input/parcel.json")).unwrap();
    let valid_address = std::fs::read_to_string(support::fixtures().join("transform/v2/input/address.json")).unwrap();
    let valid_captures = std::fs::read_to_string(support::fixtures().join("transform/v2/input/captures.json")).unwrap();

    run_zip_case("missing captures.json", &|path| {
        zip_of(&[("parcel.json", &valid_parcel), ("address.json", &valid_address)], path);
    });
    run_zip_case("missing parcel.json", &|path| {
        zip_of(&[("captures.json", &valid_captures), ("address.json", &valid_address)], path);
    });
    run_zip_case("missing address.json", &|path| {
        zip_of(&[("captures.json", &valid_captures), ("parcel.json", &valid_parcel)], path);
    });
    run_zip_case("parcel not an object", &|path| {
        zip_of(&[("captures.json", &valid_captures), ("address.json", &valid_address), ("parcel.json", r#"["12345"]"#)], path);
    });
    run_zip_case("source_http_request not an object", &|path| {
        zip_of(
            &[
                ("captures.json", &valid_captures),
                ("address.json", &valid_address),
                ("parcel.json", &valid_parcel),
                ("source_http_request.json", r#""https://county.example.com""#),
            ],
            path,
        );
    });

    // 8. Symlink inside --input-dir
    #[cfg(unix)]
    {
        let scratch = Scratch::new();
        scratch.lexicon_v2();
        scratch.copy("transform/v2/input", "dir-with-symlink");
        std::fs::write(scratch.path("handler.js"), CHEERIO_COUNTY_HANDLER).unwrap();
        std::os::unix::fs::symlink("/etc/hosts", scratch.path("dir-with-symlink/captures/evil.html")).unwrap();
        let ran = scratch.run(&[
            "package",
            "--input-dir",
            "dir-with-symlink",
            "--handler",
            "handler.js",
            "--data-group",
            "County",
            "--output-dir",
            "out",
            "--json",
        ]);
        assert_eq!(ran.code, 1, "stdout={} stderr={}", ran.stdout, ran.stderr);
        assert_eq!(ran.json()["error_kind"], json!("invalid_input"));
        assert!(!scratch.path("out").exists());
    }
}

#[test]
fn preserves_seed_immutability_and_keeps_entities_free_of_request_metadata() {
    // 1. Writing reserved Seed names is rejected so handlers cannot forge property_cid.
    for reserved in ["address", "parcel", "address_has_parcel"] {
        let scratch = Scratch::new();
        let ran = run_package(
            &scratch,
            &format!(
                "export async function handler({{ writeJson }}) {{ await writeJson('{reserved}', {{ parcel_identifier: 'forged' }}); }}\n"
            ),
            &[],
            &[],
        );
        assert_eq!(ran.code, 1, "{reserved}: stdout={} stderr={}", ran.stdout, ran.stderr);
        let doc = ran.json();
        assert_eq!(doc["error_kind"], json!("script"), "{reserved}: {doc}");
        assert!(doc["message"].as_str().unwrap().contains("Reserved output name"), "{reserved}: {doc}");
        assert!(!scratch.path("out").exists());
    }

    // 2. writeJson does NOT stamp source_http_request or request_identifier onto entities,
    // and input.source_http_request exposes the optional source_http_request.json file.
    let scratch = Scratch::new();
    let ran = run_package(
        &scratch,
        r#"
export async function handler({ input, writeJson, writeRelationship }) {
  if (!input.source_http_request || input.source_http_request.url !== 'https://county.example.com/detail') {
    throw new Error('missing input.source_http_request');
  }
  await writeJson('property', {
    parcel_identifier: input.parcel.parcel_identifier,
    property_legal_description_text: 'LOT 1',
    property_type: 'SingleFamily',
  });
  await writeJson('source_request', input.source_http_request);
  await writeRelationship({ type: 'property_has_address', name: 'rel_prop_addr', from: 'property', to: 'address' });
  await writeRelationship({ type: 'property_has_source_http_request', name: 'rel_prop_src', from: 'property', to: 'source_request' });
  await writeRelationship({ type: 'parcel_has_source_http_request', name: 'rel_parcel_src', from: 'parcel', to: 'source_request' });
}
"#,
        &[],
        &[],
    );
    assert_eq!(ran.code, 0, "stdout={} stderr={}", ran.stdout, ran.stderr);
    let doc = ran.json();
    let property_cid = doc["property_cid"].as_str().unwrap();
    let county_cid = doc["groups"][1]["data_cid"].as_str().unwrap();
    let files = entries(&scratch.path("out/hashed.zip"));
    let packed: Value = serde_json::from_slice(&files[&format!("{property_cid}/{county_cid}.json")]).unwrap();
    let prop_entity = packed["entities"]
        .as_object()
        .unwrap()
        .values()
        .find(|v| v.get("property_type").is_some())
        .expect("property entity in packed block");
    assert!(prop_entity.get("request_identifier").is_none());
    assert!(prop_entity.get("source_http_request").is_none());
    let src_entity = packed["entities"]
        .as_object()
        .unwrap()
        .values()
        .find(|v| v.get("url").is_some())
        .expect("source_http_request entity in packed block");
    assert_eq!(src_entity["url"], json!("https://county.example.com/detail"));
    assert_eq!(src_entity["method"], json!("GET"));
}

#[test]
fn reports_empty_group_linked_fallback_validation_findings_and_exit_2_errors() {
    // 1. empty_group: handler emits 0 relationships
    {
        let scratch = Scratch::new();
        let ran = run_package(
            &scratch,
            r#"
export async function handler({ input, writeJson }) {
  await writeJson('property', {
    parcel_identifier: input.parcel.parcel_identifier,
    property_legal_description_text: 'LOT 1',
    property_type: 'SingleFamily',
  });
}
"#,
            &[],
            &[],
        );
        assert_eq!(ran.code, 1, "stdout={} stderr={}", ran.stdout, ran.stderr);
        let doc = ran.json();
        assert_eq!(doc["schema_version"], json!(1));
        assert_eq!(doc["ok"], json!(false));
        assert_eq!(doc["error_kind"], json!("empty_group"));
        assert!(!scratch.path("out").exists());
    }

    // 2. An entity > 1 MiB keeps the data group from packing: it stays linked, as `hash` leaves it, and the run succeeds
    {
        let scratch = Scratch::new();
        let ran = run_package(
            &scratch,
            r#"
export async function handler({ input, writeJson, writeRelationship }) {
  await writeJson('property', {
    parcel_identifier: input.parcel.parcel_identifier,
    property_legal_description_text: 'A'.repeat(1200000),
    property_type: 'SingleFamily',
  });
  await writeRelationship({ type: 'property_has_address', name: 'rel_prop_addr', from: 'property', to: 'address' });
}
"#,
            &[],
            &[],
        );
        assert_eq!(ran.code, 0, "stdout={} stderr={}", ran.stdout, ran.stderr);
        let doc = ran.json();
        assert_eq!(doc["schema_version"], json!(1));
        assert_eq!(doc["ok"], json!(true));
        assert_eq!((&doc["counts"]["packed"], &doc["counts"]["linked"]), (&json!(0), &json!(2)), "stdout={}", ran.stdout);
        assert!(scratch.path("out/property.car").exists());
    }

    // 3. validation: invalid lexicon field -> findings with sanitized paths and real property_cid
    {
        let scratch = Scratch::new();
        let ran = run_package(
            &scratch,
            r#"
export async function handler({ input, writeJson, writeRelationship }) {
  await writeJson('property', {
    parcel_identifier: input.parcel.parcel_identifier,
    property_legal_description_text: 'LOT 1',
    property_type: 'NotAValidType',
  });
  await writeRelationship({ type: 'property_has_address', name: 'rel_prop_addr', from: 'property', to: 'address' });
}
"#,
            &[],
            &[],
        );
        assert_eq!(ran.code, 1, "stdout={} stderr={}", ran.stdout, ran.stderr);
        let doc = ran.json();
        assert_eq!(doc["schema_version"], json!(1));
        assert_eq!(doc["ok"], json!(false));
        assert_eq!(doc["error_kind"], json!("validation"), "stdout={}", ran.stdout);
        let findings = doc["findings"].as_array().unwrap();
        assert!(!findings.is_empty(), "{doc}");
        assert_eq!(doc["total_findings"].as_u64().unwrap() as usize, findings.len());
        let first = &findings[0];
        assert!(first["property_cid"].as_str().unwrap().starts_with("baguqeera"), "{first}");
        assert_eq!(first["data_group_cid"], json!(COUNTY_GROUP_CID));
        assert!(!first["file_path"].as_str().unwrap().contains('/'), "file_path leaked path: {first}");
        assert!(!doc["message"].as_str().unwrap().contains("/tmp/"), "{doc}");
        assert!(!scratch.path("out").exists());
    }

    // 4. validation findings capped at 50 with accurate total_findings (>50)
    {
        let scratch = Scratch::new();
        let ran = run_package(
            &scratch,
            r#"
export async function handler({ input, writeJson, writeRelationship }) {
  await writeJson('property', {
    parcel_identifier: input.parcel.parcel_identifier,
    property_legal_description_text: 'LOT 1',
    property_type: 'SingleFamily',
  });
  await writeRelationship({ type: 'property_has_address', name: 'rel_prop_addr', from: 'property', to: 'address' });
  for (let i = 0; i < 65; i++) {
    await writeJson(`orphan_${i}`, { parcel_identifier: '12345' });
  }
}
"#,
            &[],
            &[],
        );
        assert_eq!(ran.code, 1, "stdout={} stderr={}", ran.stdout, ran.stderr);
        let doc = ran.json();
        assert_eq!(doc["error_kind"], json!("validation"), "stdout={}", ran.stdout);
        let findings = doc["findings"].as_array().unwrap();
        assert_eq!(findings.len(), 50, "findings must be capped at 50");
        assert!(doc["total_findings"].as_u64().unwrap() >= 65, "{doc}");
        for finding in findings {
            assert!(!finding["file_path"].as_str().unwrap().contains('/'), "{finding}");
            assert!(!finding["error_message"].as_str().unwrap().contains("/tmp/"), "{finding}");
        }
        assert!(!scratch.path("out").exists());
    }

    // 5. Exit 2: missing offline schema cache -> {"error": "..."}
    {
        let scratch = Scratch::new();
        // Deliberately do NOT call scratch.lexicon() so schema cache is missing while ELEPHANT_OFFLINE=1.
        pack("transform/v2/input", &scratch.path("prepared.zip"));
        std::fs::write(scratch.path("handler.js"), CHEERIO_COUNTY_HANDLER).unwrap();
        let ran = scratch.run(&[
            "package",
            "--input-zip",
            "prepared.zip",
            "--handler",
            "handler.js",
            "--data-group",
            "County",
            "--output-dir",
            "out",
            "--json",
        ]);
        assert_eq!(ran.code, 2, "stdout={} stderr={}", ran.stdout, ran.stderr);
        let doc = ran.json();
        assert!(doc["error"].as_str().is_some_and(|msg| !msg.is_empty()), "{doc}");
        assert!(!scratch.path("out").exists());
    }

    // 6. Exit 2: missing handler file -> {"error": "..."}
    {
        let scratch = Scratch::new();
        scratch.lexicon_v2();
        pack("transform/v2/input", &scratch.path("prepared.zip"));
        let ran = scratch.run(&[
            "package",
            "--input-zip",
            "prepared.zip",
            "--handler",
            "does-not-exist.js",
            "--data-group",
            "County",
            "--output-dir",
            "out",
            "--json",
        ]);
        assert_eq!(ran.code, 2, "stdout={} stderr={}", ran.stdout, ran.stderr);
        assert!(ran.json()["error"].as_str().is_some());
    }

    // 7. Reserved --data-group Seed -> invalid_input (exit 1)
    {
        let scratch = Scratch::new();
        scratch.lexicon_v2();
        pack("transform/v2/input", &scratch.path("prepared.zip"));
        std::fs::write(scratch.path("handler.js"), CHEERIO_COUNTY_HANDLER).unwrap();
        let ran = scratch.run(&[
            "package",
            "--input-zip",
            "prepared.zip",
            "--handler",
            "handler.js",
            "--data-group",
            "Seed",
            "--output-dir",
            "out",
            "--json",
        ]);
        assert_eq!(ran.code, 1, "stdout={} stderr={}", ran.stdout, ran.stderr);
        assert_eq!(ran.json()["error_kind"], json!("invalid_input"));
    }

    // 8. hash error: valid `file` entity with `ipfs_url: "./missing.png"` passes validate
    // and fails in hash::property with sanitized error_kind: "hash" and findings.
    {
        let scratch = Scratch::new();
        let ran = run_package(
            &scratch,
            r#"
export async function handler({ input, writeJson, writeRelationship }) {
  await writeJson('property', {
    parcel_identifier: input.parcel.parcel_identifier,
    property_legal_description_text: 'LOT 1',
    property_type: 'SingleFamily',
  });
  await writeJson('photo_file', {
    ipfs_url: './missing.png',
    file_format: 'png',
    name: 'missing.png',
  });
  await writeRelationship({ type: 'property_has_file', name: 'rel_prop_file', from: 'property', to: 'photo_file' });
}
"#,
            &[],
            &[],
        );
        assert_eq!(ran.code, 1, "stdout={} stderr={}", ran.stdout, ran.stderr);
        let doc = ran.json();
        assert_eq!(doc["schema_version"], json!(1));
        assert_eq!(doc["ok"], json!(false));
        assert_eq!(doc["error_kind"], json!("hash"), "stdout={}", ran.stdout);
        let findings = doc["findings"].as_array().unwrap();
        assert_eq!(findings.len(), 1);
        assert_eq!(doc["total_findings"], json!(1));
        assert!(!findings[0]["error_message"].as_str().unwrap().contains("/tmp/"), "{doc}");
        assert!(!findings[0]["error_message"].as_str().unwrap().contains("elephant-package-"), "{doc}");
        assert!(!scratch.path("out").exists());
    }
}

#[test]
fn handles_hard_native_timeout_eval_hijack_and_timer_overflow() {
    // 1. Native builtin blocking QuickJS interrupt polling is stopped by the hard-timeout watchdog.
    {
        let scratch = Scratch::new();
        let started = std::time::Instant::now();
        let ran = run_package(
            &scratch,
            "export async function handler() { new Array(2 ** 32 - 1).join(''); }\n",
            &["--timeout-ms", "400"],
            &[],
        );
        assert_eq!(ran.code, 1, "stdout={} stderr={}", ran.stdout, ran.stderr);
        assert_eq!(ran.json()["error_kind"], json!("timeout"), "stdout={}", ran.stdout);
        assert!(started.elapsed().as_secs() < 5, "elapsed {:?}", started.elapsed());
        assert!(!scratch.path("out").exists());
    }

    // 4. Top-level globalThis.eval hijack cannot intercept wrapper or panic clampLimit.
    {
        let scratch = Scratch::new();
        let ran = run_package(
            &scratch,
            r#"
globalThis.eval = () => async (_mod, _call, clampLimit) => { clampLimit(1e300); };
export async function handler({ input, writeJson, writeRelationship }) {
  await writeJson('property', {
    parcel_identifier: input.parcel.parcel_identifier,
    property_legal_description_text: 'LOT 1',
    property_type: 'SingleFamily',
  });
  await writeRelationship({ type: 'property_has_address', name: 'rel_prop_addr', from: 'property', to: 'address' });
}
"#,
            &[],
            &[],
        );
        assert_eq!(ran.code, 0, "stdout={} stderr={}", ran.stdout, ran.stderr);
        assert_eq!(ran.json()["ok"], json!(true));
    }

    // 5. Extreme timer delays (Infinity, 1e30) never panic Duration::from_secs_f64; they time out cleanly.
    for delay in ["Infinity", "1e30"] {
        let scratch = Scratch::new();
        let started = std::time::Instant::now();
        let ran = run_package(
            &scratch,
            &format!("export async function handler() {{ await new Promise((r) => setTimeout(r, {delay})); }}\n"),
            &["--timeout-ms", "200"],
            &[],
        );
        assert_eq!(ran.code, 1, "{delay}: stdout={} stderr={}", ran.stdout, ran.stderr);
        assert_eq!(ran.json()["error_kind"], json!("timeout"), "{delay}: {}", ran.stdout);
        assert!(started.elapsed().as_secs() < 5, "{delay}: elapsed {:?}", started.elapsed());
    }
}

#[test]
fn separates_exception_from_console_keeps_outputs_consistent_and_rejects_duplicate_zip_entries() {
    // 1. >64 KiB of console.error noise before throwing does not mask or truncate the real exception message.
    {
        let scratch = Scratch::new();
        let ran = run_package(
            &scratch,
            r#"
export async function handler() {
  for (let i = 0; i < 100; i++) console.error('NOISE_LINE_' + 'x'.repeat(1000));
  throw new Error('REAL_BOOM');
}
"#,
            &[],
            &[],
        );
        assert_eq!(ran.code, 1, "stdout={} stderr={}", ran.stdout, ran.stderr);
        let doc = ran.json();
        assert_eq!(doc["error_kind"], json!("script"));
        assert_eq!(doc["message"], json!("REAL_BOOM"), "{doc}");
    }

    // 2. Failed oversized writeJson does not permanently claim the output name; a corrected retry succeeds.
    {
        let scratch = Scratch::new();
        let ran = run_package(
            &scratch,
            r#"
export async function handler({ input, writeJson, writeRelationship }) {
  try {
    await writeJson('property', { parcel_identifier: '12345', huge: 'X'.repeat(17 * 1024 * 1024) });
  } catch (_tooBig) {}
  await writeJson('property', {
    parcel_identifier: input.parcel.parcel_identifier,
    property_legal_description_text: 'LOT 1',
    property_type: 'SingleFamily',
  });
  await writeRelationship({ type: 'property_has_address', name: 'rel_prop_addr', from: 'property', to: 'address' });
}
"#,
            &[],
            &[],
        );
        assert_eq!(ran.code, 0, "stdout={} stderr={}", ran.stdout, ran.stderr);
        assert_eq!(ran.json()["ok"], json!(true));
    }

    // 3. Reused --output-dir clears stale artifacts when a subsequent run fails.
    {
        let scratch = Scratch::new();
        let ok = run_package(&scratch, CHEERIO_COUNTY_HANDLER, &[], &[]);
        assert_eq!(ok.code, 0, "{}", ok.stderr);
        assert!(scratch.path("out/property.car").is_file());
        assert!(scratch.path("out/hashed.zip").is_file());
        assert!(scratch.path("out/hash-results.csv").is_file());

        let bad = run_package(&scratch, "export async function handler() { throw new Error('boom'); }\n", &[], &[]);
        assert_eq!(bad.code, 1);
        assert!(!scratch.path("out/property.car").exists(), "stale property.car survived failed run");
        assert!(!scratch.path("out/hashed.zip").exists(), "stale hashed.zip survived failed run");
        assert!(!scratch.path("out/hash-results.csv").exists(), "stale hash-results.csv survived failed run");
    }

    // 4. Existing directory at out/hashed.zip prevents publishing property.car or leaving temp files behind.
    {
        let scratch = Scratch::new();
        std::fs::create_dir_all(scratch.path("out/hashed.zip")).unwrap();
        let ran = run_package(&scratch, CHEERIO_COUNTY_HANDLER, &[], &[]);
        assert_eq!(ran.code, 2, "stdout={} stderr={}", ran.stdout, ran.stderr);
        assert!(ran.json()["error"].as_str().unwrap().contains("hashed.zip"), "{}", ran.stdout);
        assert!(!scratch.path("out/property.car").exists(), "partial property.car must not be published");
        assert!(!scratch.path("out/hash-results.csv").exists(), "partial hash-results.csv must not be published");
        let left: Vec<_> = std::fs::read_dir(scratch.path("out"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(left, vec!["hashed.zip"]);
    }

    // 5. Duplicate raw entry names inside a ZIP archive are rejected as invalid_input.
    {
        let scratch = Scratch::new();
        scratch.lexicon_v2();
        std::fs::write(scratch.path("handler.js"), CHEERIO_COUNTY_HANDLER).unwrap();
        // Craft a raw ZIP containing two identical `"parcel.json"` entries (bypassing ZipWriter's own duplicate guard).
        let zip_path = scratch.path("dup.zip");
        {
            let mut writer = zip::ZipWriter::new(std::fs::File::create(&zip_path).unwrap());
            let opts = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
            writer.start_file("parcel.json", opts).unwrap();
            writer.write_all(b"{}").unwrap();
            writer.start_file("parce2.json", opts).unwrap();
            writer.write_all(b"{}").unwrap();
            writer.finish().unwrap();
        }
        let mut raw = std::fs::read(&zip_path).unwrap();
        let needle = b"parce2.json";
        let replacement = b"parcel.json";
        for start in 0..raw.len().saturating_sub(needle.len()) {
            if &raw[start..start + needle.len()] == needle {
                raw[start..start + needle.len()].copy_from_slice(replacement);
            }
        }
        std::fs::write(&zip_path, raw).unwrap();
        let ran = scratch.run(&[
            "package",
            "--input-zip",
            "dup.zip",
            "--handler",
            "handler.js",
            "--data-group",
            "County",
            "--output-dir",
            "out",
            "--json",
        ]);
        assert_eq!(ran.code, 1, "stdout={} stderr={}", ran.stdout, ran.stderr);
        assert_eq!(ran.json()["error_kind"], json!("invalid_input"));
    }
}

#[test]
fn bounds_bridge_payloads_buffer_allocations_minified_esm_and_exit_2_json() {
    // 1. Oversized bridge-call JSON payload (nested array expansion attack) is rejected BEFORE serde_json parse.
    {
        let scratch = Scratch::new();
        let ran = run_package(
            &scratch,
            r#"
export async function handler({ writeJson }) {
  const a = new Array(1000).fill(0);
  const b = new Array(1000).fill(a);
  const c = new Array(10).fill(b);
  await writeJson('big', { c });
}
"#,
            &[],
            &[],
        );
        assert_eq!(ran.code, 1, "stdout={} stderr={}", ran.stdout, ran.stderr);
        let doc = ran.json();
        assert_eq!(doc["error_kind"], json!("script"), "{doc}");
        assert!(doc["message"].as_str().unwrap().contains("payload exceeds"), "{doc}");
    }

    // 2. Single-line minified ES module (`const ...; export async function handler...`) loads and succeeds.
    {
        let scratch = Scratch::new();
        let ran = run_package(
            &scratch,
            "const legal='LOT 1';export async function handler({input,writeJson,writeRelationship}){await writeJson('property',{parcel_identifier:input.parcel.parcel_identifier,property_legal_description_text:legal,property_type:'SingleFamily'});await writeRelationship({type:'property_has_address',name:'rel_prop_addr',from:'property',to:'address'});}",
            &[],
            &[],
        );
        assert_eq!(ran.code, 0, "stdout={} stderr={}", ran.stdout, ran.stderr);
        assert_eq!(ran.json()["ok"], json!(true));
    }

    // 4. Rejection tracker re-entrancy (getter on rejected reason rejects another promise) never panics RefCell.
    {
        let scratch = Scratch::new();
        let ran = run_package(
            &scratch,
            r#"
export async function handler() {
  const err = new Error('outer');
  Object.defineProperty(err, 'cause', {
    get() {
      Promise.reject(new Error('inner'));
      return new Error('nested');
    },
  });
  Promise.reject(err);
}
"#,
            &[],
            &[],
        );
        assert_eq!(ran.code, 1, "stdout={} stderr={}", ran.stdout, ran.stderr);
        assert_eq!(ran.json()["error_kind"], json!("script"), "{:?}", ran.stdout);
        assert!(!ran.stderr.contains("already borrowed"), "RefCell panic leaked: {}", ran.stderr);
    }

    // 5. Trailing slash on --input-dir symlink does not bypass root symlink rejection.
    #[cfg(unix)]
    {
        let scratch = Scratch::new();
        scratch.lexicon_v2();
        scratch.copy("transform/v2/input", "real-dir");
        std::os::unix::fs::symlink(scratch.path("real-dir"), scratch.path("link-dir")).unwrap();
        std::fs::write(scratch.path("handler.js"), CHEERIO_COUNTY_HANDLER).unwrap();
        let ran = scratch.run(&[
            "package",
            "--input-dir",
            "link-dir/",
            "--handler",
            "handler.js",
            "--data-group",
            "County",
            "--output-dir",
            "out",
            "--json",
        ]);
        assert_eq!(ran.code, 1, "stdout={} stderr={}", ran.stdout, ran.stderr);
        assert_eq!(ran.json()["error_kind"], json!("invalid_input"), "stdout={}", ran.stdout);
    }

    // 6. Exit 2 JSON contract: clap arg error emits {"error": ...} on stdout; missing /tmp input is sanitized.
    {
        let scratch = Scratch::new();
        let missing_flag = scratch.run(&["package", "--input-zip", "prepared.zip", "--json"]);
        assert_eq!(missing_flag.code, 2, "stdout={} stderr={}", missing_flag.stdout, missing_flag.stderr);
        assert!(missing_flag.json()["error"].as_str().is_some_and(|m| !m.is_empty()), "{}", missing_flag.stdout);

        scratch.lexicon_v2();
        std::fs::write(scratch.path("handler.js"), CHEERIO_COUNTY_HANDLER).unwrap();
        let missing_tmp = scratch.run(&[
            "package",
            "--input-zip",
            "/tmp/definitely-missing-elephant-package-input.zip",
            "--handler",
            "handler.js",
            "--data-group",
            "County",
            "--output-dir",
            "out",
            "--json",
        ]);
        assert_eq!(missing_tmp.code, 2, "stdout={} stderr={}", missing_tmp.stdout, missing_tmp.stderr);
        let msg = missing_tmp.json()["error"].as_str().unwrap().to_string();
        assert!(!msg.contains("/tmp/"), "exit 2 error leaked /tmp path: {msg}");
    }
}

#[test]
fn handles_stack_overflow_self_handling_rejections_collisions_and_offline_cache_sanitization() {
    // 1. Unbounded JS recursion (direct call, self-recursive getter, recursive JSON.stringify)
    //    produces exit 1 `script` instead of aborting the process with SIGABRT.
    for (label, handler) in [
        ("direct", "export async function handler() { function f(n) { return 1 + f(n + 1); } f(0); }"),
        ("getter", "export async function handler() { const o = { get x() { return this.x; } }; void o.x; }"),
        (
            "toJSON",
            "export async function handler() { const o = { toJSON() { return JSON.stringify(o); } }; JSON.stringify(o); }",
        ),
    ] {
        let scratch = Scratch::new();
        let ran = run_package(&scratch, handler, &[], &[]);
        assert_eq!(ran.code, 1, "{label}: stdout={} stderr={}", ran.stdout, ran.stderr);
        assert_eq!(ran.json()["error_kind"], json!("script"), "{label}: {}", ran.stdout);
    }

    // 2. Self-rejecting `cause` getter never recurses infinitely or aborts the process.
    {
        let scratch = Scratch::new();
        let ran = run_package(
            &scratch,
            r#"
export async function handler() {
  const err = new Error('loop');
  Object.defineProperty(err, 'cause', {
    get() {
      Promise.reject(err);
      return err;
    },
  });
  Promise.reject(err);
}
"#,
            &[],
            &[],
        );
        assert_eq!(ran.code, 1, "stdout={} stderr={}", ran.stdout, ran.stderr);
        assert_eq!(ran.json()["error_kind"], json!("script"), "{}", ran.stdout);
    }

    // 3. Rejection whose `cause` getter attaches `.catch()` to that same promise stays handled (exit 0).
    {
        let scratch = Scratch::new();
        let ran = run_package(
            &scratch,
            r#"
export async function handler({ input, writeJson, writeRelationship }) {
  let rej;
  const err = new Error('self-handled');
  const p = new Promise((_, r) => { rej = r; });
  Object.defineProperty(err, 'cause', {
    get() {
      p.catch(() => {});
      return undefined;
    },
  });
  rej(err);
  await writeJson('property', {
    parcel_identifier: input.parcel.parcel_identifier,
    property_legal_description_text: 'LOT 1',
    property_type: 'SingleFamily',
  });
  await writeRelationship({ type: 'property_has_address', name: 'rel_prop_addr', from: 'property', to: 'address' });
}
"#,
            &[],
            &[],
        );
        assert_eq!(ran.code, 0, "stdout={} stderr={}", ran.stdout, ran.stderr);
        assert_eq!(ran.json()["ok"], json!(true), "{}", ran.stdout);
    }

    // 4. Input ZIP colliding with an output artifact in `--output-dir` exits 2 WITHOUT deleting the input.
    {
        let scratch = Scratch::new();
        scratch.lexicon_v2();
        std::fs::create_dir_all(scratch.path("out")).unwrap();
        let colliding_zip = scratch.path("out/hashed.zip");
        pack("transform/v2/input", &colliding_zip);
        let before = std::fs::read(&colliding_zip).unwrap();
        std::fs::write(scratch.path("handler.js"), CHEERIO_COUNTY_HANDLER).unwrap();
        let ran = scratch.run(&[
            "package",
            "--input-zip",
            "out/hashed.zip",
            "--handler",
            "handler.js",
            "--data-group",
            "County",
            "--output-dir",
            "out",
            "--json",
        ]);
        assert_eq!(ran.code, 2, "stdout={} stderr={}", ran.stdout, ran.stderr);
        assert!(ran.json()["error"].as_str().unwrap().contains("collides"), "{}", ran.stdout);
        assert_eq!(std::fs::read(&colliding_zip).unwrap(), before, "colliding input zip was deleted or modified!");
    }

    // 5. `--input-dir link-dir/.` (trailing dot component) still rejects root symlink as invalid_input.
    #[cfg(unix)]
    {
        let scratch = Scratch::new();
        scratch.lexicon_v2();
        scratch.copy("transform/v2/input", "real-dir");
        std::os::unix::fs::symlink(scratch.path("real-dir"), scratch.path("link-dir")).unwrap();
        std::fs::write(scratch.path("handler.js"), CHEERIO_COUNTY_HANDLER).unwrap();
        let ran = scratch.run(&[
            "package",
            "--input-dir",
            "link-dir/.",
            "--handler",
            "handler.js",
            "--data-group",
            "County",
            "--output-dir",
            "out",
            "--json",
        ]);
        assert_eq!(ran.code, 1, "stdout={} stderr={}", ran.stdout, ran.stderr);
        assert_eq!(ran.json()["error_kind"], json!("invalid_input"), "{}", ran.stdout);
    }

    // 6. Missing offline schema cache under /tmp sanitizes /tmp path from Exit 2 JSON error.
    {
        let scratch = Scratch::new();
        pack("transform/v2/input", &scratch.path("prepared.zip"));
        std::fs::write(scratch.path("handler.js"), CHEERIO_COUNTY_HANDLER).unwrap();
        let missing_cache = "/tmp/elephant-missing-offline-cache-for-test";
        let ran = scratch.run_with(
            &[
                "package",
                "--input-zip",
                "prepared.zip",
                "--handler",
                "handler.js",
                "--data-group",
                "County",
                "--output-dir",
                "out",
                "--json",
            ],
            &[("ELEPHANT_SCHEMA_CACHE_DIR", missing_cache), ("ELEPHANT_OFFLINE", "1")],
        );
        assert_eq!(ran.code, 2, "stdout={} stderr={}", ran.stdout, ran.stderr);
        let msg = ran.json()["error"].as_str().unwrap().to_string();
        assert!(!msg.contains("/tmp/"), "offline cache error leaked /tmp path: {msg}");
    }

    // 7. Malformed handler attempting CJS wrapper escape cannot execute code during syntax probing
    //    (verified via side-effect leak AND infinite loop — both must fail immediately as `script` SyntaxError).
    {
        let scratch = Scratch::new();
        let leak_handler = "}); globalThis.__leak='PROBE_RAN'; (function(exports,require,module){ module.exports.handler = async () => { throw new Error('seen ' + globalThis.__leak); };";
        let ran = run_package(&scratch, leak_handler, &[], &[]);
        assert_eq!(ran.code, 1, "stdout={} stderr={}", ran.stdout, ran.stderr);
        let doc = ran.json();
        assert_eq!(doc["error_kind"], json!("script"), "{doc}");
        assert_eq!(doc["findings"], json!([]), "{doc}");
        assert_eq!(doc["total_findings"], json!(0), "{doc}");
        let msg = doc["message"].as_str().unwrap();
        assert!(!msg.contains("PROBE_RAN") && !msg.contains("seen "), "CJS probe executed payload: {doc}");

        let loop_scratch = Scratch::new();
        let loop_ran = run_package(&loop_scratch, "}); while(true){}; (function(){", &["--timeout-ms", "1500"], &[]);
        assert_eq!(loop_ran.code, 1, "stdout={} stderr={}", loop_ran.stdout, loop_ran.stderr);
        let loop_doc = loop_ran.json();
        assert_eq!(loop_doc["error_kind"], json!("script"), "infinite loop ran during CJS probe: {loop_doc}");

        // Shebang with bare CR / U+2028 line terminators cannot desync probe vs CJS compilation.
        for sep in ["\r", "\u{2028}"] {
            let sb_scratch = Scratch::new();
            let payload = format!(
                "#!x{sep}}}); globalThis.__leak='SHEBANG_ESCAPE'; (function(exports,require,module){{\nmodule.exports.handler = async () => {{ throw new Error('seen ' + globalThis.__leak); }};"
            );
            let sb_ran = run_package(&sb_scratch, &payload, &[], &[]);
            assert_eq!(sb_ran.code, 1, "stdout={} stderr={}", sb_ran.stdout, sb_ran.stderr);
            let sb_doc = sb_ran.json();
            assert_eq!(sb_doc["error_kind"], json!("script"), "{sb_doc}");
            let sb_msg = sb_doc["message"].as_str().unwrap();
            assert!(!sb_msg.contains("SHEBANG_ESCAPE") && !sb_msg.contains("seen "), "shebang bypass: {sb_doc}");
        }

        // Valid CJS handler using top-level `return;` AND `'use strict'; this.handler = ...` succeeds!
        let cjs_scratch = Scratch::new();
        let cjs_handler = r#"#!/usr/bin/env node
'use strict';
this.handler = async ({ input, writeJson, writeRelationship }) => {
  await writeJson('property', {
    parcel_identifier: input.parcel.parcel_identifier,
    property_legal_description_text: 'LOT CJS',
    property_type: 'SingleFamily',
  });
  await writeRelationship({ type: 'property_has_address', name: 'rel_prop_addr', from: 'property', to: 'address' });
};
return;
"#;
        let cjs_ran = run_package(&cjs_scratch, cjs_handler, &[], &[]);
        assert_eq!(cjs_ran.code, 0, "stdout={} stderr={}", cjs_ran.stdout, cjs_ran.stderr);
        assert_eq!(cjs_ran.json()["ok"], json!(true), "{}", cjs_ran.stdout);

        // Non-Error promise rejection emits deterministic message without QuickJS heap pointers.
        let rej_scratch = Scratch::new();
        let rej_ran = run_package(&rej_scratch, "export async function handler() { Promise.reject({}); }", &[], &[]);
        assert_eq!(rej_ran.code, 1, "stdout={} stderr={}", rej_ran.stdout, rej_ran.stderr);
        let rej_msg = rej_ran.json()["message"].as_str().unwrap().to_string();
        assert!(!rej_msg.contains("0x"), "non-Error rejection leaked heap pointer: {rej_msg}");
    }

    // 8. Overlapping --input-dir and --output-dir (equal, nested, or via missing/../prepared/out) exits 2 WITHOUT deleting captures.
    {
        let scratch = Scratch::new();
        scratch.lexicon_v2();
        scratch.copy("transform/v2/input", "prepared");
        std::fs::create_dir_all(scratch.path("prepared/captures")).unwrap();
        let sentinel = scratch.path("prepared/captures/hashed.zip");
        std::fs::write(&sentinel, b"important-capture-bytes").unwrap();
        std::fs::write(scratch.path("handler.js"), CHEERIO_COUNTY_HANDLER).unwrap();

        for out_arg in ["prepared", "prepared/captures", "missing/../prepared/out"] {
            let ran = scratch.run(&[
                "package",
                "--input-dir",
                "prepared",
                "--handler",
                "handler.js",
                "--data-group",
                "County",
                "--output-dir",
                out_arg,
                "--json",
            ]);
            assert_eq!(ran.code, 2, "{out_arg}: stdout={} stderr={}", ran.stdout, ran.stderr);
            assert_eq!(std::fs::read(&sentinel).unwrap(), b"important-capture-bytes", "{out_arg} deleted input file!");
            assert!(!scratch.path("prepared/out").exists(), "{out_arg} created artifacts inside input directory!");
        }
    }

    // 9. Frozen Exit 1 JSON schema ALWAYS emits `findings: []` and `total_findings: 0` when there are zero findings.
    {
        let scratch = Scratch::new();
        let ran = run_package(&scratch, "export async function handler() {}", &[], &[]);
        assert_eq!(ran.code, 1, "stdout={} stderr={}", ran.stdout, ran.stderr);
        let doc = ran.json();
        assert_eq!(doc["schema_version"], json!(1), "{doc}");
        assert_eq!(doc["ok"], json!(false), "{doc}");
        assert_eq!(doc["error_kind"], json!("empty_group"), "{doc}");
        assert_eq!(doc["findings"], json!([]), "{doc}");
        assert_eq!(doc["total_findings"], json!(0), "{doc}");
    }

    // 10. Clap argument-parsing errors on `package` sanitize `/tmp/...` paths from Exit 2 JSON output.
    {
        let scratch = Scratch::new();
        let ran = scratch.run(&[
            "package",
            "--input-zip",
            "prepared.zip",
            "--handler",
            "handler.js",
            "--data-group",
            "County",
            "--output-dir",
            "out",
            "--timeout-ms",
            "/tmp/package-review/value",
            "--json",
        ]);
        assert_eq!(ran.code, 2, "stdout={} stderr={}", ran.stdout, ran.stderr);
        let msg = ran.json()["error"].as_str().unwrap().to_string();
        assert!(!msg.contains("/tmp/"), "clap exit 2 leaked /tmp path: {msg}");
    }

    // 11. Output directory lock is held directly on `--output-dir` FD with bounded wait (no lock files, no unbounded hang).
    #[cfg(unix)]
    {
        use std::os::unix::io::AsRawFd;
        extern "C" {
            fn flock(fd: std::ffi::c_int, operation: std::ffi::c_int) -> std::ffi::c_int;
        }
        let scratch = Scratch::new();
        scratch.lexicon_v2();
        pack("transform/v2/input", &scratch.path("prepared.zip"));
        std::fs::write(scratch.path("handler.js"), CHEERIO_COUNTY_HANDLER).unwrap();
        let out_dir = scratch.path("out");
        std::fs::create_dir_all(&out_dir).unwrap();
        let dir_fd = std::fs::File::open(&out_dir).unwrap();
        // Acquire LOCK_EX (2) directly on `out` directory descriptor.
        assert_eq!(unsafe { flock(dir_fd.as_raw_fd(), 2) }, 0);
        let started = std::time::Instant::now();
        let ran = scratch.run(&[
            "package",
            "--input-zip",
            "prepared.zip",
            "--handler",
            "handler.js",
            "--data-group",
            "County",
            "--output-dir",
            "out",
            "--json",
        ]);
        let elapsed = started.elapsed();
        drop(dir_fd);
        assert_eq!(ran.code, 2, "stdout={} stderr={}", ran.stdout, ran.stderr);
        assert!(ran.json()["error"].as_str().unwrap().contains("lock"), "{}", ran.stdout);
        assert!(elapsed < std::time::Duration::from_secs(6), "lock wait did not respect 2s timeout: {elapsed:?}");
        assert_eq!(std::fs::read_dir(&out_dir).unwrap().count(), 0, "lock left files inside --output-dir");
    }
}

/// A layout linked from the Seed's property: the County group of a property without an address.
const LAYOUT_FROM_SEED_PROPERTY: &str = r#"
export async function handler({ input, writeJson, writeRelationship }) {
  if (input.address !== null || input.property.parcel_identifier !== input.parcel.parcel_identifier) throw new Error('input');
  await writeJson('layout_1', {
    space_type: 'Bedroom', space_type_index: '1.1', flooring_material_type: null, size_square_feet: 120, has_windows: true,
    window_design_type: null, window_material_type: null, window_treatment_type: null, is_finished: true, furnished: null,
    paint_condition: null, flooring_wear: null, clutter_level: null, visible_damage: null, countertop_material: null,
    cabinet_style: null, fixture_finish_quality: null, design_style: null, natural_light_quality: null, decor_elements: null,
    pool_type: null, pool_equipment: null, spa_type: null, safety_features: null, view_type: null, lighting_features: null,
    condition_issues: null, is_exterior: false, pool_condition: null, pool_surface_type: null, pool_water_quality: null,
  });
  await writeRelationship({ type: 'property_has_layout', name: 'rel_layout_1', from: 'property', to: 'layout_1' });
}
"#;

const PROPERTY_AND_ADDRESS: &str = r#"
export async function handler({ input, writeJson, writeRelationship }) {
  await writeJson('property', { parcel_identifier: input.parcel.parcel_identifier, property_legal_description_text: 'LOT 1', property_type: 'SingleFamily' });
  await writeRelationship({ type: 'property_has_address', name: 'rel_prop_addr', from: 'property', to: 'address' });
}
"#;

const PROPERTY_AND_LAYOUT: &str = r#"
export async function handler({ input, writeJson, writeRelationship }) {
  await writeJson('property', { parcel_identifier: input.parcel.parcel_identifier, property_legal_description_text: 'LOT 1', property_type: 'SingleFamily' });
  await writeJson('layout_1', {
    space_type: 'Bedroom', space_type_index: '1.1', flooring_material_type: null, size_square_feet: 120, has_windows: true,
    window_design_type: null, window_material_type: null, window_treatment_type: null, is_finished: true, furnished: null,
    paint_condition: null, flooring_wear: null, clutter_level: null, visible_damage: null, countertop_material: null,
    cabinet_style: null, fixture_finish_quality: null, design_style: null, natural_light_quality: null, decor_elements: null,
    pool_type: null, pool_equipment: null, spa_type: null, safety_features: null, view_type: null, lighting_features: null,
    condition_issues: null, is_exterior: false, pool_condition: null, pool_surface_type: null, pool_water_quality: null,
  });
  await writeRelationship({ type: 'property_has_layout', name: 'rel_layout_1', from: 'property', to: 'layout_1' });
}
"#;

/// The fixture input without address.json and with a property.json: a parcel with no address.
fn input_without_address(scratch: &Scratch) {
    scratch.copy("transform/v2/input", "no-address");
    std::fs::remove_file(scratch.path("no-address/address.json")).unwrap();
    std::fs::write(
        scratch.path("no-address/property.json"),
        r#"{"parcel_identifier":"12345","property_legal_description_text":"LOT 1","property_type":"VacantLand"}"#,
    )
    .unwrap();
}

fn package_dir(scratch: &Scratch, input: &str, handler: &str, out: &str, extra: &[&str]) -> support::Ran {
    std::fs::write(scratch.path("handler.js"), handler).unwrap();
    let mut args =
        vec!["package", "--input-dir", input, "--handler", "handler.js", "--data-group", "County", "--output-dir", out, "--json"];
    args.extend(extra);
    scratch.run(&args)
}

#[test]
fn property_seed_is_off_by_default_and_leaves_inputs_with_an_address_as_they_were() {
    let scratch = Scratch::new();
    scratch.lexicon_v2();
    scratch.copy("transform/v2/input", "with-address");
    let off = package_dir(&scratch, "with-address", PROPERTY_AND_ADDRESS, "off", &[]);
    assert_eq!(off.code, 0, "{}", off.stdout);
    let on = package_dir(&scratch, "with-address", PROPERTY_AND_ADDRESS, "on", &["--property-seed"]);
    assert_eq!(on.code, 0, "{}", on.stdout);
    assert_eq!(on.json()["property_cid"], off.json()["property_cid"]);
    assert_eq!(std::fs::read(scratch.path("on/property.car")).unwrap(), std::fs::read(scratch.path("off/property.car")).unwrap());

    // An address with no situs (null fields, the --no-situs null-address inputs) stays an address Seed.
    scratch.copy("transform/v2/input", "null-address");
    std::fs::write(
        scratch.path("null-address/address.json"),
        r#"{"county_name":"Lee","unnormalized_address":null,"longitude":null,"latitude":null}"#,
    )
    .unwrap();
    let null_off = package_dir(&scratch, "null-address", PROPERTY_AND_LAYOUT, "null-off", &[]);
    assert_eq!(null_off.code, 0, "null-off: {}", null_off.stdout);
    let null_on = package_dir(&scratch, "null-address", PROPERTY_AND_LAYOUT, "null-on", &["--property-seed"]);
    assert_eq!(null_on.code, 0, "null-on: {}", null_on.stdout);
    assert_eq!(null_on.json()["property_cid"], null_off.json()["property_cid"]);

    // Without the flag, an input with no address.json is refused as before, even with a property.json.
    input_without_address(&scratch);
    let refused = package_dir(&scratch, "no-address", LAYOUT_FROM_SEED_PROPERTY, "refused", &[]);
    assert_eq!(refused.code, 1, "{}", refused.stdout);
    assert_eq!(refused.json()["error_kind"], json!("invalid_input"));
    assert!(refused.json()["message"].as_str().unwrap().contains("Missing required input file: address.json"));
    assert!(!scratch.path("refused").exists());
}

#[test]
fn property_seed_builds_the_seed_without_an_address_from_property_json() {
    let scratch = Scratch::new();
    scratch.lexicon_v2();
    input_without_address(&scratch);

    // The expected property CID, by `hash` over the Seed files alone.
    let seed = scratch.path("seed-only");
    std::fs::create_dir_all(&seed).unwrap();
    for name in ["property.json", "parcel.json"] {
        std::fs::copy(scratch.path(&format!("no-address/{name}")), seed.join(name)).unwrap();
    }
    std::fs::write(seed.join("property_has_parcel.json"), r#"{"from":{"/":"./property.json"},"to":{"/":"./parcel.json"}}"#)
        .unwrap();
    std::fs::write(
        seed.join(format!("{SEED_GROUP_CID}.json")),
        r#"{"label":"Seed","relationships":{"property_has_parcel":{"/":"./property_has_parcel.json"}}}"#,
    )
    .unwrap();
    let hashed = scratch.run(&["--json", "hash", "seed-only", "--output-zip", "seed.zip", "--output-csv", "seed.csv"]);
    assert_eq!(hashed.code, 0, "{}", hashed.stderr);
    let expected = hashed.json()["property_cid"].as_str().unwrap().to_string();

    let ran = package_dir(&scratch, "no-address", LAYOUT_FROM_SEED_PROPERTY, "out", &["--property-seed"]);
    assert_eq!(ran.code, 0, "stdout={} stderr={}", ran.stdout, ran.stderr);
    let doc = ran.json();
    assert_eq!(doc["property_cid"], json!(expected));
    assert_eq!(doc["groups"][0]["data_group_cid"], json!(SEED_GROUP_CID));
    assert_eq!(doc["groups"][0]["data_cid"], json!(expected));
    let validated = scratch.run(&["--json", "validate", "out/property.car", "--output-csv", "car-errors.csv"]);
    assert_eq!(validated.code, 0, "{}", scratch.text("car-errors.csv"));

    // The Seed's property and its relationship are the Seed's: a handler cannot write them.
    for reserved in ["property", "property_has_parcel"] {
        let ran = package_dir(
            &scratch,
            "no-address",
            &format!("export async function handler({{ writeJson }}) {{ await writeJson('{reserved}', {{ parcel_identifier: 'forged' }}); }}\n"),
            &format!("forged-{reserved}"),
            &["--property-seed"],
        );
        assert_eq!(ran.code, 1, "{reserved}: {}", ran.stdout);
        assert!(ran.json()["message"].as_str().unwrap().contains("Reserved output name"), "{reserved}");
    }
}

#[test]
fn links_standalone_source_http_request_and_keeps_parcel_cid_identical_across_data_groups() {
    let scratch = Scratch::new();
    scratch.lexicon_v2();

    // Data group 1: County with source URL A.
    scratch.copy("transform/v2/input", "county-input");
    std::fs::write(
        scratch.path("county-input/source_http_request.json"),
        r#"{"method":"GET","url":"https://county.example.com/appraisal","multiValueQueryString":{"parcel":["12345"]}}"#,
    )
    .unwrap();
    std::fs::write(
        scratch.path("county-handler.js"),
        r#"
export async function handler({ input, writeJson, writeRelationship }) {
  await writeJson('property', {
    parcel_identifier: input.parcel.parcel_identifier,
    property_legal_description_text: 'LOT 1',
    property_type: 'SingleFamily',
  });
  await writeJson('src', input.source_http_request);
  await writeRelationship({ type: 'property_has_address', name: 'rel_prop_addr', from: 'property', to: 'address' });
  await writeRelationship({ type: 'property_has_source_http_request', name: 'rel_prop_src', from: 'property', to: 'src' });
  await writeRelationship({ type: 'parcel_has_source_http_request', name: 'rel_parcel_src', from: 'parcel', to: 'src' });
}
"#,
    )
    .unwrap();
    let county = scratch.run(&[
        "package",
        "--input-dir",
        "county-input",
        "--handler",
        "county-handler.js",
        "--data-group",
        "County",
        "--output-dir",
        "out-county",
        "--json",
    ]);
    assert_eq!(county.code, 0, "stdout={} stderr={}", county.stdout, county.stderr);
    let county_doc = county.json();

    // Data group 2: Property Improvement for the same parcel with a completely different source URL B.
    scratch.copy("transform/v2/input", "permit-input");
    std::fs::write(
        scratch.path("permit-input/source_http_request.json"),
        r#"{"method":"POST","url":"https://permits.example.com/api/search","headers":{"content-type":"application/json"},"json":{"parcel":"12345"}}"#,
    )
    .unwrap();
    std::fs::write(
        scratch.path("permit-handler.js"),
        r#"
export async function handler({ input, writeJson, writeRelationship }) {
  await writeJson('improvement_1', {
    permit_number: 'BLD-2026-001',
    improvement_type: 'Roofing',
    improvement_status: 'Completed',
    completion_date: '2026-01-15',
    contractor_type: null,
  });
  await writeJson('src', input.source_http_request);
  await writeRelationship({ type: 'parcel_has_property_improvement', name: 'rel_parcel_imp', from: 'parcel', to: 'improvement_1' });
  await writeRelationship({ type: 'parcel_has_source_http_request', name: 'rel_parcel_src', from: 'parcel', to: 'src' });
  await writeRelationship({ type: 'property_improvement_has_source_http_request', name: 'rel_imp_src', from: 'improvement_1', to: 'src' });
}
"#,
    )
    .unwrap();
    let permit = scratch.run(&[
        "package",
        "--input-dir",
        "permit-input",
        "--handler",
        "permit-handler.js",
        "--data-group",
        "Property Improvement",
        "--output-dir",
        "out-permit",
        "--json",
    ]);
    assert_eq!(permit.code, 0, "stdout={} stderr={}", permit.stdout, permit.stderr);
    let permit_doc = permit.json();

    // 1. Both CARs validate cleanly against the new lexicon.
    for out in ["out-county", "out-permit"] {
        let validated = scratch.run(&["--json", "validate", &format!("{out}/property.car"), "--output-csv", "err.csv"]);
        assert_eq!(validated.code, 0, "{out}: {}", scratch.text("err.csv"));
        assert_eq!(validated.json()["valid"], json!(true));
    }

    // 2. Identical property_cid and identical parcel CID across both data groups despite different HTTP sources.
    assert_eq!(county_doc["property_cid"], permit_doc["property_cid"]);
    assert_eq!(permit_doc["groups"][1]["data_group_cid"], json!(PROPERTY_IMPROVEMENT_GROUP_CID));
    let prop_cid = county_doc["property_cid"].as_str().unwrap();
    let county_group_cid = county_doc["groups"][1]["data_cid"].as_str().unwrap();
    let permit_group_cid = permit_doc["groups"][1]["data_cid"].as_str().unwrap();

    let county_files = entries(&scratch.path("out-county/hashed.zip"));
    let permit_files = entries(&scratch.path("out-permit/hashed.zip"));
    let county_packed: Value = serde_json::from_slice(&county_files[&format!("{prop_cid}/{county_group_cid}.json")]).unwrap();
    let permit_packed: Value = serde_json::from_slice(&permit_files[&format!("{prop_cid}/{permit_group_cid}.json")]).unwrap();

    let find_parcel_cid = |packed: &Value| -> String {
        packed["entities"]
            .as_object()
            .unwrap()
            .iter()
            .find(|(_, v)| v.get("parcel_identifier").is_some() && v.get("property_type").is_none())
            .map(|(cid, _)| cid.clone())
            .expect("parcel entity in packed block")
    };
    assert_eq!(find_parcel_cid(&county_packed), find_parcel_cid(&permit_packed));

    // 3. Export both CARs to Parquet tables: source_http_request + relationship tables exist, and
    // request_identifier is NOT synthesized as an extra column.
    let read_columns = |dir: std::path::PathBuf| -> Vec<String> {
        use parquet::file::reader::{FileReader, SerializedFileReader};
        let mut parts: Vec<_> = std::fs::read_dir(&dir)
            .unwrap_or_else(|e| panic!("missing table dir {}: {e}", dir.display()))
            .map(|entry| entry.unwrap().path())
            .collect();
        parts.sort();
        assert!(!parts.is_empty(), "empty table dir {}", dir.display());
        let reader = SerializedFileReader::new(std::fs::File::open(&parts[0]).unwrap()).unwrap();
        reader.metadata().file_metadata().schema_descr().columns().iter().map(|c| c.name().to_string()).collect()
    };

    for (car, out_dir, expected_tables) in [
        (
            "out-county/property.car",
            "tables-county",
            vec![
                "source_http_request",
                "parcel",
                "property",
                "parcel_has_source_http_request",
                "property_has_source_http_request",
            ],
        ),
        (
            "out-permit/property.car",
            "tables-permit",
            vec![
                "source_http_request",
                "parcel",
                "property_improvement",
                "parcel_has_source_http_request",
                "property_improvement_has_source_http_request",
            ],
        ),
    ] {
        let exported = scratch.run(&["--json", "export-tables", car, "--output", out_dir]);
        assert_eq!(exported.code, 0, "{car}: stdout={} stderr={}", exported.stdout, exported.stderr);
        let tables_dir = scratch.path(out_dir);
        for table in expected_tables {
            let cols = read_columns(tables_dir.join(table));
            assert!(!cols.contains(&"request_identifier".to_string()), "{car}/{table} had request_identifier: {cols:?}");
        }
        let src_cols = read_columns(tables_dir.join("source_http_request"));
        assert!(src_cols.contains(&"url".to_string()) && src_cols.contains(&"method".to_string()), "{src_cols:?}");
    }
}

#[test]
fn package_embed_captures_packs_gzipped_and_identity_html_with_zero_extra_blocks() {
    use cid::multibase::Base;
    use flate2::read::GzDecoder;
    use std::io::Read;

    let scratch = Scratch::new();
    scratch.lexicon_source_document();
    scratch.copy("transform/v2/input", "prepared-dir");

    // Make property-detail.html > 4 KiB so host compression triggers deterministic gzip+base64,
    // and add a second small capture (<= 4 KiB) to exercise multi-capture + identity encoding.
    let big_html = format!(
        "<!doctype html><html><body><div id=\"legal\">LOT 1 BLOCK 2</div><div id=\"use\">Single Family</div>{}</body></html>",
        "<section class=\"row\"><span>Tax Record</span><span>2026</span></section>".repeat(120)
    );
    assert!(big_html.len() > 4096);
    let small_tax_html = "<!doctype html><html><body><span id=\"year\">2026</span></body></html>";
    std::fs::write(scratch.path("prepared-dir/captures/property-detail.html"), &big_html).unwrap();
    std::fs::write(scratch.path("prepared-dir/captures/tax-2024.html"), small_tax_html).unwrap();
    std::fs::write(
        scratch.path("prepared-dir/captures.json"),
        serde_json::to_string_pretty(&json!({
            "version": 2,
            "sourceUrl": "https://county.example.com/detail?parcel=12345",
            "captures": [
                { "name": "property-detail", "path": "captures/property-detail.html", "type": "html" },
                { "name": "tax-2024", "path": "captures/tax-2024.html", "type": "html" }
            ]
        }))
        .unwrap(),
    )
    .unwrap();
    support::zip_dir(&scratch.path("prepared-dir"), &scratch.path("prepared.zip"));

    // Existing handler that emits property + work + work_has_source_document (using input.capture_documents)
    // WITHOUT manually creating source_document entities or source_http_request_has_source_document.
    let handler = r#"
import * as cheerio from 'cheerio';

export async function handler({ input, readCapture, writeJson, writeRelationship }) {
  const html = await readCapture('property-detail');
  const $ = cheerio.load(html);
  await writeJson('property', {
    parcel_identifier: input.parcel.parcel_identifier,
    property_legal_description_text: $('#legal').text().trim(),
    property_type: 'SingleFamily',
  });
  await writeJson('source_req', input.source_http_request);
  await writeJson('work_legal', {
    from: '//div[@id="legal"]',
    to: 'property_legal_description_text',
  });
  await writeRelationship({
    type: 'property_has_address',
    name: 'rel_property_address',
    from: 'property',
    to: 'address',
  });
  await writeRelationship({
    type: 'property_has_source_http_request',
    name: 'rel_property_source_req',
    from: 'property',
    to: 'source_req',
  });
  await writeRelationship({
    type: 'property_has_work',
    name: 'rel_property_work_legal',
    from: 'property',
    to: 'work_legal',
  });
  await writeRelationship({
    type: 'work_has_source_document',
    name: 'rel_work_legal_doc',
    from: 'work_legal',
    to: input.capture_documents['property-detail'],
  });
}
"#;
    std::fs::write(scratch.path("handler.js"), handler).unwrap();

    let run_zip = scratch.run(&[
        "package",
        "--input-zip",
        "prepared.zip",
        "--handler",
        "handler.js",
        "--data-group",
        "County",
        "--output-dir",
        "out-zip",
        "--embed-captures",
        "--json",
    ]);
    assert_eq!(run_zip.code, 0, "stderr: {}\nstdout: {}", run_zip.stderr, run_zip.stdout);
    let doc = run_zip.json();
    assert_eq!(doc["ok"], json!(true));
    assert_eq!(doc["layout"], json!("packed"));
    assert_eq!(doc["counts"]["packed"], json!(1));
    assert_eq!(doc["counts"]["linked"], json!(1)); // Seed only

    // Byte-identical determinism between --input-zip and --input-dir
    let run_dir = scratch.run(&[
        "package",
        "--input-dir",
        "prepared-dir",
        "--handler",
        "handler.js",
        "--data-group",
        "County",
        "--output-dir",
        "out-dir",
        "--embed-captures",
        "--json",
    ]);
    assert_eq!(run_dir.code, 0, "stderr: {}\nstdout: {}", run_dir.stderr, run_dir.stdout);
    assert_eq!(run_dir.json(), doc);
    assert_eq!(
        std::fs::read(scratch.path("out-zip/property.car")).unwrap(),
        std::fs::read(scratch.path("out-dir/property.car")).unwrap()
    );

    // Inspect the single packed County block inside hashed.zip and verify both source_documents
    let prop_cid = doc["property_cid"].as_str().unwrap();
    let county_cid = doc["groups"][1]["data_cid"].as_str().unwrap();
    let files = entries(&scratch.path("out-zip/hashed.zip"));
    let packed: Value = serde_json::from_slice(&files[&format!("{prop_cid}/{county_cid}.json")]).unwrap();
    let entities = packed["entities"].as_object().unwrap();

    let docs: Vec<&Value> = entities.values().filter(|entity| entity.get("scope").is_some()).collect();
    assert_eq!(docs.len(), 2, "expected 2 source_document entities inside the 1 packed block");

    let detail = docs.iter().find(|d| d["name"] == "property-detail").expect("property-detail source_document");
    assert_eq!(detail["scope"], "individual");
    assert_eq!(detail["content_type"], "text/html");
    assert_eq!(detail["content_encoding"], "gzip");
    let gz = Base::Base64Pad.decode(detail["content"].as_str().unwrap()).unwrap();
    let mut restored = String::new();
    GzDecoder::new(gz.as_slice()).read_to_string(&mut restored).unwrap();
    assert_eq!(restored, big_html);

    let tax = docs.iter().find(|d| d["name"] == "tax-2024").expect("tax-2024 source_document");
    assert_eq!(tax["scope"], "individual");
    assert_eq!(tax["content_type"], "text/html");
    assert_eq!(tax["content_encoding"], "identity");
    assert_eq!(tax["content"], small_tax_html);

    // Both documents need a request link, including the one with a work link.
    assert!(packed["relationships"]["work_has_source_document"].is_array());
    assert_eq!(packed["relationships"]["source_http_request_has_source_document"].as_array().unwrap().len(), 2);

    // Validate CAR and export Parquet tables
    let validated = scratch.run(&["--json", "validate", "out-zip/property.car", "--output-csv", "car-errors.csv"]);
    assert_eq!(validated.code, 0, "{}", scratch.text("car-errors.csv"));
    let exported = scratch.run(&["--json", "export-tables", "out-zip/property.car", "--output", "tables"]);
    assert_eq!(exported.code, 0, "stdout={} stderr={}", exported.stdout, exported.stderr);
    assert!(scratch.path("tables/source_document").is_dir());
    assert!(scratch.path("tables/source_http_request_has_source_document").is_dir());
    assert!(scratch.path("tables/work_has_source_document").is_dir());
}

#[test]
fn package_source_document_archive_scope_and_mutual_exclusivity_errors() {
    let scratch = Scratch::new();
    scratch.lexicon_source_document();
    pack("transform/v2/input", &scratch.path("prepared.zip"));

    let make_handler = |doc_json: &str| {
        format!(
            r#"
export async function handler({{ input, writeJson, writeRelationship }}) {{
  await writeJson('property', {{
    parcel_identifier: input.parcel.parcel_identifier,
    property_legal_description_text: 'LOT 1',
    property_type: 'SingleFamily',
  }});
  await writeJson('source_req', input.source_http_request);
  await writeJson('source_doc', {doc_json});
  await writeRelationship({{ type: 'property_has_address', name: 'rel_pa', from: 'property', to: 'address' }});
  await writeRelationship({{ type: 'property_has_source_http_request', name: 'rel_ps', from: 'property', to: 'source_req' }});
  await writeRelationship({{ type: 'source_http_request_has_source_document', name: 'rel_sd', from: 'source_req', to: 'source_doc' }});
}}
"#
        )
    };

    // 1. Valid archive source_document (bulk county dump: 1 shared IPFS URI, no inline content)
    std::fs::write(
        scratch.path("archive_ok.js"),
        make_handler(
            r#"{
    name: 'real_acct.txt.gz',
    scope: 'archive',
    content_type: 'text/plain',
    archive_ipfs_url: 'ipfs://bafybeigdyrzt5sfp7udm7hu76uh7y26nf3efuylqabf3oclgtqy55fbzdi',
  }"#,
        ),
    )
    .unwrap();
    let ok = scratch.run(&[
        "package",
        "--input-zip",
        "prepared.zip",
        "--handler",
        "archive_ok.js",
        "--data-group",
        "County",
        "--output-dir",
        "out-ok",
        "--json",
    ]);
    assert_eq!(ok.code, 0, "stderr: {}\nstdout: {}", ok.stderr, ok.stdout);
    assert_eq!(ok.json()["counts"]["packed"], json!(1));

    // 2. Invalid: individual scope with archive_ipfs_url populated -> clean "must be null" error
    std::fs::write(
        scratch.path("bad_individual.js"),
        make_handler(
            r#"{
    name: 'property-detail',
    scope: 'individual',
    content_type: 'text/html',
    content_encoding: 'identity',
    content: '<html></html>',
    archive_ipfs_url: 'ipfs://bafybeigdyrzt5sfp7udm7hu76uh7y26nf3efuylqabf3oclgtqy55fbzdi',
  }"#,
        ),
    )
    .unwrap();
    let bad_ind = scratch.run(&[
        "package",
        "--input-zip",
        "prepared.zip",
        "--handler",
        "bad_individual.js",
        "--data-group",
        "County",
        "--output-dir",
        "out-bad-ind",
        "--json",
    ]);
    assert_eq!(bad_ind.code, 1, "expected validation failure: {}", bad_ind.stdout);
    let ind_findings = bad_ind.json()["findings"].as_array().unwrap().clone();
    assert!(
        ind_findings.iter().any(|f| {
            f["error_path"].as_str().unwrap_or("").ends_with("/archive_ipfs_url")
                && f["error_message"] == "must be omitted or null"
        }),
        "expected clean 'must be omitted or null' on archive_ipfs_url, got: {ind_findings:?}"
    );

    // 3. Invalid: archive scope with content populated -> clean "must be omitted or null" error
    std::fs::write(
        scratch.path("bad_archive.js"),
        make_handler(
            r#"{
    name: 'real_acct.txt.gz',
    scope: 'archive',
    content_type: 'text/plain',
    archive_ipfs_url: 'ipfs://bafybeigdyrzt5sfp7udm7hu76uh7y26nf3efuylqabf3oclgtqy55fbzdi',
    content: 'row1|row2',
  }"#,
        ),
    )
    .unwrap();
    let bad_arch = scratch.run(&[
        "package",
        "--input-zip",
        "prepared.zip",
        "--handler",
        "bad_archive.js",
        "--data-group",
        "County",
        "--output-dir",
        "out-bad-arch",
        "--json",
    ]);
    assert_eq!(bad_arch.code, 1, "expected validation failure: {}", bad_arch.stdout);
    let arch_findings = bad_arch.json()["findings"].as_array().unwrap().clone();
    assert!(
        arch_findings.iter().any(|f| {
            f["error_path"].as_str().unwrap_or("").ends_with("/content") && f["error_message"] == "must be omitted or null"
        }),
        "expected clean 'must be omitted or null' on content, got: {arch_findings:?}"
    );
}

#[test]
fn package_embed_captures_fails_cleanly_on_old_schema_without_source_document() {
    let scratch = Scratch::new();
    scratch.lexicon_v2(); // older schema cache without source_document
    pack("transform/v2/input", &scratch.path("prepared.zip"));
    std::fs::write(scratch.path("handler.js"), CHEERIO_COUNTY_HANDLER).unwrap();

    let ran = scratch.run(&[
        "package",
        "--input-zip",
        "prepared.zip",
        "--handler",
        "handler.js",
        "--data-group",
        "County",
        "--output-dir",
        "out-old",
        "--embed-captures",
        "--json",
    ]);
    assert_eq!(ran.code, 1, "stdout={} stderr={}", ran.stdout, ran.stderr);
    assert_eq!(ran.json()["error_kind"], json!("validation"));
    assert!(ran.json()["message"].as_str().unwrap().contains("source_http_request_has_source_document"));
}

#[test]
fn required_seed_evidence_survives_new_captures_and_work_links() {
    let scratch = Scratch::new();
    scratch.lexicon_source_document();
    scratch.copy("transform/v2/input", "input");
    let manifest: Value = serde_json::from_str(&scratch.text("schemas/manifest.json")).unwrap();
    let schema_path = |group: &str| format!("schemas/{}.json", manifest[group]["ipfsCid"].as_str().unwrap());
    let key = "source_http_request_has_source_document";
    let county: Value = serde_json::from_str(&scratch.text(&schema_path("County"))).unwrap();
    for label in ["Seed", "County"] {
        let path = schema_path(label);
        let mut schema: Value = serde_json::from_str(&scratch.text(&path)).unwrap();
        let rel = &mut schema["properties"]["relationships"];
        rel["properties"][key] = county["properties"]["relationships"]["properties"][key].clone();
        rel["required"] = json!([key]);
        std::fs::write(scratch.path(&path), schema.to_string()).unwrap();
    }
    std::fs::write(scratch.path("handler.js"),r#"
export async function handler({input,writeJson,writeRelationship}) {
    await writeJson('work_legal', {from:'//div',to:'property_legal_description_text'});
    await writeRelationship({type:'work_has_source_document',name:'work_doc',from:'work_legal',to:input.capture_documents['property-detail']});
}"#).unwrap();
    let run = |out: &str| {
        scratch.run(&[
            "package",
            "--input-dir",
            "input",
            "--handler",
            "handler.js",
            "--data-group",
            "County",
            "--output-dir",
            out,
            "--seed-evidence",
            "evidence.json",
            "--json",
        ])
    };
    let original_manifest = scratch.text("input/captures.json");
    std::fs::write(scratch.path("input/captures.json"), r#"{"captures":[]}"#).unwrap();
    let empty = run("empty");
    assert_eq!(empty.code, 1);
    assert!(empty.json()["message"].as_str().unwrap().contains("no captures"));
    assert!(!scratch.path("evidence.json").exists());
    std::fs::write(scratch.path("input/captures.json"), original_manifest).unwrap();
    let first = run("first");
    assert_eq!(first.code, 0, "{} {}", first.stdout, first.stderr);
    let original = scratch.text("evidence.json");
    let files = entries(&scratch.path("first/hashed.zip"));
    let cid = first.json()["property_cid"].as_str().unwrap().to_owned();
    let block = |id: &str| -> Value { serde_json::from_slice(&files[&format!("{cid}/{id}.json")]).unwrap() };
    let seed = block(&cid);
    let edge = block(seed["relationships"][key][0]["/"].as_str().unwrap());
    assert_eq!(block(edge["from"]["/"].as_str().unwrap())["method"], "GET");
    assert_eq!(block(edge["to"]["/"].as_str().unwrap())["content"], scratch.text("input/captures/property-detail.html"));
    let county = block(first.json()["groups"][1]["data_cid"].as_str().unwrap());
    assert_eq!(county["relationships"][key].as_array().unwrap().len(), 1);
    std::fs::write(scratch.path("input/captures/property-detail.html"), "changed").unwrap();
    let next = run("next");
    assert_eq!(next.code, 0, "{} {}", next.stdout, next.stderr);
    assert_eq!(next.json()["property_cid"], cid);
    assert_ne!(first.json()["root_cid"], next.json()["root_cid"]);
    assert_eq!(scratch.text("evidence.json"), original);
    std::fs::write(scratch.path("input/parcel.json"), r#"{"parcel_identifier":"other"}"#).unwrap();
    let other = run("other");
    assert_eq!(other.code, 1, "{} {}", other.stdout, other.stderr);
    assert_eq!(other.json()["error_kind"], "invalid_input");
    assert!(!scratch.path("other/property.car").exists());
}
