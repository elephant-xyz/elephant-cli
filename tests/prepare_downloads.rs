mod support;

use serde_json::{json, Value};
use support::browser::{endpoint, fetch, list, Chrome};
use support::{entries, http, Scratch};

#[test]
fn page_fetch_preserves_image_bytes_and_request_query() {
    let (url, calls) = endpoint(|call| match call["method"].as_str().unwrap() {
        "Target.attachToTarget" => json!({"sessionId":"sid"}),
        "Runtime.evaluate" => json!({"result":{"value":{
            "url":"https://example.org/image?id=1&id=2",
            "status":200,
            "headers":{"content-type":"image/jpeg; charset=binary"},
            "encoded":"/9gA/9k="
        }}}),
        _ => json!({}),
    });
    let dir = Scratch::new();
    let js = r#"export async function fetch({tools: {page, capture}}) {
        const image = await page.fetch('/image?id=1&id=2')
        if (image.status !== 200 || !image.headers['content-type'].startsWith('image/jpeg')
            || image.body.toString('hex') !== 'ffd800ffd9') throw Error('bad image')
        await capture.save('page-0001', image)
    }"#;
    let ran = fetch(&dir, js, &["--cdp-url", &url, "--target-id", "mine"]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    let files = entries(&dir.path("out.zip"));
    assert_eq!(files["captures/page-0001.jpg"], [255, 216, 0, 255, 217]);
    let source: Value = serde_json::from_slice(&files["source_http_request.json"]).unwrap();
    assert_eq!(source, json!({"method":"GET","url":"https://example.org/image","multiValueQueryString":{"id":["1","2"]}}));
    calls.join().unwrap();
}

#[test]
fn a_blob_cannot_be_recorded_as_an_http_source() {
    let (url, calls) = endpoint(|call| match call["method"].as_str().unwrap() {
        "Target.attachToTarget" => json!({"sessionId":"sid"}),
        "Runtime.evaluate" => json!({"result":{"value":{
            "url":"blob:https://example.org/id","status":200,"headers":{},"encoded":"eHl6"
        }}}),
        _ => json!({}),
    });
    let dir = Scratch::new();
    let js = r#"export async function fetch({tools: {page, capture}}) {
        const blob = await page.fetch('blob:https://example.org/id')
        if (blob.text() !== 'xyz') throw Error('unreadable blob')
        await capture.save('scan', blob)
    }"#;
    let ran = fetch(&dir, js, &["--cdp-url", &url, "--target-id", "mine"]);
    calls.join().unwrap();
    assert_eq!(ran.code, 2, "{}", ran.stdout);
    assert!(ran.stderr.contains("HTTP or HTTPS"), "{}", ran.stderr);
    assert!(!dir.path("out.zip").exists());
}

#[test]
fn a_json_record_number_cannot_be_rounded_in_the_capture_manifest() {
    let (url, calls) = endpoint(|_| {
        let reply = json!({"url":"https://example.org/scan","status":200,"headers":{},"encoded":"eHl6"});
        json!({"type":"success","result":{"type":"string","value":reply.to_string()}})
    });
    let dir = Scratch::new();
    let js = r#"export async function fetch({tools: {page, capture}}) {
        await capture.save('scan', await page.fetch('/scan', {
            method: 'POST', headers: {'Content-Type':'application/json'}, body: '{"records":[9007199254740993]}'
        }))
    }"#;
    let ran = fetch(&dir, js, &["--bidi-url", &url, "--target-id", "mine"]);
    let commands = calls.join().unwrap();
    assert_eq!(ran.code, 2, "{}", ran.stdout);
    assert!(ran.stderr.contains("safe integer"), "{}", ran.stderr);
    assert!(commands.is_empty());
    assert!(!dir.path("out.zip").exists());
}

#[test]
fn browser_form_posts_record_the_body_and_detect_generic_pdf_downloads() {
    let (url, calls) = endpoint(|call| match call["method"].as_str().unwrap() {
        "Target.attachToTarget" => json!({"sessionId":"sid"}),
        "Runtime.evaluate" => json!({"result":{"value":{
            "url":"https://example.org/copy",
            "status":200,
            "headers":{"content-type":"application/octet-stream"},
            "encoded":"JVBERi0xLjQK"
        }}}),
        _ => json!({}),
    });
    let dir = Scratch::new();
    let js = r#"export async function fetch({tools: {page, capture}}) {
        await capture.save('copy', await page.fetch('/copy', {method: 'POST', body: 'id=123'}))
    }"#;
    let ran = fetch(&dir, js, &["--cdp-url", &url, "--target-id", "mine"]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    let files = entries(&dir.path("out.zip"));
    assert_eq!(files.get("captures/copy.pdf").map(Vec::as_slice), Some(b"%PDF-1.4\n".as_slice()));
    let source: Value = serde_json::from_slice(&files["source_http_request.json"]).unwrap();
    assert_eq!(
        source,
        json!({"method":"POST","url":"https://example.org/copy","headers":{"content-type":"application/x-www-form-urlencoded"},"body":"id=123"})
    );
    calls.join().unwrap();
}

#[test]
fn browser_downloads_reject_more_than_64_mib_after_decompression() {
    let Some(chrome) = Chrome::start() else { return };
    let site = http::serve(|r| {
        if r.path != "/large" {
            return http::ok("<p>viewer</p>");
        }
        let mut body = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        std::io::copy(&mut std::io::Read::take(std::io::repeat(0), (64 << 20) + 1), &mut body).unwrap();
        http::Reply { status: 200, headers: vec![("Content-Encoding".into(), "gzip".into())], body: body.finish().unwrap() }
    });
    let dir = Scratch::new();
    let js = r#"export async function fetch({tools: {page}}) {
        await page.goto('SITE')
        await page.fetch('/large')
    }"#
    .replace("SITE", &site.url);
    let ran = fetch(&dir, &js, &["--cdp-url", &chrome.url, "--timeout-ms", "15000"]);
    assert_eq!(ran.code, 2, "{}", ran.stderr);
    assert!(ran.stderr.contains("64 MiB"), "{}", ran.stderr);
    assert!(!dir.path("out.zip").exists());
}

#[test]
fn a_caught_browser_rate_limit_still_stops_the_workflow() {
    let (url, calls) = endpoint(|call| {
        assert_eq!(call["method"], "script.evaluate");
        let reply = json!({"url":"https://example.org/scan","status":429,"headers":{"retry-after":"45"},"encoded":""});
        json!({"type":"success","result":{"type":"string","value":reply.to_string()}})
    });
    let dir = Scratch::new();
    let js = r#"export async function fetch({tools: {page, capture}}) {
        try { await Promise.all([page.fetch('/scan'), page.fetch('/next')]) } catch {}
        await capture.html('fallback')
    }"#;
    let ran = fetch(&dir, js, &["--bidi-url", &url, "--target-id", "mine", "--json"]);
    assert_eq!(ran.code, 2, "{}", ran.stdout);
    assert_eq!(ran.json()["error_kind"], "rate_limited", "{}", ran.stdout);
    assert_eq!(ran.json()["retry_after_seconds"], 45);
    assert!(!dir.path("out.zip").exists());
    assert_eq!(calls.join().unwrap().len(), 1);
}

/// Answers with this status and a body that ends too early.
fn cut_off(status: u16) -> http::Reply {
    http::Reply { status, headers: vec![("Content-Encoding".into(), "gzip".into())], body: vec![0x1f, 0x8b, 8, 0] }
}

fn refusing_site() -> http::Server {
    http::serve(|r| match r.path.as_str() {
        "/refused" => http::Reply { status: 403, headers: vec![], body: b"no".to_vec() },
        "/refused-cut" => cut_off(403),
        "/cut" => cut_off(200),
        _ => http::ok("<p>record</p>"),
    })
}

const REFUSALS: [(&str, &str, Option<u16>); 5] = [
    (r#"["/record", "/refused"]"#, "throw Error('no record')", Some(403)),
    (r#"["/refused", "/record"]"#, "throw Error('no record')", None),
    (r#"["/refused"]"#, "", Some(403)),
    (r#"["/refused-cut"]"#, "", Some(403)),
    (r#"["/refused", "/cut"]"#, "", None),
];

#[test]
fn a_failed_workflow_names_the_http_error_it_was_last_answered_with() {
    let site = refusing_site();
    for (paths, end, status) in REFUSALS {
        let js = r#"export async function fetch({tools: {http}}) {
            for (const path of PATHS) await http.get('SITE' + path)
            END
        }"#
        .replace("PATHS", paths)
        .replace("END", end)
        .replace("SITE", &site.url);
        let ran = fetch(&Scratch::new(), &js, &["--json"]);
        assert_eq!(ran.code, 2, "{}", ran.stderr);
        assert_eq!(ran.json()["error_kind"], "workflow_failed");
        assert_eq!(ran.json()["http_status"], json!(status), "{paths}");
    }
}

#[test]
fn a_list_without_usable_rows_names_the_http_error_too() {
    let site = refusing_site();
    for rows in ["{error: 'no'}", "[null]"] {
        let dir = Scratch::new();
        let js = "await arguments[0].tools.http.get('SITE/refused'); return {rows: ROWS}"
            .replace("ROWS", rows)
            .replace("SITE", &site.url);
        let ran = list(&dir, &js, &["--json"]);
        assert_eq!(ran.code, 2, "{}", ran.stderr);
        assert_eq!(ran.json()["http_status"], 403, "{rows}: {}", ran.stdout);
        assert!(!dir.path("rows.jsonl").exists());
    }
}

#[test]
fn a_failed_page_fetch_names_the_http_error_too() {
    let Some(chrome) = Chrome::start() else { return };
    let site = refusing_site();
    for (paths, end, status) in REFUSALS {
        let js = r#"export async function fetch({tools: {page}}) {
            await page.goto('SITE/record')
            for (const path of PATHS) await page.fetch(path)
            END
        }"#
        .replace("PATHS", paths)
        .replace("END", end)
        .replace("SITE", &site.url);
        let ran = fetch(&Scratch::new(), &js, &["--cdp-url", &chrome.url, "--json"]);
        assert_eq!(ran.code, 2, "{}", ran.stderr);
        assert_eq!(ran.json()["http_status"], json!(status), "{paths}: {}", ran.stdout);
    }
}

#[test]
fn browser_post_uses_the_tab_cookie_without_recording_it_or_private_headers() {
    let Some(chrome) = Chrome::start() else { return };
    let site = http::serve(|r| match r.path.as_str() {
        "/" => http::Reply {
            status: 200,
            headers: vec![("Set-Cookie".into(), "ticket=secret; HttpOnly".into()), ("Content-Type".into(), "text/html".into())],
            body: b"<p>viewer</p>".to_vec(),
        },
        "/download"
            if r.method == "POST"
                && r.header("cookie") == Some("ticket=secret")
                && r.header("x-id") == Some("private")
                && r.header("content-type") == Some("application/json")
                && r.body == br#"{"page":1}"# =>
        {
            http::Reply {
                status: 200,
                headers: vec![("Content-Type".into(), "image/png".into())],
                body: vec![137, 80, 78, 71, 0, 255],
            }
        }
        _ => http::status(403),
    });
    let dir = Scratch::new();
    let js = r#"export async function fetch({tools: {page, capture}}) {
        await page.goto('SITE')
        const reply = await page.fetch('/download', {
            method: 'POST', headers: { 'X-Id': 'private', 'Content-Type': 'application/json' },
            body: JSON.stringify({ page: 1 })
        })
        await capture.save('scan', reply)
    }"#
    .replace("SITE", &site.url);
    let ran = fetch(&dir, &js, &["--cdp-url", &chrome.url, "--timeout-ms", "10000"]);
    assert_eq!(ran.code, 0, "{} {:?}", ran.stderr, site.requests());
    let files = entries(&dir.path("out.zip"));
    assert_eq!(files["captures/scan.png"], [137, 80, 78, 71, 0, 255]);
    let source: Value = serde_json::from_slice(&files["source_http_request.json"]).unwrap();
    assert_eq!(
        source,
        json!({"method":"POST","url":format!("{}/download",site.url),"headers":{"content-type":"application/json"},"json":{"page":1}})
    );
}
