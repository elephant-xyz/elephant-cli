mod support;

use serde_json::{json, Value};
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::sync::{Arc, Mutex};
use support::{entries, Scratch};

fn write_conf_file(root: &Path, rel: &str, content: &str) {
    let path = root.join(rel);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, content).unwrap();
}

#[derive(Clone, Debug)]
struct SeenRequest {
    method: String,
    path: String,
}

fn spawn_raw_http<F>(handler: F) -> (String, Arc<Mutex<Vec<SeenRequest>>>)
where
    F: Fn(&SeenRequest, &mut std::net::TcpStream) + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let seen_bg = Arc::clone(&seen);
    let handler = Arc::new(handler);
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let req = {
                let mut reader = BufReader::new(&mut stream);
                let mut line = String::new();
                if reader.read_line(&mut line).is_err() || line.is_empty() {
                    continue;
                }
                let mut parts = line.split_whitespace();
                let (Some(method), Some(path)) = (parts.next(), parts.next()) else {
                    continue;
                };
                loop {
                    let mut hdr = String::new();
                    if reader.read_line(&mut hdr).is_err() || hdr.trim().is_empty() {
                        break;
                    }
                }
                SeenRequest { method: method.to_string(), path: path.to_string() }
            };
            seen_bg.lock().unwrap().push(req.clone());
            handler(&req, &mut stream);
        }
    });
    (url, seen)
}

#[test]
fn bulk_download_streams_over_64_mib_archive_into_offline_assemble() {
    let dir = Scratch::new();
    let conf = dir.path("conf");
    write_conf_file(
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
    write_conf_file(
        &conf,
        "states/FL/BulkTest/sources/roll_dump/prepare/handler.js",
        r#"export async function fetch({ input, tools }) {
  const result = await tools.capture.download('roll-archive', { url: input.url });
  if (result !== undefined) throw Error(`expected undefined return, got ${typeof result}`);
}
"#,
    );
    write_conf_file(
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
    write_conf_file(&conf, "states/FL/BulkTest/transforms/property/handler.js", "export async function handler() {}\n");

    // Build a real >64 MiB nested ZIP (stored CSV member ~65 MiB) on disk in Scratch.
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
    let (base_url, seen) = spawn_raw_http(move |req, stream| {
        assert_eq!(req.method, "GET");
        let len = std::fs::metadata(&serve_path).unwrap().len();
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: Application/ZIP; name=\"roll.zip\"\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n"
        );
        stream.write_all(head.as_bytes()).unwrap();
        let mut file = File::open(&serve_path).unwrap();
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let n = file.read(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            if stream.write_all(&buf[..n]).is_err() {
                break;
            }
        }
    });

    let download_url = format!("{base_url}/bulk/roll.zip?year=2026&part=1&part=2");
    std::fs::write(dir.path("row.json"), json!({ "url": download_url, "request_identifier": "fl-bulk-2026" }).to_string())
        .unwrap();

    let conf_str = conf.to_string_lossy().to_string();
    let fetched = dir.run_with(
        &[
            "prepare",
            "fetch",
            "--state",
            "FL",
            "--county",
            "BulkTest",
            "--source",
            "roll_dump",
            "--input",
            "row.json",
            "--output-zip",
            "prepared.zip",
            "--json",
        ],
        &[("ELEPHANT_CLI_CONFIGURATIONS", conf_str.as_str())],
    );
    assert_eq!(fetched.code, 0, "prepare fetch failed:\n{}\n{}", fetched.stdout, fetched.stderr);
    assert_eq!(seen.lock().unwrap().len(), 1, "must fetch exactly once without re-fetching");
    assert_eq!(seen.lock().unwrap()[0].path, "/bulk/roll.zip?year=2026&part=1&part=2");

    // Verify prepared.zip metadata without reading >64 MiB into a HashMap: read zip headers + small JSONs.
    let prepared_file = File::open(dir.path("prepared.zip")).unwrap();
    let mut prepared_zip = zip::ZipArchive::new(prepared_file).unwrap();
    let cap_manifest: Value = {
        let mut s = String::new();
        prepared_zip.by_name("captures.json").unwrap().read_to_string(&mut s).unwrap();
        serde_json::from_str(&s).unwrap()
    };
    let expected_req = json!({
        "method": "GET",
        "url": format!("{base_url}/bulk/roll.zip"),
        "multiValueQueryString": {
            "year": ["2026"],
            "part": ["1", "2"]
        }
    });
    assert_eq!(cap_manifest["request_identifier"], "fl-bulk-2026");
    assert_eq!(cap_manifest["sourceUrl"], download_url);
    assert_eq!(cap_manifest["captures"].as_array().unwrap().len(), 1);
    assert_eq!(cap_manifest["captures"][0]["name"], "roll-archive");
    assert_eq!(cap_manifest["captures"][0]["path"], "captures/roll-archive.bin");
    assert_eq!(cap_manifest["captures"][0]["type"], "bin");
    assert_eq!(cap_manifest["captures"][0]["content_type"], "application/zip");
    assert_eq!(cap_manifest["captures"][0]["request"], expected_req);
    let source_req: Value = {
        let mut s = String::new();
        prepared_zip.by_name("source_http_request.json").unwrap().read_to_string(&mut s).unwrap();
        serde_json::from_str(&s).unwrap()
    };
    assert_eq!(source_req, expected_req);
    assert_eq!(prepared_zip.by_name("captures/roll-archive.bin").unwrap().size(), nested_len);
    drop(prepared_zip);

    // Feed generated prepared.zip directly into offline `prepare assemble`.
    std::fs::write(
        dir.path("inputs.json"),
        json!({
            "version": 1,
            "inputs": [
                {
                    "source_id": "roll_dump",
                    "key": "roll-2026",
                    "archive": "prepared.zip"
                }
            ]
        })
        .to_string(),
    )
    .unwrap();
    let assembled = dir.run_with(
        &[
            "prepare",
            "assemble",
            "--state",
            "FL",
            "--county",
            "BulkTest",
            "--dataset",
            "parcels",
            "--inputs",
            "inputs.json",
            "--output",
            "assembled",
            "--offline",
            "--json",
        ],
        &[("ELEPHANT_CLI_CONFIGURATIONS", conf_str.as_str())],
    );
    assert_eq!(assembled.code, 0, "prepare assemble failed:\n{}\n{}", assembled.stdout, assembled.stderr);
    assert_eq!(seen.lock().unwrap().len(), 1, "prepare assemble must not perform any network request");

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
    let (base_url, seen) = spawn_raw_http(|req, stream| {
        if req.path == "/over-64m" {
            let total: usize = 65 * 1024 * 1024;
            let head =
                format!("HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {total}\r\nConnection: close\r\n\r\n");
            let _ = stream.write_all(head.as_bytes());
            let chunk = vec![b'A'; 64 * 1024];
            let mut rem = total;
            while rem > 0 {
                let n = rem.min(chunk.len());
                if stream.write_all(&chunk[..n]).is_err() {
                    break;
                }
                rem -= n;
            }
            return;
        }
        let body = b"should-not-be-fetched";
        let head =
            format!("HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
        let _ = stream.write_all(head.as_bytes());
        let _ = stream.write_all(body);
    });

    write_conf_file(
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
    assemble: noop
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
    write_conf_file(&conf, "states/FL/ScopeTest/sources/direct_src/prepare/handler.js", call_download);
    write_conf_file(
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
    write_conf_file(
        &conf,
        "states/FL/ScopeTest/sources/bulk_src/prepare/handler.js",
        r#"export async function fetch({ input, tools }) {
  const res = await tools.http.get(input.url);
  await tools.capture.save('too-big', res);
}
"#,
    );
    write_conf_file(&conf, "states/FL/ScopeTest/assemblers/noop/handler.js", "export async function assemble() {}\n");
    write_conf_file(&conf, "states/FL/ScopeTest/transforms/t1/handler.js", "export async function handler() {}\n");
    write_conf_file(&conf, "states/FL/ScopeTest/transforms/t2/handler.js", "export async function handler() {}\n");
    write_conf_file(&conf, "states/FL/ScopeTest/transforms/t3/handler.js", "export async function handler() {}\n");
    write_conf_file(&conf, "states/FL/LegacyScope/County/legacy.example.org/prepare/handler.js", call_download);
    support::zip_of(&[("handler.js", call_download)], &dir.path("flow.zip"));

    std::fs::write(dir.path("row.json"), json!({ "url": format!("{base_url}/file") }).to_string()).unwrap();
    let conf_str = conf.to_string_lossy().to_string();

    // 1. Manifest direct mode fetch -> rejected by Rust host, 0 HTTP requests
    let r_direct = dir.run_with(
        &[
            "prepare",
            "fetch",
            "--state",
            "FL",
            "--county",
            "ScopeTest",
            "--source",
            "direct_src",
            "--input",
            "row.json",
            "--output-zip",
            "out-direct.zip",
            "--json",
        ],
        &[("ELEPHANT_CLI_CONFIGURATIONS", conf_str.as_str())],
    );
    assert_eq!(r_direct.code, 2, "{}", r_direct.stdout);
    assert!(r_direct.json()["error"].as_str().unwrap().contains("mode: bulk"), "{}", r_direct.stdout);
    assert!(!dir.path("out-direct.zip").exists());

    // 2. Manifest list mode fetch -> rejected by Rust host, 0 HTTP requests
    let r_list_fetch = dir.run_with(
        &[
            "prepare",
            "fetch",
            "--state",
            "FL",
            "--county",
            "ScopeTest",
            "--source",
            "list_src",
            "--input",
            "row.json",
            "--output-zip",
            "out-list.zip",
            "--json",
        ],
        &[("ELEPHANT_CLI_CONFIGURATIONS", conf_str.as_str())],
    );
    assert_eq!(r_list_fetch.code, 2, "{}", r_list_fetch.stdout);
    assert!(r_list_fetch.json()["error"].as_str().unwrap().contains("mode: bulk"), "{}", r_list_fetch.stdout);
    assert!(!dir.path("out-list.zip").exists());

    // 3. Legacy 4-flag fetch -> rejected by Rust host, 0 HTTP requests
    let r_legacy = dir.run_with(
        &[
            "prepare",
            "fetch",
            "--state",
            "FL",
            "--county",
            "LegacyScope",
            "--data-group",
            "County",
            "--source",
            "legacy.example.org",
            "--input",
            "row.json",
            "--output-zip",
            "out-legacy.zip",
            "--json",
        ],
        &[("ELEPHANT_CLI_CONFIGURATIONS", conf_str.as_str())],
    );
    assert_eq!(r_legacy.code, 2, "{}", r_legacy.stdout);
    assert!(r_legacy.json()["error"].as_str().unwrap().contains("mode: bulk"), "{}", r_legacy.stdout);
    assert!(!dir.path("out-legacy.zip").exists());

    // 4. --prepare-zip fetch -> rejected by Rust host, 0 HTTP requests
    let r_zip = dir.run(&[
        "prepare",
        "fetch",
        "--prepare-zip",
        "flow.zip",
        "--input",
        "row.json",
        "--output-zip",
        "out-zip.zip",
        "--json",
    ]);
    assert_eq!(r_zip.code, 2, "{}", r_zip.stdout);
    assert!(r_zip.json()["error"].as_str().unwrap().contains("mode: bulk"), "{}", r_zip.stdout);
    assert!(!dir.path("out-zip.zip").exists());

    // 5. Manifest list mode `prepare list` does not expose tools.capture
    let r_list = dir.run_with(
        &[
            "prepare",
            "list",
            "--state",
            "FL",
            "--county",
            "ScopeTest",
            "--source",
            "list_src",
            "--from",
            "2026-01-01",
            "--to",
            "2026-01-02",
            "--output-jsonl",
            "rows.jsonl",
            "--json",
        ],
        &[("ELEPHANT_CLI_CONFIGURATIONS", conf_str.as_str())],
    );
    assert_eq!(r_list.code, 0, "{}\n{}", r_list.stdout, r_list.stderr);
    assert_eq!(seen.lock().unwrap().len(), 0, "forbidden scopes must never issue HTTP requests");

    // 6. Ordinary tools.http.get even inside mode: bulk still enforces the 64 MiB limit
    std::fs::write(dir.path("big-row.json"), json!({ "url": format!("{base_url}/over-64m") }).to_string()).unwrap();
    let r_big_http = dir.run_with(
        &[
            "prepare",
            "fetch",
            "--state",
            "FL",
            "--county",
            "ScopeTest",
            "--source",
            "bulk_src",
            "--input",
            "big-row.json",
            "--output-zip",
            "out-big-http.zip",
            "--json",
        ],
        &[("ELEPHANT_CLI_CONFIGURATIONS", conf_str.as_str())],
    );
    assert_eq!(r_big_http.code, 2, "ordinary tools.http.get must still fail >64 MiB:\n{}", r_big_http.stdout);
    assert!(!dir.path("out-big-http.zip").exists());
}

#[test]
fn bulk_download_supports_multiple_binary_captures_collisions_and_assemble_streams() {
    let dir = Scratch::new();
    let conf = dir.path("conf");

    // Raw binary payload containing all 256 byte values (0x00..=0xFF) repeated, including NULs & invalid UTF-8.
    let mut binary_payload = Vec::with_capacity(256 * 64);
    for _ in 0..64 {
        for b in 0u8..=255 {
            binary_payload.push(b);
        }
    }
    let gz_payload = {
        let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        enc.write_all(b"{\"parcel\":\"P-100\",\"amount\":4200}\n{\"parcel\":\"P-200\",\"amount\":8800}\n").unwrap();
        enc.finish().unwrap()
    };
    let noct_payload = b"\x00\xff\xfe\x80raw-bytes".to_vec();

    let bin_bg = binary_payload.clone();
    let gz_bg = gz_payload.clone();
    let noct_bg = noct_payload.clone();
    let (base_url, seen) = spawn_raw_http(move |req, stream| {
        let (ct, body): (Option<&str>, &[u8]) = if req.path.starts_with("/dbf") {
            (Some("Application/VND.Custom+Bin; version=1"), &bin_bg)
        } else if req.path.starts_with("/gz") {
            (Some("application/gzip"), &gz_bg)
        } else {
            (None, &noct_bg)
        };
        let mut head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n", body.len());
        if let Some(ct) = ct {
            head.push_str(&format!("Content-Type: {ct}\r\n"));
        }
        head.push_str("\r\n");
        let _ = stream.write_all(head.as_bytes());
        let _ = stream.write_all(body);
    });

    write_conf_file(
        &conf,
        "states/FL/MultiBulk/manifest.yaml",
        "\
version: 1
sources:
  feeds:
    mode: bulk
    host: feeds.example.org
  dup_download:
    mode: bulk
    host: feeds.example.org
  dup_mixed:
    mode: bulk
    host: feeds.example.org
  bad_name:
    mode: bulk
    host: feeds.example.org
datasets:
  merged:
    sources: [feeds]
    assemble: merge_feeds
  d_dup1:
    sources: [dup_download]
  d_dup2:
    sources: [dup_mixed]
  d_bad:
    sources: [bad_name]
transforms:
  t_merged:
    dataset: merged
  t_1:
    dataset: d_dup1
  t_2:
    dataset: d_dup2
  t_3:
    dataset: d_bad
publications:
  County: [t_merged]
  Tax: [t_1]
  Sales History: [t_2]
  Mortgage: [t_3]
",
    );
    write_conf_file(
        &conf,
        "states/FL/MultiBulk/sources/feeds/prepare/handler.js",
        r#"export async function fetch({ input, tools }) {
  await tools.capture.download('raw-dbf', { url: input.dbfUrl });
  await tools.capture.download('gz-feed', { url: input.gzUrl });
  await tools.capture.download('raw-noct', { url: input.noctUrl });
}
"#,
    );
    write_conf_file(
        &conf,
        "states/FL/MultiBulk/sources/dup_download/prepare/handler.js",
        r#"export async function fetch({ input, tools }) {
  await tools.capture.download('same-name', { url: input.dbfUrl });
  await tools.capture.download('same-name', { url: input.gzUrl });
}
"#,
    );
    write_conf_file(
        &conf,
        "states/FL/MultiBulk/sources/dup_mixed/prepare/handler.js",
        r#"export async function fetch({ input, tools }) {
  const res = await tools.http.get(input.noctUrl);
  await tools.capture.save('shared-name', res);
  await tools.capture.download('shared-name', { url: input.dbfUrl });
}
"#,
    );
    write_conf_file(
        &conf,
        "states/FL/MultiBulk/sources/bad_name/prepare/handler.js",
        r#"export async function fetch({ input, tools }) {
  await tools.capture.download(input.badName, { url: input.dbfUrl });
}
"#,
    );
    write_conf_file(
        &conf,
        "states/FL/MultiBulk/assemblers/merge_feeds/handler.js",
        r#"export async function assemble({ sources, emit, tools }) {
  const caps = Object.fromEntries(sources.feeds[0].captures.map(c => [c.name, c]));
  if (caps['raw-dbf'].content_type !== 'application/vnd.custom+bin') {
    throw Error(`bad dbf mime: ${caps['raw-dbf'].content_type}`);
  }
  if (caps['gz-feed'].content_type !== 'application/gzip') {
    throw Error(`bad gz mime: ${caps['gz-feed'].content_type}`);
  }
  if (caps['raw-noct'].content_type !== 'application/octet-stream') {
    throw Error(`bad noct mime: ${caps['raw-noct'].content_type}`);
  }
  let totalBytes = 0;
  let byteSum = 0;
  for (const chunk of tools.openChunks(caps['raw-dbf'], { chunkBytes: 4096 })) {
    totalBytes += chunk.bytes.length;
    for (let i = 0; i < chunk.bytes.length; i++) byteSum += chunk.bytes[i];
  }
  if (totalBytes !== 256 * 64) throw Error(`wrong binary length: ${totalBytes}`);
  const expectedSum = 64 * ((255 * 256) / 2);
  if (byteSum !== expectedSum) throw Error(`wrong binary checksum: ${byteSum} != ${expectedSum}`);

  for (const row of tools.openLines(caps['gz-feed'], { gunzip: true })) {
    const parsed = JSON.parse(row.text);
    await emit({
      record_key: parsed.parcel,
      captures: [
        {
          name: 'gz-row',
          type: 'json',
          json: parsed,
          provenance: { from: caps['gz-feed'], line: row.line },
        },
        {
          name: 'dbf-meta',
          type: 'json',
          json: { bytes: totalBytes, checksum: byteSum },
          provenance: { from: caps['raw-dbf'], byte_offset: 0, byte_length: totalBytes },
        },
      ],
    });
  }
}
"#,
    );
    for t in ["t_merged", "t_1", "t_2", "t_3"] {
        write_conf_file(&conf, &format!("states/FL/MultiBulk/transforms/{t}/handler.js"), "export async function handler() {}\n");
    }

    let dbf_url = format!("{base_url}/dbf?feed=dbf&tag=a&tag=b");
    let gz_url = format!("{base_url}/gz?feed=gz");
    let noct_url = format!("{base_url}/noct?x=1");
    std::fs::write(
        dir.path("row.json"),
        json!({
            "dbfUrl": dbf_url,
            "gzUrl": gz_url,
            "noctUrl": noct_url,
            "request_identifier": "multi-1"
        })
        .to_string(),
    )
    .unwrap();
    let conf_str = conf.to_string_lossy().to_string();

    let fetched = dir.run_with(
        &[
            "prepare",
            "fetch",
            "--state",
            "FL",
            "--county",
            "MultiBulk",
            "--source",
            "feeds",
            "--input",
            "row.json",
            "--output-zip",
            "prepared.zip",
            "--json",
        ],
        &[("ELEPHANT_CLI_CONFIGURATIONS", conf_str.as_str())],
    );
    assert_eq!(fetched.code, 0, "{}\n{}", fetched.stdout, fetched.stderr);
    assert_eq!(seen.lock().unwrap().len(), 3);

    let files = entries(&dir.path("prepared.zip"));
    assert!(!files.contains_key("source_http_request.json"), "multi-capture fetch must not write a single default request file");
    assert_eq!(files["captures/raw-dbf.bin"], binary_payload);
    assert_eq!(files["captures/gz-feed.bin"], gz_payload);
    assert_eq!(files["captures/raw-noct.bin"], noct_payload);

    let manifest: Value = serde_json::from_slice(&files["captures.json"]).unwrap();
    let expected_dbf_req = json!({
        "method": "GET",
        "url": format!("{base_url}/dbf"),
        "multiValueQueryString": { "feed": ["dbf"], "tag": ["a", "b"] }
    });
    let expected_gz_req = json!({
        "method": "GET",
        "url": format!("{base_url}/gz"),
        "multiValueQueryString": { "feed": ["gz"] }
    });
    assert_eq!(manifest["captures"][0]["content_type"], "application/vnd.custom+bin");
    assert_eq!(manifest["captures"][0]["request"], expected_dbf_req);
    assert_eq!(manifest["captures"][1]["content_type"], "application/gzip");
    assert_eq!(manifest["captures"][1]["request"], expected_gz_req);
    assert_eq!(manifest["captures"][2]["content_type"], "application/octet-stream");

    // Feed into offline `prepare assemble` using openChunks + openLines(gunzip:true)
    std::fs::write(
        dir.path("inputs.json"),
        json!({ "version": 1, "inputs": [{ "source_id": "feeds", "key": "k1", "archive": "prepared.zip" }] }).to_string(),
    )
    .unwrap();
    let assembled = dir.run_with(
        &[
            "prepare",
            "assemble",
            "--state",
            "FL",
            "--county",
            "MultiBulk",
            "--dataset",
            "merged",
            "--inputs",
            "inputs.json",
            "--output",
            "assembled",
            "--offline",
            "--json",
        ],
        &[("ELEPHANT_CLI_CONFIGURATIONS", conf_str.as_str())],
    );
    assert_eq!(assembled.code, 0, "{}\n{}", assembled.stdout, assembled.stderr);
    assert_eq!(seen.lock().unwrap().len(), 3, "assemble must make 0 network requests");

    let rows: Vec<Value> = dir.text("assembled/index.jsonl").lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    assert_eq!(rows.len(), 2);
    let first_zip = dir.path(&format!("assembled/{}", rows[0]["archive"].as_str().unwrap()));
    let first_manifest: Value = serde_json::from_slice(&entries(&first_zip)["captures.json"]).unwrap();
    assert_eq!(first_manifest["captures"][0]["provenance"]["original_content_type"], "application/gzip");
    assert_eq!(first_manifest["captures"][0]["provenance"]["original_request"], expected_gz_req);
    assert_eq!(first_manifest["captures"][1]["provenance"]["original_content_type"], "application/vnd.custom+bin");
    assert_eq!(first_manifest["captures"][1]["provenance"]["original_request"], expected_dbf_req);

    // Collision 1: duplicate name across two download calls (2nd fails BEFORE issuing HTTP request)
    let before = seen.lock().unwrap().len();
    let dup1 = dir.run_with(
        &[
            "prepare",
            "fetch",
            "--state",
            "FL",
            "--county",
            "MultiBulk",
            "--source",
            "dup_download",
            "--input",
            "row.json",
            "--output-zip",
            "dup1.zip",
            "--json",
        ],
        &[("ELEPHANT_CLI_CONFIGURATIONS", conf_str.as_str())],
    );
    assert_eq!(dup1.code, 2, "{}", dup1.stdout);
    assert_eq!(seen.lock().unwrap().len(), before + 1, "duplicate capture name must reject before 2nd HTTP fetch");
    assert!(!dir.path("dup1.zip").exists());

    // Collision 2: duplicate name between capture.save and capture.download
    let before = seen.lock().unwrap().len();
    let dup2 = dir.run_with(
        &[
            "prepare",
            "fetch",
            "--state",
            "FL",
            "--county",
            "MultiBulk",
            "--source",
            "dup_mixed",
            "--input",
            "row.json",
            "--output-zip",
            "dup2.zip",
            "--json",
        ],
        &[("ELEPHANT_CLI_CONFIGURATIONS", conf_str.as_str())],
    );
    assert_eq!(dup2.code, 2, "{}", dup2.stdout);
    assert_eq!(seen.lock().unwrap().len(), before + 1, "save+download collision must reject before download HTTP fetch");

    // Collision 3: duplicate name against existing input ZIP captures.json -> 0 HTTP requests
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
    write_conf_file(
        &conf,
        "states/FL/MultiBulk/sources/bad_name/prepare/handler.js",
        r#"export async function fetch({ input, params, tools }) {
  const name = params.name ?? input.badName;
  const url = input.url ?? input.dbfUrl;
  await tools.capture.download(name, { url });
}
"#,
    );
    std::fs::write(dir.path("prior-params.json"), json!({ "name": "prior-cap" }).to_string()).unwrap();
    let before = seen.lock().unwrap().len();
    let dup_prior = dir.run_with(
        &[
            "prepare",
            "fetch",
            "--state",
            "FL",
            "--county",
            "MultiBulk",
            "--source",
            "bad_name",
            "--input",
            "prior-input.zip",
            "--params",
            "prior-params.json",
            "--output-zip",
            "dup3.zip",
            "--json",
        ],
        &[("ELEPHANT_CLI_CONFIGURATIONS", conf_str.as_str())],
    );
    assert_eq!(dup_prior.code, 2, "{}", dup_prior.stdout);
    assert!(dup_prior.json()["error"].as_str().unwrap().contains("duplicate"), "{}", dup_prior.stdout);
    assert_eq!(seen.lock().unwrap().len(), before, "prior captures.json collision must reject before HTTP fetch");

    // Invalid names -> 0 HTTP requests
    for bad in ["Bad_Name", "../escape", "", "a--b", "a/b"] {
        let before = seen.lock().unwrap().len();
        std::fs::write(dir.path("bad-row.json"), json!({ "badName": bad, "dbfUrl": dbf_url }).to_string()).unwrap();
        let ran = dir.run_with(
            &[
                "prepare",
                "fetch",
                "--state",
                "FL",
                "--county",
                "MultiBulk",
                "--source",
                "bad_name",
                "--input",
                "bad-row.json",
                "--output-zip",
                "bad.zip",
                "--json",
            ],
            &[("ELEPHANT_CLI_CONFIGURATIONS", conf_str.as_str())],
        );
        assert_eq!(ran.code, 2, "expected invalid name \"{bad}\" to fail:\n{}", ran.stdout);
        assert_eq!(seen.lock().unwrap().len(), before, "invalid name \"{bad}\" must not hit HTTP");
    }
}

#[test]
fn bulk_download_rejects_manual_headers_secrets_extra_options_bad_urls_and_redirects() {
    let dir = Scratch::new();
    let conf = dir.path("conf");
    let (base_url, seen) = spawn_raw_http(|req, stream| {
        if let Some(code_str) = req.path.strip_prefix("/redirect/") {
            let code: u16 = code_str.parse().unwrap_or(302);
            let head =
                format!("HTTP/1.1 {code} Found\r\nLocation: /redirect-target\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            let _ = stream.write_all(head.as_bytes());
            return;
        }
        let body = b"ok";
        let head =
            format!("HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
        let _ = stream.write_all(head.as_bytes());
        let _ = stream.write_all(body);
    });

    write_conf_file(
        &conf,
        "states/FL/ContractTest/manifest.yaml",
        "\
version: 1
sources:
  bulk:
    mode: bulk
    host: bulk.example.org
datasets:
  d:
    sources: [bulk]
transforms:
  t:
    dataset: d
publications:
  County: [t]
",
    );
    write_conf_file(
        &conf,
        "states/FL/ContractTest/sources/bulk/prepare/handler.js",
        r#"export async function fetch({ input, tools }) {
  if (input.undefinedHeaders) {
    await tools.capture.download('bad', { url: input.url, headers: undefined });
    return;
  }
  await tools.capture.download('bad', input.spec);
}
"#,
    );
    write_conf_file(&conf, "states/FL/ContractTest/transforms/t/handler.js", "export async function handler() {}\n");

    let conf_str = conf.to_string_lossy().to_string();
    let ok_url = format!("{base_url}/file");
    let sentinel = b"existing-archive-must-stay";
    std::fs::write(dir.path("out.zip"), sentinel).unwrap();

    let bad_inputs = [
        json!({ "spec": { "url": ok_url, "headers": { "Authorization": "Bearer secret" } } }),
        json!({ "undefinedHeaders": true, "url": ok_url }),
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
        let ran = dir.run_with(
            &[
                "prepare",
                "fetch",
                "--state",
                "FL",
                "--county",
                "ContractTest",
                "--source",
                "bulk",
                "--input",
                "row.json",
                "--output-zip",
                "out.zip",
                "--json",
            ],
            &[("ELEPHANT_CLI_CONFIGURATIONS", conf_str.as_str())],
        );
        assert_eq!(ran.code, 2, "case {idx} must fail:\n{}", ran.stdout);
        assert_eq!(std::fs::read(dir.path("out.zip")).unwrap(), sentinel);
    }
    assert_eq!(seen.lock().unwrap().len(), 0, "invalid options/URLs must never hit HTTP");

    // Redirects (301/302/307/308) must never be followed and must preserve out.zip.
    for status in [301, 302, 307, 308] {
        let before = seen.lock().unwrap().len();
        std::fs::write(dir.path("row.json"), json!({ "spec": { "url": format!("{base_url}/redirect/{status}") } }).to_string())
            .unwrap();
        let ran = dir.run_with(
            &[
                "prepare",
                "fetch",
                "--state",
                "FL",
                "--county",
                "ContractTest",
                "--source",
                "bulk",
                "--input",
                "row.json",
                "--output-zip",
                "out.zip",
                "--json",
            ],
            &[("ELEPHANT_CLI_CONFIGURATIONS", conf_str.as_str())],
        );
        assert_eq!(ran.code, 2, "redirect {status} must fail:\n{}", ran.stdout);
        assert!(ran.json()["error"].as_str().unwrap().contains("redirect"), "{}", ran.stdout);
        assert_eq!(seen.lock().unwrap().len(), before + 1, "redirect {status} must not follow Location");
        assert!(!seen.lock().unwrap().iter().any(|r| r.path == "/redirect-target"), "redirect target must never be requested");
        assert_eq!(std::fs::read(dir.path("out.zip")).unwrap(), sentinel);
    }
}

#[test]
fn bulk_download_enforces_429_cooldown_even_if_caught_and_preserves_existing_output() {
    let dir = Scratch::new();
    let conf = dir.path("conf");
    let (base_url, seen) = spawn_raw_http(|req, stream| {
        if req.path == "/rate-seconds" {
            let head = "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 42\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            let _ = stream.write_all(head.as_bytes());
            return;
        }
        if req.path == "/rate-date" {
            let head = "HTTP/1.1 429 Too Many Requests\r\nRetry-After: Wed, 21 Oct 2026 07:28:00 GMT\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            let _ = stream.write_all(head.as_bytes());
            return;
        }
        let body = b"fallback-must-not-run";
        let head =
            format!("HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
        let _ = stream.write_all(head.as_bytes());
        let _ = stream.write_all(body);
    });

    write_conf_file(
        &conf,
        "states/FL/RateTest/manifest.yaml",
        "\
version: 1
sources:
  bulk:
    mode: bulk
    host: bulk.example.org
datasets:
  d:
    sources: [bulk]
transforms:
  t:
    dataset: d
publications:
  County: [t]
",
    );
    write_conf_file(
        &conf,
        "states/FL/RateTest/sources/bulk/prepare/handler.js",
        r#"export async function fetch({ input, tools }) {
  try {
    await tools.capture.download('first', { url: input.first });
  } catch {
    // Even if caught, 429 must latch and prevent further fetches.
  }
  await tools.capture.download('second', { url: input.second });
}
"#,
    );
    write_conf_file(&conf, "states/FL/RateTest/transforms/t/handler.js", "export async function handler() {}\n");

    let conf_str = conf.to_string_lossy().to_string();
    let sentinel = b"existing-zip-before-429";
    std::fs::write(dir.path("out.zip"), sentinel).unwrap();

    // Numeric Retry-After
    std::fs::write(
        dir.path("row.json"),
        json!({ "first": format!("{base_url}/rate-seconds"), "second": format!("{base_url}/fallback") }).to_string(),
    )
    .unwrap();
    let ran = dir.run_with(
        &[
            "prepare",
            "fetch",
            "--state",
            "FL",
            "--county",
            "RateTest",
            "--source",
            "bulk",
            "--input",
            "row.json",
            "--output-zip",
            "out.zip",
            "--json",
        ],
        &[("ELEPHANT_CLI_CONFIGURATIONS", conf_str.as_str())],
    );
    assert_eq!(ran.code, 2, "{}", ran.stdout);
    let report = ran.json();
    assert_eq!(report["error_kind"], "rate_limited");
    assert_eq!(report["http_status"], 429);
    assert_eq!(report["retry_after_seconds"], 42);
    assert_eq!(seen.lock().unwrap().len(), 1, "429 must stop workflow before 2nd download");
    assert_eq!(std::fs::read(dir.path("out.zip")).unwrap(), sentinel);

    // HTTP-date Retry-After
    std::fs::write(
        dir.path("row.json"),
        json!({ "first": format!("{base_url}/rate-date"), "second": format!("{base_url}/fallback") }).to_string(),
    )
    .unwrap();
    let ran = dir.run_with(
        &[
            "prepare",
            "fetch",
            "--state",
            "FL",
            "--county",
            "RateTest",
            "--source",
            "bulk",
            "--input",
            "row.json",
            "--output-zip",
            "out.zip",
            "--json",
        ],
        &[("ELEPHANT_CLI_CONFIGURATIONS", conf_str.as_str())],
    );
    assert_eq!(ran.code, 2, "{}", ran.stdout);
    let report = ran.json();
    assert_eq!(report["error_kind"], "rate_limited");
    assert_eq!(report["http_status"], 429);
    assert_eq!(report["retry_after"], "Wed, 21 Oct 2026 07:28:00 GMT");
    assert_eq!(seen.lock().unwrap().len(), 2, "second run must also stop after 429");
    assert_eq!(std::fs::read(dir.path("out.zip")).unwrap(), sentinel);
}

#[test]
fn bulk_download_enforces_timeout_during_body_streaming_and_preserves_output() {
    let dir = Scratch::new();
    let conf = dir.path("conf");
    let (base_url, _seen) = spawn_raw_http(|_req, stream| {
        let head =
            "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: 1048576\r\nConnection: close\r\n\r\n";
        let _ = stream.write_all(head.as_bytes());
        let _ = stream.write_all(&[b'Z'; 4096]);
        let _ = stream.flush();
        std::thread::sleep(std::time::Duration::from_secs(5));
    });

    write_conf_file(
        &conf,
        "states/FL/SlowTest/manifest.yaml",
        "\
version: 1
sources:
  bulk:
    mode: bulk
    host: bulk.example.org
datasets:
  d:
    sources: [bulk]
transforms:
  t:
    dataset: d
publications:
  County: [t]
",
    );
    write_conf_file(
        &conf,
        "states/FL/SlowTest/sources/bulk/prepare/handler.js",
        r#"export async function fetch({ input, tools }) {
  try {
    await tools.capture.download('slow', { url: input.url });
  } catch {
    // Even if caught, a body-streaming timeout must still fail with timeout.
  }
}
"#,
    );
    write_conf_file(&conf, "states/FL/SlowTest/transforms/t/handler.js", "export async function handler() {}\n");

    let sentinel = b"existing-zip-before-timeout";
    std::fs::write(dir.path("out.zip"), sentinel).unwrap();
    std::fs::write(dir.path("row.json"), json!({ "url": format!("{base_url}/slow") }).to_string()).unwrap();

    let started = std::time::Instant::now();
    let conf_str = conf.to_string_lossy().to_string();
    let ran = dir.run_with(
        &[
            "prepare",
            "fetch",
            "--state",
            "FL",
            "--county",
            "SlowTest",
            "--source",
            "bulk",
            "--input",
            "row.json",
            "--output-zip",
            "out.zip",
            "--timeout-ms",
            "400",
            "--json",
        ],
        &[("ELEPHANT_CLI_CONFIGURATIONS", conf_str.as_str())],
    );
    assert_eq!(ran.code, 2, "{}", ran.stdout);
    assert_eq!(ran.json()["error_kind"], "timeout", "{}", ran.stdout);
    assert!(started.elapsed() < std::time::Duration::from_secs(3), "timeout took too long: {:?}", started.elapsed());
    assert_eq!(std::fs::read(dir.path("out.zip")).unwrap(), sentinel);
}

#[test]
fn bulk_download_rejects_empty_truncated_non_2xx_and_over_limit_without_leaving_bad_evidence() {
    let dir = Scratch::new();
    let conf = dir.path("conf");
    let (base_url, _seen) = spawn_raw_http(|req, stream| match req.path.as_str() {
        "/empty-200" => {
            let _ =
                stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/csv\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        }
        "/no-content-204" => {
            let _ = stream.write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n");
        }
        "/status-404" => {
            let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 9\r\nConnection: close\r\n\r\nnot found");
        }
        "/status-500" => {
            let _ =
                stream.write_all(b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 5\r\nConnection: close\r\n\r\nerror");
        }
        "/truncated-cl" => {
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: 10000\r\nConnection: close\r\n\r\npartial-bytes",
            );
        }
        "/truncated-chunked" => {
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/csv\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n5\r\nhello\r\n",
            );
        }
        "/over-2gib" => {
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: application/zip\r\nContent-Length: 2147483649\r\nConnection: close\r\n\r\n",
            );
        }
        "/good" => {
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 7\r\nConnection: close\r\n\r\ngood-ok",
            );
        }
        _ => {
            let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        }
    });

    write_conf_file(
        &conf,
        "states/FL/ErrorTest/manifest.yaml",
        "\
version: 1
sources:
  bulk:
    mode: bulk
    host: bulk.example.org
  recover:
    mode: bulk
    host: bulk.example.org
datasets:
  d1:
    sources: [bulk]
  d2:
    sources: [recover]
transforms:
  t1:
    dataset: d1
  t2:
    dataset: d2
publications:
  County: [t1]
  Tax: [t2]
",
    );
    write_conf_file(
        &conf,
        "states/FL/ErrorTest/sources/bulk/prepare/handler.js",
        r#"export async function fetch({ input, tools }) {
  await tools.capture.download('bad', { url: input.url });
}
"#,
    );
    write_conf_file(
        &conf,
        "states/FL/ErrorTest/sources/recover/prepare/handler.js",
        r#"export async function fetch({ input, tools }) {
  let failed = false;
  try {
    await tools.capture.download('bad', { url: input.badUrl });
  } catch {
    failed = true;
  }
  if (!failed) throw Error('expected truncated download to fail');
  await tools.capture.download('good', { url: input.goodUrl });
}
"#,
    );
    write_conf_file(&conf, "states/FL/ErrorTest/transforms/t1/handler.js", "export async function handler() {}\n");
    write_conf_file(&conf, "states/FL/ErrorTest/transforms/t2/handler.js", "export async function handler() {}\n");

    let conf_str = conf.to_string_lossy().to_string();
    let sentinel = b"existing-zip-must-remain";
    std::fs::write(dir.path("out.zip"), sentinel).unwrap();

    for path in
        ["/empty-200", "/no-content-204", "/status-404", "/status-500", "/truncated-cl", "/truncated-chunked", "/over-2gib"]
    {
        std::fs::write(dir.path("row.json"), json!({ "url": format!("{base_url}{path}") }).to_string()).unwrap();
        let ran = dir.run_with(
            &[
                "prepare",
                "fetch",
                "--state",
                "FL",
                "--county",
                "ErrorTest",
                "--source",
                "bulk",
                "--input",
                "row.json",
                "--output-zip",
                "out.zip",
                "--json",
            ],
            &[("ELEPHANT_CLI_CONFIGURATIONS", conf_str.as_str())],
        );
        assert_eq!(ran.code, 2, "case {path} must fail:\n{}", ran.stdout);
        assert_eq!(std::fs::read(dir.path("out.zip")).unwrap(), sentinel, "case {path} must preserve out.zip");
    }

    // Caught truncated download followed by a valid download must leave ZERO partial/orphan files in output ZIP.
    std::fs::write(
        dir.path("recover.json"),
        json!({
            "badUrl": format!("{base_url}/truncated-cl"),
            "goodUrl": format!("{base_url}/good")
        })
        .to_string(),
    )
    .unwrap();
    let recovered = dir.run_with(
        &[
            "prepare",
            "fetch",
            "--state",
            "FL",
            "--county",
            "ErrorTest",
            "--source",
            "recover",
            "--input",
            "recover.json",
            "--output-zip",
            "recovered.zip",
            "--json",
        ],
        &[("ELEPHANT_CLI_CONFIGURATIONS", conf_str.as_str())],
    );
    assert_eq!(recovered.code, 0, "{}\n{}", recovered.stdout, recovered.stderr);
    let files = entries(&dir.path("recovered.zip"));
    assert_eq!(
        files.len(),
        3,
        "only captures.json, source_http_request.json, and captures/good.txt expected: {:?}",
        files.keys()
    );
    assert_eq!(files["captures/good.txt"], b"good-ok");
    assert!(!files.keys().any(|k| k.contains("bad")), "no partial/orphan file allowed: {:?}", files.keys());
}
