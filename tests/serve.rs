//! Integration tests for `elephant-cli serve`: NDJSON wire protocol, multiplexing,
//! connection pooling, cookie/proxy/config isolation, warm schemas, and parity with one-shot CLI.

mod support;

use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use support::{http, tar_gz_from_dir, write_file, zip_of, Scratch, FIRST, REPO, SECOND};

struct ServeClient {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    handshake: Value,
}

impl ServeClient {
    fn spawn(dir: &Path, args: &[&str], env: &[(&str, &str)]) -> Self {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_elephant-cli"));
        cmd.arg("serve")
            .args(args)
            .current_dir(dir)
            .env_remove("ELEPHANT_SCHEMA_REFRESH_MINUTES")
            .env_remove("ELEPHANT_CLI_CONFIGURATIONS")
            .env_remove("ELEPHANT_CLI_CONFIGURATIONS_REF")
            .env_remove("ELEPHANT_GITHUB_URL")
            .env("ELEPHANT_SCHEMA_CACHE_DIR", dir.join("schemas"))
            .env("ELEPHANT_OFFLINE", "1")
            .env("NO_COLOR", "1")
            .envs(env.iter().copied())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().expect("spawn elephant-cli serve");
        let stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        let n = stdout.read_line(&mut line).expect("read handshake");
        assert!(n > 0, "serve closed stdout before sending handshake");
        let handshake: Value = serde_json::from_str(&line).unwrap_or_else(|e| panic!("invalid handshake JSON ({e}): {line:?}"));
        Self { child, stdin: Some(stdin), stdout, handshake }
    }

    fn send_raw(&mut self, line: &str) {
        let stdin = self.stdin.as_mut().expect("stdin already closed");
        stdin.write_all(line.as_bytes()).unwrap();
        stdin.write_all(b"\n").unwrap();
        stdin.flush().unwrap();
    }

    fn send(&mut self, req: &Value) {
        self.send_raw(&serde_json::to_string(req).unwrap());
    }

    fn recv(&mut self) -> Value {
        let mut line = String::new();
        let n = self.stdout.read_line(&mut line).expect("read response line");
        assert!(n > 0, "serve closed stdout before sending response");
        serde_json::from_str(&line).unwrap_or_else(|e| panic!("invalid response JSON ({e}): {line:?}"))
    }

    fn call(&mut self, req: &Value) -> Value {
        self.send(req);
        self.recv()
    }

    fn finish(mut self) -> (i32, String) {
        drop(self.stdin.take());
        let mut extra = String::new();
        let _ = self.stdout.read_to_string(&mut extra);
        assert!(extra.is_empty(), "unexpected trailing bytes on stdout after EOF: {extra:?}");
        let mut stderr = String::new();
        if let Some(mut err) = self.child.stderr.take() {
            let _ = err.read_to_string(&mut stderr);
        }
        let status = self.child.wait().expect("wait serve");
        (status.code().unwrap_or(-1), stderr)
    }
}

impl Drop for ServeClient {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A minimal HTTP/1.1 Keep-Alive server for testing connection reuse, stale EOF retry, and concurrency.
struct KeepAliveServer {
    url: String,
    connections: Arc<AtomicUsize>,
    requests: Arc<AtomicUsize>,
}

fn spawn_keepalive_server(
    handler: impl Fn(usize, usize, &str, &[(String, String)]) -> (u16, Vec<(String, String)>, Vec<u8>, bool) + Send + Sync + 'static,
) -> KeepAliveServer {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let connections = Arc::new(AtomicUsize::new(0));
    let requests = Arc::new(AtomicUsize::new(0));
    let conn_counter = connections.clone();
    let req_counter = requests.clone();
    let handler = Arc::new(handler);
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let conn_id = conn_counter.fetch_add(1, Ordering::SeqCst) + 1;
            let req_counter = req_counter.clone();
            let handler = handler.clone();
            std::thread::spawn(move || {
                let mut write_stream = stream.try_clone().unwrap();
                let mut reader = BufReader::new(stream);
                loop {
                    let mut req_line = String::new();
                    match reader.read_line(&mut req_line) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {}
                    }
                    let path = req_line.split_whitespace().nth(1).unwrap_or("/").to_string();
                    let mut headers = Vec::new();
                    let mut content_len = 0usize;
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" || line == "\n" {
                            break;
                        }
                        if let Some((k, v)) = line.trim_end().split_once(':') {
                            let k = k.trim().to_string();
                            let v = v.trim().to_string();
                            if k.eq_ignore_ascii_case("content-length") {
                                content_len = v.parse().unwrap_or(0);
                            }
                            headers.push((k, v));
                        }
                    }
                    if content_len > 0 {
                        let mut body = vec![0u8; content_len];
                        if reader.read_exact(&mut body).is_err() {
                            break;
                        }
                    }
                    let req_id = req_counter.fetch_add(1, Ordering::SeqCst) + 1;
                    let (status, resp_headers, body, close_after) = handler(conn_id, req_id, &path, &headers);
                    let conn_hdr = if close_after { "close" } else { "keep-alive" };
                    let mut head =
                        format!("HTTP/1.1 {status} OK\r\nContent-Length: {}\r\nConnection: {conn_hdr}\r\n", body.len());
                    for (k, v) in resp_headers {
                        head.push_str(&format!("{k}: {v}\r\n"));
                    }
                    head.push_str("\r\n");
                    if write_stream.write_all(head.as_bytes()).is_err() || write_stream.write_all(&body).is_err() {
                        break;
                    }
                    let _ = write_stream.flush();
                    if close_after {
                        break;
                    }
                }
            });
        }
    });
    KeepAliveServer { url, connections, requests }
}

#[test]
fn handshake_and_clean_eof_exit() {
    let dir = Scratch::new();
    let client = ServeClient::spawn(&dir.0, &[], &[]);
    assert_eq!(client.handshake["protocol"], 1);
    assert_eq!(client.handshake["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(client.handshake["capabilities"], json!(["prepare.fetch", "transform", "validate", "transform.validate"]));
    let (code, stderr) = client.finish();
    assert_eq!(code, 0, "stderr: {stderr}");
}

#[test]
fn prepare_fetch_parity_success_429_invalid_and_handler_error() {
    let site = http::serve(|req| match req.path.as_str() {
        "/ok" => http::Reply {
            status: 200,
            headers: vec![("Content-Type".into(), "text/html".into())],
            body: b"<html><body>parcel-ok</body></html>".to_vec(),
        },
        "/rate-limit" => http::Reply { status: 429, headers: vec![("Retry-After".into(), "12".into())], body: Vec::new() },
        _ => http::status(500),
    });

    let dir = Scratch::new();
    zip_of(
        &[(
            "handler.js",
            r#"
            export async function fetch({ input, tools: { http, capture } }) {
                if (input.fail) throw Error('boom from handler');
                const res = await http.get(input.url);
                await capture.save('detail', res);
            }
            "#,
        )],
        &dir.path("flow.zip"),
    );

    std::fs::write(dir.path("ok.json"), json!({ "request_identifier": "p1", "url": format!("{}/ok", site.url) }).to_string())
        .unwrap();
    std::fs::write(
        dir.path("rl.json"),
        json!({ "request_identifier": "p2", "url": format!("{}/rate-limit", site.url) }).to_string(),
    )
    .unwrap();
    std::fs::write(dir.path("bad.json"), "not-json").unwrap();
    std::fs::write(dir.path("err.json"), json!({ "request_identifier": "p3", "fail": true }).to_string()).unwrap();

    // One-shot baseline for success
    let oneshot = dir.run(&[
        "--json",
        "prepare",
        "fetch",
        "--prepare-zip",
        "flow.zip",
        "--input",
        "ok.json",
        "--output-zip",
        "oneshot.zip",
    ]);
    assert_eq!(oneshot.code, 0, "{}", oneshot.stderr);
    let oneshot_json = oneshot.json();

    let mut client = ServeClient::spawn(&dir.0, &["--threads", "2"], &[]);

    // 1. Success without --json in args
    let r1 = client.call(&json!({
        "id": 1,
        "args": ["prepare", "fetch", "--prepare-zip", "flow.zip", "--input", "ok.json", "--output-zip", "serve1.zip"]
    }));
    assert_eq!(r1["id"], 1);
    assert_eq!(r1["exit_code"], 0, "{r1}");
    assert_eq!(r1["report"]["command"], oneshot_json["command"]);
    assert_eq!(r1["report"]["operation"], oneshot_json["operation"]);
    assert_eq!(r1["report"]["files"], oneshot_json["files"]);
    assert_eq!(r1["report"]["output_zip"], "serve1.zip");
    assert!(dir.path("serve1.zip").is_file());

    // 2. Success WITH --json in args (accepted cleanly)
    let r2 = client.call(&json!({
        "id": 2,
        "args": ["--json", "prepare", "fetch", "--prepare-zip", "flow.zip", "--input", "ok.json", "--output-zip", "serve2.zip"]
    }));
    assert_eq!(r2["id"], 2);
    assert_eq!(r2["exit_code"], 0, "{r2}");
    assert_eq!(r2["report"]["files"], oneshot_json["files"]);

    // 3. HTTP 429 rate limit
    let r3 = client.call(&json!({
        "id": 3,
        "args": ["prepare", "fetch", "--prepare-zip", "flow.zip", "--input", "rl.json", "--output-zip", "serve3.zip"]
    }));
    assert_eq!(r3["id"], 3);
    assert_eq!(r3["exit_code"], 2, "{r3}");
    assert_eq!(r3["report"]["error_kind"], "rate_limited");
    assert_eq!(r3["report"]["http_status"], 429);
    assert_eq!(r3["report"]["retry_after_seconds"], 12);

    // 4. Invalid input -> exit 1
    let r4 = client.call(&json!({
        "id": 4,
        "args": ["prepare", "fetch", "--prepare-zip", "flow.zip", "--input", "bad.json", "--output-zip", "serve4.zip"]
    }));
    assert_eq!(r4["id"], 4);
    assert_eq!(r4["exit_code"], 1, "{r4}");
    assert_eq!(r4["report"]["error_kind"], "invalid_input");

    // 5. Handler error -> exit 2
    let r5 = client.call(&json!({
        "id": 5,
        "args": ["prepare", "fetch", "--prepare-zip", "flow.zip", "--input", "err.json", "--output-zip", "serve5.zip"]
    }));
    assert_eq!(r5["id"], 5);
    assert_eq!(r5["exit_code"], 2, "{r5}");
    assert_eq!(r5["report"]["error_kind"], "workflow_failed");
    assert!(r5["report"]["error"].as_str().unwrap().contains("boom from handler"));

    let (code, _) = client.finish();
    assert_eq!(code, 0);
}

#[test]
fn prepare_fetch_reuses_keepalive_connections_and_retries_stale_get() {
    // Part 1: 5 consecutive requests reuse 1 TCP connection
    let reuse_server = spawn_keepalive_server(|conn_id, req_id, _path, _headers| {
        (
            200,
            vec![("Content-Type".into(), "text/html".into())],
            format!("<html>conn={conn_id} req={req_id}</html>").into_bytes(),
            false,
        )
    });

    // Part 2: stale keep-alive server that serves request 1 with Keep-Alive, then drops the socket when request 2 arrives.
    let stale_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let stale_url = format!("http://{}", stale_listener.local_addr().unwrap());
    let stale_conns = Arc::new(AtomicUsize::new(0));
    let stale_conns_bg = stale_conns.clone();
    std::thread::spawn(move || {
        for mut stream in stale_listener.incoming().flatten() {
            let n = stale_conns_bg.fetch_add(1, Ordering::SeqCst) + 1;
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                continue;
            }
            loop {
                let mut h = String::new();
                if reader.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" || h == "\n" {
                    break;
                }
            }
            if n == 1 {
                // Reply with Keep-Alive, then read the start of request 2 and abruptly close without replying!
                let body = b"<html>first</html>";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: text/html\r\nConnection: keep-alive\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.write_all(body);
                let _ = stream.flush();
                // Wait for client to send second request on this pooled socket, then immediately drop socket (EOF!)
                let mut probe = [0u8; 1];
                let _ = reader.read(&mut probe);
                drop(reader);
                drop(stream);
            } else {
                let body = b"<html>retried-fresh</html>";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: text/html\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.write_all(body);
                let _ = stream.flush();
            }
        }
    });

    let dir = Scratch::new();
    zip_of(
        &[(
            "handler.js",
            r#"
            export async function fetch({ input, tools: { http, capture } }) {
                const res = await http.get(input.url);
                await capture.save('page', res);
            }
            "#,
        )],
        &dir.path("flow.zip"),
    );

    let mut client = ServeClient::spawn(&dir.0, &["--threads", "1"], &[]);

    for i in 1..=5 {
        let input = format!("in_{i}.json");
        let output = format!("out_{i}.zip");
        std::fs::write(
            dir.path(&input),
            json!({ "request_identifier": format!("r{i}"), "url": format!("{}/p/{i}", reuse_server.url) }).to_string(),
        )
        .unwrap();
        let resp = client.call(&json!({
            "id": i,
            "args": ["prepare", "fetch", "--prepare-zip", "flow.zip", "--input", &input, "--output-zip", &output]
        }));
        assert_eq!(resp["exit_code"], 0, "request {i} failed: {resp}");
    }
    assert_eq!(reuse_server.requests.load(Ordering::SeqCst), 5);
    assert_eq!(
        reuse_server.connections.load(Ordering::SeqCst),
        1,
        "expected all 5 sequential prepare fetch calls to reuse 1 pooled TCP connection"
    );

    // Now test stale keep-alive retry on GET
    std::fs::write(
        dir.path("stale1.json"),
        json!({ "request_identifier": "s1", "url": format!("{}/s1", stale_url) }).to_string(),
    )
    .unwrap();
    std::fs::write(
        dir.path("stale2.json"),
        json!({ "request_identifier": "s2", "url": format!("{}/s2", stale_url) }).to_string(),
    )
    .unwrap();
    let s1 = client.call(&json!({
        "id": 10,
        "args": ["prepare", "fetch", "--prepare-zip", "flow.zip", "--input", "stale1.json", "--output-zip", "stale1.zip"]
    }));
    assert_eq!(s1["exit_code"], 0, "{s1}");
    let s2 = client.call(&json!({
        "id": 11,
        "args": ["prepare", "fetch", "--prepare-zip", "flow.zip", "--input", "stale2.json", "--output-zip", "stale2.zip"]
    }));
    assert_eq!(s2["exit_code"], 0, "stale keep-alive GET should retry once on a fresh connection: {s2}");
    assert_eq!(stale_conns.load(Ordering::SeqCst), 2, "expected 1 initial + 1 fresh retry connection");

    let (code, _) = client.finish();
    assert_eq!(code, 0);
}

#[test]
fn prepare_fetch_cookie_isolation_persistence_and_proxy_isolation() {
    // Synchronize two concurrent fetches at step 1 so both have set cookies before either runs step 2!
    let barrier = Arc::new(Barrier::new(2));
    let seen_cookies: Arc<Mutex<HashMap<String, Option<String>>>> = Arc::new(Mutex::new(HashMap::new()));
    let b = barrier.clone();
    let seen = seen_cookies.clone();

    let server = spawn_keepalive_server(move |_conn, _req, path, headers| {
        let cookie = headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("cookie")).map(|(_, v)| v.clone());
        match path {
            "/step1?who=A" => {
                b.wait();
                (
                    200,
                    vec![("Content-Type".into(), "text/html".into()), ("Set-Cookie".into(), "sid=alpha; Path=/".into())],
                    b"<html>a1</html>".to_vec(),
                    false,
                )
            }
            "/step1?who=B" => {
                b.wait();
                (
                    200,
                    vec![("Content-Type".into(), "text/html".into()), ("Set-Cookie".into(), "sid=beta; Path=/".into())],
                    b"<html>b1</html>".to_vec(),
                    false,
                )
            }
            "/step2?who=A" => {
                seen.lock().unwrap().insert("A".into(), cookie);
                (200, vec![("Content-Type".into(), "text/html".into())], b"<html>a2</html>".to_vec(), false)
            }
            "/step2?who=B" => {
                seen.lock().unwrap().insert("B".into(), cookie);
                (200, vec![("Content-Type".into(), "text/html".into())], b"<html>b2</html>".to_vec(), false)
            }
            "/check-clean" => {
                seen.lock().unwrap().insert("C".into(), cookie);
                (200, vec![("Content-Type".into(), "text/html".into())], b"<html>clean</html>".to_vec(), false)
            }
            _ => (404, vec![], b"not found".to_vec(), false),
        }
    });

    // Bind an unused local port and immediately drop it so a SOCKS5 proxy connection there fails closed.
    let dead_port = {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };

    let dir = Scratch::new();
    let conf = dir.path("conf");
    write_file(
        &conf,
        "states/AZ/Pinal/manifest.yaml",
        "\
version: 1
sources:
  assessor:
    mode: direct
    host: assessor.example.com
datasets:
  assessor:
    sources: [assessor]
transforms:
  property:
    dataset: assessor
publications:
  County: [property]
",
    );
    write_file(
        &conf,
        "states/AZ/Pinal/sources/assessor/prepare/handler.js",
        r#"
        export async function fetch({ input, tools: { http, capture } }) {
            const first = await http.get(input.step1);
            await capture.save('step-one', first);
            if (input.step2) {
                const second = await http.get(input.step2);
                await capture.save('step-two', second);
            }
        }
        "#,
    );
    write_file(&conf, "states/AZ/Pinal/transforms/property/handler.js", "export async function handler() {}\n");

    std::fs::write(
        dir.path("a.json"),
        json!({
            "request_identifier": "A",
            "step1": format!("{}/step1?who=A", server.url),
            "step2": format!("{}/step2?who=A", server.url),
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        dir.path("b.json"),
        json!({
            "request_identifier": "B",
            "step1": format!("{}/step1?who=B", server.url),
            "step2": format!("{}/step2?who=B", server.url),
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        dir.path("c.json"),
        json!({
            "request_identifier": "C",
            "step1": format!("{}/check-clean", server.url),
        })
        .to_string(),
    )
    .unwrap();

    let mut client = ServeClient::spawn(&dir.0, &["--threads", "4"], &[]);
    let env_conf = json!({ "ELEPHANT_CLI_CONFIGURATIONS": conf.to_string_lossy() });

    // Send A and B concurrently so they meet at the barrier
    client.send(&json!({
        "id": 1,
        "args": ["prepare", "fetch", "--state", "AZ", "--county", "Pinal", "--source", "assessor", "--input", "a.json", "--output-zip", "a.zip"],
        "env": env_conf
    }));
    client.send(&json!({
        "id": 2,
        "args": ["prepare", "fetch", "--state", "AZ", "--county", "Pinal", "--source", "assessor", "--input", "b.json", "--output-zip", "b.zip"],
        "env": env_conf
    }));
    let r1 = client.recv();
    let r2 = client.recv();
    assert_eq!(r1["exit_code"], 0, "{r1}");
    assert_eq!(r2["exit_code"], 0, "{r2}");

    // Send C after A & B finish -> must see NO cookies from A or B!
    let r3 = client.call(&json!({
        "id": 3,
        "args": ["prepare", "fetch", "--state", "AZ", "--county", "Pinal", "--source", "assessor", "--input", "c.json", "--output-zip", "c.zip"],
        "env": env_conf
    }));
    assert_eq!(r3["exit_code"], 0, "{r3}");

    {
        let seen = seen_cookies.lock().unwrap();
        assert_eq!(seen.get("A").cloned().flatten().as_deref(), Some("sid=alpha"));
        assert_eq!(seen.get("B").cloned().flatten().as_deref(), Some("sid=beta"));
        assert_eq!(seen.get("C").cloned().flatten(), None, "cookies leaked across sequential requests");
    }

    // Proxy isolation: proxied request to dead SOCKS5 port fails closed, while direct request still succeeds
    let r4 = client.call(&json!({
        "id": 4,
        "args": [
            "prepare", "fetch", "--state", "AZ", "--county", "Pinal", "--source", "assessor",
            "--source-proxy", format!("socks5://127.0.0.1:{dead_port}"),
            "--input", "c.json", "--output-zip", "proxied.zip"
        ],
        "env": env_conf
    }));
    assert_eq!(r4["exit_code"], 2, "proxied request must fail closed: {r4}");

    let r5 = client.call(&json!({
        "id": 5,
        "args": ["prepare", "fetch", "--state", "AZ", "--county", "Pinal", "--source", "assessor", "--input", "c.json", "--output-zip", "direct.zip"],
        "env": env_conf
    }));
    assert_eq!(r5["exit_code"], 0, "direct request must remain unaffected by proxy pool: {r5}");

    let (code, _) = client.finish();
    assert_eq!(code, 0);
}

#[test]
fn multi_county_and_multi_commit_configuration_isolation() {
    let dir = Scratch::new();
    let home = dir.path("home");
    std::fs::create_dir_all(&home).unwrap();

    // Build two different commit trees: FIRST and SECOND
    let commit1 = dir.path("commit1");
    let commit2 = dir.path("commit2");
    for (root, marker) in [(&commit1, "v1"), (&commit2, "v2")] {
        for (st, co) in [("AZ", "Pinal"), ("CA", "Sacramento")] {
            write_file(
                root,
                &format!("states/{st}/{co}/manifest.yaml"),
                "\
version: 1
sources:
  assessor:
    mode: direct
    host: assessor.example.com
datasets:
  assessor:
    sources: [assessor]
transforms:
  property:
    dataset: assessor
publications:
  County: [property]
",
            );
            write_file(
                root,
                &format!("states/{st}/{co}/sources/assessor/prepare/handler.js"),
                &format!(
                    r#"
                    export async function fetch({{ input, tools: {{ http, capture }} }}) {{
                        const res = await http.get(input.url + '?tag={st}-{co}-{marker}');
                        await capture.save('detail', res);
                    }}
                    "#
                ),
            );
            write_file(root, &format!("states/{st}/{co}/transforms/property/handler.js"), "export async function handler() {}\n");
        }
    }

    let tar1 = tar_gz_from_dir(FIRST, &commit1);
    let tar2 = tar_gz_from_dir(SECOND, &commit2);
    let github = http::serve(move |req| {
        if req.path == format!("/{REPO}/tar.gz/{FIRST}") {
            return http::ok(tar1.clone());
        }
        if req.path == format!("/{REPO}/tar.gz/{SECOND}") {
            return http::ok(tar2.clone());
        }
        http::status(404)
    });

    let site = http::serve(|req| http::Reply {
        status: 200,
        headers: vec![("Content-Type".into(), "text/html".into())],
        body: format!("<html>{}</html>", req.path).into_bytes(),
    });

    std::fs::write(dir.path("row.json"), json!({ "request_identifier": "1", "url": format!("{}/item", site.url) }).to_string())
        .unwrap();

    let mut client = ServeClient::spawn(&dir.0, &["--threads", "2"], &[("HOME", &home.to_string_lossy())]);

    // 1. AZ/Pinal at FIRST
    let r1 = client.call(&json!({
        "id": 1,
        "args": ["prepare", "fetch", "--state", "AZ", "--county", "Pinal", "--source", "assessor", "--input", "row.json", "--output-zip", "az1.zip"],
        "env": {
            "ELEPHANT_OFFLINE": "0",
            "ELEPHANT_GITHUB_URL": github.url,
            "ELEPHANT_CLI_CONFIGURATIONS_REF": FIRST
        }
    }));
    assert_eq!(r1["exit_code"], 0, "{r1}");
    assert_eq!(r1["report"]["script"]["commit"], FIRST);
    assert_eq!(r1["report"]["script"]["county"], "Pinal");

    // 2. CA/Sacramento at FIRST (proves OnceLock single-county bug is fixed!)
    let r2 = client.call(&json!({
        "id": 2,
        "args": ["prepare", "fetch", "--state", "CA", "--county", "Sacramento", "--source", "assessor", "--input", "row.json", "--output-zip", "ca1.zip"],
        "env": {
            "ELEPHANT_OFFLINE": "0",
            "ELEPHANT_GITHUB_URL": github.url,
            "ELEPHANT_CLI_CONFIGURATIONS_REF": FIRST
        }
    }));
    assert_eq!(r2["exit_code"], 0, "{r2}");
    assert_eq!(r2["report"]["script"]["commit"], FIRST);
    assert_eq!(r2["report"]["script"]["county"], "Sacramento");

    // 3. AZ/Pinal at SECOND (proves different commit runs updated handler!)
    let r3 = client.call(&json!({
        "id": 3,
        "args": ["prepare", "fetch", "--state", "AZ", "--county", "Pinal", "--source", "assessor", "--input", "row.json", "--output-zip", "az2.zip"],
        "env": {
            "ELEPHANT_OFFLINE": "0",
            "ELEPHANT_GITHUB_URL": github.url,
            "ELEPHANT_CLI_CONFIGURATIONS_REF": SECOND
        }
    }));
    assert_eq!(r3["exit_code"], 0, "{r3}");
    assert_eq!(r3["report"]["script"]["commit"], SECOND);

    let paths: Vec<String> = site.requests().into_iter().map(|r| r.path).collect();
    assert_eq!(paths, vec!["/item?tag=AZ-Pinal-v1", "/item?tag=CA-Sacramento-v1", "/item?tag=AZ-Pinal-v2"]);

    // 4. Local checkout is NEVER cached across requests (live edit is picked up immediately)
    let local_conf = dir.path("local-conf");
    write_file(
        &local_conf,
        "states/AZ/Pinal/manifest.yaml",
        &std::fs::read_to_string(commit1.join("states/AZ/Pinal/manifest.yaml")).unwrap(),
    );
    write_file(&local_conf, "states/AZ/Pinal/transforms/property/handler.js", "export async function handler() {}\n");
    write_file(
        &local_conf,
        "states/AZ/Pinal/sources/assessor/prepare/handler.js",
        "export async function fetch({ input, tools: { http, capture } }) { await capture.save('detail', await http.get(input.url + '?local=1')); }\n",
    );
    let r4 = client.call(&json!({
        "id": 4,
        "args": ["prepare", "fetch", "--state", "AZ", "--county", "Pinal", "--source", "assessor", "--input", "row.json", "--output-zip", "loc1.zip"],
        "env": { "ELEPHANT_CLI_CONFIGURATIONS": local_conf.to_string_lossy() }
    }));
    assert_eq!(r4["exit_code"], 0, "{r4}");

    write_file(
        &local_conf,
        "states/AZ/Pinal/sources/assessor/prepare/handler.js",
        "export async function fetch({ input, tools: { http, capture } }) { await capture.save('detail', await http.get(input.url + '?local=2')); }\n",
    );
    let r5 = client.call(&json!({
        "id": 5,
        "args": ["prepare", "fetch", "--state", "AZ", "--county", "Pinal", "--source", "assessor", "--input", "row.json", "--output-zip", "loc2.zip"],
        "env": { "ELEPHANT_CLI_CONFIGURATIONS": local_conf.to_string_lossy() }
    }));
    assert_eq!(r5["exit_code"], 0, "{r5}");
    let all_paths: Vec<String> = site.requests().into_iter().map(|r| r.path).collect();
    assert_eq!(all_paths[3], "/item?local=1");
    assert_eq!(all_paths[4], "/item?local=2");

    let (code, _) = client.finish();
    assert_eq!(code, 0);
}

#[test]
fn transform_parity_outcomes_errors_and_deep_recursion_stack() {
    let dir = Scratch::new();
    dir.lexicon();
    zip_of(
        &[
            ("captures.json", r#"{"captures":[{"name":"detail","path":"captures/detail.html","type":"html"}]}"#),
            ("captures/detail.html", "<html><body>hello</body></html>"),
            ("parcel.json", r#"{"parcel_identifier":"P-1"}"#),
            ("address.json", r#"{"unnormalized_address":"1 Main St"}"#),
        ],
        &dir.path("prepared.zip"),
    );

    let conf = dir.path("conf");
    write_file(
        &conf,
        "states/AZ/Pinal/manifest.yaml",
        "\
version: 1
sources:
  assessor:
    mode: direct
    host: example.com
datasets:
  assessor:
    sources: [assessor]
transforms:
  t_ok:
    dataset: assessor
  t_skip:
    dataset: assessor
  t_reject:
    dataset: assessor
  t_block:
    dataset: assessor
  t_retry:
    dataset: assessor
  t_err:
    dataset: assessor
  t_deep:
    dataset: assessor
publications:
  County: [t_ok, t_skip, t_reject, t_block, t_retry, t_err, t_deep]
",
    );
    write_file(&conf, "states/AZ/Pinal/sources/assessor/prepare/handler.js", "export async function fetch() {}\n");
    write_file(
        &conf,
        "states/AZ/Pinal/transforms/t_ok/handler.js",
        r#"
        export async function handler({ input, writeJson, writeRelationship }) {
            await writeJson('property', { parcel_identifier: input.parcel.parcel_identifier });
            await writeJson('address', { unnormalized_address: input.address.unnormalized_address });
            await writeRelationship({ type: 'property_has_address', name: 'rel_addr', from: 'property', to: 'address' });
        }
        "#,
    );
    write_file(
        &conf,
        "states/AZ/Pinal/transforms/t_skip/handler.js",
        "export async function handler({ skip }) { skip('NO_RECORD'); }\n",
    );
    write_file(
        &conf,
        "states/AZ/Pinal/transforms/t_reject/handler.js",
        "export async function handler({ reject }) { reject('BAD_DATA'); }\n",
    );
    write_file(
        &conf,
        "states/AZ/Pinal/transforms/t_block/handler.js",
        "export async function handler({ block }) { block('CAPTCHA_WALL'); }\n",
    );
    write_file(
        &conf,
        "states/AZ/Pinal/transforms/t_retry/handler.js",
        "export async function handler({ retry }) { retry('TRY_LATER'); }\n",
    );
    write_file(
        &conf,
        "states/AZ/Pinal/transforms/t_err/handler.js",
        "export async function handler() { throw new Error('transform-boom'); }\n",
    );
    // Deep recursion (~2500 frames) that overflows a default 2 MiB Rust worker thread stack if 16 MiB stack isn't set!
    write_file(
        &conf,
        "states/AZ/Pinal/transforms/t_deep/handler.js",
        r#"
        function recurse(n) {
            const local = [n, n + 1, n + 2, n + 3];
            if (n <= 0) return local[0];
            return recurse(n - 1) + 1;
        }
        export async function handler({ writeJson, writeRelationship }) {
            const depth = recurse(2500);
            await writeJson('property', { parcel_identifier: 'DEPTH-' + depth });
            await writeJson('address', { unnormalized_address: '1 Stack Way' });
            await writeRelationship({ type: 'property_has_address', name: 'rel_addr', from: 'property', to: 'address' });
        }
        "#,
    );

    let env_conf = json!({ "ELEPHANT_CLI_CONFIGURATIONS": conf.to_string_lossy() });
    let mut client = ServeClient::spawn(&dir.0, &["--threads", "2"], &[]);

    // 1. Success parity
    let oneshot = dir.run_with(
        &[
            "--json",
            "transform",
            "--state",
            "AZ",
            "--county",
            "Pinal",
            "--transform",
            "t_ok",
            "--input-zip",
            "prepared.zip",
            "--output-zip",
            "one.zip",
        ],
        &[("ELEPHANT_CLI_CONFIGURATIONS", &conf.to_string_lossy())],
    );
    assert_eq!(oneshot.code, 0, "{}", oneshot.stderr);

    let r_ok = client.call(&json!({
        "id": 1,
        "args": ["transform", "--state", "AZ", "--county", "Pinal", "--transform", "t_ok", "--input-zip", "prepared.zip", "--output-zip", "srv.zip"],
        "env": env_conf
    }));
    assert_eq!(r_ok["exit_code"], 0, "{r_ok}");
    assert_eq!(r_ok["report"]["files"], oneshot.json()["files"]);
    assert!(dir.path("srv.zip").is_file());

    // 2. Explicit non-producing outcomes -> exit 1 and NO output zip written
    for (id, tf, outcome, reason) in [
        (2, "t_skip", "skipped", "NO_RECORD"),
        (3, "t_reject", "rejected", "BAD_DATA"),
        (4, "t_block", "blocked", "CAPTCHA_WALL"),
        (5, "t_retry", "retryable", "TRY_LATER"),
    ] {
        let out = format!("{tf}.zip");
        let resp = client.call(&json!({
            "id": id,
            "args": ["transform", "--state", "AZ", "--county", "Pinal", "--transform", tf, "--input-zip", "prepared.zip", "--output-zip", &out],
            "env": env_conf
        }));
        assert_eq!(resp["exit_code"], 1, "{tf}: {resp}");
        assert_eq!(resp["report"]["outcome"], outcome);
        assert_eq!(resp["report"]["reason"], reason);
        assert!(!dir.path(&out).exists(), "{tf} should not create output zip");
    }

    // 3. Handler error -> exit 2
    let r_err = client.call(&json!({
        "id": 6,
        "args": ["transform", "--state", "AZ", "--county", "Pinal", "--transform", "t_err", "--input-zip", "prepared.zip", "--output-zip", "err.zip"],
        "env": env_conf
    }));
    assert_eq!(r_err["exit_code"], 2, "{r_err}");
    assert!(r_err["report"]["error"].as_str().unwrap().contains("transform-boom"));

    // 4. Deep recursion on 16 MiB worker stack -> exit 0
    let r_deep = client.call(&json!({
        "id": 7,
        "args": ["transform", "--state", "AZ", "--county", "Pinal", "--transform", "t_deep", "--input-zip", "prepared.zip", "--output-zip", "deep.zip"],
        "env": env_conf
    }));
    assert_eq!(r_deep["exit_code"], 0, "deep recursion failed: {r_deep}");
    assert!(dir.path("deep.zip").is_file());

    let (code, _) = client.finish();
    assert_eq!(code, 0);
}

#[test]
fn validate_parity_and_warm_schema_reuse_and_online_refresh() {
    let dir = Scratch::new();
    dir.lexicon();
    dir.copy("validate/clean", "valid_prop");
    dir.copy("validate/batch", "batch_props");
    dir.copy("validate/bad-value", "invalid_prop");

    // One-shot baseline
    let one_valid = dir.run(&["--json", "validate", "valid_prop", "--output-csv", "one_valid.csv"]);
    assert_eq!(one_valid.code, 0, "{}", one_valid.stderr);
    let one_invalid = dir.run(&["--json", "validate", "invalid_prop", "--output-csv", "one_invalid.csv"]);
    assert_eq!(one_invalid.code, 1, "{}", one_invalid.stderr);

    let mut client = ServeClient::spawn(&dir.0, &["--threads", "2"], &[]);

    // 1. Valid -> exit 0
    let r1 = client.call(&json!({
        "id": 1,
        "args": ["validate", "valid_prop", "--output-csv", "srv_valid.csv"]
    }));
    assert_eq!(r1["exit_code"], 0, "{r1}");
    assert_eq!(r1["report"]["valid"], true);
    assert_eq!(r1["report"]["data_groups"], one_valid.json()["data_groups"]);
    assert_eq!(r1["report"]["error_count"], 0);

    // 2. Warm reuse on second valid call
    let r2 = client.call(&json!({
        "id": 2,
        "args": ["validate", "valid_prop", "--output-csv", "srv_valid2.csv"]
    }));
    assert_eq!(r2["exit_code"], 0, "{r2}");
    assert_eq!(r2["report"]["valid"], true);

    // 3. Invalid -> exit 1
    let r3 = client.call(&json!({
        "id": 3,
        "args": ["validate", "invalid_prop", "--output-csv", "srv_invalid.csv"]
    }));
    assert_eq!(r3["exit_code"], 1, "{r3}");
    assert_eq!(r3["report"]["valid"], false);
    assert_eq!(r3["report"]["error_count"], one_invalid.json()["error_count"]);

    // 4. Missing schema cache in offline mode -> exit 2
    let r4 = client.call(&json!({
        "id": 4,
        "args": ["validate", "valid_prop", "--output-csv", "srv_missing.csv"],
        "env": { "ELEPHANT_SCHEMA_CACHE_DIR": dir.path("empty-schemas").to_string_lossy() }
    }));
    assert_eq!(r4["exit_code"], 2, "{r4}");

    // 5. Online mode with ELEPHANT_SCHEMA_REFRESH_MINUTES=0 must re-check manifest server on each request!
    let manifest_bytes = std::fs::read(dir.path("schemas/manifest.json")).unwrap();
    let online_cache = dir.path("online-schemas");
    dir.copy("lexicon", "online-schemas");
    let _ = std::fs::remove_file(online_cache.join("manifest.json"));
    let manifest_server = http::serve(move |_req| http::Reply {
        status: 200,
        headers: vec![("Content-Type".into(), "application/json".into())],
        body: manifest_bytes.clone(),
    });
    for id in [5, 6] {
        let resp = client.call(&json!({
            "id": id,
            "args": ["validate", "valid_prop", "--output-csv", format!("online_{id}.csv")],
            "env": {
                "ELEPHANT_OFFLINE": "0",
                "ELEPHANT_SCHEMA_CACHE_DIR": online_cache.to_string_lossy(),
                "ELEPHANT_SCHEMA_MANIFEST_URL": format!("{}/manifest", manifest_server.url),
                "ELEPHANT_SCHEMA_REFRESH_MINUTES": "0"
            }
        }));
        assert_eq!(resp["exit_code"], 0, "online validate {id} failed: {resp}");
    }
    assert_eq!(
        manifest_server.requests().len(),
        2,
        "ELEPHANT_SCHEMA_REFRESH_MINUTES=0 must re-check online manifest on every request, not freeze it forever"
    );

    let (code, _) = client.finish();
    assert_eq!(code, 0);
}

#[test]
fn concurrent_out_of_order_ids_isolated_stderr_and_malformed_lines() {
    // Request /slow blocks until the test explicitly releases `gate` AFTER receiving 102's response,
    // deterministically proving true multiplexed concurrency and out-of-order completion!
    let release_slow = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
    let gate = release_slow.clone();
    let server = spawn_keepalive_server(move |_conn, _req, path, _headers| {
        if path == "/slow" {
            let (lock, cvar) = &*gate;
            let done = lock.lock().unwrap();
            let _ = cvar.wait_timeout_while(done, std::time::Duration::from_secs(5), |d| !*d);
            return (200, vec![("Content-Type".into(), "text/html".into())], b"<html>slow</html>".to_vec(), false);
        }
        if path == "/fast" {
            return (200, vec![("Content-Type".into(), "text/html".into())], b"<html>fast</html>".to_vec(), false);
        }
        (404, vec![], Vec::new(), false)
    });

    let dir = Scratch::new();
    zip_of(
        &[(
            "handler.js",
            r#"
            export async function fetch({ input, tools: { http, capture, logger } }) {
                logger.log('MARKER_START_' + input.tag);
                const res = await http.get(input.url);
                logger.error('MARKER_END_' + input.tag);
                await capture.save('page', res);
            }
            "#,
        )],
        &dir.path("flow.zip"),
    );

    std::fs::write(
        dir.path("slow.json"),
        json!({ "request_identifier": "slow", "tag": "SLOW_101", "url": format!("{}/slow", server.url) }).to_string(),
    )
    .unwrap();
    std::fs::write(
        dir.path("fast.json"),
        json!({ "request_identifier": "fast", "tag": "FAST_102", "url": format!("{}/fast", server.url) }).to_string(),
    )
    .unwrap();

    let mut client = ServeClient::spawn(&dir.0, &["--threads", "4"], &[]);

    // Send slow (id 101), malformed garbage (no id), malformed known-id (id 103), then fast (id 102)
    client.send(&json!({
        "id": 101,
        "args": ["prepare", "fetch", "--prepare-zip", "flow.zip", "--input", "slow.json", "--output-zip", "slow.zip"]
    }));
    client.send_raw("{not valid json at all");
    client.send(&json!({ "id": 103, "args": "not-an-array" }));
    client.send(&json!({
        "id": 102,
        "args": ["prepare", "fetch", "--prepare-zip", "flow.zip", "--input", "fast.json", "--output-zip", "fast.zip"]
    }));

    // While 101 is still blocked on the server, 102 and 103 must both complete!
    let mut responses = vec![client.recv(), client.recv()];
    assert!(responses.iter().any(|r| r["id"] == 102), "expected 102 while 101 blocked: {responses:?}");
    assert!(responses.iter().any(|r| r["id"] == 103), "expected 103 while 101 blocked: {responses:?}");
    assert!(responses.iter().all(|r| r["id"] != 101), "101 should still be blocked: {responses:?}");

    // Now unblock 101 and receive its response.
    {
        let (lock, cvar) = &*release_slow;
        *lock.lock().unwrap() = true;
        cvar.notify_all();
    }
    responses.push(client.recv());
    assert_eq!(responses[2]["id"], 101);

    let by_id: HashMap<u64, Value> = responses.into_iter().map(|r| (r["id"].as_u64().unwrap(), r)).collect();

    assert_eq!(by_id[&101]["exit_code"], 0);
    assert_eq!(by_id[&102]["exit_code"], 0);
    assert_eq!(by_id[&103]["exit_code"], 2);

    // Per-request stderr isolation: zero cross-talk!
    let err_101 = by_id[&101]["stderr"].as_str().unwrap();
    let err_102 = by_id[&102]["stderr"].as_str().unwrap();
    assert!(err_101.contains("MARKER_START_SLOW_101") && err_101.contains("MARKER_END_SLOW_101"), "err_101: {err_101:?}");
    assert!(!err_101.contains("FAST_102"), "stderr leaked into 101: {err_101:?}");
    assert!(err_102.contains("MARKER_START_FAST_102") && err_102.contains("MARKER_END_FAST_102"), "err_102: {err_102:?}");
    assert!(!err_102.contains("SLOW_101"), "stderr leaked into 102: {err_102:?}");

    let (code, process_stderr) = client.finish();
    assert_eq!(code, 0);
    assert!(!process_stderr.is_empty(), "expected malformed line diagnostic on process stderr");
}

#[test]
fn rejects_unsupported_commands_with_unsupported_in_serve() {
    let dir = Scratch::new();
    dir.lexicon();
    dir.copy("validate/clean", "valid_prop");
    dir.copy("validate/batch", "batch_props");

    let mut client = ServeClient::spawn(&dir.0, &["--threads", "2"], &[]);

    let cases: &[(&str, &[&str])] = &[
        ("prepare --plan", &["prepare", "--plan", "--state", "AZ", "--county", "Pinal", "--data-group", "County"]),
        (
            "prepare list",
            &[
                "prepare",
                "list",
                "--prepare-zip",
                "flow.zip",
                "--from",
                "2026-01-01",
                "--to",
                "2026-01-02",
                "--output-jsonl",
                "out.jsonl",
            ],
        ),
        (
            "prepare assemble",
            &[
                "prepare",
                "assemble",
                "--state",
                "AZ",
                "--county",
                "Pinal",
                "--dataset",
                "d",
                "--inputs",
                "i.json",
                "--output",
                "out",
            ],
        ),
        ("prepare legacy", &["prepare", "req.zip", "--output-zip", "out.zip"]),
        (
            "prepare fetch --cdp-url",
            &[
                "prepare",
                "fetch",
                "--prepare-zip",
                "flow.zip",
                "--cdp-url",
                "ws://127.0.0.1:9222",
                "--input",
                "in.json",
                "--output-zip",
                "out.zip",
            ],
        ),
        (
            "prepare fetch --bidi-url",
            &[
                "prepare",
                "fetch",
                "--prepare-zip",
                "flow.zip",
                "--bidi-url",
                "ws://127.0.0.1:9222",
                "--input",
                "in.json",
                "--output-zip",
                "out.zip",
            ],
        ),
        ("validate .car", &["validate", "county.car"]),
        ("validate batch dir", &["validate", "batch_props"]),
        ("validate --output-csv -", &["validate", "valid_prop", "--output-csv", "-"]),
        ("hash", &["hash", "valid_prop"]),
        ("export-tables", &["export-tables", "county.car", "--output", "tables"]),
        ("upload", &["upload", "county.car"]),
        ("units", &["units", "page.html"]),
        ("learn-selectors", &["learn-selectors", "page.html", "--output-json", "sel.json"]),
        ("update", &["update", "--check"]),
        ("serve", &["serve"]),
        ("help", &["--help"]),
        ("version", &["--version"]),
    ];

    for (idx, (label, args)) in cases.iter().enumerate() {
        let id = (idx + 1) as u64;
        let resp = client.call(&json!({ "id": id, "args": args }));
        assert_eq!(resp["id"], id, "{label}: {resp}");
        assert_eq!(resp["exit_code"], 2, "{label}: {resp}");
        assert_eq!(resp["report"]["error_kind"], "unsupported_in_serve", "{label}: {resp}");
        assert!(resp["report"]["error"].as_str().is_some_and(|s| !s.is_empty()), "{label}: {resp}");
    }

    let (code, _) = client.finish();
    assert_eq!(code, 0);
}

#[test]
fn request_timeout_ms_enforces_deadline_and_zip_inputs_work() {
    let dir = Scratch::new();
    dir.lexicon();
    dir.copy("validate/clean", "valid_prop");
    dir.copy("validate/batch", "batch_props");
    support::zip_dir(&dir.path("valid_prop"), &dir.path("valid_prop.zip"));

    zip_of(
        &[(
            "handler.js",
            r#"
            export async function fetch() {
                await new Promise(resolve => setTimeout(resolve, 10000));
            }
            "#,
        )],
        &dir.path("slow_fetch.zip"),
    );
    std::fs::write(dir.path("row.json"), json!({ "request_identifier": "t1" }).to_string()).unwrap();

    zip_of(
        &[
            ("captures.json", r#"{"captures":[{"name":"detail","path":"captures/detail.html","type":"html"}]}"#),
            ("captures/detail.html", "<html><body>hello</body></html>"),
            ("parcel.json", r#"{"parcel_identifier":"P-9"}"#),
            ("address.json", r#"{"unnormalized_address":"9 Zip Rd"}"#),
        ],
        &dir.path("prepared.zip"),
    );
    zip_of(
        &[(
            "handler.js",
            r#"
            export async function handler({ input, writeJson, writeRelationship }) {
                await writeJson('property', { parcel_identifier: input.parcel.parcel_identifier });
                await writeJson('address', { unnormalized_address: input.address.unnormalized_address });
                await writeRelationship({ type: 'property_has_address', name: 'rel_addr', from: 'property', to: 'address' });
            }
            "#,
        )],
        &dir.path("tf.zip"),
    );

    let mut client = ServeClient::spawn(&dir.0, &["--threads", "2"], &[]);

    // 1. Short request timeout_ms cuts off slow prepare fetch promptly
    let r_timeout = client.call(&json!({
        "id": 1,
        "args": ["prepare", "fetch", "--prepare-zip", "slow_fetch.zip", "--input", "row.json", "--output-zip", "never.zip"],
        "timeout_ms": 200
    }));
    assert_eq!(r_timeout["exit_code"], 2, "{r_timeout}");
    assert_eq!(r_timeout["report"]["error_kind"], "timeout", "{r_timeout}");

    // 2. Transform with --transform-zip works cleanly
    let r_tf = client.call(&json!({
        "id": 2,
        "args": ["transform", "--transform-zip", "tf.zip", "--input-zip", "prepared.zip", "--output-zip", "tf_out.zip"]
    }));
    assert_eq!(r_tf["exit_code"], 0, "{r_tf}");
    assert!(dir.path("tf_out.zip").is_file());

    // 3. Validate with a ZIP input works cleanly
    let r_val = client.call(&json!({
        "id": 3,
        "args": ["validate", "valid_prop.zip", "--output-csv", "zip_val.csv"]
    }));
    assert_eq!(r_val["exit_code"], 0, "{r_val}");
    assert_eq!(r_val["report"]["valid"], true);

    // 4. Non-UTF-8 stdin line must not terminate serve; subsequent valid request still gets a response
    {
        let stdin = client.stdin.as_mut().unwrap();
        stdin.write_all(b"\xff\xfe\n").unwrap();
        stdin.flush().unwrap();
    }
    let r_after_bad_utf8 = client.call(&json!({
        "id": 4,
        "args": ["validate", "valid_prop.zip", "--output-csv", "after_bad_utf8.csv"]
    }));
    assert_eq!(r_after_bad_utf8["id"], 4);
    assert_eq!(r_after_bad_utf8["exit_code"], 0, "{r_after_bad_utf8}");

    // 5. Empty args returns clean invalid_request instead of full CLI help text
    let r_empty = client.call(&json!({ "id": 5, "args": [] }));
    assert_eq!(r_empty["exit_code"], 2, "{r_empty}");
    assert_eq!(r_empty["report"]["error_kind"], "invalid_request", "{r_empty}");

    // 6. Invalid ELEPHANT_OFFLINE values (including empty string, matching clap BoolishValueParser) return exit 2
    for (id, bad) in [(6u64, "maybe"), (7u64, "")] {
        let r_bad_offline = client.call(&json!({
            "id": id,
            "args": ["validate", "valid_prop.zip", "--output-csv", "bad_offline.csv"],
            "env": { "ELEPHANT_OFFLINE": bad }
        }));
        assert_eq!(r_bad_offline["exit_code"], 2, "{bad:?}: {r_bad_offline}");
        assert!(r_bad_offline["report"]["error"].as_str().unwrap().contains("ELEPHANT_OFFLINE"), "{r_bad_offline}");
    }

    let (code, _) = client.finish();
    assert_eq!(code, 0);

    // 6. Outer CLI --offline / --schema-cache / --json flags on `serve` are rejected cleanly
    for bad in [vec!["serve", "--offline"], vec!["--json", "serve"], vec!["--schema-cache", "schemas", "serve"]] {
        let ran = dir.run(&bad);
        assert_eq!(ran.code, 2, "{bad:?}: {} {}", ran.stdout, ran.stderr);
        assert!(ran.stderr.contains("does not apply to serve"), "{bad:?}: {}", ran.stderr);
    }
}

#[test]
fn serve_transform_honors_tighter_of_job_and_flag_timeout_ms() {
    let dir = Scratch::new();
    dir.lexicon_v2();
    zip_of(
        &[
            ("captures.json", r#"{"captures":[{"name":"detail","path":"captures/detail.html","type":"html"}]}"#),
            ("captures/detail.html", "<html><body>hello</body></html>"),
        ],
        &dir.path("prepared.zip"),
    );
    zip_of(
        &[("handler.js", "export const config = { timeoutMs: 300000 };\nexport async function handler() { for (;;) {} }\n")],
        &dir.path("slow_tf.zip"),
    );

    let mut client = ServeClient::spawn(&dir.0, &["--threads", "2"], &[]);

    for (id, flag, job) in [(1, "200", 1500), (2, "1500", 200)] {
        let reply = client.call(&json!({
            "id": id,
            "args": [
                "transform", "--transform-zip", "slow_tf.zip", "--input-zip", "prepared.zip",
                "--timeout-ms", flag, "--output-zip", format!("out{id}.zip")
            ],
            "timeout_ms": job
        }));
        assert_eq!(reply["exit_code"], 2, "{reply}");
        assert!(
            reply["report"]["error"].as_str().unwrap_or("").contains("Transform v2 timed out after 200ms"),
            "expected tighter cap 200ms: {reply}"
        );
    }

    let (code, _) = client.finish();
    assert_eq!(code, 0);
}

#[test]
fn validate_gives_no_verdict_in_a_schema_outage_and_recovers_in_the_same_process() {
    let dir = Scratch::new();
    dir.copy("validate/clean", "clean");
    dir.copy("validate/bad-value", "bad");
    let gateway = support::gateway::Gateway::new(support::gateway::manifest(), vec![]);
    let mut client = ServeClient::spawn(&dir.0, &["--threads", "4"], &gateway.env());
    // Concurrent good and bad inputs, answered in any order.
    let mut round = || -> HashMap<u64, Value> {
        for id in 1..=8 {
            let input = ["clean", "bad"][id % 2];
            client.send(&json!({ "id": id, "args": ["validate", input, "--output-csv", format!("{id}.csv")] }));
        }
        (0..8).map(|_| client.recv()).map(|reply| (reply["id"].as_u64().unwrap(), reply)).collect()
    };
    let [group, relation, _] = support::gateway::nested();
    for cid in [group, relation] {
        gateway.fail(&cid);
        for reply in round().values() {
            assert_eq!(reply["exit_code"], 2, "{reply}");
            assert_eq!(reply["report"]["error_kind"], "dependency_unavailable", "{reply}");
            assert!(reply["report"]["error"].as_str().unwrap().contains(&cid), "{reply}");
            assert!(reply["report"].get("valid").is_none(), "{reply}");
        }
    }
    gateway.recover();
    for (id, reply) in round() {
        assert_eq!((&reply["exit_code"], &reply["report"]["valid"]), (&json!(id % 2), &json!(id % 2 == 0)), "{reply}");
    }
}

#[test]
fn idle_serve_exits_on_a_single_sigterm() {
    let dir = Scratch::new();
    let mut client = ServeClient::spawn(&dir.0, &["--threads", "2"], &[]);
    let pid = client.child.id();
    let signaled = std::time::Instant::now();
    assert!(Command::new("kill").args(["-TERM", &pid.to_string()]).status().unwrap().success());
    let status = client.child.wait().unwrap();
    assert!(signaled.elapsed() < std::time::Duration::from_secs(2), "idle serve lingered after SIGTERM");
    assert!(!status.success());
}

#[test]
fn serve_transform_reuses_bytecode_across_json_html_cjs_and_esm_with_parity() {
    let dir = Scratch::new();
    dir.lexicon_source_document();

    zip_of(
        &[
            (
                "captures.json",
                r#"{"version":2,"sourceUrl":"https://example.com/p","captures":[{"name":"account","path":"captures/account.json","type":"json"}]}"#,
            ),
            ("captures/account.json", r#"{"zoning":"R-1","lot":{"sqft":5000}}"#),
            ("parcel.json", r#"{"parcel_identifier":"P-JSON"}"#),
        ],
        &dir.path("json_in.zip"),
    );
    zip_of(
        &[
            (
                "captures.json",
                r#"{"version":2,"sourceUrl":"https://example.com/p","captures":[{"name":"detail","path":"captures/detail.html","type":"html"}]}"#,
            ),
            ("captures/detail.html", r#"<div id="wrap"><span id="legal">LOT 9</span><b id="x">OK</b></div>"#),
            ("parcel.json", r#"{"parcel_identifier":"P-HTML"}"#),
        ],
        &dir.path("html_in.zip"),
    );

    // ESM JSON handler with an unused top-level cheerio import + relative helper import.
    zip_of(
        &[
            ("helper.js", "export const fmt = (z) => 'Z:' + z;\n"),
            (
                "handler.js",
                r#"
                import * as cheerio from 'cheerio';
                import { fmt } from './helper.js';
                export async function handler({ input, map, writeJson }) {
                    if (typeof cheerio.load !== 'function') throw new Error('missing cheerio');
                    const zoning = map('account', ['zoning'], { entity: 'property', field: 'zoning' });
                    await writeJson('property', { parcel_identifier: input.parcel.parcel_identifier, zoning: fmt(zoning) });
                }
                "#,
            ),
        ],
        &dir.path("json_esm.zip"),
    );
    // ESM HTML handler exercising cheerio.load, cheerio.contains, cheerio.merge, and map.
    zip_of(
        &[(
            "handler.js",
            r#"
            import * as cheerio from 'cheerio';
            export async function handler({ input, readCapture, map, writeJson }) {
                const legal = map('detail', '#legal', { entity: 'property', field: 'property_legal_description_text' });
                const $ = cheerio.load(await readCapture('detail'));
                const inside = cheerio.contains($('#wrap')[0], $('#legal')[0]);
                const merged = cheerio.merge([$('#legal')[0]], [$('#x')[0]]).length;
                if (!inside || merged !== 2) throw new Error(`bad cheerio helpers: ${inside}/${merged}`);
                await writeJson('property', {
                    parcel_identifier: input.parcel.parcel_identifier,
                    property_legal_description_text: legal,
                });
            }
            "#,
        )],
        &dir.path("html_esm.zip"),
    );
    // CJS handler with relative helper require.
    zip_of(
        &[
            ("helper.js", "exports.tag = (v) => 'CJS:' + v;\n"),
            (
                "handler.js",
                r#"
                const { tag } = require('./helper');
                exports.handler = async ({ input, map, writeJson }) => {
                    const zoning = map('account', ['zoning'], { entity: 'property', field: 'zoning' });
                    await writeJson('property', { parcel_identifier: input.parcel.parcel_identifier, zoning: tag(zoning) });
                };
                "#,
            ),
        ],
        &dir.path("json_cjs.zip"),
    );

    // One-shot baselines
    let baseline = |input: &str, handler: &str, out: &str| {
        let ran = dir.run(&[
            "--json",
            "transform",
            "--input-zip",
            input,
            "--transform-zip",
            handler,
            "--embed-captures",
            "--output-zip",
            out,
        ]);
        assert_eq!(ran.code, 0, "{handler}: {}", ran.stderr);
        support::entries(&dir.path(out))
    };
    let want_json_esm = baseline("json_in.zip", "json_esm.zip", "one_json_esm.zip");
    let want_html_esm = baseline("html_in.zip", "html_esm.zip", "one_html_esm.zip");
    let want_json_cjs = baseline("json_in.zip", "json_cjs.zip", "one_json_cjs.zip");

    let mut client = ServeClient::spawn(&dir.0, &["--threads", "4"], &[]);
    // Send 12 concurrent requests (4 repeats of each handler) to exercise multi-threaded cache population & hits.
    for round in 0..4u64 {
        for (offset, (input, handler, tag)) in [
            (1u64, ("json_in.zip", "json_esm.zip", "je")),
            (2u64, ("html_in.zip", "html_esm.zip", "he")),
            (3u64, ("json_in.zip", "json_cjs.zip", "jc")),
        ] {
            let id = round * 10 + offset;
            client.send(&json!({
                "id": id,
                "args": [
                    "transform", "--input-zip", input, "--transform-zip", handler,
                    "--embed-captures", "--output-zip", format!("srv_{tag}_{round}.zip")
                ]
            }));
        }
    }
    for _ in 0..12 {
        let resp = client.recv();
        assert_eq!(resp["exit_code"], 0, "{resp}");
    }
    for round in 0..4u64 {
        assert_eq!(support::entries(&dir.path(&format!("srv_je_{round}.zip"))), want_json_esm);
        assert_eq!(support::entries(&dir.path(&format!("srv_he_{round}.zip"))), want_html_esm);
        assert_eq!(support::entries(&dir.path(&format!("srv_jc_{round}.zip"))), want_json_cjs);
    }

    let (code, _) = client.finish();
    assert_eq!(code, 0);
}

#[test]
fn serve_transform_isolates_global_prototype_and_module_state_across_invocations() {
    let dir = Scratch::new();
    dir.lexicon_v2();
    zip_of(&[("captures.json", r#"{"captures":[]}"#)], &dir.path("empty_in.zip"));

    // CJS handler that aggressively mutates globals, prototypes, process.env, require.cache, and module-scope state,
    // and asserts none of its mutations were visible when it started.
    zip_of(
        &[(
            "handler.js",
            r#"
            let count = 0;
            exports.handler = async ({ writeJson }) => {
                const leaked = {
                    global: globalThis.K3_LEAK ?? null,
                    objProto: ({}).K3_POLLUTED ?? null,
                    arrProto: ([]).K3_POLLUTED ?? null,
                    dateProto: (new Date(0)).K3_POLLUTED ?? null,
                    env: process.env.K3_LEAK ?? null,
                    reqCache: Object.keys(require.cache).length,
                    modCount: count,
                };
                globalThis.K3_LEAK = 'contaminated';
                Object.prototype.K3_POLLUTED = 'contaminated';
                Array.prototype.K3_POLLUTED = 'contaminated';
                Date.prototype.K3_POLLUTED = 'contaminated';
                process.env.K3_LEAK = 'contaminated';
                require.cache['leaked'] = { exports: 1 };
                count += 1;
                await writeJson('probe', { leaked });
            };
            "#,
        )],
        &dir.path("cjs_mutate.zip"),
    );

    // ESM handler with module-level mutable state + global/prototype checks.
    zip_of(
        &[(
            "handler.js",
            r#"
            let runs = 0;
            export async function handler({ writeJson }) {
                const leaked = {
                    global: globalThis.K3_LEAK ?? null,
                    objProto: ({}).K3_POLLUTED ?? null,
                    env: process.env.K3_LEAK ?? null,
                    modRuns: runs,
                };
                globalThis.K3_LEAK = 'esm-contaminated';
                Object.prototype.K3_POLLUTED = 'esm-contaminated';
                process.env.K3_LEAK = 'esm-contaminated';
                runs += 1;
                await writeJson('probe', { leaked });
            }
            "#,
        )],
        &dir.path("esm_mutate.zip"),
    );

    // CJS handler mutating Array.prototype.raw BEFORE requiring a helper with a tagged template literal.
    // Proves neither prototype state nor non-frozen template arrays leak into a subsequent clean run.
    zip_of(
        &[
            (
                "tagged_helper.js",
                r#"
                const tag = (strings, v) => ({
                    text: strings[0] + v + strings[1],
                    frozen: Object.isFrozen(strings),
                    lenWritable: Object.getOwnPropertyDescriptor(strings, 'length').writable,
                    rawLeak: Object.prototype.hasOwnProperty.call(strings.raw, 'raw') ? strings.raw.raw : null,
                });
                exports.run = (v) => tag`pre:${v}:post`;
                "#,
            ),
            (
                "handler.js",
                r#"
                exports.handler = async ({ input, writeJson }) => {
                    if (input.parcel && input.parcel.parcel_identifier === 'POISON') {
                        Array.prototype.raw = ['LEAKED'];
                    }
                    const helper = require('./tagged_helper');
                    await writeJson('probe', { tagged: helper.run('ok') });
                };
                "#,
            ),
        ],
        &dir.path("cjs_tagged.zip"),
    );
    zip_of(
        &[("captures.json", r#"{"captures":[]}"#), ("parcel.json", r#"{"parcel_identifier":"POISON"}"#)],
        &dir.path("poison_in.zip"),
    );

    // Single worker thread guarantees sequential invocations run on the exact same thread.
    let mut client = ServeClient::spawn(&dir.0, &["--threads", "1"], &[]);
    let want_cjs = json!({ "global": null, "objProto": null, "arrProto": null, "dateProto": null, "env": null, "reqCache": 0, "modCount": 0 });
    let want_esm = json!({ "global": null, "objProto": null, "env": null, "modRuns": 0 });
    for (id, handler, expected) in [
        (1u64, "cjs_mutate.zip", &want_cjs),
        (2u64, "cjs_mutate.zip", &want_cjs),
        (3u64, "esm_mutate.zip", &want_esm),
        (4u64, "esm_mutate.zip", &want_esm),
        (5u64, "cjs_mutate.zip", &want_cjs),
    ] {
        let out = format!("iso_{id}.zip");
        let resp = client.call(&json!({
            "id": id,
            "args": ["transform", "--input-zip", "empty_in.zip", "--transform-zip", handler, "--output-zip", &out]
        }));
        assert_eq!(resp["exit_code"], 0, "run {id}: {resp}");
        let probe: Value = serde_json::from_slice(&support::entries(&dir.path(&out))["data/probe.json"]).unwrap();
        assert_eq!(&probe["leaked"], expected, "state leaked on run {id}");
    }

    for (id, input) in [(6u64, "poison_in.zip"), (7u64, "empty_in.zip")] {
        let out = format!("tagged_{id}.zip");
        let resp = client.call(&json!({
            "id": id,
            "args": ["transform", "--input-zip", input, "--transform-zip", "cjs_tagged.zip", "--output-zip", &out]
        }));
        assert_eq!(resp["exit_code"], 0, "tagged run {id}: {resp}");
        let probe: Value = serde_json::from_slice(&support::entries(&dir.path(&out))["data/probe.json"]).unwrap();
        assert_eq!(
            probe["tagged"],
            json!({ "text": "pre:ok:post", "frozen": true, "lenWritable": false, "rawLeak": null }),
            "tagged template regression on run {id}"
        );
    }

    let (code, _) = client.finish();
    assert_eq!(code, 0);
}

#[test]
fn serve_transform_enforces_timeout_and_memory_limit_across_repeated_invocations() {
    let dir = Scratch::new();
    dir.lexicon_v2();
    zip_of(&[("captures.json", r#"{"captures":[]}"#)], &dir.path("empty_in.zip"));
    zip_of(&[("handler.js", "export async function handler() { for (;;) {} }\n")], &dir.path("hang.zip"));
    zip_of(&[("handler.js", "export async function handler() { return new Uint8Array(0x7fffffff); }\n")], &dir.path("oom.zip"));
    zip_of(&[("handler.js", "exports.handler = async () => new Uint8Array(0x7fffffff);\n")], &dir.path("cjs_oom.zip"));
    zip_of(
        &[("handler.js", "export async function handler({ writeJson }) { await writeJson('probe', { ok: true }); }\n")],
        &dir.path("ok.zip"),
    );

    let mut client = ServeClient::spawn(&dir.0, &["--threads", "1"], &[]);
    for (idx, (handler, timeout_ms, want_err)) in [
        ("hang.zip", Some(200u64), Some("timed out")),
        ("ok.zip", None, None),
        ("oom.zip", None, Some("out of memory")),
        ("cjs_oom.zip", None, Some("out of memory")),
        ("cjs_oom.zip", None, Some("out of memory")),
        ("ok.zip", None, None),
        ("hang.zip", Some(200u64), Some("timed out")),
        ("ok.zip", None, None),
    ]
    .into_iter()
    .enumerate()
    {
        let id = (idx + 1) as u64;
        let mut req = json!({
            "id": id,
            "args": ["transform", "--input-zip", "empty_in.zip", "--transform-zip", handler, "--output-zip", format!("r{id}.zip")]
        });
        if let Some(ms) = timeout_ms {
            req["timeout_ms"] = json!(ms);
        }
        let resp = client.call(&req);
        match want_err {
            Some(expected) => {
                assert_eq!(resp["exit_code"], 2, "step {id}: {resp}");
                assert!(
                    resp["report"]["error"].as_str().unwrap_or("").to_ascii_lowercase().contains(expected),
                    "step {id}: expected {expected:?} in {resp}"
                );
            }
            None => assert_eq!(resp["exit_code"], 0, "step {id}: {resp}"),
        }
    }

    let (code, _) = client.finish();
    assert_eq!(code, 0);
}

#[test]
fn serve_transform_validate_reuses_schemas_matches_standalone_and_writes_no_csv() {
    let dir = Scratch::new();
    dir.lexicon_source_document();
    support::pack("transform/v2/input", &dir.path("input.zip"));
    support::pack("transform/v2/handler", &dir.path("ok_handler.zip"));

    let conf = dir.path("conf");
    write_file(
        &conf,
        "states/AZ/Pinal/manifest.yaml",
        "\
version: 1
sources:
  assessor:
    mode: direct
    host: example.com
datasets:
  assessor:
    sources: [assessor]
transforms:
  t_bad:
    dataset: assessor
  t_skip:
    dataset: assessor
publications:
  County: [t_bad, t_skip]
",
    );
    write_file(&conf, "states/AZ/Pinal/sources/assessor/prepare/handler.js", "export async function fetch() {}\n");
    write_file(
        &conf,
        "states/AZ/Pinal/transforms/t_bad/handler.js",
        r#"
        export async function handler({ input, writeJson, writeRelationship }) {
            await writeJson('property', { parcel_identifier: input.parcel.parcel_identifier, property_type: 'BogusType' });
            await writeJson('address', input.address);
            await writeJson('orphan', { unused: true });
            await writeRelationship({ type: 'property_has_address', name: 'rel_addr', from: 'property', to: 'address' });
        }
        "#,
    );
    write_file(
        &conf,
        "states/AZ/Pinal/transforms/t_skip/handler.js",
        "export async function handler({ skip }) { skip('NO_RECORD'); }\n",
    );

    // Baseline standalone transform + validate for t_bad
    let t_one = dir.run_with(
        &[
            "--json",
            "transform",
            "--state",
            "AZ",
            "--county",
            "Pinal",
            "--transform",
            "t_bad",
            "--input-zip",
            "input.zip",
            "--embed-captures",
            "--output-zip",
            "bad.zip",
        ],
        &[("ELEPHANT_CLI_CONFIGURATIONS", &conf.to_string_lossy())],
    );
    assert_eq!(t_one.code, 0, "{}", t_one.stderr);
    let v_one = dir.run(&["--json", "validate", "bad.zip", "--output-csv", "bad.csv"]);
    assert_eq!(v_one.code, 1, "{}", v_one.stdout);
    let expected_errors: Vec<Value> = dir
        .rows("bad.csv")
        .into_iter()
        .map(|row| {
            let file_name = Path::new(&row[2]).file_name().unwrap().to_string_lossy().into_owned();
            json!({
                "property_cid": row[0],
                "data_group_cid": row[1],
                "file_path": file_name,
                "error_path": row[3],
                "error_message": row[4],
                "current_value": row[5],
            })
        })
        .collect();
    std::fs::remove_file(dir.path("bad.zip")).unwrap();
    std::fs::remove_file(dir.path("bad.csv")).unwrap();

    // Point TMPDIR at a regular file so any temp dir allocation fails.
    let tmp_blocker = dir.path("tmp-blocker");
    std::fs::write(&tmp_blocker, b"not a dir").unwrap();

    let mut client = ServeClient::spawn(&dir.0, &["--threads", "2"], &[("TMPDIR", &tmp_blocker.to_string_lossy())]);
    let env_conf = json!({ "ELEPHANT_CLI_CONFIGURATIONS": conf.to_string_lossy() });

    // 1. Valid transform --validate offline -> exit 0, writes output zip, structured validation ok.
    let r1 = client.call(&json!({
        "id": 1,
        "args": [
            "--offline", "transform",
            "--input-zip", "input.zip",
            "--transform-zip", "ok_handler.zip",
            "--data-group", "County",
            "--embed-captures",
            "--validate",
            "--output-zip", "ok1.zip"
        ]
    }));
    assert_eq!(r1["exit_code"], 0, "{r1}");
    assert_eq!(r1["report"]["validation"], json!({ "valid": true, "data_groups": 1, "error_count": 0, "errors": [] }));
    assert!(dir.path("ok1.zip").is_file());

    // 2. Remove the on-disk schema cache completely; second request MUST still pass using warm in-memory Schemas!
    std::fs::remove_dir_all(dir.path("schemas")).unwrap();
    let r2 = client.call(&json!({
        "id": 2,
        "args": [
            "--offline", "transform",
            "--input-zip", "input.zip",
            "--transform-zip", "ok_handler.zip",
            "--data-group", "County",
            "--embed-captures",
            "--validate",
            "--output-zip", "ok2.zip"
        ]
    }));
    assert_eq!(r2["exit_code"], 0, "warm cached Schemas should serve offline without disk reload: {r2}");
    assert_eq!(r2["report"]["validation"]["valid"], true);
    assert!(dir.path("ok2.zip").is_file());

    // 3. Invalid transform --validate -> exit 1, no output zip, exact parity with standalone validate!
    let r3 = client.call(&json!({
        "id": 3,
        "args": [
            "--offline", "transform",
            "--state", "AZ", "--county", "Pinal", "--transform", "t_bad",
            "--input-zip", "input.zip",
            "--embed-captures",
            "--validate",
            "--output-zip", "bad.zip"
        ],
        "env": env_conf
    }));
    assert_eq!(r3["exit_code"], 1, "{r3}");
    assert!(!dir.path("bad.zip").exists(), "invalid transform --validate must not write output zip");
    assert!(r3["report"].get("output_zip").is_none(), "{r3}");
    assert!(r3["report"].get("files").is_none(), "{r3}");
    assert_eq!(r3["report"]["validation"]["valid"], false);
    assert_eq!(r3["report"]["validation"]["error_count"], expected_errors.len());
    assert_eq!(r3["report"]["validation"]["errors"], json!(expected_errors));

    // 4. Manifest outcome (skip) with --validate -> exit 1, no validation run, no output zip.
    let r4 = client.call(&json!({
        "id": 4,
        "args": [
            "--offline", "transform",
            "--state", "AZ", "--county", "Pinal", "--transform", "t_skip",
            "--input-zip", "input.zip",
            "--validate",
            "--output-zip", "skip.zip"
        ],
        "env": env_conf
    }));
    assert_eq!(r4["exit_code"], 1, "{r4}");
    assert_eq!(r4["report"]["outcome"], "skipped");
    assert_eq!(r4["report"]["reason"], "NO_RECORD");
    assert!(r4["report"].get("validation").is_none(), "{r4}");
    assert!(!dir.path("skip.zip").exists());

    // Zero CSV files created during the entire serve session!
    let csvs: Vec<_> = std::fs::read_dir(&dir.0)
        .unwrap()
        .flatten()
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "csv"))
        .collect();
    assert!(csvs.is_empty(), "unexpected CSV files created: {csvs:?}");

    // 5. Online schema outage during transform --validate -> exit 2 dependency_unavailable, then recovers!
    let lexicon = support::fixtures().join("lexicon-source-document");
    let manifest_bytes = std::fs::read(lexicon.join("manifest.json")).unwrap();
    let manifest_json: Value = serde_json::from_slice(&manifest_bytes).unwrap();
    let prop_cid = manifest_json["property"]["ipfsCid"].as_str().unwrap().to_string();
    let fail_prop = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let fail_flag = fail_prop.clone();
    let prop_cid_srv = prop_cid.clone();
    let schema_server = http::serve(move |req| {
        if req.path == "/manifest" {
            return http::ok(manifest_bytes.clone());
        }
        let cid = req.path.trim_start_matches("/ipfs/").trim_end_matches("?format=raw");
        if cid == prop_cid_srv && fail_flag.load(Ordering::SeqCst) {
            return http::status(503);
        }
        match std::fs::read(lexicon.join(format!("{cid}.json"))) {
            Ok(bytes) => http::ok(bytes),
            Err(_) => http::status(404),
        }
    });
    let online_cache = dir.path("online-schemas");
    let online_env = json!({
        "ELEPHANT_OFFLINE": "0",
        "ELEPHANT_SCHEMA_CACHE_DIR": online_cache.to_string_lossy(),
        "ELEPHANT_SCHEMA_MANIFEST_URL": format!("{}/manifest", schema_server.url),
        "ELEPHANT_IPFS_GATEWAYS": schema_server.url,
    });
    let r5 = client.call(&json!({
        "id": 5,
        "args": [
            "transform",
            "--input-zip", "input.zip",
            "--transform-zip", "ok_handler.zip",
            "--data-group", "County",
            "--validate",
            "--output-zip", "outage.zip"
        ],
        "env": online_env
    }));
    assert_eq!(r5["exit_code"], 2, "{r5}");
    assert_eq!(r5["report"]["error_kind"], "dependency_unavailable", "{r5}");
    assert!(!dir.path("outage.zip").exists());

    fail_prop.store(false, Ordering::SeqCst);
    let r6 = client.call(&json!({
        "id": 6,
        "args": [
            "transform",
            "--input-zip", "input.zip",
            "--transform-zip", "ok_handler.zip",
            "--data-group", "County",
            "--validate",
            "--output-zip", "recovered.zip"
        ],
        "env": online_env
    }));
    assert_eq!(r6["exit_code"], 0, "{r6}");
    assert_eq!(r6["report"]["validation"]["valid"], true);
    assert!(dir.path("recovered.zip").is_file());

    let (code, _) = client.finish();
    assert_eq!(code, 0);
}
