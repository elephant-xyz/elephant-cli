//! Text WebSocket messages observed on one attached CDP tab.
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_SOCKETS: usize = 128;
const MAX_FRAMES: usize = 2000;
const MAX_BYTES: usize = 8 * 1024 * 1024;

#[derive(Default)]
pub struct Frames {
    sockets: VecDeque<(String, String)>,
    frames: VecDeque<(usize, Value)>,
    bytes: usize,
    seq: u64,
}

impl Frames {
    /// Keep sequence numbers unique for the lifetime of this workflow.
    pub fn reset(&mut self) {
        self.sockets.clear();
        self.clear_history();
    }

    pub fn clear_history(&mut self) {
        self.frames.clear();
        self.bytes = 0;
    }

    pub fn note(&mut self, event: &Value) {
        let params = &event["params"];
        let Some(id) = params["requestId"].as_str() else {
            return;
        };
        let direction = match event["method"].as_str() {
            Some("Network.webSocketCreated") => {
                if let Some(url) = params["url"].as_str().filter(|url| url.len() + id.len() <= 64 * 1024) {
                    if self.sockets.len() == MAX_SOCKETS {
                        self.sockets.pop_front();
                    }
                    self.sockets.push_back((id.to_owned(), url.to_owned()));
                }
                return;
            }
            Some("Network.webSocketFrameReceived") => "received",
            Some("Network.webSocketFrameSent") => "sent",
            _ => return,
        };
        let frame = &params["response"];
        if frame["opcode"] != 1 {
            return;
        }
        let Some(payload) = frame["payloadData"].as_str() else {
            return;
        };
        let Some((_, url)) = self.sockets.iter().find(|(key, _)| key == id) else {
            return;
        };
        let size = url.len() + payload.len();
        if size > MAX_BYTES {
            return;
        }
        self.seq += 1;
        let timestamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis();
        self.bytes += size;
        self.frames.push_back((
            size,
            json!({"seq":self.seq, "url":url, "payload":payload, "direction":direction, "timestamp":timestamp}),
        ));
        while self.frames.len() > MAX_FRAMES || self.bytes > MAX_BYTES {
            if let Some((size, _)) = self.frames.pop_front() {
                self.bytes -= size;
            }
        }
    }

    pub fn snapshot(&self, since: u64) -> Value {
        let urls: Vec<_> = self.sockets.iter().map(|(_, url)| url).collect();
        let start = self.frames.len().saturating_sub(self.seq.saturating_sub(since) as usize);
        let frames: Vec<_> = self.frames.iter().skip(start).map(|(_, frame)| frame).collect();
        json!({"urls":urls, "frames":frames, "lastSeq":self.seq})
    }
}
