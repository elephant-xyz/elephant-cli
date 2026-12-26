mod support;

use serde_json::{json, Value};
use std::fs::File;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::Path;
use support::{entries, http, write_file, Ran, Scratch};

fn fetch(dir: &Scratch, conf: &Path, county: &str, source: &str, input: &str, out: &str, extra: &[&str]) -> Ran {
    let cmd = format!("prepare fetch --state FL --county {county} --source {source} --input {input} --output-zip {out} --json");
    let args: Vec<&str> = cmd.split(' ').chain(extra.iter().copied()).collect();
    dir.run_with(&args, &[("ELEPHANT_CLI_CONFIGURATIONS", conf.to_str().unwrap())])
}

fn assemble(dir: &Scratch, conf: &Path, county: &str, dataset: &str) -> Ran {
    let cmd = format!(
        "prepare assemble --state FL --county {county} --dataset {dataset} --inputs inputs.json --output assembled --offline --json"
    );
    let args: Vec<&str> = cmd.split(' ').collect();
    dir.run_with(&args, &[("ELEPHANT_CLI_CONFIGURATIONS", conf.to_str().unwrap())])
}

fn bulk_county(conf: &Path, county: &str, handler: &str) {
    write_file(
        conf,
        &format!("states/FL/{county}/manifest.yaml"),
        "version: 1\nsources:\n  bulk:\n    mode: bulk\n    host: bulk.example.org\ndatasets:\n  d:\n    sources: [bulk]\ntransforms:\n  t:\n    dataset: d\npublications:\n  County: [t]\n",
    );
    write_file(conf, &format!("states/FL/{county}/sources/bulk/prepare/handler.js"), handler);
    write_file(conf, &format!("states/FL/{county}/transforms/t/handler.js"), "export async function handler() {}\n");
}

#[test]
fn bulk_download_streams_over_64_mib_archive_into_offline_assemble() {
    let dir = Scratch::new();
    let conf = dir.path("conf");
    write_file(
        &conf,
        "states/FL/BulkTest/manifest.yaml",
        "\
version: 1
sources:
  roll_dump:
    mode: bulk
    host: bulk.example.org
datasets:
  parcels:
    sources: [roll_dump]
    assemble: split_roll
transforms:
  property:
    dataset: parcels
publications:
  County: [property]
",
    );
    write_file(
        &conf,
        "states/FL/BulkTest/sources/roll_dump/prepare/handler.js",
        r#"export async function fetch({ input, tools }) {
  const result = await tools.capture.download('roll-archive', { url: input.url });
  if (result !== undefined) throw Error(`expected undefined return, got ${typeof result}`);
}
"#,
    );
    write_file(
        &conf,
        "states/FL/BulkTest/assemblers/split_roll/handler.js",
        r#"export async function assemble({ sources, emit, tools }) {
  const cap = sources.roll_dump[0].captures[0];
  if (cap.name !== 'roll-archive') throw Error(`unexpected name: ${cap.name}`);
  if (cap.content_type !== 'application/zip') throw Error(`unexpected content_type: ${cap.content_type}`);
  const members = tools.listZipMembers(cap).map(m => m.name);
  if (!members.includes('parcels.csv')) throw Error(`missing parcels.csv in ${JSON.stringify(members)}`);
  let count = 0;
  let first = null;
  let last = null;
  for (const row of tools.openLines({ capture: cap, member: 'parcels.csv' })) {
    if (row.line === 1) continue;
    count += 1;
    if (first === null) first = row;
    last = row;
  }
  if (count < 500000) throw Error(`expected >500k rows across >64 MiB CSV, got ${count}`);
  for (const picked of [first, last]) {
    const [parcelId, owner] = picked.text.split(',');
    await emit({
      record_key: parcelId,
      captures: [
        {
          name: 'roll-row',
          type: 'json',
          json: { parcel_id: parcelId, owner, total_rows: count },
          provenance: { from: cap, member: 'parcels.csv', line: picked.line },
        },
      ],
    });
  }
}
"#,
    );
    write_file(&conf, "states/FL/BulkTest/transforms/property/handler.js", "export async function handler() {}\n");

    let nested_zip_path = dir.path("fixture-roll.zip");
    let row_count: usize = 570_000;
    {
        let file = File::create(&nested_zip_path).unwrap();
        let mut writer = zip::ZipWriter::new(std::io::BufWriter::with_capacity(64 * 1024, file));
        let stored = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
        writer.start_file("parcels.csv", stored).unwrap();
        writer.write_all(b"parcel_id,owner,padding\n").unwrap();
        let pad = "X".repeat(96);
        for i in 1..=row_count {
            writeln!(writer, "P-{i:07},OWNER-{i:07},{pad}").unwrap();
        }
        writer.start_file("meta.json", stored).unwrap();
        writer.write_all(br#"{"release":"2026-q1"}"#).unwrap();
        writer.finish().unwrap().flush().unwrap();
    }
    let nested_len = std::fs::metadata(&nested_zip_path).unwrap().len();
    assert!(nested_len > 64 * 1024 * 1024, "fixture ZIP must exceed 64 MiB, got {nested_len}");

    let serve_path = nested_zip_path.clone();
    let site = http::serve(move |req| {
        assert_eq!(req.method, "GET");
        http::Reply {
            status: 200,
            headers: vec![("Content-Type".into(), "Application/ZIP; name=\"roll.zip\"".into())],
            body: std::fs::read(&serve_path).unwrap(),
        }
    });

    let download_url = format!("{}/bulk/roll.zip?year=2026&part=1&part=2", site.url);
    std::fs::write(dir.path("row.json"), json!({ "url": download_url, "request_identifier": "fl-bulk-2026" }).to_string())
        .unwrap();

    let fetched = fetch(&dir, &conf, "BulkTest", "roll_dump", "row.json", "prepared.zip", &[]);
    assert_eq!(fetched.code, 0, "prepare fetch failed:\n{}\n{}", fetched.stdout, fetched.stderr);
    assert_eq!(site.requests().len(), 1, "must fetch exactly once without re-fetching");
    assert_eq!(site.requests()[0].path, "/bulk/roll.zip?year=2026&part=1&part=2");
    assert_eq!(site.requests()[0].header("content-length"), None, "bulk GET must not send Content-Length");

    let files = entries(&dir.path("prepared.zip"));
    let cap_manifest: Value = serde_json::from_slice(&files["captures.json"]).unwrap();
    let expected_req = json!({
        "method": "GET",
        "url": format!("{}/bulk/roll.zip", site.url),
        "multiValueQueryString": { "year": ["2026"], "part": ["1", "2"] }
    });
    assert_eq!(cap_manifest["request_identifier"], "fl-bulk-2026");
    assert_eq!(cap_manifest["sourceUrl"], download_url);
    assert_eq!(cap_manifest["captures"].as_array().unwrap().len(), 1);
    assert_eq!(cap_manifest["captures"][0]["name"], "roll-archive");
    assert_eq!(cap_manifest["captures"][0]["path"], "captures/roll-archive.bin");
    assert_eq!(cap_manifest["captures"][0]["type"], "bin");
    assert_eq!(cap_manifest["captures"][0]["content_type"], "application/zip");
    assert_eq!(cap_manifest["captures"][0]["request"], expected_req);
    assert_eq!(serde_json::from_slice::<Value>(&files["source_http_request.json"]).unwrap(), expected_req);
    assert_eq!(files["captures/roll-archive.bin"].len() as u64, nested_len);
    drop(files);

    std::fs::write(
        dir.path("inputs.json"),
        json!({ "version": 1, "inputs": [{ "source_id": "roll_dump", "key": "roll-2026", "archive": "prepared.zip" }] })
            .to_string(),
    )
    .unwrap();
    let assembled = assemble(&dir, &conf, "BulkTest", "parcels");
    assert_eq!(assembled.code, 0, "prepare assemble failed:\n{}\n{}", assembled.stdout, assembled.stderr);
    assert_eq!(site.requests().len(), 1, "prepare assemble must not perform any network request");

    let index_rows: Vec<Value> =
        dir.text("assembled/index.jsonl").lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    assert_eq!(index_rows.len(), 2);
    assert_eq!(index_rows[0]["record_key"], "P-0000001");
    assert_eq!(index_rows[1]["record_key"], format!("P-{row_count:07}"));

    let last_zip = dir.path(&format!("assembled/{}", index_rows[1]["archive"].as_str().unwrap()));
    let last_files = entries(&last_zip);
    let last_row: Value = serde_json::from_slice(&last_files["captures/roll-row.json"]).unwrap();
    assert_eq!(last_row["parcel_id"], format!("P-{row_count:07}"));
    assert_eq!(last_row["total_rows"], row_count);
    let last_manifest: Value = serde_json::from_slice(&last_files["captures.json"]).unwrap();
    assert_eq!(last_manifest["captures"][0]["request"], expected_req);
    assert_eq!(last_manifest["captures"][0]["provenance"]["original_content_type"], "application/zip");
    assert_eq!(last_manifest["captures"][0]["provenance"]["original_request"], expected_req);
    assert_eq!(last_manifest["captures"][0]["provenance"]["member"], "parcels.csv");
}

#[test]
fn bulk_download_is_forbidden_outside_manifest_bulk_fetch_and_ordinary_http_keeps_64_mib_cap() {
    let dir = Scratch::new();
    let conf = dir.path("conf");
    let site = http::serve(|req| {
        if req.path == "/over-64m" {
            return http::Reply {
                status: 200,
                headers: vec![("Content-Type".into(), "text/plain".into())],
                body: vec![b'A'; 65 * 1024 * 1024],
            };
        }
        http::ok("should-not-be-fetched")
    });

    write_file(
        &conf,
        "states/FL/ScopeTest/manifest.yaml",
        "\
version: 1
sources:
  direct_src:
    mode: direct
    host: direct.example.org
  list_src:
    mode: list
    host: list.example.org
  bulk_src:
    mode: bulk
    host: bulk.example.org
datasets:
  d1:
    sources: [direct_src]
  d2:
    sources: [list_src]
  d3:
    sources: [bulk_src]
transforms:
  t1:
    dataset: d1
  t2:
    dataset: d2
  t3:
    dataset: d3
publications:
  County: [t1]
  Tax: [t2]
  Sales History: [t3]
",
    );
    let call_download = r#"export async function fetch({ input, tools }) {
  await tools.capture.download('disallowed', { url: input.url });
}
"#;
    write_file(&conf, "states/FL/ScopeTest/sources/direct_src/prepare/handler.js", call_download);
    write_file(
        &conf,
        "states/FL/ScopeTest/sources/list_src/prepare/handler.js",
        r#"export async function list({ tools }) {
  if ('capture' in tools) throw Error('list must not expose tools.capture');
  return [];
}
export async function fetch({ input, tools }) {
  await tools.capture.download('disallowed', { url: input.url });
}
"#,
    );
    write_file(
        &conf,
        "states/FL/ScopeTest/sources/bulk_src/prepare/handler.js",
        r#"export async function fetch({ input, tools }) {
  const res = await tools.http.get(input.url);
  await tools.capture.save('too-big', res);
}
"#,
    );
    for t in ["t1", "t2", "t3"] {
        write_file(&conf, &format!("states/FL/ScopeTest/transforms/{t}/handler.js"), "export async function handler() {}\n");
    }
    write_file(&conf, "states/FL/LegacyScope/County/legacy.example.org/prepare/handler.js", call_download);
    support::zip_of(&[("handler.js", call_download)], &dir.path("flow.zip"));

    std::fs::write(dir.path("row.json"), json!({ "url": format!("{}/file", site.url) }).to_string()).unwrap();

    for (source, out) in [("direct_src", "out-direct.zip"), ("list_src", "out-list.zip")] {
        let ran = fetch(&dir, &conf, "ScopeTest", source, "row.json", out, &[]);
        assert_eq!(ran.code, 2, "{}", ran.stdout);
        assert!(ran.json()["error"].as_str().unwrap().contains("mode: bulk"), "{}", ran.stdout);
        assert!(!dir.path(out).exists());
    }

    let r_legacy =
        fetch(&dir, &conf, "LegacyScope", "legacy.example.org", "row.json", "out-legacy.zip", &["--data-group", "County"]);
    assert_eq!(r_legacy.code, 2, "{}", r_legacy.stdout);
    assert!(r_legacy.json()["error"].as_str().unwrap().contains("mode: bulk"), "{}", r_legacy.stdout);
    assert!(!dir.path("out-legacy.zip").exists());

    let zip_args: Vec<&str> =
        "prepare fetch --prepare-zip flow.zip --input row.json --output-zip out-zip.zip --json".split(' ').collect();
    let r_zip = dir.run(&zip_args);
    assert_eq!(r_zip.code, 2, "{}", r_zip.stdout);
    assert!(r_zip.json()["error"].as_str().unwrap().contains("mode: bulk"), "{}", r_zip.stdout);
    assert!(!dir.path("out-zip.zip").exists());

    let list_args: Vec<&str> =
        "prepare list --state FL --county ScopeTest --source list_src --from 2026-01-01 --to 2026-01-02 --output-jsonl rows.jsonl --json"
            .split(' ')
            .collect();
    let r_list = dir.run_with(&list_args, &[("ELEPHANT_CLI_CONFIGURATIONS", conf.to_str().unwrap())]);
    assert_eq!(r_list.code, 0, "{}\n{}", r_list.stdout, r_list.stderr);
    assert_eq!(site.requests().len(), 0, "forbidden scopes must never issue HTTP requests");

    std::fs::write(dir.path("big-row.json"), json!({ "url": format!("{}/over-64m", site.url) }).to_string()).unwrap();
    let r_big_http = fetch(&dir, &conf, "ScopeTest", "bulk_src", "big-row.json", "out-big-http.zip", &[]);
    assert_eq!(r_big_http.code, 2, "ordinary tools.http.get must still fail >64 MiB:\n{}", r_big_http.stdout);
    assert!(!dir.path("out-big-http.zip").exists());
}

#[test]
fn bulk_download_supports_multiple_binary_captures_collisions_and_assemble_streams() {
    let dir = Scratch::new();
    let conf = dir.path("conf");

    let binary_payload = (0u8..=255).collect::<Vec<_>>().repeat(64);
    let gz_payload = {
        let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        enc.write_all(b"{\"parcel\":\"P-100\",\"amount\":4200}\n{\"parcel\":\"P-200\",\"amount\":8800}\n").unwrap();
        enc.finish().unwrap()
    };
    let noct_payload = b"\x00\xff\xfe\x80raw-bytes".to_vec();

    let (bin_bg, gz_bg, noct_bg) = (binary_payload.clone(), gz_payload.clone(), noct_payload.clone());
    let site = http::serve(move |req| {
        if req.path.starts_with("/dbf") {
            http::Reply {
                status: 200,
                headers: vec![("Content-Type".into(), "Application/VND.Custom+Bin; version=1".into())],
                body: bin_bg.clone(),
            }
        } else if req.path.starts_with("/gz") {
            http::Reply { status: 200, headers: vec![("Content-Type".into(), "application/gzip".into())], body: gz_bg.clone() }
        } else {
            http::ok(noct_bg.clone())
        }
    });

    write_file(
        &conf,
        "states/FL/MultiBulk/manifest.yaml",
        "\
version: 1
sources:
  feeds:
    mode: bulk
    host: feeds.example.org
datasets:
  merged:
    sources: [feeds]
    assemble: merge_feeds
transforms:
  t_merged:
    dataset: merged
publications:
  County: [t_merged]
",
    );
    write_file(
        &conf,
        "states/FL/MultiBulk/sources/feeds/prepare/handler.js",
        r#"export async function fetch({ input, tools }) {
  await tools.capture.download('raw-dbf', { url: input.dbfUrl });
  await tools.capture.download('gz-feed', { url: input.gzUrl });
  await tools.capture.download('raw-noct', { url: input.noctUrl });
}
"#,
    );
    write_file(&conf, "states/FL/MultiBulk/transforms/t_merged/handler.js", "export async function handler() {}\n");
    bulk_county(
        &conf,
        "DupDownload",
        "export async function fetch({ input, tools }) {\n  await tools.capture.download('same-name', { url: input.dbfUrl });\n  await tools.capture.download('same-name', { url: input.gzUrl });\n}\n",
    );
    bulk_county(
        &conf,
        "DupMixed",
        "export async function fetch({ input, tools }) {\n  await tools.capture.save('shared-name', await tools.http.get(input.noctUrl));\n  await tools.capture.download('shared-name', { url: input.dbfUrl });\n}\n",
    );
    bulk_county(
        &conf,
        "BadName",
        "export async function fetch({ input, params, tools }) {\n  await tools.capture.download(params.name ?? input.badName, { url: input.url });\n}\n",
    );
    write_file(
        &conf,
        "states/FL/MultiBulk/assemblers/merge_feeds/handler.js",
        r#"export async function assemble({ sources, emit, tools }) {
  const caps = Object.fromEntries(sources.feeds[0].captures.map(c => [c.name, c]));
  if (caps['raw-dbf'].content_type !== 'application/vnd.custom+bin') throw Error(`bad dbf mime: ${caps['raw-dbf'].content_type}`);
  if (caps['gz-feed'].content_type !== 'application/gzip') throw Error(`bad gz mime: ${caps['gz-feed'].content_type}`);
  if (caps['raw-noct'].content_type !== 'application/octet-stream') throw Error(`bad noct mime: ${caps['raw-noct'].content_type}`);
  let totalBytes = 0;
  let byteSum = 0;
  for (const chunk of tools.openChunks(caps['raw-dbf'], { chunkBytes: 4096 })) {
    totalBytes += chunk.bytes.length;
    for (let i = 0; i < chunk.bytes.length; i++) byteSum += chunk.bytes[i];
  }
  if (totalBytes !== 256 * 64) throw Error(`wrong binary length: ${totalBytes}`);
  if (byteSum !== 64 * ((255 * 256) / 2)) throw Error(`wrong binary checksum: ${byteSum}`);

  for (const row of tools.openLines(caps['gz-feed'], { gunzip: true })) {
    const parsed = JSON.parse(row.text);
    await emit({
      record_key: parsed.parcel,
      captures: [
        { name: 'gz-row', type: 'json', json: parsed, provenance: { from: caps['gz-feed'], line: row.line } },
        { name: 'dbf-meta', type: 'json', json: { bytes: totalBytes, checksum: byteSum }, provenance: { from: caps['raw-dbf'], byte_offset: 0, byte_length: totalBytes } },
      ],
    });
  }
}
"#,
    );

    let dbf_url = format!("{}/dbf?feed=dbf&tag=a&tag=b", site.url);
    let gz_url = format!("{}/gz?feed=gz", site.url);
    let noct_url = format!("{}/noct?x=1", site.url);
    std::fs::write(
        dir.path("row.json"),
        json!({ "dbfUrl": dbf_url, "gzUrl": gz_url, "noctUrl": noct_url, "request_identifier": "multi-1" }).to_string(),
    )
    .unwrap();

    let fetched = fetch(&dir, &conf, "MultiBulk", "feeds", "row.json", "prepared.zip", &[]);
    assert_eq!(fetched.code, 0, "{}\n{}", fetched.stdout, fetched.stderr);
    assert_eq!(site.requests().len(), 3);

    let files = entries(&dir.path("prepared.zip"));
    assert!(!files.contains_key("source_http_request.json"), "multi-capture fetch must not write a single default request file");
    assert_eq!(files["captures/raw-dbf.bin"], binary_payload);
    assert_eq!(files["captures/gz-feed.bin"], gz_payload);
    assert_eq!(files["captures/raw-noct.bin"], noct_payload);

    let manifest: Value = serde_json::from_slice(&files["captures.json"]).unwrap();
    let expected_dbf_req = json!({ "method": "GET", "url": format!("{}/dbf", site.url), "multiValueQueryString": { "feed": ["dbf"], "tag": ["a", "b"] } });
    let expected_gz_req =
        json!({ "method": "GET", "url": format!("{}/gz", site.url), "multiValueQueryString": { "feed": ["gz"] } });
    assert_eq!(manifest["captures"][0]["content_type"], "application/vnd.custom+bin");
    assert_eq!(manifest["captures"][0]["request"], expected_dbf_req);
    assert_eq!(manifest["captures"][1]["content_type"], "application/gzip");
    assert_eq!(manifest["captures"][1]["request"], expected_gz_req);
    assert_eq!(manifest["captures"][2]["content_type"], "application/octet-stream");

    std::fs::write(
        dir.path("inputs.json"),
        json!({ "version": 1, "inputs": [{ "source_id": "feeds", "key": "k1", "archive": "prepared.zip" }] }).to_string(),
    )
    .unwrap();
    let assembled = assemble(&dir, &conf, "MultiBulk", "merged");
    assert_eq!(assembled.code, 0, "{}\n{}", assembled.stdout, assembled.stderr);
    assert_eq!(site.requests().len(), 3, "assemble must make 0 network requests");

    let rows: Vec<Value> = dir.text("assembled/index.jsonl").lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    assert_eq!(rows.len(), 2);
    let first_zip = dir.path(&format!("assembled/{}", rows[0]["archive"].as_str().unwrap()));
    let first_manifest: Value = serde_json::from_slice(&entries(&first_zip)["captures.json"]).unwrap();
    assert_eq!(first_manifest["captures"][0]["provenance"]["original_content_type"], "application/gzip");
    assert_eq!(first_manifest["captures"][0]["provenance"]["original_request"], expected_gz_req);
    assert_eq!(first_manifest["captures"][1]["provenance"]["original_content_type"], "application/vnd.custom+bin");
    assert_eq!(first_manifest["captures"][1]["provenance"]["original_request"], expected_dbf_req);

    let before = site.requests().len();
    let dup1 = fetch(&dir, &conf, "DupDownload", "bulk", "row.json", "dup1.zip", &[]);
    assert_eq!(dup1.code, 2, "{}", dup1.stdout);
    assert_eq!(site.requests().len(), before + 1);
    assert!(!dir.path("dup1.zip").exists());

    let before = site.requests().len();
    let dup2 = fetch(&dir, &conf, "DupMixed", "bulk", "row.json", "dup2.zip", &[]);
    assert_eq!(dup2.code, 2, "{}", dup2.stdout);
    assert_eq!(site.requests().len(), before + 1);

    let prior_req = json!({ "method": "GET", "url": dbf_url });
    let prior_manifest = json!({
        "version": 2,
        "sourceUrl": dbf_url,
        "captures": [{ "name": "prior-cap", "path": "captures/prior-cap.csv", "type": "csv", "request": prior_req }]
    });
    support::zip_of(
        &[
            ("source_http_request.json", &prior_req.to_string()),
            ("captures.json", &prior_manifest.to_string()),
            ("captures/prior-cap.csv", "a,b\n1,2\n"),
        ],
        &dir.path("prior-input.zip"),
    );
    std::fs::write(dir.path("prior-params.json"), json!({ "name": "prior-cap" }).to_string()).unwrap();
    let before = site.requests().len();
    let dup_prior = fetch(&dir, &conf, "BadName", "bulk", "prior-input.zip", "dup3.zip", &["--params", "prior-params.json"]);
    assert_eq!(dup_prior.code, 2, "{}", dup_prior.stdout);
    assert!(dup_prior.json()["error"].as_str().unwrap().contains("duplicate"), "{}", dup_prior.stdout);
    assert_eq!(site.requests().len(), before);

    for bad in ["Bad_Name", "../escape", "", "a--b", "a/b"] {
        let before = site.requests().len();
        std::fs::write(dir.path("bad-row.json"), json!({ "badName": bad, "url": dbf_url }).to_string()).unwrap();
        let ran = fetch(&dir, &conf, "BadName", "bulk", "bad-row.json", "bad.zip", &[]);
        assert_eq!(ran.code, 2, "expected invalid name \"{bad}\" to fail:\n{}", ran.stdout);
        assert_eq!(site.requests().len(), before);
    }
}

#[test]
fn bulk_download_rejects_manual_headers_secrets_extra_options_bad_urls_and_redirects() {
    let dir = Scratch::new();
    let conf = dir.path("conf");
    let site = http::serve(|req| {
        if let Some(code_str) = req.path.strip_prefix("/hop/") {
            return http::Reply {
                status: code_str.parse().unwrap_or(302),
                headers: vec![("Location".into(), "/hop-target".into())],
                body: Vec::new(),
            };
        }
        http::ok("ok")
    });

    bulk_county(
        &conf,
        "ContractTest",
        "export async function fetch({ input, tools }) { await tools.capture.download('bad', input.spec); }\n",
    );

    let ok_url = format!("{}/file", site.url);
    let sentinel = b"existing-archive-must-stay";
    std::fs::write(dir.path("out.zip"), sentinel).unwrap();

    let bad_inputs = [
        json!({ "spec": { "url": ok_url, "headers": { "Authorization": "Bearer secret" } } }),
        json!({ "spec": { "url": ok_url, "method": "POST" } }),
        json!({ "spec": { "url": ok_url, "body": "x" } }),
        json!({ "spec": { "url": ok_url, "multiValueQueryString": { "a": ["1"] } } }),
        json!({ "spec": ok_url }),
        json!({ "spec": null }),
        json!({ "spec": [ok_url] }),
        json!({ "spec": { "url": "file:///etc/passwd" } }),
        json!({ "spec": { "url": "ftp://example.org/file.zip" } }),
        json!({ "spec": { "url": ok_url.replace("http://", "http://user:pass@") } }),
        json!({ "spec": { "url": format!("{ok_url}#frag") } }),
        json!({ "spec": { "url": format!("{ok_url}\nX-Inject: 1") } }),
    ];

    for (idx, payload) in bad_inputs.iter().enumerate() {
        std::fs::write(dir.path("row.json"), payload.to_string()).unwrap();
        let ran = fetch(&dir, &conf, "ContractTest", "bulk", "row.json", "out.zip", &[]);
        assert_eq!(ran.code, 2, "case {idx} must fail:\n{}", ran.stdout);
        assert_eq!(std::fs::read(dir.path("out.zip")).unwrap(), sentinel);
    }
    assert_eq!(site.requests().len(), 0, "invalid options/URLs must never hit HTTP");

    for status in [301, 302, 307, 308] {
        let before = site.requests().len();
        std::fs::write(dir.path("row.json"), json!({ "spec": { "url": format!("{}/hop/{status}", site.url) } }).to_string())
            .unwrap();
        let ran = fetch(&dir, &conf, "ContractTest", "bulk", "row.json", "out.zip", &[]);
        assert_eq!(ran.code, 2, "redirect {status} must fail:\n{}", ran.stdout);
        assert!(ran.json()["error"].as_str().unwrap().contains(&format!("HTTP {status}")), "{}", ran.stdout);
        assert_eq!(site.requests().len(), before + 1);
        assert!(!site.requests().iter().any(|r| r.path == "/hop-target"));
        assert_eq!(std::fs::read(dir.path("out.zip")).unwrap(), sentinel);
    }
}

#[test]
fn bulk_download_enforces_429_cooldown_even_if_caught_and_preserves_existing_output() {
    let dir = Scratch::new();
    let conf = dir.path("conf");
    let site = http::serve(|req| match req.path.as_str() {
        "/rate-seconds" => http::Reply { status: 429, headers: vec![("Retry-After".into(), "42".into())], body: Vec::new() },
        "/rate-date" => http::Reply {
            status: 429,
            headers: vec![("Retry-After".into(), "Wed, 21 Oct 2026 07:28:00 GMT".into())],
            body: Vec::new(),
        },
        _ => http::ok("fallback-must-not-run"),
    });

    bulk_county(
        &conf,
        "RateTest",
        "export async function fetch({ input, tools }) {\n  try { await tools.capture.download('first', { url: input.first }); } catch {}\n  await tools.capture.download('second', { url: input.second });\n}\n",
    );

    let sentinel = b"existing-zip-before-429";
    std::fs::write(dir.path("out.zip"), sentinel).unwrap();

    for (expected_reqs, (path, key, want)) in [
        ("/rate-seconds", "retry_after_seconds", json!(42)),
        ("/rate-date", "retry_after", json!("Wed, 21 Oct 2026 07:28:00 GMT")),
    ]
    .into_iter()
    .enumerate()
    {
        std::fs::write(
            dir.path("row.json"),
            json!({ "first": format!("{}{path}", site.url), "second": format!("{}/fallback", site.url) }).to_string(),
        )
        .unwrap();
        let ran = fetch(&dir, &conf, "RateTest", "bulk", "row.json", "out.zip", &[]);
        assert_eq!(ran.code, 2, "{}", ran.stdout);
        let report = ran.json();
        assert_eq!(report["error_kind"], "rate_limited");
        assert_eq!(report["http_status"], 429);
        assert_eq!(report[key], want);
        assert_eq!(site.requests().len(), expected_reqs + 1);
        assert_eq!(std::fs::read(dir.path("out.zip")).unwrap(), sentinel);
    }
}

#[test]
fn bulk_download_enforces_timeout_during_body_streaming_and_preserves_output() {
    let dir = Scratch::new();
    let conf = dir.path("conf");
    let site = http::serve_with_body(
        |_| http::Reply {
            status: 200,
            headers: vec![("Content-Type".into(), "application/octet-stream".into())],
            body: vec![b'Z'; 1024 * 1024],
        },
        |stream, body| {
            let _ = stream.write_all(&body[..4096]);
            let _ = stream.flush();
            std::thread::sleep(std::time::Duration::from_secs(5));
            Ok(())
        },
    );

    bulk_county(
        &conf,
        "SlowTest",
        "export async function fetch({ input, tools }) { try { await tools.capture.download('slow', { url: input.url }); } catch {} }\n",
    );

    let sentinel = b"existing-zip-before-timeout";
    std::fs::write(dir.path("out.zip"), sentinel).unwrap();
    std::fs::write(dir.path("row.json"), json!({ "url": format!("{}/slow", site.url) }).to_string()).unwrap();

    let started = std::time::Instant::now();
    let ran = fetch(&dir, &conf, "SlowTest", "bulk", "row.json", "out.zip", &["--timeout-ms", "400"]);
    assert_eq!(ran.code, 2, "{}", ran.stdout);
    assert_eq!(ran.json()["error_kind"], "timeout", "{}", ran.stdout);
    assert!(started.elapsed() < std::time::Duration::from_secs(3), "timeout took too long: {:?}", started.elapsed());
    assert_eq!(std::fs::read(dir.path("out.zip")).unwrap(), sentinel);
}

#[test]
fn bulk_download_rejects_empty_truncated_non_2xx_and_over_limit_without_leaving_bad_evidence() {
    let dir = Scratch::new();
    let conf = dir.path("conf");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let path = {
                let mut reader = BufReader::new(&mut stream);
                let mut line = String::new();
                if reader.read_line(&mut line).is_err() {
                    continue;
                }
                while reader.read_line(&mut String::new()).is_ok_and(|n| n > 2) {}
                line.split_whitespace().nth(1).unwrap_or("").to_string()
            };
            let reply = match path.as_str() {
                "/empty-200" => "HTTP/1.1 200 OK\r\nContent-Type: text/csv\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                "/partial-206" => "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-2/100\r\nContent-Length: 3\r\nConnection: close\r\n\r\nabc",
                "/range-200" => "HTTP/1.1 200 OK\r\nContent-Range: bytes 0-2/100\r\nContent-Length: 3\r\nConnection: close\r\n\r\nabc",
                "/no-content-204" => "HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n",
                "/status-404" => "HTTP/1.1 404 Not Found\r\nContent-Length: 9\r\nConnection: close\r\n\r\nnot found",
                "/status-500" => "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 5\r\nConnection: close\r\n\r\nerror",
                "/truncated-cl" => "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: 10000\r\nConnection: close\r\n\r\npartial-bytes",
                "/truncated-chunked" => "HTTP/1.1 200 OK\r\nContent-Type: text/csv\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n5\r\nhello\r\n",
                "/over-2gib" => "HTTP/1.1 200 OK\r\nContent-Type: application/zip\r\nContent-Length: 2147483649\r\nConnection: close\r\n\r\n",
                "/good" => "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 7\r\nConnection: close\r\n\r\ngood-ok",
                _ => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            };
            let _ = stream.write_all(reply.as_bytes());
        }
    });

    bulk_county(
        &conf,
        "ErrorTest",
        "export async function fetch({ input, tools }) { await tools.capture.download('bad', { url: input.url }); }\n",
    );
    bulk_county(
        &conf,
        "Recover",
        r#"export async function fetch({ input, tools }) {
  let failed = false;
  try { await tools.capture.download('bad', { url: input.badUrl }); } catch { failed = true; }
  if (!failed) throw Error('expected truncated download to fail');
  await tools.capture.download('good', { url: input.goodUrl });
}
"#,
    );

    let sentinel = b"existing-zip-must-remain";
    std::fs::write(dir.path("out.zip"), sentinel).unwrap();

    for path in [
        "/partial-206",
        "/range-200",
        "/empty-200",
        "/no-content-204",
        "/status-404",
        "/status-500",
        "/truncated-cl",
        "/truncated-chunked",
        "/over-2gib",
    ] {
        std::fs::write(dir.path("row.json"), json!({ "url": format!("{base_url}{path}") }).to_string()).unwrap();
        let ran = fetch(&dir, &conf, "ErrorTest", "bulk", "row.json", "out.zip", &[]);
        assert_eq!(ran.code, 2, "case {path} must fail:\n{}", ran.stdout);
        assert_eq!(std::fs::read(dir.path("out.zip")).unwrap(), sentinel, "case {path} must preserve out.zip");
    }

    std::fs::write(
        dir.path("recover.json"),
        json!({ "badUrl": format!("{base_url}/truncated-cl"), "goodUrl": format!("{base_url}/good") }).to_string(),
    )
    .unwrap();
    let recovered = fetch(&dir, &conf, "Recover", "bulk", "recover.json", "recovered.zip", &[]);
    assert_eq!(recovered.code, 0, "{}\n{}", recovered.stdout, recovered.stderr);
    let files = entries(&dir.path("recovered.zip"));
    assert_eq!(files.len(), 3, "unexpected files: {:?}", files.keys());
    assert_eq!(files["captures/good.txt"], b"good-ok");
    assert!(!files.keys().any(|k| k.contains("bad")), "no partial/orphan file allowed: {:?}", files.keys());
}

#[test]
fn bulk_download_postback_streams_zip_with_post_provenance_into_offline_assemble() {
    let dir = Scratch::new();
    let conf = dir.path("conf");
    let filename = "allsales_09_18_2026.zip";
    let target = "grdFiles$ctl00$ctl04$ctl00";
    let expected_body = "__EVENTTARGET=grdFiles%24ctl00%24ctl04%24ctl00&__EVENTARGUMENT=";
    support::zip_bytes(&[("allsales.csv", b"parcel_id,price\nP-1,250000\nP-2,375000\n")], &dir.path("fixture.zip"));
    let zip_payload = std::fs::read(dir.path("fixture.zip")).unwrap();

    let serve_zip = zip_payload.clone();
    let site = http::serve(move |req| {
        match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/Default.aspx") => http::Reply {
            status: 200,
            headers: vec![
                ("Content-Type".into(), "text/html; charset=utf-8".into()),
                ("Set-Cookie".into(), "ASP.NET_SessionId=secret-session-cookie; HttpOnly".into()),
            ],
            body: format!(
                r#"<html><body><form id="form1" method="post" action="./Default.aspx"><input type="hidden" name="__VIEWSTATE" value="hidden-secret"/><a href="javascript:__doPostBack('{target}','')"> {filename}</a></form></body></html>"#
            )
            .into_bytes(),
        },
        ("POST", "/Default.aspx") => http::Reply {
            status: 200,
            headers: vec![
                ("Content-Type".into(), "Application/octet-stream".into()),
                ("Content-Disposition".into(), format!("attachment; filename={filename}")),
            ],
            body: serve_zip.clone(),
        },
        _ => http::status(404),
    }
    });

    write_file(
        &conf,
        "states/FL/PostbackTest/manifest.yaml",
        "\
version: 1
sources:
  hcpa_sales:
    mode: bulk
    host: downloads.hcpafl.org
datasets:
  sales:
    sources: [hcpa_sales]
    assemble: split_sales
transforms:
  t_sales:
    dataset: sales
publications:
  Sales History: [t_sales]
",
    );
    write_file(
        &conf,
        "states/FL/PostbackTest/sources/hcpa_sales/prepare/handler.js",
        r#"export async function fetch({ input, tools }) {
  const page = await tools.http.get(input.url);
  if (page.status !== 200) throw Error(`GET failed: ${page.status}`);
  const res = await tools.capture.download('sales-09-18-2026', {
    url: input.url,
    postback: { target: input.target, filename: input.filename },
  });
  if (res !== undefined) throw Error(`expected undefined, got ${typeof res}`);
}
"#,
    );
    write_file(
        &conf,
        "states/FL/PostbackTest/assemblers/split_sales/handler.js",
        r#"export async function assemble({ sources, emit, tools }) {
  const cap = sources.hcpa_sales[0].captures[0];
  if (cap.content_type !== 'application/octet-stream') throw Error(`bad content_type: ${cap.content_type}`);
  for (const row of tools.openLines({ capture: cap, member: 'allsales.csv' })) {
    if (row.line === 1) continue;
    const [parcelId, price] = row.text.split(',');
    await emit({
      record_key: parcelId,
      captures: [{ name: 'sale-row', type: 'json', json: { parcel_id: parcelId, price: Number(price) }, provenance: { from: cap, member: 'allsales.csv', line: row.line } }],
    });
  }
}
"#,
    );
    write_file(&conf, "states/FL/PostbackTest/transforms/t_sales/handler.js", "export async function handler() {}\n");

    let portal_url = format!("{}/Default.aspx", site.url);
    std::fs::write(
        dir.path("row.json"),
        json!({ "request_identifier": "hcpa_sales", "url": portal_url, "target": target, "filename": filename }).to_string(),
    )
    .unwrap();

    let fetched = fetch(&dir, &conf, "PostbackTest", "hcpa_sales", "row.json", "prepared.zip", &[]);
    assert_eq!(fetched.code, 0, "prepare fetch failed:\n{}\n{}", fetched.stdout, fetched.stderr);

    let reqs = site.requests();
    assert_eq!(reqs.len(), 2, "expected 1 GET + 1 POST");
    assert_eq!(reqs[0].method, "GET");
    assert_eq!(reqs[1].method, "POST");
    assert_eq!(reqs[1].path, "/Default.aspx");
    assert_eq!(reqs[1].header("content-type"), Some("application/x-www-form-urlencoded"));
    assert_eq!(reqs[1].header("cookie"), Some("ASP.NET_SessionId=secret-session-cookie"));
    assert_eq!(reqs[1].body, expected_body.as_bytes());

    let files = entries(&dir.path("prepared.zip"));
    let cap_manifest: Value = serde_json::from_slice(&files["captures.json"]).unwrap();
    let expected_req = json!({
        "method": "POST",
        "url": portal_url,
        "headers": { "content-type": "application/x-www-form-urlencoded" },
        "body": expected_body,
    });
    assert_eq!(cap_manifest["sourceUrl"], portal_url);
    assert_eq!(cap_manifest["captures"].as_array().unwrap().len(), 1);
    assert_eq!(cap_manifest["captures"][0]["name"], "sales-09-18-2026");
    assert_eq!(cap_manifest["captures"][0]["path"], "captures/sales-09-18-2026.bin");
    assert_eq!(cap_manifest["captures"][0]["type"], "bin");
    assert_eq!(cap_manifest["captures"][0]["content_type"], "application/octet-stream");
    assert_eq!(cap_manifest["captures"][0]["request"], expected_req);
    assert_eq!(serde_json::from_slice::<Value>(&files["source_http_request.json"]).unwrap(), expected_req);
    assert_eq!(files["captures/sales-09-18-2026.bin"], zip_payload);
    for (name, bytes) in &files {
        assert!(!bytes.windows(b"hidden-secret".len()).any(|w| w == b"hidden-secret"), "leaked viewstate in {name}");
        assert!(!bytes.windows(b"secret-session-cookie".len()).any(|w| w == b"secret-session-cookie"), "leaked cookie in {name}");
    }

    std::fs::write(
        dir.path("inputs.json"),
        json!({ "version": 1, "inputs": [{ "source_id": "hcpa_sales", "key": "hcpa-2026", "archive": "prepared.zip" }] })
            .to_string(),
    )
    .unwrap();
    let assembled = assemble(&dir, &conf, "PostbackTest", "sales");
    assert_eq!(assembled.code, 0, "prepare assemble failed:\n{}\n{}", assembled.stdout, assembled.stderr);
    assert_eq!(site.requests().len(), 2, "assemble must make 0 network requests");
    let index_rows: Vec<Value> =
        dir.text("assembled/index.jsonl").lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    assert_eq!(index_rows.len(), 2);
    let rec_zip = dir.path(&format!("assembled/{}", index_rows[0]["archive"].as_str().unwrap()));
    let rec_manifest: Value = serde_json::from_slice(&entries(&rec_zip)["captures.json"]).unwrap();
    assert_eq!(rec_manifest["captures"][0]["provenance"]["original_request"], expected_req);
    assert_eq!(rec_manifest["captures"][0]["provenance"]["original_content_type"], "application/octet-stream");
}

#[test]
fn bulk_download_postback_rejects_invalid_options_targets_and_filenames() {
    let dir = Scratch::new();
    let conf = dir.path("conf");
    let site = http::serve(|_| http::ok("must-never-be-called"));

    bulk_county(
        &conf,
        "PostbackValidate",
        "export async function fetch({ input, tools }) { await tools.capture.download('bad', input.spec); }\n",
    );

    let ok_url = format!("{}/Default.aspx", site.url);
    let ok_target = "grdFiles$ctl00$ctl04$ctl00";
    let ok_filename = "allsales_09_18_2026.zip";
    let sentinel = b"existing-postback-zip-must-stay";
    std::fs::write(dir.path("out.zip"), sentinel).unwrap();

    let long_target = format!("grdFiles${}", "a".repeat(121));
    let long_filename = format!("{}.zip", "a".repeat(252));
    let bad_specs = [
        // Invalid postback shapes and extra/missing keys
        json!({ "url": ok_url, "postback": null }),
        json!({ "url": ok_url, "postback": "grdFiles$ctl00" }),
        json!({ "url": ok_url, "postback": [ok_target, ok_filename] }),
        json!({ "url": ok_url, "postback": {} }),
        json!({ "url": ok_url, "postback": { "target": ok_target } }),
        json!({ "url": ok_url, "postback": { "filename": ok_filename } }),
        json!({ "url": ok_url, "postback": { "target": ok_target, "filename": ok_filename, "argument": "" } }),
        json!({ "url": ok_url, "postback": { "target": ok_target, "filename": ok_filename, "viewstate": "x" } }),
        json!({ "url": ok_url, "postback": { "target": ok_target, "filename": ok_filename }, "headers": { "Cookie": "a=b" } }),
        json!({ "url": ok_url, "postback": { "target": ok_target, "filename": ok_filename }, "method": "POST" }),
        json!({ "url": ok_url, "postback": { "target": ok_target, "filename": ok_filename }, "body": "x=1" }),
        // Invalid ASP.NET control targets
        json!({ "url": ok_url, "postback": { "target": "", "filename": ok_filename } }),
        json!({ "url": ok_url, "postback": { "target": "$ctl00", "filename": ok_filename } }),
        json!({ "url": ok_url, "postback": { "target": "grdFiles$", "filename": ok_filename } }),
        json!({ "url": ok_url, "postback": { "target": "grdFiles$$ctl00", "filename": ok_filename } }),
        json!({ "url": ok_url, "postback": { "target": "__VIEWSTATE", "filename": ok_filename } }),
        json!({ "url": ok_url, "postback": { "target": "_ctl0$btn", "filename": ok_filename } }),
        json!({ "url": ok_url, "postback": { "target": "1ctl$btn", "filename": ok_filename } }),
        json!({ "url": ok_url, "postback": { "target": "grdFiles$1ctl", "filename": ok_filename } }),
        json!({ "url": ok_url, "postback": { "target": "grdFiles&__VIEWSTATE=1", "filename": ok_filename } }),
        json!({ "url": ok_url, "postback": { "target": "grdFiles%24ctl00", "filename": ok_filename } }),
        json!({ "url": ok_url, "postback": { "target": "grdFiles$ctl00 ", "filename": ok_filename } }),
        json!({ "url": ok_url, "postback": { "target": long_target, "filename": ok_filename } }),
        // Invalid zip basenames
        json!({ "url": ok_url, "postback": { "target": ok_target, "filename": "" } }),
        json!({ "url": ok_url, "postback": { "target": ok_target, "filename": ".zip" } }),
        json!({ "url": ok_url, "postback": { "target": ok_target, "filename": "../allsales.zip" } }),
        json!({ "url": ok_url, "postback": { "target": ok_target, "filename": "dir/allsales.zip" } }),
        json!({ "url": ok_url, "postback": { "target": ok_target, "filename": r"dir\allsales.zip" } }),
        json!({ "url": ok_url, "postback": { "target": ok_target, "filename": "all..sales.zip" } }),
        json!({ "url": ok_url, "postback": { "target": ok_target, "filename": "allsales.dbf" } }),
        json!({ "url": ok_url, "postback": { "target": ok_target, "filename": "allsales 1.zip" } }),
        json!({ "url": ok_url, "postback": { "target": ok_target, "filename": "allsales;x=1.zip" } }),
        json!({ "url": ok_url, "postback": { "target": ok_target, "filename": "allsales\"x.zip" } }),
        json!({ "url": ok_url, "postback": { "target": ok_target, "filename": long_filename } }),
    ];

    for (idx, spec) in bad_specs.iter().enumerate() {
        std::fs::write(dir.path("row.json"), json!({ "spec": spec }).to_string()).unwrap();
        let ran = fetch(&dir, &conf, "PostbackValidate", "bulk", "row.json", "out.zip", &[]);
        assert_eq!(ran.code, 2, "bad spec case {idx} ({spec}) must fail:\n{}", ran.stdout);
        assert_eq!(std::fs::read(dir.path("out.zip")).unwrap(), sentinel);
    }

    assert_eq!(site.requests().len(), 0, "invalid postback specs must never touch HTTP");
}

#[test]
fn bulk_download_postback_verifies_content_disposition_zip_integrity_429_timeout_and_cleanup() {
    let dir = Scratch::new();
    let conf = dir.path("conf");
    let filename = "allsales_09_18_2026.zip";
    let target = "grdFiles$ctl00$ctl04$ctl00";
    support::zip_bytes(&[("allsales.dbf", b"fixture-dbf-rows")], &dir.path("valid.zip"));
    support::zip_bytes(&[], &dir.path("empty.zip"));
    let valid_zip = std::fs::read(dir.path("valid.zip")).unwrap();
    let empty_zip = std::fs::read(dir.path("empty.zip")).unwrap();
    let truncated_zip = valid_zip[..valid_zip.len() - 20].to_vec();
    let mut bad_local_zip = valid_zip.clone();
    bad_local_zip[0] = b'X';
    let mut trailing_junk_zip = valid_zip.clone();
    trailing_junk_zip.extend_from_slice(b"trailing");

    let ok_cd = format!("attachment; filename={filename}");
    let oct = "Application/octet-stream";
    let mk = |status: u16, headers: Vec<(&str, String)>, body: Vec<u8>| http::Reply {
        status,
        headers: headers.into_iter().map(|(k, v)| (k.into(), v)).collect(),
        body,
    };
    let ok = |ct: &str, cd: String, body: &[u8]| {
        mk(200, vec![("Content-Type", ct.into()), ("Content-Disposition", cd)], body.to_vec())
    };
    let routes: Vec<(&'static str, http::Reply)> = vec![
        ("/cd-quoted", ok(oct, format!("Attachment; Filename=\"{filename}\"; size=42"), &valid_zip)),
        ("/cd-trailing-semi", ok(oct, format!("{ok_cd};"), &valid_zip)),
        ("/cd-rfc5987", ok("application/zip", format!("attachment; filename*=UTF-8''{filename}"), &valid_zip)),
        ("/cd-both-match", ok(oct, format!("attachment; filename=\"{filename}\"; filename*=UTF-8''{filename}"), &valid_zip)),
        ("/cd-missing", mk(200, vec![("Content-Type", oct.into())], valid_zip.clone())),
        (
            "/cd-dup-header",
            mk(
                200,
                vec![
                    ("Content-Type", oct.into()),
                    ("Content-Disposition", ok_cd.clone()),
                    ("Content-Disposition", ok_cd.clone()),
                ],
                valid_zip.clone(),
            ),
        ),
        ("/cd-inline", ok(oct, format!("inline; filename={filename}"), &valid_zip)),
        ("/cd-no-filename", ok(oct, "attachment".into(), &valid_zip)),
        ("/cd-wrong", ok(oct, "attachment; filename=different.zip".into(), &valid_zip)),
        ("/cd-path", ok(oct, format!("attachment; filename=\"sub/{filename}\""), &valid_zip)),
        ("/cd-dup-param", ok(oct, format!("attachment; filename={filename}; filename={filename}"), &valid_zip)),
        ("/cd-conflict", ok(oct, format!("attachment; filename=\"{filename}\"; filename*=UTF-8''other.zip"), &valid_zip)),
        ("/cd-bad-quote", ok(oct, format!("attachment; filename=\"{filename}"), &valid_zip)),
        ("/body-html", ok(oct, ok_cd.clone(), b"<html>not a ZIP</html>")),
        ("/body-truncated-zip", ok(oct, ok_cd.clone(), &truncated_zip)),
        ("/body-bad-local-zip", ok(oct, ok_cd.clone(), &bad_local_zip)),
        ("/body-trailing-junk", ok(oct, ok_cd.clone(), &trailing_junk_zip)),
        ("/body-empty-zip", ok(oct, ok_cd.clone(), &empty_zip)),
        ("/body-zero", ok(oct, ok_cd.clone(), b"")),
        ("/mime-html", ok("text/html; charset=utf-8", ok_cd.clone(), &valid_zip)),
        ("/mime-gif", ok("image/gif", ok_cd.clone(), &valid_zip)),
        ("/redirect-302", mk(302, vec![("Location", "/cd-quoted".into())], Vec::new())),
        (
            "/status-206",
            mk(
                206,
                vec![
                    ("Content-Range", "bytes 0-10/100".into()),
                    ("Content-Type", oct.into()),
                    ("Content-Disposition", ok_cd.clone()),
                ],
                valid_zip.clone(),
            ),
        ),
        ("/status-429", mk(429, vec![("Retry-After", "19".into()), ("Content-Type", oct.into())], Vec::new())),
        ("/slow", ok(oct, ok_cd, &vec![b'Z'; 100_000])),
    ];
    let site = http::serve_with_body(
        move |req| {
            routes
                .iter()
                .find(|(path, _)| *path == req.path)
                .map(|(_, r)| http::Reply { status: r.status, headers: r.headers.clone(), body: r.body.clone() })
                .unwrap_or_else(|| http::status(404))
        },
        |stream, body| {
            if body.len() == 100_000 {
                let _ = stream.write_all(&body[..10]);
                let _ = stream.flush();
                std::thread::sleep(std::time::Duration::from_secs(4));
                return Ok(());
            }
            stream.write_all(body)
        },
    );
    let base_url = site.url.as_str();

    bulk_county(
        &conf,
        "PostbackResp",
        "export async function fetch({ input, tools }) { await tools.capture.download('sales', { url: input.url, postback: { target: input.target, filename: input.filename } }); }\n",
    );
    bulk_county(
        &conf,
        "PostbackRate",
        "export async function fetch({ input, tools }) {\n  try { await tools.capture.download('first', { url: input.first, postback: { target: input.target, filename: input.filename } }); } catch {}\n  await tools.capture.download('second', { url: input.second, postback: { target: input.target, filename: input.filename } });\n}\n",
    );
    bulk_county(
        &conf,
        "PostbackRecover",
        "export async function fetch({ input, tools }) {\n  let failed = false;\n  try { await tools.capture.download('bad', { url: input.badUrl, postback: { target: input.target, filename: input.filename } }); } catch { failed = true; }\n  if (!failed) throw Error('expected bad postback to fail');\n  await tools.capture.download('good', { url: input.goodUrl, postback: { target: input.target, filename: input.filename } });\n}\n",
    );

    for (idx, path) in ["/cd-quoted", "/cd-trailing-semi", "/cd-rfc5987", "/cd-both-match"].into_iter().enumerate() {
        let out = format!("ok-{idx}.zip");
        std::fs::write(
            dir.path("row.json"),
            json!({ "url": format!("{base_url}{path}"), "target": target, "filename": filename }).to_string(),
        )
        .unwrap();
        let ran = fetch(&dir, &conf, "PostbackResp", "bulk", "row.json", &out, &[]);
        assert_eq!(ran.code, 0, "valid case {path} failed:\n{}\n{}", ran.stdout, ran.stderr);
        assert_eq!(entries(&dir.path(&out))["captures/sales.bin"], valid_zip);
    }

    let sentinel = b"existing-zip-must-remain";
    std::fs::write(dir.path("out.zip"), sentinel).unwrap();
    for path in [
        "/cd-missing",
        "/cd-dup-header",
        "/cd-inline",
        "/cd-no-filename",
        "/cd-wrong",
        "/cd-path",
        "/cd-dup-param",
        "/cd-conflict",
        "/cd-bad-quote",
        "/body-html",
        "/body-truncated-zip",
        "/body-bad-local-zip",
        "/body-trailing-junk",
        "/body-empty-zip",
        "/body-zero",
        "/mime-html",
        "/mime-gif",
        "/redirect-302",
        "/status-206",
    ] {
        std::fs::write(
            dir.path("row.json"),
            json!({ "url": format!("{base_url}{path}"), "target": target, "filename": filename }).to_string(),
        )
        .unwrap();
        let ran = fetch(&dir, &conf, "PostbackResp", "bulk", "row.json", "out.zip", &[]);
        assert_eq!(ran.code, 2, "case {path} must fail:\n{}", ran.stdout);
        assert_eq!(std::fs::read(dir.path("out.zip")).unwrap(), sentinel, "case {path} clobbered out.zip");
    }

    std::fs::write(
        dir.path("rate.json"),
        json!({ "first": format!("{base_url}/status-429"), "second": format!("{base_url}/cd-quoted"), "target": target, "filename": filename })
            .to_string(),
    )
    .unwrap();
    let limited = fetch(&dir, &conf, "PostbackRate", "bulk", "rate.json", "out.zip", &[]);
    assert_eq!(limited.code, 2, "{}", limited.stdout);
    let report = limited.json();
    assert_eq!(report["error_kind"], "rate_limited");
    assert_eq!(report["http_status"], 429);
    assert_eq!(report["retry_after_seconds"], 19);
    assert_eq!(std::fs::read(dir.path("out.zip")).unwrap(), sentinel);

    std::fs::write(
        dir.path("slow.json"),
        json!({ "url": format!("{base_url}/slow"), "target": target, "filename": filename }).to_string(),
    )
    .unwrap();
    let started = std::time::Instant::now();
    let timed_out = fetch(&dir, &conf, "PostbackResp", "bulk", "slow.json", "out.zip", &["--timeout-ms", "400"]);
    assert_eq!(timed_out.code, 2, "{}", timed_out.stdout);
    assert_eq!(timed_out.json()["error_kind"], "timeout", "{}", timed_out.stdout);
    assert!(started.elapsed() < std::time::Duration::from_secs(3));
    assert_eq!(std::fs::read(dir.path("out.zip")).unwrap(), sentinel);

    std::fs::write(
        dir.path("recover.json"),
        json!({ "badUrl": format!("{base_url}/body-html"), "goodUrl": format!("{base_url}/cd-quoted"), "target": target, "filename": filename })
            .to_string(),
    )
    .unwrap();
    let recovered = fetch(&dir, &conf, "PostbackRecover", "bulk", "recover.json", "recovered.zip", &[]);
    assert_eq!(recovered.code, 0, "{}\n{}", recovered.stdout, recovered.stderr);
    let files = entries(&dir.path("recovered.zip"));
    assert_eq!(files.len(), 3, "no orphan partial files allowed: {:?}", files.keys());
    assert_eq!(files["captures/good.bin"], valid_zip);
    assert!(!files.keys().any(|k| k.contains("bad")), "orphan file left behind: {:?}", files.keys());
}

#[test]
fn bulk_form_streams_a_selected_zip_and_preserves_the_request_without_a_browser() {
    let dir = Scratch::new();
    let conf = dir.path("conf");
    bulk_county(
        &conf,
        "Catalog",
        r#"export async function fetch({input, tools}) {
        await tools.capture.download("roll", {url:input.url, form:{
            fields:{hdn_tbl_name:"RP_PROPERTY_INFO", hdn_ftype:"csv"}, filename:"RP_PROPERTY_INFO_csv.zip"
        }});
    }"#,
    );
    support::zip_bytes(&[("RP_PROPERTY_INFO.csv", b"parcel_id\n00042\n")], &dir.path("archive.zip"));
    let expected = std::fs::read(dir.path("archive.zip")).unwrap();
    let archive = expected.clone();
    let site = http::serve(move |req| http::Reply {
        status: 200,
        headers: vec![
            ("Content-Type".into(), "application/zip".into()),
            (
                "Content-Disposition".into(),
                format!("attachment; filename={}_csv.zip", if req.path == "/wrong" { "RP_PERMITS" } else { "RP_PROPERTY_INFO" }),
            ),
        ],
        body: archive.clone(),
    });
    let url = format!("{}/export", site.url);
    std::fs::write(dir.path("row.json"), json!({"url":url}).to_string()).unwrap();
    let ran = fetch(&dir, &conf, "Catalog", "bulk", "row.json", "out.zip", &[]);
    assert_eq!(ran.code, 0, "{} {}", ran.stderr, ran.stdout);
    let calls = site.requests();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].method, "POST");
    assert_eq!(calls[0].header("content-type"), Some("application/x-www-form-urlencoded"));
    assert!(calls[0].header("user-agent").unwrap().contains("elephant-cli/"));
    let body = "hdn_tbl_name=RP_PROPERTY_INFO&hdn_ftype=csv";
    assert_eq!(calls[0].body, body.as_bytes());
    let files = entries(&dir.path("out.zip"));
    let manifest: Value = serde_json::from_slice(&files["captures.json"]).unwrap();
    assert_eq!(
        manifest["captures"][0]["request"],
        json!({"method":"POST","url":url,
        "headers":{"content-type":"application/x-www-form-urlencoded"},"body":body})
    );
    assert_eq!(files["captures/roll.bin"], expected);
    std::fs::write(dir.path("row.json"), json!({"url":format!("{}/wrong",site.url)}).to_string()).unwrap();
    let rejected = fetch(&dir, &conf, "Catalog", "bulk", "row.json", "wrong.zip", &[]);
    assert_eq!(rejected.code, 2);
    assert!(rejected.stdout.contains("filename mismatch"), "{}", rejected.stdout);
    assert!(!dir.path("wrong.zip").exists());
}

#[test]
fn invalid_catalog_forms_make_no_requests() {
    let dir = Scratch::new();
    let conf = dir.path("conf");
    bulk_county(
        &conf,
        "Catalog",
        "export async function fetch({input,tools}) { await tools.capture.download('roll',input.spec) }",
    );
    let site = http::serve(|_| http::status(500));
    let fields = json!({"table":"property"});
    let form = json!({"fields":fields,"filename":"property.zip"});
    for spec in [
        json!({"url":site.url,"form":form,"postback":{"target":"download","filename":"file.zip"}}),
        json!({"url":site.url,"form":form,"headers":{"Cookie":"secret"}}),
        json!({"url":site.url,"form":{"fields":fields,"filename":"../property.zip"}}),
        json!({"url":site.url,"form":{"fields":fields,"filename":"file.zip","body":"x"}}),
        json!({"url":site.url,"form":{"fields":{},"filename":"file.zip"}}),
        json!({"url":site.url,"form":{"fields":{"__VIEWSTATE":"x"},"filename":"file.zip"}}),
        json!({"url":site.url,"form":{"fields":{"x":123},"filename":"file.zip"}}),
        json!({"url":site.url,"form":{"fields":{"x":"a\nb"},"filename":"file.zip"}}),
    ] {
        std::fs::write(dir.path("row.json"), json!({"spec":spec}).to_string()).unwrap();
        let ran = fetch(&dir, &conf, "Catalog", "bulk", "row.json", "out.zip", &[]);
        assert_eq!(ran.code, 2, "{spec}");
        assert!(!dir.path("out.zip").exists());
    }
    assert!(site.requests().is_empty());
}

#[test]
fn a_failed_bulk_source_names_the_http_error_it_was_last_answered_with() {
    let site = http::serve(|r| match r.path.as_str() {
        "/refused" => http::Reply { status: 403, headers: vec![], body: b"no".to_vec() },
        _ => http::ok("roll"),
    });
    let dir = Scratch::new();
    let conf = dir.path("conf");
    let handler = "export async function fetch({ input, tools }) {
  if (input.first) await tools.http.get(input.first);
  await tools.capture.download('roll', { url: input.url });
  throw Error('unusable roll');
}
";
    bulk_county(&conf, "RefusedBulk", handler);
    for (first, last, status) in [(None, "/refused", Some(403)), (Some("/refused"), "/roll", None)] {
        let row = json!({ "first": first.map(|path| site.url.clone() + path), "url": site.url.clone() + last });
        std::fs::write(dir.path("row.json"), row.to_string()).unwrap();
        let ran = fetch(&dir, &conf, "RefusedBulk", "bulk", "row.json", "out.zip", &[]);
        assert_eq!(ran.code, 2, "{}", ran.stdout);
        assert_eq!(ran.json()["http_status"], json!(status), "{}", ran.stdout);
    }
}
