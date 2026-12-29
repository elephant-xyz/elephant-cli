//! A CAR in parts through Filebase's S3 API, for a CAR that its RPC API refuses.
//!
//! `rpc.filebase.io` answers a request over 100 GiB with HTTP 413 and takes a CAR only in one request. The
//! S3 API joins the parts of an upload to one object. With the metadata `import=car` Filebase imports that
//! object as a CAR and pins its root, as `dag/import` does.

use crate::car::Car;
use crate::report::now;
use crate::Fail;
use cid::multibase::Base;
use cid::Cid;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;
use ureq::http::Request;
use ureq::Agent;

/// The bytes of one part.
const PART: u64 = 64 << 20;
/// The most parts S3 joins to one object.
const PARTS: u64 = 10_000;
/// The parts on their way at the same time. Each one is held in memory when the CAR is compressed.
const LANES: usize = 4;
/// The tries of one request. The waits between them add up to about two minutes.
const TRIES: u32 = 8;

pub struct Store {
    pub endpoint: String,
    access: String,
    secret: String,
    bucket: String,
}

/// Why a request failed.
struct Refusal {
    /// None when no answer came.
    status: Option<u16>,
    text: String,
}

impl Refusal {
    /// Whether the same request can succeed later.
    fn passing(&self) -> bool {
        self.status.is_none_or(|status| status >= 500 || status == 429)
    }

    /// Whether the server may have done what it was asked for: only its answer is missing.
    fn unclear(&self) -> bool {
        matches!(self.status, None | Some(502 | 504))
    }
}

struct Answer {
    etag: Option<String>,
    text: String,
}

fn hmac(key: &[u8], text: &str) -> [u8; 32] {
    let short = if key.len() > 64 { Sha256::digest(key).to_vec() } else { key.to_vec() };
    let pad = |with: u8| -> Vec<u8> { (0..64).map(|at| short.get(at).unwrap_or(&0) ^ with).collect() };
    let inner = Sha256::new().chain_update(pad(0x36)).chain_update(text).finalize();
    Sha256::new().chain_update(pad(0x5c)).chain_update(inner).finalize().into()
}

fn hex(bytes: impl AsRef<[u8]>) -> String {
    Base::Base16Lower.encode(bytes)
}

/// Percent-encode a query value as a signature needs it.
fn encode(text: &str) -> String {
    let plain = |byte: u8| byte.is_ascii_alphanumeric() || b"-._~".contains(&byte);
    text.bytes().map(|byte| if plain(byte) { char::from(byte).to_string() } else { format!("%{byte:02X}") }).collect()
}

/// The text of the first `<name>` element.
fn element<'a>(xml: &'a str, name: &str) -> Option<&'a str> {
    let (_, rest) = xml.split_once(&format!("<{name}>"))?;
    Some(rest.split_once(&format!("</{name}>"))?.0)
}

impl Store {
    /// The keys are in the token of the RPC API: base64 of `access:secret:bucket`.
    pub fn new(endpoint: &str, token: Option<&str>) -> Result<Store, Fail> {
        let parts = token
            .and_then(|token| Base::Base64Pad.decode(token).ok())
            .and_then(|bytes| String::from_utf8(bytes).ok())
            .map(|text| text.split(':').map(str::to_string).collect::<Vec<_>>());
        let Some([access, secret, bucket]) = parts.as_deref().filter(|parts| parts.iter().all(|part| !part.is_empty())) else {
            return Err("A CAR this large goes to Filebase through its S3 API, which needs FILEBASE_ACCESS_KEY, \
                        FILEBASE_SECRET_KEY and FILEBASE_BUCKET, or the token made of them"
                .into());
        };
        Ok(Store {
            endpoint: endpoint.trim_end_matches('/').to_string(),
            access: access.clone(),
            secret: secret.clone(),
            bucket: bucket.clone(),
        })
    }

    /// The `authorization` header of AWS Signature Version 4. `query` is encoded and sorted.
    fn sign(&self, method: &str, path: &str, query: &str, headers: &BTreeMap<String, String>, stamp: &str) -> String {
        let names = headers.keys().map(String::as_str).collect::<Vec<_>>().join(";");
        let lines: String = headers.iter().map(|(name, value)| format!("{name}:{value}\n")).collect();
        let digest = headers.get("x-amz-content-sha256").map_or("", String::as_str);
        let request = format!("{method}\n{path}\n{query}\n{lines}\n{names}\n{digest}");
        let day = &stamp[..8];
        let scope = format!("{day}/us-east-1/s3/aws4_request");
        let text = format!("AWS4-HMAC-SHA256\n{stamp}\n{scope}\n{}", hex(Sha256::digest(request)));
        let start = hmac(format!("AWS4{}", self.secret).as_bytes(), day);
        let key = ["us-east-1", "s3", "aws4_request"].iter().fold(start, |key, step| hmac(&key, step));
        let signature = hex(hmac(&key, &text));
        format!("AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={names}, Signature={signature}", self.access)
    }

    fn call(&self, agent: &Agent, method: &str, path: &str, query: &str, import: bool, body: &[u8]) -> Result<Answer, Refusal> {
        let refuse = |status, text: String| Refusal { status, text: text.replace(&self.access, "<key>") };
        let stamp: String = now().split('.').next().unwrap_or_default().replace(['-', ':'], "") + "Z";
        let host = self.endpoint.split_once("://").map_or("", |(_, rest)| rest);
        let mut headers = BTreeMap::from([
            ("host".to_string(), host.to_string()),
            ("x-amz-content-sha256".to_string(), hex(Sha256::digest(body))),
            ("x-amz-date".to_string(), stamp.clone()),
        ]);
        if import {
            headers.insert("x-amz-meta-import".to_string(), "car".to_string());
        }
        let signed = self.sign(method, path, query, &headers, &stamp);
        let request = Request::builder().method(method).uri(format!("{}{path}?{query}", self.endpoint));
        let request = headers.iter().fold(request, |request, (name, value)| request.header(name, value));
        let request = request.header("authorization", signed).body(body).map_err(|error| refuse(None, error.to_string()))?;
        let mut response = agent.run(request).map_err(|error| refuse(None, error.to_string()))?;
        let status = response.status();
        let etag = response.headers().get("etag").and_then(|value| value.to_str().ok()).map(str::to_string);
        let text = response.body_mut().read_to_string().map_err(|error| refuse(None, error.to_string()))?;
        if !status.is_success() {
            return Err(refuse(Some(status.as_u16()), format!("HTTP {}: {text}", status.as_u16())));
        }
        // S3 can start a 200 answer before it is done, and then says in it that it failed.
        if text.contains("<Error>") {
            return Err(refuse(Some(503), format!("HTTP 200: {text}")));
        }
        Ok(Answer { etag, text })
    }

    /// Repeat `step` while its failure can pass.
    fn retry<T>(stop: &AtomicBool, mut step: impl FnMut() -> Result<T, Refusal>) -> Result<T, Refusal> {
        let mut attempt = 0;
        loop {
            match step() {
                Err(refusal) if refusal.passing() && attempt + 1 < TRIES && !stop.load(Ordering::Relaxed) => {
                    std::thread::sleep(Duration::from_secs(1 << attempt));
                    attempt += 1;
                }
                result => return result,
            }
        }
    }

    /// Send the uncompressed CAR and have Filebase import it. The caller waits for the pin of `root`.
    pub fn send(&self, agent: &Agent, root: &Cid, car: &Car) -> Result<(), Fail> {
        let path = format!("/{}/import/{root}.car", encode(&self.bucket));
        let stop = AtomicBool::new(false);
        let opened = Self::retry(&stop, || self.call(agent, "POST", &path, "uploads=", true, &[]))
            .map_err(|refusal| format!("S3 upload of {root} could not start: {}", refusal.text))?;
        let Some(id) = element(&opened.text, "UploadId").map(encode) else {
            return Err(format!("S3 upload of {root} got no UploadId: {}", opened.text).into());
        };
        let size = car.size();
        let length = PART.max(size.div_ceil(PARTS));
        let count = size.div_ceil(length) as usize;
        let next = AtomicUsize::new(0);
        let part = |at: usize| -> Result<String, Fail> {
            let from = at as u64 * length;
            let bytes = car.bytes((from as usize, size.min(from + length) as usize))?;
            let query = format!("partNumber={}&uploadId={id}", at + 1);
            Self::retry(&stop, || self.call(agent, "PUT", &path, &query, false, &bytes))
                .map_err(|refusal| refusal.text)
                .and_then(|answer| answer.etag.ok_or_else(|| "the answer has no ETag".to_string()))
                .map_err(|reason| format!("S3 upload of {root} failed at part {} of {count}: {reason}", at + 1).into())
        };
        let lane = || -> Result<Vec<(usize, String)>, Fail> {
            let mut sent = Vec::new();
            loop {
                let at = next.fetch_add(1, Ordering::Relaxed);
                if at >= count || stop.load(Ordering::Relaxed) {
                    return Ok(sent);
                }
                sent.push((at, part(at).inspect_err(|_| stop.store(true, Ordering::Relaxed))?));
            }
        };
        let sent = std::thread::scope(|scope| {
            let lanes: Vec<_> = (0..LANES).map(|_| scope.spawn(lane)).collect();
            let ended = lanes.into_iter().map(|lane| lane.join().unwrap_or_else(|_| Err("a part's thread panicked".into())));
            ended.collect::<Vec<_>>().into_iter().collect::<Result<Vec<_>, Fail>>()
        });
        // Filebase keeps the parts of an unfinished upload until it is told to drop them.
        let abort = || drop(self.call(agent, "DELETE", &path, &format!("uploadId={id}"), false, &[]));
        let parts: BTreeMap<usize, String> = sent.inspect_err(|_| abort())?.into_iter().flatten().collect();
        let listed: String = parts
            .iter()
            .map(|(at, etag)| format!("<Part><PartNumber>{}</PartNumber><ETag>{etag}</ETag></Part>", at + 1))
            .collect();
        let body = format!("<CompleteMultipartUpload>{listed}</CompleteMultipartUpload>");
        let unclear = AtomicBool::new(false);
        let ended = Self::retry(&stop, || {
            self.call(agent, "POST", &path, &format!("uploadId={id}"), false, body.as_bytes()).inspect_err(|refusal| {
                unclear.fetch_or(refusal.unclear(), Ordering::Relaxed);
            })
        });
        match ended {
            Ok(_) => Ok(()),
            // An earlier try finished the upload, and its answer got lost. The pin will tell.
            Err(refusal) if unclear.load(Ordering::Relaxed) && (refusal.status == Some(404) || refusal.unclear()) => Ok(()),
            Err(refusal) => {
                abort();
                Err(format!("S3 upload of {root} could not be finished: {}", refusal.text).into())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// "Example: GET Object" of the Amazon S3 documentation of Signature Version 4.
    #[test]
    fn signs_as_amazon_documents() {
        let store = Store {
            endpoint: String::new(),
            access: "AKIAIOSFODNN7EXAMPLE".to_string(),
            secret: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".to_string(),
            bucket: String::new(),
        };
        let headers = [
            ("host", "examplebucket.s3.amazonaws.com"),
            ("range", "bytes=0-9"),
            ("x-amz-content-sha256", "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"),
            ("x-amz-date", "20130524T000000Z"),
        ];
        let headers = headers.map(|(name, value)| (name.to_string(), value.to_string())).into();
        let signed = store.sign("GET", "/test.txt", "", &headers, "20130524T000000Z");
        assert!(signed.ends_with("Signature=f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41"), "{signed}");
    }
}
