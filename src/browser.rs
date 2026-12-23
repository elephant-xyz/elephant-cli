//! A running browser, driven over a local WebSocket: Chrome DevTools Protocol
//! or WebDriver BiDi. Page interaction goes through JavaScript in the page.

use crate::Fail;
use serde_json::{json, Value};
use std::io::ErrorKind;
use std::net::TcpStream;
use std::time::{Duration, Instant};
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Message, WebSocket};

/// A workflow that ran out of time.
#[derive(Debug)]
pub struct Timeout(pub String);

impl std::fmt::Display for Timeout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Timeout {}

pub struct Browser {
    socket: WebSocket<MaybeTlsStream<TcpStream>>,
    session: String,
    deadline: Instant,
    sent: u64,
    /// Events received while waiting for something else, oldest first.
    events: Vec<Value>,
    frames: crate::frames::Frames,
}

impl Browser {
    /// Connect to the caller's existing endpoint. Bound DNS, TCP and the WebSocket handshake together.
    pub fn connect(endpoint: &str, deadline: Instant) -> Result<Self, Fail> {
        if !endpoint.starts_with("ws://") {
            return Err("browser attachment needs a ws:// endpoint".into());
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let endpoint = endpoint.to_owned();
        std::thread::spawn(move || {
            // A 64 MiB capture travels as one base64 value inside a JSON reply.
            let config =
                tungstenite::protocol::WebSocketConfig::default().max_frame_size(Some(96 << 20)).max_message_size(Some(96 << 20));
            let _ = tx.send(tungstenite::client::connect_with_config(endpoint, Some(config), 0).map(|(socket, _)| socket));
        });
        let socket = rx
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .map_err(|_| "browser connection timed out")?
            .map_err(|_| "cannot connect to browser endpoint")?;
        Ok(Self { socket, deadline, session: String::new(), sent: 0, events: Vec::new(), frames: Default::default() })
    }

    /// Read one message, waiting at most `within`. `None` when nothing came.
    fn read(&mut self, within: Duration) -> Result<Option<Value>, Fail> {
        if let MaybeTlsStream::Plain(stream) = self.socket.get_mut() {
            stream.set_read_timeout(Some(within.max(Duration::from_millis(1))))?;
        }
        match self.socket.read() {
            Ok(Message::Text(text)) => Ok(Some(serde_json::from_str(text.as_str())?)),
            Ok(_) => Ok(None),
            Err(tungstenite::Error::Io(error)) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => Ok(None),
            Err(error) => {
                // A rejected frame can leave the stream mid-message. Never read it again during cleanup.
                let _ = self.socket.close(None);
                Err(format!("the browser connection failed: {error}").into())
            }
        }
    }

    fn note(&mut self, event: Value, navigating: bool) {
        if event["sessionId"].as_str().is_some_and(|id| id != self.session) {
            return;
        }
        // The departing document can still open sockets until the next commit.
        if event["method"] == "Page.frameNavigated" && event["params"]["frame"]["parentId"].is_null() {
            self.frames.reset();
        }
        if event["method"].as_str().is_some_and(|m| m.starts_with("Network.webSocket")) {
            self.frames.note(&event);
            return;
        }
        if !navigating
            || !(matches!(event["method"].as_str(), Some("Page.frameNavigated" | "Page.lifecycleEvent"))
                || (event["method"] == "network.responseCompleted" && event["params"]["navigation"].is_string())
                || (event["method"] == "Network.responseReceived" && event["params"]["type"] == "Document"))
        {
            return;
        }
        self.events.push(event);
    }

    /// Send a command without waiting for a reply.
    pub fn send(&mut self, method: &str, params: Value) -> Result<Value, Fail> {
        self.sent += 1;
        let id = self.sent;
        let mut command = json!({ "id": id, "method": method, "params": params });
        if !self.session.is_empty() {
            command["sessionId"] = json!(self.session);
        }
        if let MaybeTlsStream::Plain(stream) = self.socket.get_mut() {
            stream
                .set_write_timeout(Some(self.deadline.saturating_duration_since(Instant::now()).max(Duration::from_millis(1))))?;
        }
        self.socket.send(Message::Text(command.to_string().into()))?;
        Ok(command)
    }

    /// Send one command and wait for its answer.
    pub fn call(&mut self, method: &str, params: Value) -> Result<Value, Fail> {
        let until = self.deadline;
        // After a timeout only cleanup may still touch the caller's session.
        if Instant::now() >= until
            && !matches!(
                method,
                "network.removeDataCollector" | "session.unsubscribe" | "browsingContext.close" | "Target.closeTarget"
            )
        {
            return Err(format!("browser timed out before {method}").into());
        }
        let command = self.send(method, params)?;
        loop {
            let Some(left) = until.checked_duration_since(Instant::now()) else {
                return Err(format!("browser timed out waiting for {method}").into());
            };
            let Some(message) = self.read(left)? else {
                continue;
            };
            if message["id"] != command["id"] {
                // No-content responses can abort navigation without a completion
                // event. A rate limit also needs no further body or subresource wait.
                if method == "browsingContext.navigate"
                    && matches!(message["method"].as_str(), Some("network.responseStarted" | "network.responseCompleted"))
                    && message["params"]["context"] == command["params"]["context"]
                    && message["params"]["navigation"].is_string()
                    && matches!(message["params"]["response"]["status"].as_f64(), Some(204.0 | 205.0 | 429.0))
                {
                    let navigation = json!({"navigation":message["params"]["navigation"]});
                    self.events.push(message);
                    return Ok(navigation);
                }
                self.note(message, matches!(method, "Page.navigate" | "browsingContext.navigate"));
                continue;
            }
            if let Some(problem) = message.get("error") {
                return Err(format!(
                    "{method} failed: {}",
                    problem["message"].as_str().or(message["message"].as_str()).unwrap_or("unknown error")
                )
                .into());
            }
            return Ok(message["result"].clone());
        }
    }

    /// Attach commands to one existing CDP target on the browser socket.
    pub fn attach(&mut self, target: &str) -> Result<(), Fail> {
        let reply = self.call("Target.attachToTarget", json!({ "targetId": target, "flatten": true }))?;
        self.session = reply["sessionId"].as_str().ok_or("the browser gave no CDP session")?.to_owned();
        self.call("Page.enable", json!({}))?;
        Ok(())
    }

    pub fn close_target(&mut self, target: &str) -> Result<Value, Fail> {
        self.session.clear();
        self.call("Target.closeTarget", json!({"targetId":target}))
    }

    pub fn within(&mut self, remaining: Option<u64>, f: impl FnOnce(&mut Self) -> Result<Value, Fail>) -> Result<Value, Fail> {
        let deadline = self.deadline;
        if let Some(end) = remaining.and_then(|ms| Instant::now().checked_add(Duration::from_millis(ms))) {
            self.deadline = deadline.min(end);
        }
        let result = f(self);
        let expired = Instant::now() >= self.deadline;
        self.deadline = deadline;
        // Slow cleanup cannot undo a rate limit already received.
        if expired && result.as_ref().is_ok_and(|reply| reply["status"] != 429) {
            return Err("browser operation timed out".into());
        }
        result
    }

    pub fn frames(&mut self, since: u64) -> Result<Value, Fail> {
        // A reply on this session follows the events already in transit.
        self.call("Page.getFrameTree", json!({}))?;
        Ok(self.frames.snapshot(since))
    }

    pub fn bidi_navigate(&mut self, target: &str, url: &str) -> Result<Option<Value>, Fail> {
        self.events.clear();
        let result = self.call("browsingContext.navigate", json!({"context":target, "url":url, "wait":"complete"}))?;
        // Redirects share a navigation id. Only the last response belongs to the loaded page.
        Ok(self
            .events
            .drain(..)
            .rev()
            .find(|e| e["params"]["context"] == target && e["params"]["navigation"] == result["navigation"])
            .map(|mut e| e["params"].take()))
    }

    /// Wait for the new document's actual load event. A target reused from
    /// an earlier fetch can still report its old document as ready.
    pub fn navigate(&mut self, url: &str) -> Result<Option<Value>, Fail> {
        self.call("Page.setLifecycleEventsEnabled", json!({"enabled":true}))?;
        self.events.clear();
        // Fragment changes keep the document and its sockets alive.
        self.frames.clear_history();
        let answer = self.call("Page.navigate", json!({ "url": url }))?;
        let error = answer["errorText"].as_str();
        let loader = answer["loaderId"].as_str().unwrap_or_default();
        if loader.is_empty() && error.is_none() {
            return Ok(None); // same-document navigation
        }
        let until = self.deadline;
        let mut committed = None;
        let mut document = None;
        loop {
            for event in self.events.drain(..) {
                let params = &event["params"];
                let frame = &params["frame"];
                if event["method"] == "Network.responseReceived" && params["frameId"] == answer["frameId"] {
                    // Subresources can stall load long after the server told us to stop.
                    if (committed.is_some() || params["loaderId"] == loader)
                        && params["response"]["status"].as_f64() == Some(429.0)
                    {
                        return Ok(Some(params.clone()));
                    }
                    document = Some(params.clone());
                }
                // Ignore old commits until the requested document arrives, then follow
                // replacements in its frame even if the original never finished loading.
                if event["method"] == "Page.frameNavigated"
                    && frame["id"] == answer["frameId"]
                    && (committed.is_some() || frame["loaderId"] == loader)
                {
                    committed = frame["loaderId"].as_str().map(str::to_owned);
                }
                if event["method"] == "Page.lifecycleEvent"
                    && params["name"] == "load"
                    && params["frameId"] == answer["frameId"]
                    && params["loaderId"] == committed.as_deref().unwrap_or(loader)
                {
                    if committed.is_none() {
                        // Some peers report only load. Do not reuse the old document's sockets.
                        self.frames.reset();
                    }
                    return Ok(document.filter(|doc| doc["loaderId"] == params["loaderId"]));
                }
            }
            // Chrome reports an empty HTTP error page as a failed navigation
            // after sending its response headers.
            if let Some(reason) = error {
                if let Some(doc) = document.filter(|doc| doc["loaderId"] == loader) {
                    let status = doc["response"]["status"].as_f64().unwrap_or_default();
                    if status >= 400.0 || matches!(status, 204.0 | 205.0) {
                        return Ok(Some(doc));
                    }
                }
                return Err(format!("navigation failed: {reason}").into());
            }
            let left = until.checked_duration_since(Instant::now()).ok_or("browser timed out waiting for page load")?;
            if let Some(event) = self.read(left)? {
                self.note(event, true);
            }
        }
    }

    /// Evaluate an expression in the page and return its JSON value; a promise is awaited.
    pub fn evaluate(&mut self, expression: &str) -> Result<Value, Fail> {
        let params = json!({ "expression": expression, "returnByValue": true, "awaitPromise": true, "userGesture": true });
        let answer = self.call("Runtime.evaluate", params)?;
        if let Some(thrown) = answer.get("exceptionDetails") {
            let described = thrown["exception"]["description"].as_str().or(thrown["text"].as_str()).unwrap_or("the page threw");
            return Err(described.into());
        }
        Ok(answer["result"]["value"].clone())
    }
}

impl Drop for Browser {
    fn drop(&mut self) {
        let _ = self.socket.close(None);
    }
}
