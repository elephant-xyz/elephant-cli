//! A lexicon a test can take offline, one CID at a time.

use super::http::{ok, serve, status, Server};
use super::{fixtures, Block};
use std::sync::{Arc, Mutex};

/// The lexicon fixture and `extra` blocks behind a manifest and an IPFS gateway, which answers
/// 502 for every CID in `down`.
pub struct Gateway {
    pub down: Arc<Mutex<Vec<String>>>,
    pub server: Server,
    manifest: String,
}

impl Gateway {
    pub fn new(manifest: Vec<u8>, extra: Vec<Block>) -> Gateway {
        let down: Arc<Mutex<Vec<String>>> = Arc::default();
        let failing = down.clone();
        let server = serve(move |request| {
            if request.path == "/manifest" {
                return ok(manifest.clone());
            }
            let cid = request.path.trim_start_matches("/ipfs/").trim_end_matches("?format=raw");
            if failing.lock().unwrap().iter().any(|held| held == cid) {
                return status(502);
            }
            if let Some(block) = extra.iter().find(|block| block.cid.to_string() == cid) {
                return ok(block.bytes.clone());
            }
            std::fs::read(fixtures().join("lexicon").join(format!("{cid}.json"))).map_or_else(|_| status(404), ok)
        });
        Gateway { down, manifest: format!("{}/manifest", server.url), server }
    }

    pub fn env(&self) -> [(&str, &str); 3] {
        [
            ("ELEPHANT_OFFLINE", "0"),
            ("ELEPHANT_IPFS_GATEWAYS", &self.server.url),
            ("ELEPHANT_SCHEMA_MANIFEST_URL", &self.manifest),
        ]
    }

    pub fn fail(&self, cid: &str) {
        *self.down.lock().unwrap() = vec![cid.to_string()];
    }

    pub fn recover(&self) {
        self.down.lock().unwrap().clear();
    }
}
