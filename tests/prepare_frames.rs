//! Observe the attached tab's WebSocket traffic through a Prepare Workflow.
mod support;
use serde_json::{json, Value};
use support::{
    browser::{self, endpoint},
    Scratch,
};

/// Run a one-row workflow with CDP events delivered during browser commands.
fn list(js: &str, mut reply: impl FnMut(&str) -> Value + Send + 'static) -> Result<Value, String> {
    let (url, calls) = endpoint(move |call| match call["method"].as_str().unwrap() {
        "Target.attachToTarget" => json!({"sessionId":"sid"}),
        method => reply(method),
    });
    let dir = Scratch::new();
    let ran = browser::list(&dir, js, &["--cdp-url", &url, "--target-id", "tab", "--timeout-ms", "5000", "--json"]);
    calls.join().unwrap();
    if ran.code == 2 {
        assert!(!dir.path("rows.jsonl").exists());
        return Err(ran.json()["error"].as_str().unwrap().to_owned());
    }
    assert_eq!(ran.code, 0, "{}", ran.stdout);
    Ok(serde_json::from_str(&dir.text("rows.jsonl")).unwrap())
}

fn socket() -> Value {
    json!({"sessionId":"sid","method":"Network.webSocketCreated","params":{"requestId":"1","url":"wss://example.org/search"}})
}

fn frame(direction: &str, payload: &str) -> Value {
    json!({"sessionId":"sid","method":format!("Network.webSocketFrame{direction}"),"params":{
        "requestId":"1","response":{"opcode":1,"payloadData":payload}
    }})
}

#[test]
fn list_reads_sent_and_received_text_frames_from_its_tab_during_a_command() {
    let mut binary = frame("Received", "YQ==");
    binary["params"]["response"]["opcode"] = json!(2);
    let mut foreign = frame("Received", "other tab");
    foreign["sessionId"] = json!("other");
    let mut events = Some(json!([socket(), frame("Sent", "query"), foreign, binary, frame("Received", "results")]));
    let js = "page.url(); return [await page.websocketFrames()];";
    let snapshot = list(js, move |method| match method {
        "Runtime.evaluate" => json!({"result":{"value":"https://example.org"},"events":events.take()}),
        _ => json!({}),
    })
    .unwrap();
    assert_eq!(snapshot["urls"], json!(["wss://example.org/search"]));
    assert_eq!(snapshot["lastSeq"], 2);
    let frames = snapshot["frames"].as_array().unwrap();
    assert_eq!(frames.len(), 2);
    for (i, (direction, payload)) in [("sent", "query"), ("received", "results")].iter().enumerate() {
        assert_eq!(frames[i]["seq"], i + 1);
        assert_eq!(frames[i]["direction"], *direction);
        assert_eq!(frames[i]["payload"], *payload);
        assert_eq!(frames[i]["url"], "wss://example.org/search");
        assert!(frames[i]["timestamp"].as_u64().unwrap() > 1_000_000_000_000);
    }
}

#[test]
fn list_can_pick_up_after_a_snapshot_without_replaying_old_frames() {
    let mut replies = [json!([socket(), frame("Received", "old")]), json!([frame("Received", "new")])].into_iter();
    let js = r#"
        page.url();
        const { lastSeq } = await page.websocketFrames();
        page.url();
        const { frames } = await page.websocketFrames({ since: lastSeq });
        return frames.map(({ seq, payload }) => ({ seq, payload }));
    "#;
    let row = list(js, move |method| match method {
        "Runtime.evaluate" => json!({"result":{"value":"https://example.org"},"events":replies.next()}),
        _ => json!({}),
    })
    .unwrap();
    assert_eq!(row, json!({"seq":2,"payload":"new"}));
}

#[test]
fn a_new_navigation_forgets_previously_opened_sockets_and_frames() {
    let mut events = Some(json!([socket(), frame("Received", "old")]));
    let js = r#"
        const before = await page.websocketFrames();
        await page.goto('https://example.org/new');
        return [{ before: before.lastSeq, ...await page.websocketFrames() }];
    "#;
    let snapshot = list(js, move |method| match method {
        "Network.enable" => json!({"events":events.take()}),
        "Page.navigate" => json!({"frameId":"main","loaderId":"new","events":[
            {"method":"Page.frameNavigated","params":{"frame":{"id":"main","loaderId":"new"}}},
            frame("Received","late message from old page"),
            {"method":"Page.lifecycleEvent","params":{"frameId":"main","loaderId":"new","name":"load"}}
        ]}),
        "Runtime.evaluate" => json!({"result":{"value":"https://example.org/new"}}),
        _ => json!({}),
    })
    .unwrap();
    assert_eq!(snapshot, json!({"before":1,"urls":[],"frames":[],"lastSeq":1}));
}

#[test]
fn wait_matches_only_new_frames_and_calls_the_predicate_once_per_frame() {
    let mut events =
        [json!([socket(), frame("Received", "old")]), json!([frame("Sent", "query")]), json!([frame("Received", "reply")])]
            .into_iter();
    let js = r#"
        const { lastSeq: since } = await page.websocketFrames();
        const seen = [];
        const match = await page.waitForWebSocketFrame(frame => {
            seen.push(frame.payload);
            return frame.direction === 'received';
        }, { since, timeoutMs: 1000 });
        return [{ seen, seq: match.seq }];
    "#;
    let row = list(js, move |method| match method {
        "Page.getFrameTree" => json!({"events":events.next()}),
        _ => json!({}),
    })
    .unwrap();
    assert_eq!(row, json!({"seen":["query","reply"],"seq":3}));
}

#[test]
fn socket_creation_alone_cannot_satisfy_a_wait_for_a_server_frame() {
    let js = r#"
        await page.goto('https://example.org', { waitForWebSocket: true, timeoutMs: 1000 });
        await page.goto('https://example.org', { waitForWebSocket: 'frame', timeoutMs: 200 });
        return [];
    "#;
    let error = list(js, move |method| match method {
        "Page.navigate" => json!({"frameId":"main","loaderId":"new","events":[
            {"method":"Page.frameNavigated","params":{"frame":{"id":"main","loaderId":"new"}}},
            socket(), frame("Sent","hello"),
            {"method":"Page.lifecycleEvent","params":{"frameId":"main","loaderId":"new","name":"load"}}
        ]}),
        "Runtime.evaluate" => json!({"result":{"value":"https://example.org"}}),
        _ => json!({}),
    })
    .unwrap_err();
    assert!(error.contains("Timed out waiting for WebSocket frame"), "{error}");
}

#[test]
fn wait_rejects_invalid_timeouts_before_observing_traffic() {
    let js = "await page.waitForWebSocketFrame(() => true, { timeoutMs: -1 });";
    let error = list(js, |_| json!({})).unwrap_err();
    assert!(error.contains("Invalid timeoutMs"), "{error}");
}

#[test]
fn a_busy_page_keeps_only_the_latest_messages_and_socket_urls() {
    let js = r#"
        const { frames, urls, lastSeq } = await page.websocketFrames();
        return [{ count: frames.length, first: frames[0].payload, lastSeq, sockets: urls.length }];
    "#;
    let row = list(js, move |method| match method {
        "Network.enable" => {
            let mut events: Vec<_> = (2..=130)
                .map(|n| {
                    let mut open = socket();
                    open["params"]["requestId"] = json!(n.to_string());
                    open["params"]["url"] = json!(format!("wss://example.org/{n}"));
                    open
                })
                .collect();
            events.push(socket());
            events.extend((1..=2005).map(|n| frame("Received", &n.to_string())));
            json!({"events":events})
        }
        _ => json!({}),
    })
    .unwrap();
    assert_eq!(row, json!({"count":2000, "first":"6", "lastSeq":2005,"sockets":128}));
}

#[test]
fn frame_history_also_limits_the_total_bytes_of_repeated_urls_and_payloads() {
    let js = r#"
        const { frames } = await page.websocketFrames({ since: 0 });
        return [{ first: frames[0].seq, count: frames.length }];
    "#;
    let row = list(js, move |method| match method {
        "Network.enable" => {
            let mut open = socket();
            open["params"]["url"] = json!(format!("wss://example.org/{}", "x".repeat(16 * 1024)));
            let mut events = vec![open];
            events.extend((0..512).map(|_| frame("Received", "message")));
            json!({"events":events})
        }
        _ => json!({}),
    })
    .unwrap();
    assert_eq!(row, json!({"first":2, "count":511}));
}

#[test]
fn chrome_observes_an_actual_reply_during_navigation() {
    use std::net::TcpListener;
    use support::{browser::Chrome, http};
    use tungstenite::Message;

    let Some(chrome) = Chrome::start() else { return };
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("ws://{}/records", listener.local_addr().unwrap());
    let peer = std::thread::spawn(move || {
        let mut socket = tungstenite::accept(listener.accept().unwrap().0).unwrap();
        assert_eq!(socket.read().unwrap().to_text().unwrap(), "lookup");
        socket.send(Message::Text("result".into())).unwrap();
    });
    let html = format!("<script>const ws = new WebSocket('{endpoint}'); ws.onopen = () => ws.send('lookup')</script>");
    let server = http::serve(move |_| {
        let mut reply = http::ok(html.clone());
        reply.headers.push(("Content-Type".to_owned(), "text/html".to_owned()));
        reply
    });
    let dir = Scratch::new();
    let js = format!(
        r#"
        await page.goto('{}', {{ waitForWebSocket: 'frame' }});
        const {{ frames }} = await page.websocketFrames();
        return frames.map(({{ url, payload, direction }}) => ({{ url, payload, direction }}));
    "#,
        server.url
    );
    let ran = browser::list(&dir, &js, &["--cdp-url", &chrome.url, "--timeout-ms", "10000", "--json"]);
    assert_eq!(ran.code, 0, "{}", ran.stdout);
    peer.join().unwrap();
    let rows: Vec<Value> = dir.text("rows.jsonl").lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    assert_eq!(
        rows,
        [
            json!({"url":endpoint,"payload":"lookup","direction":"sent"}),
            json!({"url":endpoint,"payload":"result","direction":"received"})
        ]
    );
}

#[test]
fn frame_wait_requires_a_predicate_even_if_a_socket_is_ready() {
    let js = "await page.waitForWebSocketFrame(true, { timeoutMs: 100 }); return [{}];";
    let error = list(js, |method| match method {
        "Network.enable" => json!({"events":[socket()]}),
        _ => json!({}),
    })
    .unwrap_err();
    assert!(error.contains("predicate"), "{error}");
}

#[test]
fn bidi_rejects_frame_observation_before_navigating_the_borrowed_tab() {
    for js in [
        "await page.goto('https://example.org', { waitForWebSocket: 'frame' });",
        "await page.websocketFrames();",
        "await page.waitForWebSocketFrame(() => true);",
    ] {
        let (url, calls) = endpoint(|_| json!({}));
        let dir = Scratch::new();
        let ran = browser::list(&dir, js, &["--bidi-url", &url, "--target-id", "tab", "--timeout-ms", "2000", "--json"]);
        assert!(calls.join().unwrap().is_empty());
        assert_eq!(ran.code, 2, "{}", ran.stdout);
        let report = ran.json();
        let error = report["error"].as_str().unwrap();
        assert!(error.contains("WebSocket") && error.contains("BiDi") && error.contains("CDP"), "{error}");
    }
}

#[test]
fn a_socket_opened_by_the_departing_document_cannot_make_the_new_one_ready() {
    let js = r#"
        await page.goto('https://example.org/new', {waitForWebSocket:'frame', timeoutMs:1000});
        const { frames } = await page.websocketFrames();
        return [{ payloads: frames.map(f => f.payload) }];
    "#;
    let mut fresh = socket();
    fresh["params"]["requestId"] = json!("2");
    let mut reply = frame("Received", "new");
    reply["params"]["requestId"] = json!("2");
    let row = list(js, move |method| match method {
        "Page.navigate" => json!({"frameId":"main","loaderId":"new","events":[
            socket(), frame("Received","stale"),
            {"method":"Page.frameNavigated","params":{"frame":{"id":"main","loaderId":"new"}}},
            fresh, reply, frame("Received","late"),
            {"method":"Page.lifecycleEvent","params":{"frameId":"main","loaderId":"new","name":"load"}}
        ]}),
        _ => json!({}),
    })
    .unwrap();
    assert_eq!(row, json!({"payloads":["new"]}));
}

#[test]
fn a_fragment_change_keeps_the_socket_and_discards_its_previous_messages() {
    let js = r#"
        await page.goto('https://example.org/#records');
        const {frames} = await page.websocketFrames();
        return [{ payloads: frames.map(f => f.payload) }];
    "#;
    let row = list(js, |method| match method {
        "Network.enable" => json!({"events":[socket(),frame("Received","before")]}),
        "Page.navigate" => json!({"frameId":"main", "events":[frame("Received","during")]}),
        "Page.getFrameTree" => json!({"events":[frame("Received","after")]}),
        _ => json!({}),
    })
    .unwrap();
    assert_eq!(row, json!({"payloads":["during","after"]}));
}
