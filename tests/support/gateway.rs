//! A lexicon a test can take offline, one CID at a time.

use super::http::{ok, serve, status, Server};
use super::{fixtures, Block};
use serde_json::Value;
use std::sync::{Arc, Mutex};

/// The Property Management data group schema.
const GROUP: &str = "bafkreigqszh64fy5ra7lrkjytsaefr5iauv36fta2vkscniom4echf2v4y";

pub fn manifest() -> Vec<u8> {
    std::fs::read(fixtures().join("lexicon/manifest.json")).unwrap()
}

fn schema(cid: &str) -> Value {
    serde_json::from_slice(&std::fs::read(fixtures().join(format!("lexicon/{cid}.json"))).unwrap()).unwrap()
}

/// The group schema, the relationship schema it names, and the class schema that one names.
pub fn nested() -> [String; 3] {
    let relation = &schema(GROUP)["properties"]["relationships"]["properties"]["property_has_property_management"]["cid"];
    let relation = relation.as_str().unwrap().to_string();
    let class = schema(&relation)["properties"]["to"]["cid"].as_str().unwrap().to_string();
    [GROUP.to_string(), relation, class]
}

/// The lexicon fixture and `extra` blocks behind a manifest and an IPFS gateway, which answers
/// 502 for every CID in `down`.
pub struct Gateway {
    pub down: Arc<Mutex<Vec<String>>>,
    pub server: Server,
    manifest: String,
}

impl Gateway {
    pub fn new(manifest: Vec<u8>, extra: Vec<Block>) -> Gateway {
        Self::with_dir("lexicon", manifest, extra)
    }

    pub fn from_dir(dir: &str) -> Gateway {
        let manifest = std::fs::read(fixtures().join(dir).join("manifest.json")).unwrap();
        Self::with_dir(dir, manifest, vec![])
    }

    fn with_dir(dir: &str, manifest: Vec<u8>, extra: Vec<Block>) -> Gateway {
        let down: Arc<Mutex<Vec<String>>> = Arc::default();
        let failing = down.clone();
        let root = fixtures().join(dir);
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
            std::fs::read(root.join(format!("{cid}.json"))).map_or_else(|_| status(404), ok)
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
