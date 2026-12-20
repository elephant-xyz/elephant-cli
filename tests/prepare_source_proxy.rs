//! Integration tests for manifest-only `--source-proxy socks5://127.0.0.1:<port>`
//! on `prepare list` and `prepare fetch`.

mod support;

use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::sync::{Arc, Mutex};
use support::{entries, http, write_file, Scratch};

#[derive(Clone, Debug, PartialEq, Eq)]
struct SocksConnect {
    atyp: u8,
    host: String,
    port: u16,
}

struct SocksProxy {
    url: String,
    seen: Arc<Mutex<Vec<SocksConnect>>>,
}

impl SocksProxy {
    fn requests(&self) -> Vec<SocksConnect> {
        self.seen.lock().unwrap().clone()
    }
}

fn read_socks5_connect(client: &mut TcpStream) -> std::io::Result<SocksConnect> {
    let mut head = [0u8; 2];
    client.read_exact(&mut head)?;
    assert_eq!(head[0], 5, "expected SOCKS5 greeting version 5");
    let mut methods = vec![0u8; head[1] as usize];
    client.read_exact(&mut methods)?;
    assert!(methods.contains(&0), "expected NO AUTH (0) method in SOCKS5 greeting: {methods:?}");
    client.write_all(&[5, 0])?;

    let mut req = [0u8; 4];
    client.read_exact(&mut req)?;
    assert_eq!(req[0], 5, "expected SOCKS5 request version 5");
    assert_eq!(req[1], 1, "expected SOCKS5 CONNECT command");
    assert_eq!(req[2], 0, "expected SOCKS5 reserved byte 0");
    let atyp = req[3];
    let host = match atyp {
        1 => {
            let mut ip = [0u8; 4];
            client.read_exact(&mut ip)?;
            std::net::Ipv4Addr::from(ip).to_string()
        }
        3 => {
            let mut len = [0u8; 1];
            client.read_exact(&mut len)?;
            let mut domain = vec![0u8; len[0] as usize];
            client.read_exact(&mut domain)?;
            String::from_utf8(domain).expect("valid ASCII domain in SOCKS5 CONNECT")
        }
        4 => {
            let mut ip = [0u8; 16];
            client.read_exact(&mut ip)?;
            std::net::Ipv6Addr::from(ip).to_string()
        }
        other => panic!("unexpected SOCKS5 ATYP {other}"),
    };
    let mut port_bytes = [0u8; 2];
    client.read_exact(&mut port_bytes)?;
    let port = u16::from_be_bytes(port_bytes);
    Ok(SocksConnect { atyp, host, port })
}

fn start_socks5_forwarder(upstream: SocketAddr) -> SocksProxy {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let record = seen.clone();
    std::thread::spawn(move || {
        for mut client in listener.incoming().flatten() {
            let record = record.clone();
            std::thread::spawn(move || {
                let Ok(connect) = read_socks5_connect(&mut client) else {
                    return;
                };
                record.lock().unwrap().push(connect);
                let Ok(mut target) = TcpStream::connect(upstream) else {
                    let _ = client.write_all(&[5, 5, 0, 1, 0, 0, 0, 0, 0, 0]);
                    return;
                };
                if client.write_all(&[5, 0, 0, 1, 127, 0, 0, 1, 0, 0]).is_err() {
                    return;
                }
                let Ok(mut client_read) = client.try_clone() else {
                    return;
                };
                let Ok(mut target_write) = target.try_clone() else {
                    return;
                };
                let forward = std::thread::spawn(move || {
                    let _ = std::io::copy(&mut client_read, &mut target_write);
                    let _ = target_write.shutdown(std::net::Shutdown::Write);
                });
                let _ = std::io::copy(&mut target, &mut client);
                let _ = client.shutdown(std::net::Shutdown::Write);
                let _ = forward.join();
            });
        }
    });
    SocksProxy { url: format!("socks5://{addr}"), seen }
}

fn server_addr(url: &str) -> SocketAddr {
    url.strip_prefix("http://").unwrap().parse().unwrap()
}

fn write_direct_county(conf: &Path) {
    write_file(
        conf,
        "states/AZ/ProxyTest/manifest.yaml",
        "\
version: 1
sources:
  assessor:
    mode: direct
    host: assessor.county.invalid
datasets:
  parcels:
    sources: [assessor]
transforms:
  property:
    dataset: parcels
publications:
  County: [property]
",
    );
    write_file(
        conf,
        "states/AZ/ProxyTest/sources/assessor/prepare/handler.js",
        r#"export async function fetch({ input, tools }) {
  const response = await tools.http.get(input.url);
  if (response.status !== 200) throw new Error(`HTTP ${response.status}`);
  await tools.capture.save('parcel-detail', response);
}
"#,
    );
    write_file(conf, "states/AZ/ProxyTest/transforms/property/handler.js", "export async function handler() {}\n");
}

#[test]
fn manifest_direct_prepare_fetch_routes_domain_http_through_source_proxy_and_preserves_provenance() {
    let dir = Scratch::new();
    let conf = dir.path("conf");
    write_direct_county(&conf);

    let site = http::serve(|req| {
        if req.path == "/parcel/100?tab=1&tab=2" {
            http::Reply {
                status: 200,
                headers: vec![("Content-Type".into(), "application/json".into())],
                body: br#"{"parcel":"100","via":"socks5"}"#.to_vec(),
            }
        } else {
            http::status(404)
        }
    });
    let proxy = start_socks5_forwarder(server_addr(&site.url));

    let domain_url = "http://assessor.county.invalid:8080/parcel/100?tab=1&tab=2";
    std::fs::write(dir.path("proxied-row.json"), json!({ "request_identifier": "100", "url": domain_url }).to_string()).unwrap();
    let env = [("ELEPHANT_CLI_CONFIGURATIONS", conf.to_str().unwrap())];

    let proxied = dir.run_with(
        &[
            "prepare",
            "fetch",
            "--state",
            "AZ",
            "--county",
            "ProxyTest",
            "--source",
            "assessor",
            "--input",
            "proxied-row.json",
            "--output-zip",
            "proxied.zip",
            "--source-proxy",
            &proxy.url,
            "--json",
        ],
        &env,
    );
    assert_eq!(proxied.code, 0, "{}\n{}", proxied.stdout, proxied.stderr);

    // Proxy-side DNS: ureq must send ATYP=0x03 domain name rather than resolving locally.
    assert_eq!(proxy.requests(), vec![SocksConnect { atyp: 3, host: "assessor.county.invalid".into(), port: 8080 }]);
    let reqs = site.requests();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].path, "/parcel/100?tab=1&tab=2");
    assert_eq!(reqs[0].header("host"), Some("assessor.county.invalid:8080"));

    // Original request provenance is preserved (never rewritten to proxy address).
    let files = entries(&dir.path("proxied.zip"));
    let cap_manifest: Value = serde_json::from_slice(&files["captures.json"]).unwrap();
    let expected_req = json!({
        "method": "GET",
        "url": "http://assessor.county.invalid:8080/parcel/100",
        "multiValueQueryString": { "tab": ["1", "2"] }
    });
    assert_eq!(cap_manifest["sourceUrl"], domain_url);
    assert_eq!(cap_manifest["captures"][0]["request"], expected_req);
    assert_eq!(serde_json::from_slice::<Value>(&files["source_http_request.json"]).unwrap(), expected_req);
    assert_eq!(files["captures/parcel-detail.json"], br#"{"parcel":"100","via":"socks5"}"#);

    // Without --source-proxy, direct requests work normally and never touch the proxy.
    let direct_url = format!("{}/parcel/100?tab=1&tab=2", site.url);
    std::fs::write(dir.path("direct-row.json"), json!({ "request_identifier": "100-direct", "url": direct_url }).to_string())
        .unwrap();
    let direct = dir.run_with(
        &[
            "prepare",
            "fetch",
            "--state",
            "AZ",
            "--county",
            "ProxyTest",
            "--source",
            "assessor",
            "--input",
            "direct-row.json",
            "--output-zip",
            "direct.zip",
            "--json",
        ],
        &env,
    );
    assert_eq!(direct.code, 0, "{}\n{}", direct.stdout, direct.stderr);
    assert_eq!(proxy.requests().len(), 1, "direct run without --source-proxy must not touch the proxy");
    assert_eq!(site.requests().len(), 2);
}

#[test]
fn rejects_malformed_source_proxy_without_echoing_value_or_touching_network() {
    let dir = Scratch::new();
    let conf = dir.path("conf");
    write_direct_county(&conf);
    std::fs::write(dir.path("row.json"), json!({ "url": "http://assessor.county.invalid/p" }).to_string()).unwrap();

    let github = http::serve(|_| http::status(500));
    let home = dir.path("home");
    let cases = [
        ("", None),
        ("socks5://127.0.0.1:", None),
        ("socks5://127.0.0.1:0", Some(":0")),
        ("socks5://127.0.0.1:01080", Some("01080")),
        ("socks5://127.0.0.1:+1080", Some("+1080")),
        ("socks5://127.0.0.1:-1", Some("-1")),
        ("socks5://127.0.0.1:65536", Some("65536")),
        ("socks5://127.0.0.1:1080/", Some("1080/")),
        ("socks5://127.0.0.1:1080/secretpath", Some("secretpath")),
        ("socks5://127.0.0.1:1080?token=xyz", Some("token=xyz")),
        ("socks5://127.0.0.1:1080#frag123", Some("frag123")),
        ("socks5://127.0.0.1:1080 ", Some("1080")),
        (" socks5://127.0.0.1:1080", Some("1080")),
        ("SOCKS5://127.0.0.1:1080", Some("SOCKS5://")),
        ("socks5h://127.0.0.1:1080", Some("socks5h://")),
        ("http://127.0.0.1:1080", Some("http://127.0.0.1:1080")),
        ("socks5://localhost:1080", Some("localhost")),
        ("socks5://[::1]:1080", Some("[::1]")),
        ("socks5://0.0.0.0:1080", Some("0.0.0.0")),
        ("socks5://127.0.0.2:1080", Some("127.0.0.2")),
        ("socks5://remote.example.org:1080", Some("remote.example.org")),
        ("socks5://alice:SUPER_SECRET_99@127.0.0.1:1080", Some("SUPER_SECRET_99")),
        ("socks5://127.0.0.1:1080@evil.example:1080", Some("evil.example")),
    ];

    let online_env = [
        ("HOME", home.to_str().unwrap()),
        ("ELEPHANT_CLI_CONFIGURATIONS", ""),
        ("ELEPHANT_OFFLINE", "0"),
        ("ELEPHANT_GITHUB_URL", github.url.as_str()),
    ];

    let mut expected_stderr: Option<String> = None;
    let mut expected_error: Option<String> = None;

    for (raw, forbidden) in cases {
        let ran = dir.run_with(
            &[
                "prepare",
                "fetch",
                "--state",
                "AZ",
                "--county",
                "ProxyTest",
                "--source",
                "assessor",
                "--input",
                "row.json",
                "--output-zip",
                "out.zip",
                "--source-proxy",
                raw,
                "--json",
            ],
            &online_env,
        );
        assert_eq!(ran.code, 2, "expected exit 2 for malformed --source-proxy {raw:?}:\n{}\n{}", ran.stdout, ran.stderr);
        if let Some(needle) = forbidden {
            assert!(!ran.stderr.contains(needle), "stderr leaked malformed value {needle:?}: {}", ran.stderr);
            assert!(!ran.stdout.contains(needle), "stdout leaked malformed value {needle:?}: {}", ran.stdout);
        }
        let error = ran.json()["error"].as_str().unwrap().to_owned();
        assert!(error.contains("--source-proxy"), "{}", ran.stdout);
        match (&expected_stderr, &expected_error) {
            (None, None) => {
                expected_stderr = Some(ran.stderr.clone());
                expected_error = Some(error);
            }
            (Some(want_stderr), Some(want_error)) => {
                assert_eq!(&ran.stderr, want_stderr, "error output must be static and never vary with malformed value {raw:?}");
                assert_eq!(&error, want_error, "JSON error must be static and never vary with malformed value {raw:?}");
            }
            _ => unreachable!(),
        }
        assert!(!dir.path("out.zip").exists());
    }

    #[cfg(unix)]
    {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        let bad = OsStr::from_bytes(b"socks5://127.0.0.1:1080\xffSECRET_NONUTF8");
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_elephant-cli"))
            .args([
                "prepare",
                "fetch",
                "--state",
                "AZ",
                "--county",
                "ProxyTest",
                "--source",
                "assessor",
                "--input",
                "row.json",
                "--output-zip",
                "out.zip",
                "--json",
                "--source-proxy",
            ])
            .arg(bad)
            .current_dir(&dir.0)
            .env("HOME", &home)
            .env("ELEPHANT_CLI_CONFIGURATIONS", "")
            .env("ELEPHANT_OFFLINE", "0")
            .env("ELEPHANT_GITHUB_URL", &github.url)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2));
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(!stderr.contains("SECRET_NONUTF8"), "stderr leaked non-utf8 value: {stderr}");
        assert!(!stdout.contains("SECRET_NONUTF8"), "stdout leaked non-utf8 value: {stdout}");
    }

    assert!(
        github.requests().is_empty(),
        "malformed --source-proxy must fail before any config/network request, got {:?}",
        github.requests()
    );
}

#[test]
fn rejects_source_proxy_on_legacy_prepare_zip_plan_assemble_and_browser_attachments() {
    let dir = Scratch::new();
    let conf = dir.path("conf");
    write_direct_county(&conf);
    let legacy_js = r#"export async function list({ tools }) {
  await tools.http.get('http://127.0.0.1:1/never');
  return [];
}
export async function fetch({ input, tools }) {
  const res = await tools.http.get(input.url);
  await tools.capture.save('page', res);
}
"#;
    write_file(&conf, "states/FL/LegacyCounty/County/legacy.example.org/prepare/handler.js", legacy_js);
    support::zip_of(&[("handler.js", legacy_js)], &dir.path("flow.zip"));

    let site = http::serve(|_| http::ok("should-not-be-called"));
    let proxy = start_socks5_forwarder(server_addr(&site.url));
    std::fs::write(dir.path("row.json"), json!({ "url": format!("{}/never", site.url) }).to_string()).unwrap();
    support::zip_of(
        &[("source_http_request.json", &json!({ "method": "GET", "url": format!("{}/never", site.url) }).to_string())],
        &dir.path("request.zip"),
    );
    std::fs::write(dir.path("inputs.json"), r#"{"version":1,"inputs":[]}"#).unwrap();
    let env = [("ELEPHANT_CLI_CONFIGURATIONS", conf.to_str().unwrap())];

    let rejected: Vec<Vec<&str>> = vec![
        // Legacy prepare <zip>
        vec!["prepare", "request.zip", "--output-zip", "out.zip", "--source-proxy", &proxy.url, "--json"],
        // prepare --plan
        vec![
            "prepare",
            "--plan",
            "--state",
            "AZ",
            "--county",
            "ProxyTest",
            "--data-group",
            "County",
            "--source-proxy",
            &proxy.url,
            "--json",
        ],
        // prepare assemble
        vec![
            "prepare",
            "assemble",
            "--state",
            "AZ",
            "--county",
            "ProxyTest",
            "--dataset",
            "parcels",
            "--inputs",
            "inputs.json",
            "--output",
            "assembled",
            "--source-proxy",
            &proxy.url,
            "--json",
        ],
        // prepare-zip fetch & list
        vec![
            "prepare",
            "fetch",
            "--prepare-zip",
            "flow.zip",
            "--input",
            "row.json",
            "--output-zip",
            "out.zip",
            "--source-proxy",
            &proxy.url,
            "--json",
        ],
        vec![
            "prepare",
            "list",
            "--prepare-zip",
            "flow.zip",
            "--from",
            "2026-01-01",
            "--to",
            "2026-01-02",
            "--output-jsonl",
            "rows.jsonl",
            "--source-proxy",
            &proxy.url,
            "--json",
        ],
        // Legacy 4-flag fetch & list
        vec![
            "prepare",
            "fetch",
            "--state",
            "FL",
            "--county",
            "LegacyCounty",
            "--data-group",
            "County",
            "--source",
            "legacy.example.org",
            "--input",
            "row.json",
            "--output-zip",
            "out.zip",
            "--source-proxy",
            &proxy.url,
            "--json",
        ],
        vec![
            "prepare",
            "list",
            "--state",
            "FL",
            "--county",
            "LegacyCounty",
            "--data-group",
            "County",
            "--source",
            "legacy.example.org",
            "--from",
            "2026-01-01",
            "--to",
            "2026-01-02",
            "--output-jsonl",
            "rows.jsonl",
            "--source-proxy",
            &proxy.url,
            "--json",
        ],
        // Browser attachments: CDP, BiDi, target-id
        vec![
            "prepare",
            "fetch",
            "--state",
            "AZ",
            "--county",
            "ProxyTest",
            "--source",
            "assessor",
            "--input",
            "row.json",
            "--output-zip",
            "out.zip",
            "--cdp-url",
            "ws://127.0.0.1:9222/devtools/browser/1",
            "--source-proxy",
            &proxy.url,
            "--json",
        ],
        vec![
            "prepare",
            "list",
            "--state",
            "AZ",
            "--county",
            "ProxyTest",
            "--source",
            "assessor",
            "--from",
            "2026-01-01",
            "--to",
            "2026-01-02",
            "--output-jsonl",
            "rows.jsonl",
            "--cdp-url",
            "ws://127.0.0.1:9222/devtools/browser/1",
            "--source-proxy",
            &proxy.url,
            "--json",
        ],
        vec![
            "prepare",
            "fetch",
            "--state",
            "AZ",
            "--county",
            "ProxyTest",
            "--source",
            "assessor",
            "--input",
            "row.json",
            "--output-zip",
            "out.zip",
            "--bidi-url",
            "ws://127.0.0.1:9222/session",
            "--source-proxy",
            &proxy.url,
            "--json",
        ],
        vec![
            "prepare",
            "fetch",
            "--state",
            "AZ",
            "--county",
            "ProxyTest",
            "--source",
            "assessor",
            "--input",
            "row.json",
            "--output-zip",
            "out.zip",
            "--cdp-url",
            "ws://127.0.0.1:9222/devtools/browser/1",
            "--target-id",
            "tab-1",
            "--source-proxy",
            &proxy.url,
            "--json",
        ],
        // prepare list on a direct-mode manifest source
        vec![
            "prepare",
            "list",
            "--state",
            "AZ",
            "--county",
            "ProxyTest",
            "--source",
            "assessor",
            "--from",
            "2026-01-01",
            "--to",
            "2026-01-02",
            "--output-jsonl",
            "rows.jsonl",
            "--source-proxy",
            &proxy.url,
            "--json",
        ],
        // Conflict with secret-bearing malformed value must still not leak the value
        vec![
            "prepare",
            "fetch",
            "--prepare-zip",
            "flow.zip",
            "--input",
            "row.json",
            "--output-zip",
            "out.zip",
            "--source-proxy",
            "socks5://u:CONFLICT_SECRET@127.0.0.1:1080",
            "--json",
        ],
    ];

    for argv in rejected {
        let ran = dir.run_with(&argv, &env);
        assert_eq!(ran.code, 2, "expected exit 2 for {argv:?}:\n{}\n{}", ran.stdout, ran.stderr);
        assert!(!ran.stderr.contains("CONFLICT_SECRET"), "stderr leaked value: {}", ran.stderr);
        assert!(!ran.stdout.contains("CONFLICT_SECRET"), "stdout leaked value: {}", ran.stdout);
        assert!(!dir.path("out.zip").exists(), "must not write out.zip for {argv:?}");
        assert!(!dir.path("rows.jsonl").exists(), "must not write rows.jsonl for {argv:?}");
    }

    assert!(site.requests().is_empty(), "rejected runs must not contact target server");
    assert!(proxy.requests().is_empty(), "rejected runs must not contact SOCKS5 proxy");
}

fn write_multi_mode_county(conf: &Path) {
    write_file(
        conf,
        "states/FL/ProxyModes/manifest.yaml",
        "\
version: 1
sources:
  list_src:
    mode: list
    host: permits.county.invalid
  bulk_src:
    mode: bulk
    host: bulk.county.invalid
datasets:
  d_list:
    sources: [list_src]
  d_bulk:
    sources: [bulk_src]
transforms:
  t_list:
    dataset: d_list
  t_bulk:
    dataset: d_bulk
publications:
  County: [t_list]
  Tax: [t_bulk]
",
    );
    write_file(
        conf,
        "states/FL/ProxyModes/sources/list_src/prepare/handler.js",
        r#"export async function list({ from, to, params, tools }) {
  const res = await tools.http.get(`${params.baseUrl}/list?from=${from}&to=${to}`);
  if (res.status !== 200) throw new Error(`HTTP ${res.status}`);
  return res.json();
}
export async function fetch({ input, tools }) {
  const res = input.method === 'POST'
    ? await tools.http.request({ url: input.url, method: 'POST', json: input.payload })
    : await tools.http.get(input.url);
  if (input.fallbackUrl) {
    try { await tools.http.get(input.fallbackUrl); } catch {}
  }
  if (res.status !== 200) throw new Error(`HTTP ${res.status}`);
  await tools.capture.save('record-detail', res);
}
"#,
    );
    write_file(
        conf,
        "states/FL/ProxyModes/sources/bulk_src/prepare/handler.js",
        r#"export async function fetch({ input, tools }) {
  if (input.droppedUrl) {
    let failed = false;
    try { await tools.capture.download('dropped-part', { url: input.droppedUrl }); } catch { failed = true; }
    if (!failed) throw new Error('expected dropped download to fail');
  }
  if (input.rateLimitUrl) {
    try { await tools.capture.download('limited', { url: input.rateLimitUrl }); } catch {}
    if (input.afterLimitUrl) {
      await tools.capture.download('after-limit', { url: input.afterLimitUrl });
    }
    return;
  }
  await tools.capture.download('bulk-roll', { url: input.url });
}
"#,
    );
    for t in ["t_list", "t_bulk"] {
        write_file(conf, &format!("states/FL/ProxyModes/transforms/{t}/handler.js"), "export async function handler() {}\n");
    }
}

#[test]
fn manifest_list_and_bulk_fetch_route_http_and_streaming_downloads_through_source_proxy() {
    let dir = Scratch::new();
    let conf = dir.path("conf");
    write_multi_mode_county(&conf);

    let site = http::serve(|req| match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/list?from=2026-01-01&to=2026-01-31") => http::Reply {
            status: 200,
            headers: vec![("Content-Type".into(), "application/json".into())],
            body: br#"[{"request_identifier":"P-1","id":"P-1"}]"#.to_vec(),
        },
        ("POST", "/detail") => http::Reply {
            status: 200,
            headers: vec![("Content-Type".into(), "application/json".into())],
            body: format!(r#"{{"echo":{}}}"#, String::from_utf8_lossy(&req.body)).into_bytes(),
        },
        ("GET", "/roll.csv?year=2026") => http::Reply {
            status: 200,
            headers: vec![("Content-Type".into(), "text/csv; charset=utf-8".into())],
            body: b"parcel,owner\nP-1,Alice\n".to_vec(),
        },
        _ => http::status(404),
    });
    let proxy = start_socks5_forwarder(server_addr(&site.url));
    let env = [("ELEPHANT_CLI_CONFIGURATIONS", conf.to_str().unwrap())];

    // 1. prepare list (list mode) over SOCKS5 with domain routing
    std::fs::write(dir.path("params.json"), json!({ "baseUrl": "http://permits.county.invalid:8081" }).to_string()).unwrap();
    let listed = dir.run_with(
        &[
            "prepare",
            "list",
            "--state",
            "FL",
            "--county",
            "ProxyModes",
            "--source",
            "list_src",
            "--from",
            "2026-01-01",
            "--to",
            "2026-01-31",
            "--params",
            "params.json",
            "--output-jsonl",
            "rows.jsonl",
            "--source-proxy",
            &proxy.url,
            "--json",
        ],
        &env,
    );
    assert_eq!(listed.code, 0, "{}\n{}", listed.stdout, listed.stderr);
    assert_eq!(listed.json()["count"], json!(1));
    assert_eq!(
        serde_json::from_str::<Value>(dir.text("rows.jsonl").trim()).unwrap(),
        json!({ "request_identifier": "P-1", "id": "P-1" })
    );

    // 2. prepare fetch (list mode, POST via tools.http.request) over SOCKS5
    std::fs::write(
        dir.path("list-row.json"),
        json!({
            "request_identifier": "P-1",
            "method": "POST",
            "url": "http://permits.county.invalid:8081/detail",
            "payload": { "id": "P-1" }
        })
        .to_string(),
    )
    .unwrap();
    let list_fetched = dir.run_with(
        &[
            "prepare",
            "fetch",
            "--state",
            "FL",
            "--county",
            "ProxyModes",
            "--source",
            "list_src",
            "--input",
            "list-row.json",
            "--output-zip",
            "list-fetched.zip",
            "--source-proxy",
            &proxy.url,
            "--json",
        ],
        &env,
    );
    assert_eq!(list_fetched.code, 0, "{}\n{}", list_fetched.stdout, list_fetched.stderr);
    let list_files = entries(&dir.path("list-fetched.zip"));
    assert_eq!(list_files["captures/record-detail.json"], br#"{"echo":{"id":"P-1"}}"#);
    let list_req: Value = serde_json::from_slice(&list_files["source_http_request.json"]).unwrap();
    assert_eq!(list_req["url"], "http://permits.county.invalid:8081/detail");
    assert_eq!(list_req["method"], "POST");
    assert_eq!(list_req["json"], json!({ "id": "P-1" }));

    // 3. prepare fetch (bulk mode, streaming tools.capture.download) over SOCKS5
    let bulk_url = "http://bulk.county.invalid:8082/roll.csv?year=2026";
    std::fs::write(dir.path("bulk-row.json"), json!({ "request_identifier": "roll-2026", "url": bulk_url }).to_string()).unwrap();
    let bulk_fetched = dir.run_with(
        &[
            "prepare",
            "fetch",
            "--state",
            "FL",
            "--county",
            "ProxyModes",
            "--source",
            "bulk_src",
            "--input",
            "bulk-row.json",
            "--output-zip",
            "bulk-fetched.zip",
            "--source-proxy",
            &proxy.url,
            "--json",
        ],
        &env,
    );
    assert_eq!(bulk_fetched.code, 0, "{}\n{}", bulk_fetched.stdout, bulk_fetched.stderr);
    let bulk_files = entries(&dir.path("bulk-fetched.zip"));
    assert_eq!(bulk_files["captures/bulk-roll.csv"], b"parcel,owner\nP-1,Alice\n");
    let bulk_manifest: Value = serde_json::from_slice(&bulk_files["captures.json"]).unwrap();
    assert_eq!(bulk_manifest["sourceUrl"], bulk_url);
    assert_eq!(bulk_manifest["captures"][0]["content_type"], "text/csv");
    assert_eq!(
        bulk_manifest["captures"][0]["request"],
        json!({
            "method": "GET",
            "url": "http://bulk.county.invalid:8082/roll.csv",
            "multiValueQueryString": { "year": ["2026"] }
        })
    );

    // Every single call used SOCKS5h proxy-side DNS (ATYP=3).
    assert_eq!(
        proxy.requests(),
        vec![
            SocksConnect { atyp: 3, host: "permits.county.invalid".into(), port: 8081 },
            SocksConnect { atyp: 3, host: "permits.county.invalid".into(), port: 8081 },
            SocksConnect { atyp: 3, host: "bulk.county.invalid".into(), port: 8082 },
        ]
    );
}

#[test]
fn source_proxy_routes_https_tls_inside_socks5h_tunnel_for_http_and_bulk_download() {
    let dir = Scratch::new();
    let conf = dir.path("conf");
    write_multi_mode_county(&conf);

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let proxy_url = format!("socks5://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::<(SocksConnect, Vec<u8>)>::new()));
    let record = seen.clone();
    std::thread::spawn(move || {
        for mut client in listener.incoming().flatten() {
            let record = record.clone();
            std::thread::spawn(move || {
                let Ok(connect) = read_socks5_connect(&mut client) else {
                    return;
                };
                if client.write_all(&[5, 0, 0, 1, 127, 0, 0, 1, 0, 0]).is_err() {
                    return;
                }
                let mut buf = [0u8; 512];
                let n = client.read(&mut buf).unwrap_or(0);
                record.lock().unwrap().push((connect, buf[..n].to_vec()));
            });
        }
    });

    let env = [("ELEPHANT_CLI_CONFIGURATIONS", conf.to_str().unwrap())];
    for (source, host, port) in
        [("list_src", "tls-http.county.invalid", 8443u16), ("bulk_src", "tls-bulk.county.invalid", 9443u16)]
    {
        std::fs::write(dir.path("tls-row.json"), json!({ "url": format!("https://{host}:{port}/doc") }).to_string()).unwrap();
        let ran = dir.run_with(
            &[
                "prepare",
                "fetch",
                "--state",
                "FL",
                "--county",
                "ProxyModes",
                "--source",
                source,
                "--input",
                "tls-row.json",
                "--output-zip",
                "tls.zip",
                "--source-proxy",
                &proxy_url,
                "--json",
            ],
            &env,
        );
        assert_eq!(ran.code, 2, "closed TLS peer must fail closed:\n{}\n{}", ran.stdout, ran.stderr);
        assert!(!dir.path("tls.zip").exists());
    }

    let captured = seen.lock().unwrap().clone();
    assert_eq!(captured.len(), 2);
    for ((connect, hello), (want_host, want_port)) in
        captured.iter().zip([("tls-http.county.invalid", 8443u16), ("tls-bulk.county.invalid", 9443u16)])
    {
        assert_eq!(*connect, SocksConnect { atyp: 3, host: want_host.into(), port: want_port });
        assert!(hello.len() > 5 && hello[0] == 0x16 && hello[1] == 0x03, "expected TLS ClientHello inside SOCKS5 tunnel");
        assert!(
            hello.windows(want_host.len()).any(|w| w == want_host.as_bytes()),
            "expected SNI {want_host} inside TLS ClientHello"
        );
    }
}

#[test]
fn source_proxy_preserves_429_latching_and_cleans_up_partial_bulk_downloads() {
    let dir = Scratch::new();
    let conf = dir.path("conf");
    write_multi_mode_county(&conf);

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let upstream = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        use std::io::{BufRead, BufReader};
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
                "/rate-limit" => {
                    "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 37\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                }
                "/truncated" => {
                    "HTTP/1.1 200 OK\r\nContent-Type: text/csv\r\nContent-Length: 10000\r\nConnection: close\r\n\r\npartial-bytes"
                }
                "/good" => {
                    "HTTP/1.1 200 OK\r\nContent-Type: text/csv\r\nContent-Length: 9\r\nConnection: close\r\n\r\ncol\nval\n\n"
                }
                _ => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            };
            let _ = stream.write_all(reply.as_bytes());
        }
    });
    let proxy = start_socks5_forwarder(upstream);
    let env = [("ELEPHANT_CLI_CONFIGURATIONS", conf.to_str().unwrap())];
    let sentinel = b"existing-zip-preserved";
    std::fs::write(dir.path("out.zip"), sentinel).unwrap();

    // 429 through SOCKS5 latches for tools.http.*
    std::fs::write(
        dir.path("http-429.json"),
        json!({
            "url": "http://permits.county.invalid:8081/rate-limit",
            "fallbackUrl": "http://permits.county.invalid:8081/good"
        })
        .to_string(),
    )
    .unwrap();
    let ran = dir.run_with(
        &[
            "prepare",
            "fetch",
            "--state",
            "FL",
            "--county",
            "ProxyModes",
            "--source",
            "list_src",
            "--input",
            "http-429.json",
            "--output-zip",
            "out.zip",
            "--source-proxy",
            &proxy.url,
            "--json",
        ],
        &env,
    );
    assert_eq!(ran.code, 2, "{}\n{}", ran.stdout, ran.stderr);
    assert_eq!(ran.json()["error_kind"], "rate_limited");
    assert_eq!(ran.json()["http_status"], 429);
    assert_eq!(ran.json()["retry_after_seconds"], 37);
    assert_eq!(proxy.requests().len(), 1, "429 must latch and prevent fallback request");
    assert_eq!(std::fs::read(dir.path("out.zip")).unwrap(), sentinel);

    // 429 through SOCKS5 latches for tools.capture.download
    std::fs::write(
        dir.path("bulk-429.json"),
        json!({
            "rateLimitUrl": "http://bulk.county.invalid:8082/rate-limit",
            "afterLimitUrl": "http://bulk.county.invalid:8082/good"
        })
        .to_string(),
    )
    .unwrap();
    let ran = dir.run_with(
        &[
            "prepare",
            "fetch",
            "--state",
            "FL",
            "--county",
            "ProxyModes",
            "--source",
            "bulk_src",
            "--input",
            "bulk-429.json",
            "--output-zip",
            "out.zip",
            "--source-proxy",
            &proxy.url,
            "--json",
        ],
        &env,
    );
    assert_eq!(ran.code, 2, "{}\n{}", ran.stdout, ran.stderr);
    assert_eq!(ran.json()["error_kind"], "rate_limited");
    assert_eq!(ran.json()["http_status"], 429);
    assert_eq!(ran.json()["retry_after_seconds"], 37);
    assert_eq!(proxy.requests().len(), 2, "bulk 429 must latch and prevent follow-up download");
    assert_eq!(std::fs::read(dir.path("out.zip")).unwrap(), sentinel);

    // Dropped/truncated stream through SOCKS5 leaves zero orphan partial files
    std::fs::write(
        dir.path("bulk-recover.json"),
        json!({
            "droppedUrl": "http://bulk.county.invalid:8082/truncated",
            "url": "http://bulk.county.invalid:8082/good"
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
            "ProxyModes",
            "--source",
            "bulk_src",
            "--input",
            "bulk-recover.json",
            "--output-zip",
            "recovered.zip",
            "--source-proxy",
            &proxy.url,
            "--json",
        ],
        &env,
    );
    assert_eq!(recovered.code, 0, "{}\n{}", recovered.stdout, recovered.stderr);
    let files = entries(&dir.path("recovered.zip"));
    assert_eq!(files.len(), 3, "no orphan partial files allowed: {:?}", files.keys());
    assert!(files.contains_key("captures/bulk-roll.csv"));
    assert!(!files.keys().any(|k| k.contains("dropped")), "orphan partial file leaked: {:?}", files.keys());
}

fn closed_loopback_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    port
}

#[test]
fn unavailable_source_proxy_fails_closed_with_no_direct_fallback_or_no_proxy_bypass() {
    let dir = Scratch::new();
    let conf = dir.path("conf");
    write_direct_county(&conf);
    write_multi_mode_county(&conf);

    // Directly reachable loopback HTTP server that must NEVER receive a request when the tunnel is down.
    let direct_target = http::serve(|_| http::ok("direct-bypass-must-not-happen"));
    let dead_proxy_url = format!("socks5://127.0.0.1:{}", closed_loopback_port());

    // Also test a live SOCKS5 proxy that rejects CONNECT with RFC 1928 reply 0x05 (connection refused).
    let reject_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let reject_proxy_url = format!("socks5://{}", reject_listener.local_addr().unwrap());
    let reject_seen = Arc::new(Mutex::new(Vec::<SocksConnect>::new()));
    let reject_record = reject_seen.clone();
    std::thread::spawn(move || {
        for mut client in reject_listener.incoming().flatten() {
            let reject_record = reject_record.clone();
            std::thread::spawn(move || {
                let Ok(connect) = read_socks5_connect(&mut client) else {
                    return;
                };
                reject_record.lock().unwrap().push(connect);
                let _ = client.write_all(&[5, 5, 0, 1, 0, 0, 0, 0, 0, 0]);
            });
        }
    });

    let sentinel = b"existing-zip-before-outage";
    std::fs::write(dir.path("out.zip"), sentinel).unwrap();
    std::fs::write(dir.path("direct-target.json"), json!({ "url": format!("{}/parcel/1", direct_target.url) }).to_string())
        .unwrap();

    // Set aggressive NO_PROXY and ambient proxy env vars to prove none of them bypass --source-proxy.
    let env = [
        ("ELEPHANT_CLI_CONFIGURATIONS", conf.to_str().unwrap()),
        ("NO_PROXY", "*,127.0.0.1,localhost"),
        ("no_proxy", "*,127.0.0.1,localhost"),
        ("HTTP_PROXY", direct_target.url.as_str()),
        ("HTTPS_PROXY", direct_target.url.as_str()),
        ("ALL_PROXY", direct_target.url.as_str()),
    ];

    for (state, county, source, proxy_url) in [
        ("AZ", "ProxyTest", "assessor", dead_proxy_url.as_str()),
        ("FL", "ProxyModes", "bulk_src", dead_proxy_url.as_str()),
        ("AZ", "ProxyTest", "assessor", reject_proxy_url.as_str()),
        ("FL", "ProxyModes", "bulk_src", reject_proxy_url.as_str()),
    ] {
        let ran = dir.run_with(
            &[
                "prepare",
                "fetch",
                "--state",
                state,
                "--county",
                county,
                "--source",
                source,
                "--input",
                "direct-target.json",
                "--output-zip",
                "out.zip",
                "--source-proxy",
                proxy_url,
                "--json",
            ],
            &env,
        );
        assert_eq!(ran.code, 2, "must fail closed for {source} via {proxy_url}:\n{}\n{}", ran.stdout, ran.stderr);
        assert_eq!(std::fs::read(dir.path("out.zip")).unwrap(), sentinel);
    }

    assert!(
        direct_target.requests().is_empty(),
        "must never fall back directly to reachable target, got {:?}",
        direct_target.requests()
    );
    assert_eq!(reject_seen.lock().unwrap().len(), 2, "rejecting proxy must have handled both requests");
}

#[test]
fn source_proxy_applies_only_to_acquisition_and_keeps_config_retrieval_and_ambient_env_isolated() {
    let dir = Scratch::new();
    let conf = dir.path("conf");
    write_direct_county(&conf);

    let github = support::mock_github(support::FIRST, conf.clone());
    let site = http::serve(|req| {
        if req.path == "/parcel/77" {
            http::Reply {
                status: 200,
                headers: vec![("Content-Type".into(), "application/json".into())],
                body: br#"{"parcel":"77"}"#.to_vec(),
            }
        } else {
            http::status(404)
        }
    });
    let proxy = start_socks5_forwarder(server_addr(&site.url));
    let home = dir.path("home");
    let dead_ambient_proxy = format!("http://127.0.0.1:{}", closed_loopback_port());

    std::fs::write(
        dir.path("row.json"),
        json!({ "request_identifier": "77", "url": "http://assessor.county.invalid:8080/parcel/77" }).to_string(),
    )
    .unwrap();

    // Online cli-configurations fetch from mock GitHub (direct, not via --source-proxy) +
    // acquisition over --source-proxy (ignoring NO_PROXY=*).
    let ran = dir.run_with(
        &[
            "prepare",
            "fetch",
            "--state",
            "AZ",
            "--county",
            "ProxyTest",
            "--source",
            "assessor",
            "--input",
            "row.json",
            "--output-zip",
            "isolated.zip",
            "--source-proxy",
            &proxy.url,
            "--json",
        ],
        &[
            ("HOME", home.to_str().unwrap()),
            ("ELEPHANT_CLI_CONFIGURATIONS", ""),
            ("ELEPHANT_CLI_CONFIGURATIONS_REF", support::FIRST),
            ("ELEPHANT_OFFLINE", "0"),
            ("ELEPHANT_GITHUB_URL", github.url.as_str()),
            ("NO_PROXY", "*"),
        ],
    );
    assert_eq!(ran.code, 0, "{}\n{}", ran.stdout, ran.stderr);
    assert_eq!(ran.json()["script"]["commit"], json!(support::FIRST));
    assert!(
        github.requests().iter().any(|r| r.path.contains("/tar.gz/")),
        "expected direct GitHub config retrieval, got {:?}",
        github.requests()
    );
    assert_eq!(
        proxy.requests(),
        vec![SocksConnect { atyp: 3, host: "assessor.county.invalid".into(), port: 8080 }],
        "SOCKS5 proxy must see ONLY acquisition traffic, never GitHub config retrieval"
    );

    // Even when ambient HTTP_PROXY/HTTPS_PROXY/ALL_PROXY point to a dead port, explicit --source-proxy overrides them
    // for acquisition while local cached config still works.
    let ran_override = dir.run_with(
        &[
            "prepare",
            "fetch",
            "--state",
            "AZ",
            "--county",
            "ProxyTest",
            "--source",
            "assessor",
            "--input",
            "row.json",
            "--output-zip",
            "override.zip",
            "--source-proxy",
            &proxy.url,
            "--json",
        ],
        &[
            ("ELEPHANT_CLI_CONFIGURATIONS", conf.to_str().unwrap()),
            ("HTTP_PROXY", dead_ambient_proxy.as_str()),
            ("HTTPS_PROXY", dead_ambient_proxy.as_str()),
            ("ALL_PROXY", dead_ambient_proxy.as_str()),
            ("NO_PROXY", "*"),
        ],
    );
    assert_eq!(ran_override.code, 0, "{}\n{}", ran_override.stdout, ran_override.stderr);
    assert_eq!(proxy.requests().len(), 2);
}

#[test]
fn source_proxy_enforces_workflow_deadline_during_handshake_and_streaming_body() {
    let dir = Scratch::new();
    let conf = dir.path("conf");
    write_direct_county(&conf);
    write_multi_mode_county(&conf);
    let env = [("ELEPHANT_CLI_CONFIGURATIONS", conf.to_str().unwrap())];
    let sentinel = b"existing-zip-before-timeout";
    std::fs::write(dir.path("out.zip"), sentinel).unwrap();

    // 1. Proxy accepts TCP and stalls during SOCKS5 handshake.
    let stall_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let stall_proxy_url = format!("socks5://{}", stall_listener.local_addr().unwrap());
    std::thread::spawn(move || {
        let mut held = Vec::new();
        for stream in stall_listener.incoming().flatten() {
            held.push(stream);
            std::thread::sleep(std::time::Duration::from_secs(5));
        }
    });

    std::fs::write(dir.path("stall-row.json"), json!({ "url": "http://assessor.county.invalid:8080/stall" }).to_string())
        .unwrap();
    let started = std::time::Instant::now();
    let stalled = dir.run_with(
        &[
            "prepare",
            "fetch",
            "--state",
            "AZ",
            "--county",
            "ProxyTest",
            "--source",
            "assessor",
            "--input",
            "stall-row.json",
            "--output-zip",
            "out.zip",
            "--source-proxy",
            &stall_proxy_url,
            "--timeout-ms",
            "350",
            "--json",
        ],
        &env,
    );
    assert_eq!(stalled.code, 2, "{}\n{}", stalled.stdout, stalled.stderr);
    assert_eq!(stalled.json()["error_kind"], "timeout", "{}", stalled.stdout);
    assert!(started.elapsed() < std::time::Duration::from_secs(3), "handshake timeout took too long: {:?}", started.elapsed());
    assert_eq!(std::fs::read(dir.path("out.zip")).unwrap(), sentinel);

    // 2. Proxy completes SOCKS5 handshake and relays a slow bulk body stream.
    let slow_site = http::serve_with_body(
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
    let slow_proxy = start_socks5_forwarder(server_addr(&slow_site.url));
    std::fs::write(dir.path("slow-bulk.json"), json!({ "url": "http://bulk.county.invalid:8082/slow" }).to_string()).unwrap();

    let started = std::time::Instant::now();
    let slow_ran = dir.run_with(
        &[
            "prepare",
            "fetch",
            "--state",
            "FL",
            "--county",
            "ProxyModes",
            "--source",
            "bulk_src",
            "--input",
            "slow-bulk.json",
            "--output-zip",
            "out.zip",
            "--source-proxy",
            &slow_proxy.url,
            "--timeout-ms",
            "400",
            "--json",
        ],
        &env,
    );
    assert_eq!(slow_ran.code, 2, "{}\n{}", slow_ran.stdout, slow_ran.stderr);
    assert_eq!(slow_ran.json()["error_kind"], "timeout", "{}", slow_ran.stdout);
    assert!(started.elapsed() < std::time::Duration::from_secs(3), "stream timeout took too long: {:?}", started.elapsed());
    assert_eq!(std::fs::read(dir.path("out.zip")).unwrap(), sentinel);
    assert_eq!(slow_proxy.requests().len(), 1);
}
