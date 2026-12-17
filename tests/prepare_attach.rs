//! Local WebSocket peers exercise the real browser protocols without requiring a browser.
mod support;
use serde_json::{json, Value};
use std::net::TcpListener;
use std::thread;
use support::{entries, zip_of, Ran, Scratch};
use tungstenite::Message;

fn endpoint(mut reply: impl FnMut(&Value) -> Value + Send + 'static) -> (String, thread::JoinHandle<Vec<Value>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("ws://{}/session/abc", listener.local_addr().unwrap());
    let calls = thread::spawn(move || {
        let mut socket = tungstenite::accept(listener.accept().unwrap().0).unwrap();
        let mut calls = vec![];
        while let Ok(Message::Text(text)) = socket.read() {
            let request: Value = serde_json::from_str(&text).unwrap();
            let result = reply(&request);
            // Navigation events can arrive before the command's reply.
            for event in result["events"].as_array().into_iter().flatten() {
                socket.send(Message::Text(event.to_string().into())).unwrap();
            }
            let answer = if let Some(reason) = result.as_str() {
                json!({"id":request["id"],"type":"error","error":"no such frame","message":reason})
            } else {
                json!({"id":request["id"],"type":"success","result":result})
            };
            calls.push(request);
            let _ = socket.send(Message::Text(answer.to_string().into()));
        }
        calls
    });
    (url, calls)
}

fn fetch(dir: &Scratch, js: &str, flags: &[&str]) -> Ran {
    zip_of(&[("handler.js", js)], &dir.path("handler.zip"));
    std::fs::write(dir.path("row.json"), r#"{"request_identifier":"1234"}"#).unwrap();
    let mut args = vec!["prepare", "fetch", "--prepare-zip", "handler.zip", "--input", "row.json", "--output-zip", "out.zip"];
    args.extend(flags);
    dir.run(&args)
}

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
        "browsingContext.close" => json!({}),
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
