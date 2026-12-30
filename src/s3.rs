//! A CAR in parts through Filebase's S3 API, for a CAR that its RPC API refuses.
//!
//! `rpc.filebase.io` answers a request over 100 GiB with HTTP 413 and takes a CAR only in one request. The
//! S3 API joins the parts of an upload to one object. With the metadata `import=car` Filebase imports that
//! object as a CAR and pins its root, as `dag/import` does.
//!
//! Such an upload takes hours. So what can pass is waited out, and what arrived is never sent again: the next
//! run goes on with the parts of an unfinished upload, and only waits for the pin of a finished one.

use crate::car::Car;
use crate::report::now;
use crate::Fail;
use cid::multibase::Base;
use cid::Cid;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use ureq::http::{HeaderMap, Request};
use ureq::Agent;

/// The bytes of one part.
const PART: u64 = 64 << 20;
/// The most parts S3 joins to one object.
const PARTS: u64 = 10_000;
/// The parts on their way at the same time. Each one is held in memory when the CAR is compressed.
const LANES: usize = 4;
/// The most bytes read from the CAR at once. A compressed one gives no more.
const PIECE: u64 = 64 << 20;
/// How long a request is repeated when little is lost without it.
const SHORT: Duration = Duration::from_secs(2 * 60);
/// How long a part and the end of an upload are repeated: a line can be down for a while.
pub const LONG: Duration = Duration::from_secs(30 * 60);
/// The longest wait between two tries.
const PAUSE: u64 = 60;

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
    /// Whether the same request can succeed later. S3 reports a part that came too slowly as a 400.
    fn passing(&self) -> bool {
        match self.status {
            None | Some(408 | 429) => true,
            Some(400) => element(&self.text, "Code") == Some("RequestTimeout"),
            Some(status) => status >= 500 && status != 501,
        }
    }
}

struct Answer {
    headers: HeaderMap,
    text: String,
}

impl Answer {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name)?.to_str().ok()
    }
}

/// Number, size and ETag of a part in the bucket.
type Held = (u64, u64, String);

/// The agents of an upload. Both give up on a connection that is silent for too long.
pub struct Agents {
    pub parts: Agent,
    /// For the end of the upload, which Filebase can answer only after it has read the whole CAR.
    pub end: Agent,
    /// How long a part and the end of the upload are repeated while their failure can pass.
    pub patience: Duration,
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

/// The text of every `<name>` element.
fn elements<'a>(xml: &'a str, name: &str) -> Vec<&'a str> {
    let (open, close) = (format!("<{name}>"), format!("</{name}>"));
    xml.split(&open).skip(1).filter_map(|rest| Some(rest.split_once(&close)?.0)).collect()
}

/// Reads part of a CAR.
pub type Bytes<'a> = dyn Fn(u64, u64) -> Result<Vec<u8>, Fail> + Sync + 'a;

/// Part of the uncompressed CAR.
pub fn read(car: &Car, from: u64, to: u64) -> Result<Vec<u8>, Fail> {
    let mut bytes = Vec::with_capacity((to - from) as usize);
    for at in (from..to).step_by(PIECE as usize) {
        bytes.extend_from_slice(&car.bytes((at as usize, to.min(at + PIECE) as usize))?);
    }
    Ok(bytes)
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
        let mark = if query.is_empty() { "" } else { "?" };
        let request = Request::builder().method(method).uri(format!("{}{path}{mark}{query}", self.endpoint));
        let request = headers.iter().fold(request, |request, (name, value)| request.header(name, value));
        let request = request.header("authorization", signed).body(body).map_err(|error| refuse(None, error.to_string()))?;
        let answer = if matches!(method, "GET" | "HEAD") { agent.run(request.map(|_| ())) } else { agent.run(request) };
        let mut response = answer.map_err(|error| refuse(None, error.to_string()))?;
        let status = response.status();
        let headers = response.headers().clone();
        let text = response.body_mut().read_to_string().map_err(|error| refuse(None, error.to_string()))?;
        if !status.is_success() {
            return Err(refuse(Some(status.as_u16()), format!("HTTP {}: {text}", status.as_u16())));
        }
        // S3 can start a 200 answer before it is done, and then says in it that it failed.
        if text.contains("<Error>") {
            return Err(refuse(Some(503), format!("HTTP 200: {text}")));
        }
        Ok(Answer { headers, text })
    }

    /// Repeat `step` while its failure can pass, for as long as `patience`.
    fn retry<T>(patience: Duration, stop: &AtomicBool, mut step: impl FnMut() -> Result<T, Refusal>) -> Result<T, Refusal> {
        let (mut pause, mut since) = (1, None);
        loop {
            let refusal = match step() {
                Err(refusal) if refusal.passing() => refusal,
                result => return result,
            };
            let again = Instant::now() + Duration::from_secs(pause);
            if again > *since.get_or_insert_with(Instant::now) + patience {
                return Err(refusal);
            }
            while Instant::now() < again {
                // Another part has ended the upload.
                if stop.load(Ordering::Relaxed) {
                    return Err(refusal);
                }
                std::thread::sleep(Duration::from_millis(250).min(again.saturating_duration_since(Instant::now())));
            }
            pause = (pause * 2).min(PAUSE);
        }
    }

    /// Ask for what an earlier run left. A refusal, as for keys that may not ask, means that there is nothing.
    fn ask(&self, agent: &Agent, method: &str, path: &str, query: &str) -> Result<Option<Answer>, Fail> {
        match Self::retry(SHORT, &AtomicBool::new(false), || self.call(agent, method, path, query, false, &[])) {
            Ok(answer) => Ok(Some(answer)),
            Err(refusal) if refusal.passing() => Err(format!("S3 {method} {path} failed: {}", refusal.text).into()),
            Err(_) => Ok(None),
        }
    }

    /// The object of a CAR. `layout` stands for the order of its blocks: two CARs of one root can differ in it, and
    /// their parts must not mix.
    fn key(root: &Cid, layout: &str) -> String {
        format!("import/{root}-{layout}.car")
    }

    /// Whether the whole CAR is in the bucket, and Filebase has not failed to pin it.
    pub fn holds(&self, agents: &Agents, root: &Cid, layout: &str, size: u64) -> Result<bool, Fail> {
        let path = format!("/{}/{}", encode(&self.bucket), Self::key(root, layout));
        let Some(found) = self.ask(&agents.parts, "HEAD", &path, "")? else {
            return Ok(false);
        };
        let whole = found.header("content-length").and_then(|value| value.parse().ok()) == Some(size);
        let other = found.header("x-amz-meta-cid").is_some_and(|cid| cid != root.to_string());
        Ok(whole && !other && found.header("x-amz-meta-pinning-status") != Some("failed"))
    }

    /// The unfinished uploads of this object.
    fn unfinished(&self, agent: &Agent, key: &str) -> Result<Vec<String>, Fail> {
        let found = self.ask(agent, "GET", &format!("/{}", encode(&self.bucket)), &format!("prefix={}&uploads=", encode(key)))?;
        let uploads = found.iter().flat_map(|answer| elements(&answer.text, "Upload"));
        Ok(uploads
            .filter(|upload| element(upload, "Key") == Some(key))
            .filter_map(|upload| Some(encode(element(upload, "UploadId")?)))
            .collect())
    }

    /// The parts that an unfinished upload holds. None when it is gone.
    fn held(&self, agent: &Agent, path: &str, id: &str) -> Result<Option<Vec<Held>>, Fail> {
        let (mut parts, mut after) = (Vec::new(), "0".to_string());
        loop {
            let Some(page) = self.ask(agent, "GET", path, &format!("part-number-marker={after}&uploadId={id}"))? else {
                return Ok(None);
            };
            parts.extend(elements(&page.text, "Part").into_iter().filter_map(|part| {
                let number = |name| element(part, name)?.parse().ok();
                Some((number("PartNumber")?, number("Size")?, element(part, "ETag")?.to_string()))
            }));
            match element(&page.text, "NextPartNumberMarker") {
                Some(next) if element(&page.text, "IsTruncated") == Some("true") && next != after => after = next.to_string(),
                _ => return Ok(Some(parts)),
            }
        }
    }

    /// Send the uncompressed CAR and have Filebase import it. The caller waits for the pin of `root`.
    /// An upload that fails keeps its parts for the next run, unless S3 refused one of them or their sum.
    /// `read` gives the bytes between two places of the CAR, again and in any order.
    pub fn send(&self, agents: &Agents, root: &Cid, layout: &str, size: u64, read: &Bytes) -> Result<(), Fail> {
        let key = Self::key(root, layout);
        let path = format!("/{}/{key}", encode(&self.bucket));
        let stop = AtomicBool::new(false);
        let agent = &agents.parts;
        let length = PART.max(size.div_ceil(PARTS));
        let count = size.div_ceil(length) as usize;
        let place = |at: usize| (at as u64 * length, size.min((at as u64 + 1) * length));

        let earlier = self.unfinished(agent, &key)?;
        let mut kept: BTreeMap<usize, String> = BTreeMap::new();
        let mut resumed = None;
        if let Some(id) = earlier.first() {
            if let Some(parts) = self.held(agent, &path, id)? {
                let fits = |at: usize, size| at < count && place(at).1 - place(at).0 == size;
                let parts =
                    parts.into_iter().filter_map(|(number, size, etag)| Some((number.checked_sub(1)? as usize, size, etag)));
                kept = parts.filter(|(at, size, _)| fits(*at, *size)).map(|(at, _, etag)| (at, etag)).collect();
                resumed = Some(id.clone());
            }
        }
        let id = match resumed {
            Some(id) => id,
            None => {
                let opened = Self::retry(SHORT, &stop, || self.call(agent, "POST", &path, "uploads=", true, &[]))
                    .map_err(|refusal| format!("S3 upload of {root} could not start: {}", refusal.text))?;
                element(&opened.text, "UploadId")
                    .map(encode)
                    .ok_or_else(|| format!("S3 upload of {root} got no UploadId: {}", opened.text))?
            }
        };
        // Filebase keeps the parts of an unfinished upload until it is told to drop them.
        let abort = |id: &str| {
            let query = format!("uploadId={id}");
            drop(Self::retry(SHORT, &AtomicBool::new(false), || self.call(agent, "DELETE", &path, &query, false, &[])));
        };

        let missing: Vec<usize> = (0..count).filter(|at| !kept.contains_key(at)).collect();
        let next = AtomicUsize::new(0);
        let refused = AtomicBool::new(false);
        let part = |at: usize| -> Result<String, Fail> {
            let bytes = read(place(at).0, place(at).1)?;
            let query = format!("partNumber={}&uploadId={id}", at + 1);
            Self::retry(agents.patience, &stop, || self.call(agent, "PUT", &path, &query, false, &bytes))
                .map_err(|refusal| {
                    refused.fetch_or(!refusal.passing(), Ordering::Relaxed);
                    refusal.text
                })
                .and_then(|answer| answer.header("etag").map(str::to_string).ok_or_else(|| "the answer has no ETag".to_string()))
                .map_err(|reason| format!("S3 upload of {root} failed at part {} of {count}: {reason}", at + 1).into())
        };
        let lane = || -> Result<Vec<(usize, String)>, Fail> {
            let mut sent = Vec::new();
            while let Some(at) = missing.get(next.fetch_add(1, Ordering::Relaxed)).filter(|_| !stop.load(Ordering::Relaxed)) {
                sent.push((*at, part(*at).inspect_err(|_| stop.store(true, Ordering::Relaxed))?));
            }
            Ok(sent)
        };
        let sent = std::thread::scope(|scope| {
            let lanes: Vec<_> = (0..LANES).map(|_| scope.spawn(lane)).collect();
            let ended = lanes.into_iter().map(|lane| lane.join().unwrap_or_else(|_| Err("a part's thread panicked".into())));
            ended.collect::<Vec<_>>().into_iter().collect::<Result<Vec<_>, Fail>>()
        });
        let sent = sent.inspect_err(|_| {
            if refused.load(Ordering::Relaxed) {
                abort(&id);
            }
        })?;
        kept.extend(sent.into_iter().flatten());

        let listed: String = kept
            .iter()
            .map(|(at, etag)| format!("<Part><PartNumber>{}</PartNumber><ETag>{etag}</ETag></Part>", at + 1))
            .collect();
        let body = format!("<CompleteMultipartUpload>{listed}</CompleteMultipartUpload>");
        // Whether a try may have finished the upload, or may still do so. Then only the pin can tell.
        let mut unclear = false;
        let ended = Self::retry(agents.patience, &stop, || {
            self.call(&agents.end, "POST", &path, &format!("uploadId={id}"), false, body.as_bytes())
                .inspect_err(|refusal| unclear |= refusal.passing() && refusal.status != Some(429))
        });
        match ended {
            Ok(_) => {
                // The CAR is there, so nobody goes on with these.
                earlier.iter().filter(|other| **other != id).for_each(|other| abort(other));
                Ok(())
            }
            Err(_) if unclear => Ok(()),
            Err(refusal) => {
                if !refusal.passing() {
                    abort(&id);
                }
                Err(format!("S3 upload of {root} could not be finished: {}", refusal.text).into())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Above 625 GiB a part is larger than what a compressed CAR gives at once.
    #[test]
    fn reads_a_large_part_of_a_compressed_car() {
        let mut plain = crate::car::header(&[]);
        let start = plain.len() as u64;
        plain.resize(plain.len() + PIECE as usize + 5, 7);
        plain.push(9);
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), crate::compressed::pack(&plain, 4).unwrap()).unwrap();
        let car = Car::open(file.path()).unwrap();
        assert!(car.bytes((start as usize, plain.len())).is_err());
        assert!(read(&car, start, plain.len() as u64).unwrap() == plain[start as usize..]);
    }

    /// Send a small CAR to an S3 API that gives these answers. The result, and the methods it was asked with.
    fn sent(answers: &'static [(u16, &str)]) -> (Result<(), Fail>, Vec<String>) {
        use std::io::{BufRead, BufReader, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let store = Store {
            endpoint: format!("http://{}", listener.local_addr().unwrap()),
            access: "access".to_string(),
            secret: "secret".to_string(),
            bucket: "bucket".to_string(),
        };
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let mut asked = Vec::new();
            let mut answers = answers.iter();
            loop {
                let mut reader = BufReader::new(listener.accept().unwrap().0);
                let (mut line, mut length) = (String::new(), 0);
                reader.read_line(&mut line).unwrap();
                if line == "END\n" {
                    return asked;
                }
                asked.push(line.split(' ').next().unwrap().to_string());
                let (status, body) = answers.next().unwrap_or(&(204, ""));
                while line.trim_end() != "" {
                    line.clear();
                    reader.read_line(&mut line).unwrap();
                    if let Some(value) = line.to_lowercase().strip_prefix("content-length:") {
                        length = value.trim().parse().unwrap();
                    }
                }
                reader.read_exact(&mut vec![0; length]).unwrap();
                let head =
                    format!("HTTP/1.1 {status} X\r\netag: \"1\"\r\nconnection: close\r\ncontent-length: {}\r\n\r\n", body.len());
                reader.get_mut().write_all((head + body).as_bytes()).unwrap();
            }
        });
        let (root, block) = (crate::cids::of(crate::cids::RAW, b"block"), b"block");
        let mut bytes = crate::car::header(&[root]);
        bytes.push((root.to_bytes().len() + block.len()) as u8);
        bytes.extend(root.to_bytes());
        bytes.extend(block);
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), bytes).unwrap();
        let agent = || Agent::from(Agent::config_builder().http_status_as_error(false).build());
        let agents = Agents { parts: agent(), end: agent(), patience: Duration::ZERO };
        let result = {
            let car = Car::open(file.path()).unwrap();
            store.send(&agents, &root, "0", car.size(), &|from, to| read(&car, from, to))
        };
        std::net::TcpStream::connect(address).unwrap().write_all(b"END\n").unwrap();
        (result, server.join().unwrap())
    }

    const NONE: (u16, &str) = (200, "<ListMultipartUploadsResult/>");
    const OPENED: (u16, &str) = (200, "<UploadId>1</UploadId>");

    #[test]
    fn keeps_the_parts_when_the_line_stays_down() {
        let (result, asked) = sent(&[NONE, OPENED, (503, "")]);
        assert!(result.unwrap_err().to_string().contains("failed at part 1 of 1"));
        assert_eq!(asked, ["GET", "POST", "PUT"]);
    }

    #[test]
    fn drops_the_parts_when_one_is_refused() {
        let (result, asked) = sent(&[NONE, OPENED, (403, "")]);
        assert!(result.is_err());
        assert_eq!(asked, ["GET", "POST", "PUT", "DELETE"]);
    }

    /// Each can come after the upload has ended.
    #[test]
    fn leaves_an_unclear_end_to_the_pin() {
        for answers in [&[NONE, OPENED, (200, ""), (503, "")], &[NONE, OPENED, (200, ""), (504, "")]] {
            let (result, asked) = sent(answers);
            assert!(result.is_ok());
            assert_eq!(asked, ["GET", "POST", "PUT", "POST"]);
        }
    }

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
