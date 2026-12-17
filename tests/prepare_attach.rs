//! Local WebSocket peers exercise the real browser protocols without requiring a browser.
mod support;
use serde_json::{json, Value};
use support::{
    browser::{endpoint, fetch},
    entries, zip_of, Scratch,
};

#[test]
fn fetch_attaches_to_the_named_cdp_tab_and_leaves_it_open() {
    let mut navigation_errors = ["Execution context was destroyed.", "Inspected target navigated or closed"].into_iter();
    let (url, calls) = endpoint(move |call| match call["method"].as_str().unwrap() {
        "Target.attachToTarget" => {
            assert_eq!(call["params"]["targetId"], "mine");
            json!({"sessionId":"sid"})
        }
        "Runtime.evaluate" => {
            assert_eq!(call["sessionId"], "sid");
            let expr = call["params"]["expression"].as_str().unwrap();
            if expr.contains("querySelector") {
                if let Some(error) = navigation_errors.next() {
                    return json!(error);
                }
                return json!({"result":{"type":"boolean","value":true}});
            }
            let value = if expr.contains("outerHTML") { "<p>abc</p>" } else { "https://example.org/parcel" };
            json!({"result":{"type":"string","value":value}})
        }
        _ => json!({}),
    });
    let dir = Scratch::new();
    let js =
        "export async function fetch({ tools }) { await tools.page.waitForSelector('p'); await tools.capture.html('property'); }";
    let ran = fetch(&dir, js, &["--cdp-url", &url, "--target-id", "mine", "--timeout-ms", "2000"]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert_eq!(entries(&dir.path("out.zip"))["captures/property.html"], b"<p>abc</p>");
    for call in calls.join().unwrap() {
        assert!(!matches!(call["method"].as_str(), Some("Target.closeTarget" | "Target.createTarget" | "Browser.close")));
    }
}

#[test]
fn cdp_removes_its_own_tab_on_navigation_failure() {
    let (url, calls) = endpoint(|call| match call["method"].as_str().unwrap() {
        "Target.createTarget" => json!({"targetId":"scratch"}),
        "Target.attachToTarget" => json!({"sessionId":"sid"}),
        "Page.navigate" => json!({"errorText":"net::ERR_ABORTED"}),
        _ => json!({}),
    });
    let dir = Scratch::new();
    let js = "export async function fetch({ tools }) { await tools.page.goto('https://example.org'); }";
    let ran = fetch(&dir, js, &["--cdp-url", &url]);
    assert!(ran.stderr.contains("ERR_ABORTED"), "{}", ran.stderr);
    assert!(!dir.path("out.zip").exists());
    let calls = calls.join().unwrap();
    let last = calls.last().unwrap();
    assert_eq!(last["method"], "Target.closeTarget");
    assert!(last.get("sessionId").is_none());
    assert_eq!(last["params"]["targetId"], "scratch");
}

#[test]
fn bidi_navigates_in_a_temporary_context_and_disconnects_from_the_session() {
    let mut navigating = true;
    let (url, calls) = endpoint(move |call| match call["method"].as_str().unwrap() {
        "browsingContext.create" => json!({"context":"temp"}),
        "browsingContext.navigate" => {
            assert_eq!(call["params"]["context"], "temp");
            assert_eq!(call["params"]["wait"], "complete");
            json!({"url":"https://example.org"})
        }
        "script.evaluate" => {
            assert_eq!(call["params"]["target"]["context"], "temp");
            assert_eq!(call["params"]["awaitPromise"], true);
            let expr = call["params"]["expression"].as_str().unwrap();
            if expr.contains("querySelector") {
                if std::mem::take(&mut navigating) {
                    return json!("DiscardedBrowsingContextError: Browsing context was discarded");
                }
                return json!({"type":"success","realm":"2","result":{"type":"string","value":"true"}});
            }
            let value = if expr.contains("outerHTML") { "<p>hello</p>" } else { "https://example.org" };
            json!({"type":"success","realm":"1","result":{"type":"string","value":json!(value).to_string()}})
        }
        "session.subscribe" => json!({"subscription":"sub"}),
        "network.addDataCollector" => json!({"collector":"cache"}),
        "session.unsubscribe" | "network.removeDataCollector" | "browsingContext.close" => json!({}),
        method => panic!("unexpected BiDi command {method}"),
    });
    let dir = Scratch::new();
    let js = r#"export async function fetch({ tools }) {
        await tools.page.goto('https://example.org');
        await tools.page.waitForSelector('p');
        await tools.capture.html('property');
    }"#;
    let ran = fetch(&dir, js, &["--bidi-url", &url, "--timeout-ms", "2000"]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert_eq!(entries(&dir.path("out.zip"))["captures/property.html"], b"<p>hello</p>");
    let calls = calls.join().unwrap();
    assert!(calls.iter().any(|call| call["method"] == "browsingContext.navigate"));
    let last = calls.last().unwrap();
    assert_eq!(last["method"], "browsingContext.close");
    assert_eq!(last["params"]["context"], "temp");
}

#[test]
fn cdp_list_cannot_return_stale_data_while_the_next_page_is_loading() {
    let (url, calls) = endpoint(|call| match call["method"].as_str().unwrap() {
        "Target.attachToTarget" => json!({"sessionId":"sid"}),
        "Page.navigate" => json!({"loaderId":"pending","frameId":"main","events":[
            {"method":"Page.frameNavigated","params":{"frame":{"id":"main","loaderId":"old"}}},
            {"method":"Page.lifecycleEvent","params":{"name":"load","frameId":"main","loaderId":"old"}},
            {"method":"Page.frameNavigated","params":{"frame":{"id":"main","loaderId":"pending"}}},
            {"method":"Page.frameNavigated","params":{"frame":{"id":"child","loaderId":"other"}}},
            {"method":"Page.lifecycleEvent","params":{"name":"load","frameId":"child","loaderId":"other"}}
        ]}),
        _ => json!({}),
    });
    let dir = Scratch::new();
    let js = "export async function list({ tools }) { await tools.page.goto('https://example.org'); return { rows: [] }; }";
    zip_of(&[("handler.js", js)], &dir.path("handler.zip"));
    let ran = dir.run(&[
        "prepare",
        "list",
        "--prepare-zip",
        "handler.zip",
        "--from",
        "2026-01-01",
        "--to",
        "2026-01-02",
        "--output-jsonl",
        "rows.jsonl",
        "--cdp-url",
        &url,
        "--target-id",
        "mine",
        "--timeout-ms",
        "800",
        "--json",
    ]);
    assert_eq!(ran.code, 2, "{}", ran.stderr);
    assert_eq!(ran.json()["error_kind"], "timeout", "{}", ran.stderr);
    assert!(!dir.path("rows.jsonl").exists());
    assert!(calls.join().unwrap().iter().any(|call| call["method"] == "Page.navigate"));
}

#[test]
fn cdp_follows_a_redirect_before_the_original_document_loads() {
    let (url, calls) = endpoint(|call| match call["method"].as_str().unwrap() {
        "Target.attachToTarget" => json!({"sessionId":"sid"}),
        "Page.navigate" => json!({"loaderId":"first","frameId":"main","events":[
            {"method":"Page.frameNavigated","params":{"frame":{"id":"main","loaderId":"first"}}},
            {"method":"Page.frameNavigated","params":{"frame":{"id":"main","loaderId":"second"}}},
            {"method":"Page.lifecycleEvent","params":{"name":"load","frameId":"main","loaderId":"second"}}
        ]}),
        "Runtime.evaluate" => json!({"result":{"value":"https://example.org/redirected"}}),
        _ => json!({}),
    });
    let dir = Scratch::new();
    let js = "export async function fetch({tools}) { await tools.page.goto('https://example.org'); await tools.capture.html('page'); }";
    let ran = fetch(&dir, js, &["--cdp-url", &url, "--target-id", "mine", "--timeout-ms", "1200"]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    calls.join().unwrap();
}

#[test]
fn bidi_reports_a_missing_borrowed_context_without_replacing_it() {
    let (url, calls) = endpoint(|call| {
        assert_eq!(call["method"], "script.evaluate");
        assert_eq!(call["params"]["target"]["context"], "borrowed");
        json!("tab was closed")
    });
    let dir = Scratch::new();
    let ran = fetch(
        &dir,
        "export async function fetch({ tools }) { await tools.page.content(); }",
        &["--bidi-url", &url, "--target-id", "borrowed"],
    );
    assert_eq!(ran.code, 2);
    assert!(ran.stderr.contains("tab was closed"), "{}", ran.stderr);
    assert_eq!(calls.join().unwrap().len(), 1);
}

#[test]
fn screenshot_saves_the_current_viewport_as_png_on_both_protocols() {
    for flag in ["--cdp-url", "--bidi-url"] {
        let (url, calls) = endpoint(move |call| match call["method"].as_str().unwrap() {
            "Target.attachToTarget" => json!({"sessionId":"sid"}),
            "Runtime.evaluate" => json!({"result":{"value":"https://example.org/view"}}),
            "script.evaluate" => json!({"result":{"value":"\"https://example.org/view\""}}),
            "Page.captureScreenshot" | "browsingContext.captureScreenshot" => {
                if flag == "--bidi-url" {
                    assert_eq!(call["params"]["context"], "mine");
                } else {
                    assert_eq!(call["sessionId"], "sid");
                }
                json!({"data":"iVBORw0KGgo="})
            }
            _ => json!({}),
        });
        let dir = Scratch::new();
        let ran = fetch(
            &dir,
            r#"export async function fetch({ tools }) {
            const png = await tools.page.screenshot()
            if (png.length !== 8 || png[0] !== 137) throw Error('missing PNG bytes')
            await tools.capture.save('viewport', png)
        }"#,
            &[flag, &url, "--target-id", "mine"],
        );
        calls.join().unwrap();
        assert_eq!(ran.code, 0, "{}", ran.stderr);
        let files = entries(&dir.path("out.zip"));
        assert_eq!(files["captures/viewport.png"], b"\x89PNG\r\n\x1a\n");
        let request: Value = serde_json::from_slice(&files["source_http_request.json"]).unwrap();
        assert_eq!(request["url"], "https://example.org/view");
    }
}

#[test]
fn goto_returns_the_loaded_document_even_with_iframes_and_redirects() {
    let (url, calls) = endpoint(|call| match call["method"].as_str().unwrap() {
        "Target.attachToTarget" => json!({"sessionId":"sid"}),
        "Page.navigate" => json!({"loaderId":"first","frameId":"main","events":[
            {"method":"Page.frameNavigated","params":{"frame":{"id":"main","loaderId":"first"}}},
            {"method":"Network.responseReceived","params":{"frameId":"main","type":"Document","loaderId":"final","requestId":"r","response":{
                "status":201,"url":"https://example.org/landing","headers":{"Content-Type":"application/json","X-Test":"ok"}
            }}},
            {"method":"Page.frameNavigated","params":{"frame":{"id":"main","loaderId":"final"}}},
            {"method":"Network.responseReceived","params":{"frameId":"child","type":"Document","loaderId":"child","response":{"status":404}}},
            {"method":"Page.lifecycleEvent","params":{"name":"load","frameId":"main","loaderId":"final"}}
        ]}),
        "Network.getResponseBody" => {
            assert_eq!(call["params"]["requestId"], "r");
            json!({"body":"{\"id\":123}","base64Encoded":false})
        }
        _ => json!({}),
    });
    let dir = Scratch::new();
    let ran = fetch(
        &dir,
        r#"export async function fetch({tools}) {
        const r = await tools.page.goto('https://example.org')
        if (r.status !== 201 || r.headers['x-test'] !== 'ok' || r.json().id !== 123 ||
            r.url !== 'https://example.org/landing') throw Error('wrong response')
        await tools.capture.save('landing', r)
    }"#,
        &["--cdp-url", &url, "--target-id", "mine"],
    );
    calls.join().unwrap();
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert_eq!(entries(&dir.path("out.zip"))["captures/landing.json"], br#"{"id":123}"#);
}

#[test]
fn navigation_timeout_leaves_time_to_recover_in_the_handler() {
    let (url, calls) = endpoint(|call| match call["method"].as_str().unwrap() {
        "Target.attachToTarget" => json!({"sessionId":"sid"}),
        "Page.navigate" => json!({"loaderId":"pending","frameId":"main"}),
        "Runtime.evaluate" => json!({"result":{"value":"https://example.org/timeout"}}),
        _ => json!({}),
    });
    let dir = Scratch::new();
    let ran = fetch(
        &dir,
        r#"export async function fetch({tools}) {
        try { await tools.page.goto('https://example.org', {timeoutMs: 150}) }
        catch (err) {
            if (!/timed out/i.test(err.message)) throw err
            await tools.capture.html('timeout')
        }
    }"#,
        &["--cdp-url", &url, "--target-id", "mine", "--timeout-ms", "1600"],
    );
    calls.join().unwrap();
    assert_eq!(ran.code, 0, "{}", ran.stderr);
}

#[test]
fn bidi_returns_the_navigation_response_and_releases_only_its_own_subscription_and_collector() {
    let (url, calls) = endpoint(|call| match call["method"].as_str().unwrap() {
        "session.subscribe" => json!({"subscription":"sub"}),
        "network.addDataCollector" => json!({"collector":"ours"}),
        "browsingContext.navigate" => json!({"navigation":"n","url":"https://example.org/image","events":[
            {"method":"network.responseCompleted","params":{"navigation":"n","context":"mine","request":{"request":"req"},"response":{
                "url":"https://example.org/image","status":200,"headers":[{"name":"Content-Type","value":{"type":"string","value":"image/png"}}]
            }}},
            {"method":"network.responseCompleted","params":{"navigation":"other","context":"other","response":{"status":404}}}
        ]}),
        "network.getData" => {
            assert_eq!(call["params"]["request"], "req");
            json!({"bytes":{"type":"base64","value":"iVBORw=="}})
        }
        _ => json!({}),
    });
    let dir = Scratch::new();
    let ran = fetch(
        &dir,
        r#"export async function fetch({tools}) {
        const r = await tools.page.goto('https://example.org/image')
        await tools.capture.save('image', r)
    }"#,
        &["--bidi-url", &url, "--target-id", "mine"],
    );
    let calls = calls.join().unwrap();
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert_eq!(entries(&dir.path("out.zip"))["captures/image.png"], b"\x89PNG");
    assert!(calls.iter().any(|c| c["method"] == "session.unsubscribe" && c["params"]["subscriptions"] == json!(["sub"])));
    assert!(calls.iter().any(|c| c["method"] == "network.removeDataCollector" && c["params"]["collector"] == "ours"));
}

#[test]
fn page_fetch_accepts_a_download_larger_than_one_default_protocol_frame() {
    let (url, calls) = endpoint(|call| match call["method"].as_str().unwrap() {
        "Target.attachToTarget" => json!({"sessionId":"sid"}),
        "Runtime.evaluate" => json!({"result":{"value":{
            "url":"https://example.org/document","status":200,"headers":{},"encoded":"AAAA".repeat(4 << 20)
        }}}),
        _ => json!({}),
    });
    let dir = Scratch::new();
    let ran = support::browser::list(
        &dir,
        "return [{bytes: (await page.fetch('/document')).body.length}]",
        &["--cdp-url", &url, "--target-id", "mine"],
    );
    calls.join().unwrap();
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert_eq!(dir.text("rows.jsonl").trim(), r#"{"bytes":12582912}"#);
}

#[test]
fn older_bidi_sessions_can_still_use_the_dom_when_response_collection_is_unavailable() {
    let (url, calls) = endpoint(|call| match call["method"].as_str().unwrap() {
        "session.subscribe" => json!({"subscription":"sub"}),
        "network.addDataCollector" => json!("unknown command"),
        "browsingContext.navigate" => json!({"navigation":"n","url":"https://example.org/","events":[
            {"method":"network.responseCompleted","params":{"navigation":"n","context":"mine","response":{
                "url":"https://example.org/","status":200,"headers":[]
            }}}
        ]}),
        "script.evaluate" => json!({"result":{"value":"\"https://example.org/\""}}),
        _ => json!({}),
    });
    let dir = Scratch::new();
    let ran = support::browser::list(
        &dir,
        r#"
        const r = await page.goto('https://example.org/')
        try { r.text() } catch (e) {
          if (!e.message.includes('network.addDataCollector')) throw e
          return [{status:r.status, url:page.url()}]
        }
        throw Error('missing body appeared readable')
    "#,
        &["--bidi-url", &url, "--target-id", "mine"],
    );
    calls.join().unwrap();
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert_eq!(dir.text("rows.jsonl").trim(), r#"{"status":200,"url":"https://example.org/"}"#);
}

#[test]
fn navigation_body_retrieval_is_part_of_the_navigation_timeout() {
    let (url, calls) = endpoint(|call| match call["method"].as_str().unwrap() {
        "Target.attachToTarget" => json!({"sessionId":"sid"}),
        "Page.navigate" => json!({"loaderId":"L","frameId":"main","events":[
            {"method":"Network.responseReceived","params":{"type":"Document","frameId":"main","loaderId":"L","requestId":"R",
                "response":{"status":200,"url":"https://example.org/"}}},
            {"method":"Page.lifecycleEvent","params":{"frameId":"main","loaderId":"L","name":"load"}}
        ]}),
        "Network.getResponseBody" => {
            std::thread::sleep(std::time::Duration::from_millis(400));
            json!({"body":"late"})
        }
        _ => json!({}),
    });
    let dir = Scratch::new();
    let ran = support::browser::list(
        &dir,
        "await page.goto('https://example.org/', { timeoutMs: 200 }); return [];",
        &["--cdp-url", &url, "--target-id", "mine", "--json"],
    );
    calls.join().unwrap();
    assert_eq!(ran.code, 2, "{}", ran.stdout);
    assert!(ran.json()["error"].as_str().unwrap().contains("timed out"));
}

fn check_rate_limit(url: &str) {
    let dir = Scratch::new();
    let ran = support::browser::list(
        &dir,
        "try { await page.goto('https://example.org/', {timeoutMs: 300}) } catch {} return [];",
        &["--cdp-url", url, "--target-id", "mine", "--json"],
    );
    assert_eq!(ran.code, 2, "{}", ran.stdout);
    assert_eq!(ran.json()["error_kind"], "rate_limited");
    assert_eq!(ran.json()["retry_after_seconds"], 13);
    assert!(!dir.path("rows.jsonl").exists());
}

#[test]
fn a_rate_limited_document_stops_the_workflow_before_slow_subresources_finish() {
    let (url, calls) = endpoint(|call| match call["method"].as_str().unwrap() {
        "Target.attachToTarget" => json!({"sessionId":"sid"}),
        "Page.navigate" => json!({"loaderId":"L","frameId":"main","events":[
            {"method":"Network.responseReceived","params":{"type":"Document","frameId":"main","loaderId":"L",
                "response":{"url":"https://example.org/","status":429,"headers":{"Retry-After":"13"}}}}
        ]}),
        _ => json!({}),
    });
    check_rate_limit(&url);
    calls.join().unwrap();
}

#[test]
fn an_empty_rate_limit_response_takes_precedence_over_chromes_navigation_error() {
    let (url, calls) = endpoint(|call| match call["method"].as_str().unwrap() {
        "Target.attachToTarget" => json!({"sessionId":"sid"}),
        "Page.navigate" => json!({"errorText":"net::ERR_HTTP_RESPONSE_CODE_FAILURE","loaderId":"L","frameId":"main","events":[
            {"method":"Network.responseReceived","params":{"type":"Document","frameId":"main","loaderId":"L",
                "response":{"url":"https://example.org/","status":429,"headers":{"Retry-After":"13"}}}}
        ]}),
        _ => json!({}),
    });
    check_rate_limit(&url);
    calls.join().unwrap();
}

#[test]
fn a_rate_limited_replacement_document_stops_the_workflow_too() {
    let (url, calls) = endpoint(|call| match call["method"].as_str().unwrap() {
        "Target.attachToTarget" => json!({"sessionId":"sid"}),
        "Page.navigate" => json!({"loaderId":"L","frameId":"main","events":[
            {"method":"Page.frameNavigated","params":{"frame":{"id":"main","loaderId":"L"}}},
            {"method":"Network.responseReceived","params":{"type":"Document","frameId":"main","loaderId":"next",
                "response":{"url":"https://example.org/limit","status":429,"headers":{"Retry-After":"13"}}}},
            {"method":"Page.frameNavigated","params":{"frame":{"id":"main","loaderId":"next"}}}
        ]}),
        _ => json!({}),
    });
    check_rate_limit(&url);
    calls.join().unwrap();
}

#[test]
fn bidi_preserves_a_rate_limit_when_the_document_never_finishes_loading() {
    let (url, calls) = endpoint(|call| match call["method"].as_str().unwrap() {
        "session.subscribe" => {
            assert!(call["params"]["events"].as_array().unwrap().contains(&json!("network.responseStarted")));
            json!({"subscription":"sub"})
        }
        "network.removeDataCollector" => json!({"noReply":true}),
        "network.addDataCollector" => json!({"collector":"ours"}),
        "browsingContext.navigate" => json!({"noReply":true,"events":[
            {"method":"network.responseStarted","params":{"navigation":"n","context":"mine","response":{
                "url":"https://example.org/","status":429,"headers":[{"name":"Retry-After","value":{"type":"string","value":"13"}}]
            }}}
        ]}),
        _ => json!({}),
    });
    let dir = Scratch::new();
    let ran = support::browser::list(
        &dir,
        "try { await page.goto('https://example.org/') } catch {} return [];",
        &["--bidi-url", &url, "--target-id", "mine", "--json", "--timeout-ms", "900"],
    );
    let commands = calls.join().unwrap();
    assert!(commands.iter().any(|c| c["method"] == "session.unsubscribe"));
    assert_eq!(ran.code, 2, "{}", ran.stdout);
    assert_eq!(ran.json()["error_kind"], "rate_limited");
    assert_eq!(ran.json()["retry_after_seconds"], 13);
    assert!(!dir.path("rows.jsonl").exists());
}

#[test]
fn an_empty_http_error_page_still_exposes_its_status_and_headers() {
    let (url, calls) = endpoint(|call| match call["method"].as_str().unwrap() {
        "Target.attachToTarget" => json!({"sessionId":"sid"}),
        "Page.navigate" => json!({"errorText":"net::ERR_HTTP_RESPONSE_CODE_FAILURE","loaderId":"L","frameId":"main","events":[
            {"method":"Network.responseReceived","params":{"type":"Document","frameId":"main","loaderId":"L",
                "response":{"url":"https://example.org/","status":403,"headers":{"X-Test":"denied"}}}}
        ]}),
        "Network.getResponseBody" => json!("No resource with given identifier"),
        _ => json!({}),
    });
    let dir = Scratch::new();
    let ran = support::browser::list(
        &dir,
        "const r = await page.goto('https://example.org/', {waitForWebSocket:true,timeoutMs:500}); return [{status:r.status,header:r.headers['x-test']}];",
        &["--cdp-url", &url, "--target-id", "mine"],
    );
    calls.join().unwrap();
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert_eq!(serde_json::from_str::<Value>(&dir.text("rows.jsonl")).unwrap(), json!({"status":403,"header":"denied"}));
}

#[test]
fn expired_collector_setup_cannot_navigate_a_borrowed_tab() {
    let (url, calls) = endpoint(|call| match call["method"].as_str().unwrap() {
        "session.subscribe" => json!({"subscription":"sub"}),
        "network.addDataCollector" => json!({"noReply":true}),
        _ => json!({}),
    });
    let dir = Scratch::new();
    let ran = support::browser::list(
        &dir,
        "try { await page.goto('https://example.org/', {timeoutMs: 250}) } catch { return [] } throw Error('expected timeout')",
        &["--bidi-url", &url, "--target-id", "mine", "--timeout-ms", "2000"],
    );
    let commands = calls.join().unwrap();
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert!(commands.iter().any(|c| c["method"] == "session.unsubscribe"));
    assert!(!commands.iter().any(|c| c["method"] == "browsingContext.navigate"));
}

#[test]
fn bidi_no_content_responses_have_empty_bodies_without_a_collector_read() {
    for status in [204, 205] {
        let (url, calls) = endpoint(move |call| match call["method"].as_str().unwrap() {
            "session.subscribe" => json!({"subscription":"sub"}),
            "network.addDataCollector" => json!({"collector":"ours"}),
            "browsingContext.navigate" => json!({"noReply":true,"events":[
                {"method":"network.responseStarted","params":{"navigation":"n","context":"mine","response":{
                    "url":"https://example.org/","status":status,"headers":[{"name":"X-Test","value":{"type":"string","value":"none"}}]
                }}}
            ]}),
            _ => json!({}),
        });
        let dir = Scratch::new();
        let ran = support::browser::list(
            &dir,
            "const r = await page.goto('https://example.org/', {timeoutMs:500}); return [{status:r.status,header:r.headers['x-test'],body:r.text()}];",
            &["--bidi-url", &url, "--target-id", "mine"],
        );
        let commands = calls.join().unwrap();
        assert_eq!(ran.code, 0, "{}", ran.stderr);
        assert_eq!(
            serde_json::from_str::<Value>(&dir.text("rows.jsonl")).unwrap(),
            json!({"status":status,"header":"none","body":""})
        );
        assert!(!commands.iter().any(|c| c["method"] == "network.getData"));
    }
}

#[test]
fn chrome_no_content_responses_skip_readiness_and_have_empty_bodies() {
    let Some(chrome) = support::browser::Chrome::start() else { return };
    let site = support::http::serve(|request| support::http::status(if request.path == "/reset" { 205 } else { 204 }));
    let dir = Scratch::new();
    let ran = support::browser::list(
        &dir,
        &r#"const statuses = []
        for (const path of ['/empty', '/reset']) {
            const r = await page.goto('SITE' + path, {waitForWebSocket:'frame',timeoutMs:2000})
            if (r.body.length) throw Error('Expected empty response')
            statuses.push(r.status)
        }
        return [{statuses}]"#
            .replace("SITE", &site.url),
        &["--cdp-url", &chrome.url],
    );
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert_eq!(serde_json::from_str::<Value>(&dir.text("rows.jsonl")).unwrap(), json!({"statuses":[204,205]}));
}
