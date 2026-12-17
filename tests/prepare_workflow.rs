mod support;

use serde_json::{json, Value};
use support::{entries, http, zip_of, Ran, Scratch};

fn list(dir: &Scratch, from: &str, to: &str) -> Ran {
    let mut args = vec![
        "prepare",
        "list",
        "--prepare-zip",
        "flow.zip",
        "--from",
        from,
        "--to",
        to,
        "--output-jsonl",
        "rows.jsonl",
        "--json",
    ];
    if dir.path("params.json").exists() {
        args.extend(["--params", "params.json"]);
    }
    dir.run(&args)
}

fn fetch(dir: &Scratch, input: &str, extra: &[&str]) -> Ran {
    let mut args = vec!["prepare", "fetch", "--prepare-zip", "flow.zip", "--input", input, "--output-zip", "out.zip", "--json"];
    args.extend(extra);
    dir.run(&args)
}

#[test]
fn fetch_runs_an_http_workflow_without_a_browser() {
    let site = http::serve(|_| http::Reply {
        status: 200,
        headers: vec![("Content-Type".into(), "application/json".into())],
        body: br#"{"sale":12}"#.to_vec(),
    });
    let dir = Scratch::new();
    let handler = r#"
        export async function fetch({input, tools}) {
            if ('page' in tools) throw Error('expected HTTP only');
            const response = await tools.http.get(input.url);
            if (response.json().sale !== 12) throw Error('bad sale');
            await tools.capture.save('sales', response);
        }"#;
    zip_of(&[("handler.js", handler)], &dir.path("flow.zip"));
    let url = format!("{}/sale", site.url);
    std::fs::write(dir.path("row.json"), json!({"url":url,"request_identifier":"abc"}).to_string()).unwrap();
    let ran = fetch(&dir, "row.json", &[]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert_eq!(ran.json()["operation"], "fetch");
    let files = entries(&dir.path("out.zip"));
    assert_eq!(files["captures/sales.json"], br#"{"sale":12}"#);
    let manifest: Value = serde_json::from_slice(&files["captures.json"]).unwrap();
    assert_eq!(manifest["captures"][0]["request"]["url"], url);
    assert_eq!(manifest["request_identifier"], "abc");
    let request: Value = serde_json::from_slice(&files["source_http_request.json"]).unwrap();
    assert_eq!(request, manifest["captures"][0]["request"]);
    assert_eq!(site.requests().len(), 1);
}

#[test]
fn list_writes_reusable_rows_for_the_inclusive_window_and_reports_gaps() {
    let dir = Scratch::new();
    let js = r#"export async function list({ from, to, params, tools }) {
        if (tools.page) throw Error('unexpected browser');
        return { rows: [from,to].map(date=>({date, code:params.code})), truncated:true,
                 portalTotal:3, listedCount:2, gaps:['missing page'] };
    }"#;
    zip_of(&[("handler.js", js)], &dir.path("flow.zip"));
    std::fs::write(dir.path("params.json"), r#"{"code":"MTG"}"#).unwrap();
    let ran = list(&dir, "2024-02-29", "2024-03-01");
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    let report = ran.json();
    assert_eq!(report["count"], 2);
    assert_eq!(report["truncated"], true);
    assert_eq!(report["portal_total"], 3);
    assert_eq!(report["listed_count"], 2);
    assert_eq!(report["gaps"], json!(["missing page"]));
    let rows: Vec<Value> = dir.text("rows.jsonl").lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    assert_eq!(Value::Array(rows), json!([{"date":"2024-02-29","code":"MTG"},{"date":"2024-03-01","code":"MTG"}]));
}

#[test]
fn list_rejects_invalid_windows_before_the_workflow_runs() {
    let dir = Scratch::new();
    for (from, to) in [("2025-02-29", "2025-03-01"), ("2025-03-02", "2025-03-01"), ("2025-1-1", "2026-12-12")] {
        let ran = list(&dir, from, to);
        assert_eq!(ran.code, 1, "{}", ran.stderr);
        assert_eq!(ran.json()["error_kind"], "invalid_input");
        assert!(!dir.path("rows.jsonl").exists());
    }
}

#[test]
fn seed_workflow_posts_json_keeps_cookies_and_saves_pdf_bytes() {
    let pdf = include_bytes!("../examples/ocr/input/captures/document.pdf");
    let site = http::serve(|r| match r.path.as_str() {
        "/start?id=012" if r.method == "POST" && r.header("x-parcel") == Some("012") && r.body == br#"{"year":2026}"# => {
            http::Reply {
                status: 200,
                headers: vec![
                    ("Set-Cookie".into(), "ticket=abc; Path=/".into()),
                    ("Content-Type".into(), "application/json; charset=utf-8".into()),
                ],
                body: br#"{"ok":true}"#.to_vec(),
            }
        }
        "/pdf" if r.header("cookie") == Some("ticket=abc") => http::Reply {
            status: 200,
            headers: vec![("Content-Type".into(), "application/octet-stream".into())],
            body: pdf.to_vec(),
        },
        _ => http::status(403),
    });
    let dir = Scratch::new();
    zip_of(
        &[(
            "handler.js",
            r#"
        export async function fetch({ input, tools: { http, capture } }) {
            const start = await http.request(input.source_http_request);
            if (input.parcel.parcel_identifier !== '012' || !input.address || start.status !== 200) throw Error('seed request failed');
            await capture.save('search', start);
            await capture.save('document',await http.get(input.address.pdf));
        }"#,
        )],
        &dir.path("flow.zip"),
    );
    let req = json!({"url":format!("{}/start",site.url),"multiValueQueryString":{"id":["012"]},"method":"POST","headers":{"x-parcel":"012"},"body":null,"json":{"year":2026}});
    let parcel = r#"{"parcel_identifier":"012"}"#;
    zip_of(
        &[
            ("parcel.json", parcel),
            ("address.json", &json!({"pdf":format!("{}/pdf",site.url)}).to_string()),
            ("source_http_request.json", &req.to_string()),
        ],
        &dir.path("seed.zip"),
    );
    let ran = dir.run(&["prepare", "fetch", "--prepare-zip", "flow.zip", "--input", "seed.zip", "--output-zip", "out.zip"]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    let files = entries(&dir.path("out.zip"));
    assert_eq!(files["parcel.json"], parcel.as_bytes());
    assert_eq!(files["captures/document.pdf"], pdf);
    let manifest: Value = serde_json::from_slice(&files["captures.json"]).unwrap();
    assert_eq!(manifest["captures"][0]["request"]["method"], "POST");
    assert_eq!(manifest["captures"][1]["request"]["method"], "GET");
    assert!(!manifest.to_string().contains("ticket=abc"));
}

#[test]
fn a_bad_row_never_replaces_a_previous_listing() {
    let dir = Scratch::new();
    std::fs::write(dir.path("rows.jsonl"), "previous\n").unwrap();
    for bad in ["null", "{request_identifier:42}"] {
        let handler = format!("export function list(){{ return [{{id:'valid'}},{bad}] }}");
        zip_of(&[("handler.js", &handler)], &dir.path("flow.zip"));
        let ran = list(&dir, "2026-01-01", "2026-01-01");
        assert_eq!(ran.code, 2, "{bad}: {}", ran.stdout);
        assert_eq!(ran.json()["error_kind"], "workflow_failed");
        assert_eq!(dir.text("rows.jsonl"), "previous\n");
        assert_eq!(ran.json()["operation"], "list");
        assert!(ran.json()["error"].as_str().unwrap().contains("row"));
    }
}

#[test]
fn a_rate_limit_after_a_capture_reports_retry_after_without_publishing() {
    let site = http::serve(|req| {
        if req.path == "/one" {
            http::ok("first")
        } else {
            http::Reply { status: 429, headers: vec![("Retry-After".into(), "90".into())], body: vec![] }
        }
    });
    let dir = Scratch::new();
    zip_of(
        &[(
            "handler.js",
            r#"export async function fetch({input,tools:{http,capture,logger}}){
        await capture.save('first', await http.get(input.url+'/one'));
        logger.info('requesting second document');
        await capture.save('second', await http.get(input.url+'/two'));
    }"#,
        )],
        &dir.path("flow.zip"),
    );
    std::fs::write(dir.path("record.json"), json!({"url":site.url}).to_string()).unwrap();
    let ran = fetch(&dir, "record.json", &[]);
    assert_eq!(ran.code, 2, "{}", ran.stderr);
    let report = ran.json();
    assert_eq!(report["error_kind"], "rate_limited");
    assert_eq!(report["http_status"], 429);
    assert_eq!(report["retry_after_seconds"], 90);
    assert_eq!(report["input"], "record.json");
    assert!(ran.stderr.contains("requesting second document"));
    assert_eq!(site.requests().len(), 2);
    assert!(!dir.path("out.zip").exists());
}

#[test]
fn an_unreadable_rate_limit_body_cannot_hide_the_retry_delay() {
    let site = http::serve(|_| http::Reply {
        status: 429,
        headers: vec![("Retry-After".into(), "17".into()), ("Content-Encoding".into(), "gzip".into())],
        body: b"invalid gzip".to_vec(),
    });
    let dir = Scratch::new();
    let handler = r#"export async function list({params, tools}) {
        try { await tools.http.get(params.url) } catch {}
        return [];
    }"#;
    zip_of(&[("handler.js", handler)], &dir.path("flow.zip"));
    std::fs::write(dir.path("params.json"), json!({"url":site.url}).to_string()).unwrap();
    let ran = list(&dir, "2026-01-01", "2026-01-01");
    assert_eq!(ran.code, 2, "{}", ran.stdout);
    assert_eq!(ran.json()["error_kind"], "rate_limited");
    assert_eq!(ran.json()["retry_after_seconds"], 17);
    assert!(!dir.path("rows.jsonl").exists());
}

#[test]
fn a_pending_timer_cannot_replace_a_rate_limit_with_a_timeout() {
    let site = http::serve(|_| http::Reply { status: 429, headers: vec![("Retry-After".into(), "80".into())], body: vec![] });
    let dir = Scratch::new();
    let handler = r#"export async function fetch({input, tools}) {
        try { await tools.http.get(input.url) } catch {
            await new Promise(resolve => setTimeout(resolve, 2000))
        }
    }"#;
    zip_of(&[("handler.js", handler)], &dir.path("flow.zip"));
    std::fs::write(dir.path("row.json"), json!({"url":site.url}).to_string()).unwrap();
    let ran = fetch(&dir, "row.json", &["--timeout-ms", "500"]);
    assert_eq!(ran.code, 2, "{}", ran.stdout);
    assert_eq!(ran.json()["error_kind"], "rate_limited");
    assert_eq!(ran.json()["retry_after_seconds"], 80);
    assert!(!dir.path("out.zip").exists());
}

#[test]
fn a_timeout_keeps_the_previous_zip() {
    let dir = Scratch::new();
    zip_of(
        &[("handler.js", "export async function fetch(){ await new Promise(resolve=>setTimeout(resolve,1000)); }")],
        &dir.path("flow.zip"),
    );
    std::fs::write(dir.path("row.json"), "{}").unwrap();
    std::fs::write(dir.path("out.zip"), "keep").unwrap();
    let ran = fetch(&dir, "row.json", &["--timeout-ms", "40"]);
    assert_eq!(ran.code, 2, "{}", ran.stderr);
    assert_eq!(ran.json()["error_kind"], "timeout");
    assert_eq!(dir.text("out.zip"), "keep");
}

#[test]
fn each_listing_row_can_drive_a_separate_fetch_without_session_state() {
    let site = http::serve(|r| match r.path.as_str() {
        "/index" => http::ok(r#"<a href="/details?id=42">42</a>"#),
        "/details?id=42" => http::Reply {
            status: 200,
            headers: vec![("Content-Type".into(), "text/html".into())],
            body: b"<p>Parcel 42</p>".to_vec(),
        },
        _ => http::status(404),
    });
    let dir = Scratch::new();
    let handler = r#"
        export async function list({ params, tools }) {
            const page = await tools.http.get(params.url + '/index');
            const link = tools.cheerio.load(page.text())('a');
            tools.logger.info('found a link');
            return [{ request_identifier: link.text(), url: params.url + link.attr('href') }];
        }
        export async function fetch({ input, tools }) {
            await tools.capture.save('detail', await tools.http.get(input.url));
        }"#;
    zip_of(&[("handler.js", handler)], &dir.path("flow.zip"));
    std::fs::write(dir.path("params.json"), json!({"url":site.url}).to_string()).unwrap();
    let listing = list(&dir, "2026-01-01", "2026-01-01");
    assert_eq!(listing.code, 0, "{}", listing.stderr);
    assert_eq!(listing.json()["count"], 1);
    assert!(listing.stderr.contains("found a link"));
    let fetch = fetch(&dir, "rows.jsonl", &[]);
    assert_eq!(fetch.code, 0, "{}", fetch.stderr);
    let files = entries(&dir.path("out.zip"));
    assert_eq!(files["captures/detail.html"], b"<p>Parcel 42</p>");
    let manifest: Value = serde_json::from_slice(&files["captures.json"]).unwrap();
    assert_eq!(manifest["sourceUrl"], format!("{}/details?id=42", site.url));
    assert_eq!(manifest["captures"][0]["request"]["multiValueQueryString"]["id"], json!(["42"]));
}

#[test]
fn fetch_validates_one_record_and_parameters_before_running_the_handler() {
    let dir = Scratch::new();
    zip_of(&[("handler.js", "export function fetch(){ throw Error('should not run'); }")], &dir.path("flow.zip"));
    for (record, params) in [("[]", "{}"), ("{}", "null"), ("{}\n{}", "{}"), (r#"{"request_identifier":42}"#, "{}")] {
        std::fs::write(dir.path("input.json"), record).unwrap();
        std::fs::write(dir.path("params.json"), params).unwrap();
        let ran = fetch(&dir, "input.json", &["--params", "params.json"]);
        assert_eq!(ran.code, 1, "{}", ran.stderr);
        assert_eq!(ran.json()["error_kind"], "invalid_input");
        assert!(!dir.path("out.zip").exists());
    }
}

#[test]
fn fetch_rejects_invalid_request_archives_before_starting_the_workflow() {
    let dir = Scratch::new();
    zip_of(&[("handler.js", "export function fetch(){ throw Error('should not run'); }")], &dir.path("flow.zip"));
    let name = "source_http_request.json";
    let request = r#"{"url":"https://example.org/"}"#;
    zip_of(&[(name, r#"{"url":"https://example.org/","request_identifier":42}"#)], &dir.path("number.zip"));
    zip_of(&[(name, request), ("../outside", "invalid")], &dir.path("unsafe.zip"));
    std::fs::write(dir.path("bad.zip"), "not a ZIP").unwrap();
    for input in ["number.zip", "unsafe.zip", "bad.zip"] {
        let ran = fetch(&dir, input, &[]);
        assert_eq!(ran.code, 1, "{input}: {}", ran.stdout);
        assert_eq!(ran.json()["error_kind"], "invalid_input");
        assert!(!dir.path("out.zip").exists());
    }
}

#[test]
fn an_early_exit_cannot_commit_an_unfinished_fetch() {
    let dir = Scratch::new();
    let site = http::serve(|_| http::ok("partial"));
    let js = r#"export async function fetch({input,tools:{capture,http}}) {
        await capture.save('first',await http.get(input.url));
        process.exit(0);
    }"#;
    zip_of(&[("handler.js", js)], &dir.path("flow.zip"));
    std::fs::write(dir.path("row.json"), json!({"url":site.url}).to_string()).unwrap();
    let ran = fetch(&dir, "row.json", &[]);
    assert_ne!(ran.code, 0);
    assert!(!dir.path("out.zip").exists());
}

#[test]
fn a_bad_coverage_report_cannot_look_like_an_empty_window() {
    let dir = Scratch::new();
    let js = "export function list() { return {rows:[],truncated:'no',portalTotal:-1,gaps:'unknown'} }";
    zip_of(&[("handler.js", js)], &dir.path("flow.zip"));
    let ran = list(&dir, "2026-01-01", "2026-01-01");
    assert_ne!(ran.code, 0);
    assert!(!dir.path("rows.jsonl").exists());
}

#[test]
fn missing_workflow_files_are_identified_in_errors() {
    let dir = Scratch::new();
    std::fs::write(dir.path("row.json"), "{}").unwrap();
    for (input, missing) in [("absent.json", "absent.json"), ("absent.zip", "absent.zip"), ("row.json", "settings.json")] {
        let ran = fetch(&dir, input, &["--params", "settings.json"]);
        assert_eq!(ran.code, 2);
        assert!(ran.stderr.contains(missing), "{}", ran.stderr);
    }
}

#[test]
fn json_post_body_becomes_a_structured_request_before_sending() {
    let site = http::serve(|_| http::ok("record"));
    let dir = Scratch::new();
    let handler = r#"export async function fetch({input,tools:{http,capture}}) {
        await capture.save('result', await http.request(input));
    }"#;
    zip_of(&[("handler.js", handler)], &dir.path("flow.zip"));
    let body = r#"{"year": 2026,"id":9007199254740991,"large":"9007199254740993"}"#;
    for data in [body, "invalid", "", "null", "[-9007199254740993]"] {
        let request =
            json!({"url":site.url,"method":"POST","body":data,"headers":{"Content-Type":"Application/JSON; charset=utf-8"}});
        std::fs::write(dir.path("row.json"), request.to_string()).unwrap();
        let ran = fetch(&dir, "row.json", &[]);
        if data != body {
            assert_eq!(ran.code, 2, "{}", ran.stdout);
            continue;
        }
        assert_eq!(ran.code, 0, "{}", ran.stderr);
        let manifest: Value = serde_json::from_slice(&entries(&dir.path("out.zip"))["captures.json"]).unwrap();
        let source = &manifest["captures"][0]["request"];
        assert_eq!(source["json"], serde_json::from_str::<Value>(body).unwrap());
        assert_eq!(source["headers"]["content-type"], "application/json");
        assert!(source.get("body").is_none());
    }
    assert_eq!(site.requests().len(), 1);
    assert_eq!(site.requests()[0].body, body.as_bytes());
}

#[cfg(unix)]
#[test]
fn listings_respect_the_umask_and_keep_private_outputs_private() {
    use std::os::unix::fs::PermissionsExt;
    let dir = Scratch::new();
    zip_of(&[("handler.js", "export function list() { return [] }")], &dir.path("flow.zip"));
    let mode = |name| dir.path(name).metadata().unwrap().permissions().mode() & 0o777;
    let run = || list(&dir, "2026-01-01", "2026-01-01");
    assert_eq!(run().code, 0);
    assert_eq!(mode("rows.jsonl"), mode("flow.zip"));
    std::fs::set_permissions(dir.path("rows.jsonl"), std::fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(run().code, 0);
    assert_eq!(mode("rows.jsonl"), 0o600);
}

#[test]
fn a_failed_workflow_keeps_both_log_streams_out_of_the_json_error() {
    let dir = Scratch::new();
    let js = r#"export function list({tools}) {
        tools.logger.info('searching');
        tools.logger.warn('partial response');
        throw Error('missing page');
    }"#;
    zip_of(&[("handler.js", js)], &dir.path("flow.zip"));
    let ran = list(&dir, "2026-01-01", "2026-01-01");
    assert_eq!(ran.code, 2);
    for text in ["searching", "partial response", "missing page"] {
        assert_eq!(ran.stderr.matches(text).count(), 1, "{}", ran.stderr);
    }
    assert!(ran.json()["error"].as_str().unwrap().contains("missing page"));
    assert!(!ran.stdout.contains("searching") && !ran.stdout.contains("partial response"));
}

#[test]
fn request_zip_flows_through_a_standalone_county_group() {
    let dir = Scratch::new();
    dir.lexicon_source_document();
    let site = http::serve(|_| http::Reply {
        status: 200,
        headers: vec![("Content-Type".into(), "text/html".into())],
        body: b"<p>Parcel 42</p>".to_vec(),
    });
    let mut request = json!({"method":"GET","url":format!("{}/detail",site.url),"request_identifier":"42"});
    zip_of(&[("source_http_request.json", &request.to_string())], &dir.path("request.zip"));
    let workflow = r#"export async function fetch({input, tools}) {
        if (input.parcel !== null || input.address !== null || input.request_identifier !== '42') throw Error('wrong input');
        await tools.capture.save('detail', await tools.http.request(input.source_http_request));
    }"#;
    zip_of(&[("handler.js", workflow)], &dir.path("flow.zip"));
    let ran = fetch(&dir, "request.zip", &[]);
    assert_eq!(ran.code, 0, "{} {}", ran.stderr, ran.stdout);
    let files = entries(&dir.path("out.zip"));
    request.as_object_mut().unwrap().remove("request_identifier");
    assert_eq!(serde_json::from_slice::<Value>(&files["source_http_request.json"]).unwrap(), request);
    let handler = r#"export async function handler({input, readCapture}) {
        if (input.address !== null || input.parcel !== null) throw Error('unexpected Seed');
        if (input.captures.request_identifier !== '42' || await readCapture('detail') !== '<p>Parcel 42</p>') throw Error('bad capture');
    }"#;
    zip_of(&[("handler.js", handler)], &dir.path("handler.zip"));
    let ran = dir.run(&[
        "transform",
        "--input-zip",
        "out.zip",
        "--transform-zip",
        "handler.zip",
        "--data-group",
        "County",
        "--embed-captures",
        "--output-zip",
        "county.zip",
    ]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    let checked = dir.run(&["validate", "county.zip"]);
    assert_eq!(checked.code, 0, "{} {}", checked.stderr, dir.text("submit_errors.csv"));
    let hashed = dir.run(&["hash", "county.zip", "--output-car", "county.car", "--json"]);
    assert_eq!(hashed.code, 0, "{}", hashed.stderr);
    let result = hashed.json();
    assert!(result["property_cid"].is_null() && result["group_cid"].is_string(), "{}", hashed.stdout);
    let checked = dir.run(&["validate", "county.car"]);
    assert_eq!(checked.code, 0, "{} {}", checked.stderr, dir.text("submit_errors.csv"));
}

#[test]
fn address_only_zip_preserves_earlier_captures_and_refuses_to_overwrite_them() {
    let dir = Scratch::new();
    let site = http::serve(|_| http::ok("new"));
    let request = json!({"method":"GET", "url":format!("{}/detail",site.url)});
    let address = json!({"source_http_request":request,"request_identifier":"address-1"});
    let old = json!({"name":"prior","path":"captures/prior.html","type":"html"});
    let manifest = json!({"version":2,"sourceUrl":"https://example.org/original","captures":[old]});
    let js = r#"export async function fetch({input,tools}) {
        if(input.parcel !== null || !input.address || input.request_identifier !== 'address-1') throw Error('wrong records');
        await tools.capture.save('new', await tools.http.get(input.url));
    }"#;
    zip_of(&[("handler.js", js)], &dir.path("flow.zip"));
    zip_of(
        &[("address.json", &address.to_string()), ("captures.json", &manifest.to_string()), ("captures/prior.html", "old")],
        &dir.path("input.zip"),
    );
    let ran = fetch(&dir, "input.zip", &[]);
    assert_eq!(ran.code, 0, "{} {}", ran.stderr, ran.stdout);
    let files = entries(&dir.path("out.zip"));
    let saved: Value = serde_json::from_slice(&files["captures.json"]).unwrap();
    assert_eq!(saved["captures"][0], old);
    assert_eq!(saved["captures"][1]["name"], "new");
    assert_eq!(saved["sourceUrl"], manifest["sourceUrl"]);
    assert_eq!(saved["request_identifier"], "address-1");
    assert_eq!(files["captures/prior.html"], b"old");
    assert_eq!(serde_json::from_slice::<Value>(&files["source_http_request.json"]).unwrap(), request);
    let repeated = fetch(&dir, "out.zip", &[]);
    assert_eq!(repeated.code, 2, "{}", repeated.stdout);
    assert_eq!(entries(&dir.path("out.zip")), files);
}

#[test]
fn a_caught_collision_is_not_a_saved_capture() {
    let dir = Scratch::new();
    let site = http::serve(|_| http::Reply {
        status: 200,
        headers: vec![("Content-Type".into(), "text/html".into())],
        body: b"replacement".to_vec(),
    });
    let request = json!({"method":"GET","url":site.url});
    zip_of(&[("source_http_request.json", &request.to_string()), ("captures/detail.html", "original")], &dir.path("input.zip"));
    let js = r#"export async function fetch({input,tools}) {
        try { await tools.capture.save('detail', await tools.http.get(input.url)); } catch {}
    }"#;
    zip_of(&[("handler.js", js)], &dir.path("flow.zip"));
    let ran = fetch(&dir, "input.zip", &[]);
    assert_eq!(ran.code, 2, "{}", ran.stdout);
    assert!(ran.stderr.contains("fetch must save at least one capture"), "{}", ran.stderr);
    assert!(!dir.path("out.zip").exists());
}
