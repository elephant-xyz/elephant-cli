//! `upload`: hand a county CAR, or the tables directory `export-tables`
//! wrote, to an IPFS node over the Kubo RPC API, and prove it arrived.
//!
//! A CAR is imported whole (`dag/import`); the node must report the root the
//! archive declares, and a gateway must serve the root block with bytes that
//! hash to it. A raw CountyTables block has no traversable links, so each
//! distinct part needs its own pin and full UnixFS readback first.

use crate::car::{self, Car, Place, Stream};
use crate::cids::{self, DAG_JSON, RAW};
use crate::packages::Packages;
use crate::property::Work;
use crate::report::now;
use crate::s3::{self, Agents, Store};
use crate::space::Space;
use crate::{fetched, unixfs, Fail};
use cid::Cid;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fs::File;
use std::io::{BufWriter, Cursor, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use ureq::unversioned::resolver::DefaultResolver;
use ureq::unversioned::transport::{Connector, TcpConnector};

pub struct Target {
    pub api: String,
    token: Option<String>,
    pub gateway: String,
    pub timeout: Duration,
    unpaced: bool,
    /// Where a CAR goes that is too large for one request, and the most bytes of one request.
    parts: Option<(String, u64)>,
}

/// What the end of an S3 upload can take: Filebase reads the whole CAR before it pins the root.
const READ: u64 = 50_000_000;
/// The same for the pin, which can come long after that.
const PIN: u64 = 10_000_000;

impl Target {
    /// Options win over `IPFS_API`, `IPFS_API_TOKEN` and `ELEPHANT_CAR_GATEWAY`;
    /// with all three `FILEBASE_*` variables set they make the token.
    pub fn new(
        api: Option<&str>,
        token: Option<&str>,
        gateway: Option<&str>,
        timeout: &str,
        unpaced: bool,
        s3: Option<&str>,
        above: u64,
    ) -> Result<Target, Fail> {
        let set = |name: &str| std::env::var(name).ok().filter(|value| !value.is_empty());
        let given = |option: Option<&str>| option.filter(|value| !value.is_empty()).map(str::to_string);
        let seconds: f64 = timeout
            .parse()
            .ok()
            .filter(|seconds: &f64| seconds.is_finite() && *seconds > 0.0)
            .ok_or_else(|| format!("--timeout must be a number of seconds greater than zero, got {timeout}"))?;
        let api = given(api).or_else(|| set("IPFS_API")).unwrap_or_else(|| "http://127.0.0.1:5001".to_string());
        let api = api.trim_end_matches('/').to_string();
        let Some((_, rest)) = api.split_once("://").filter(|(scheme, rest)| !scheme.is_empty() && !rest.is_empty()) else {
            return Err(format!("--api must be a URL with a scheme, got {api}").into());
        };
        let filebase = || {
            let parts = [set("FILEBASE_ACCESS_KEY")?, set("FILEBASE_SECRET_KEY")?, set("FILEBASE_BUCKET")?];
            Some(cid::multibase::Base::Base64Pad.encode(parts.join(":")))
        };
        let hosted = rest.split('/').next() == Some("rpc.filebase.io");
        let gateway = given(gateway).or_else(|| set("ELEPHANT_CAR_GATEWAY")).unwrap_or_else(|| match hosted {
            true => "https://ipfs.filebase.io".to_string(),
            false => "http://127.0.0.1:8080".to_string(),
        });
        let s3 = given(s3).or_else(|| hosted.then(|| "https://s3.filebase.com".to_string()));
        if let Some(url) = s3.as_ref().filter(|url| !url.contains("://")) {
            return Err(format!("--s3-api must be a URL with a scheme, got {url}").into());
        }
        Ok(Target {
            parts: s3.map(|url| (url, above)),
            token: given(token).or_else(|| set("IPFS_API_TOKEN")).or_else(filebase),
            gateway: gateway.trim_end_matches('/').to_string(),
            timeout: Duration::from_secs_f64(seconds),
            api,
            unpaced,
        })
    }

    /// An agent for one URL. Without `within` it is for the transfer of a file.
    fn agent(&self, url: &str, within: Option<Duration>) -> ureq::Agent {
        self.connect(
            url,
            ureq::Agent::config_builder().http_status_as_error(false).timeout_global(within).build(),
            within.is_none(),
        )
    }

    /// An agent for the transfer of a file that gives up when the server takes nothing for `--timeout` or does not
    /// answer within `answer`.
    fn patient(&self, url: &str, answer: Duration) -> ureq::Agent {
        let limit = Some(self.timeout);
        let config = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_resolve(limit)
            .timeout_connect(limit)
            .timeout_per_write(limit)
            .timeout_recv_response(Some(answer))
            .timeout_recv_body(Some(answer));
        self.connect(url, config.build(), true)
    }

    fn connect(&self, url: &str, config: ureq::config::Config, transfer: bool) -> ureq::Agent {
        let (tls, resolver) = (crate::answer::Tls::default(), DefaultResolver::default());
        // A host in NO_PROXY is reached without the proxy.
        let proxy = config.proxy().filter(|proxy| !url.parse().is_ok_and(|url| proxy.is_no_proxy(&url)));
        match (transfer, proxy) {
            // Through a proxy, ureq's own connectors do it.
            (true, None) if self.unpaced => {
                ureq::Agent::with_parts(config, ().chain(TcpConnector::default()).chain(tls), resolver)
            }
            (true, None) => ureq::Agent::with_parts(config, crate::pace::Tcp.chain(tls), resolver),
            _ => config.into(),
        }
    }

    fn rpc(&self, call: &str, within: Option<Duration>) -> ureq::RequestBuilder<ureq::typestate::WithBody> {
        let url = format!("{}/api/v0/{call}", self.api);
        let mut request = self.agent(&url, within).post(url);
        if let Some(token) = &self.token {
            request = request.header("authorization", format!("Bearer {token}"));
        }
        request
    }

    /// Stream `size` bytes as the one field of a multipart form, under the name of the file.
    fn post(&self, call: &str, file: &Path, size: u64, bytes: impl Read) -> Result<String, Fail> {
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos();
        let boundary = format!("----elephant-cli-{stamp:x}-{:x}", std::process::id());
        let name = file.file_name().unwrap_or_default().to_string_lossy();
        let head = format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{name}\"\r\nContent-Type: application/octet-stream\r\n\r\n"
        );
        let tail = format!("\r\n--{boundary}--\r\n");
        let length = head.len() as u64 + size + tail.len() as u64;
        let mut body = Cursor::new(head.into_bytes()).chain(bytes).chain(Cursor::new(tail.into_bytes()));
        let mut response = self
            .rpc(call, None)
            .header("content-type", format!("multipart/form-data; boundary={boundary}"))
            .header("content-length", length.to_string())
            .send(ureq::SendBody::from_reader(&mut body))
            .map_err(|error| self.redacted(error.to_string()))?;
        let status = response.status();
        let text = response.body_mut().with_config().limit(64 << 20).read_to_string()?;
        if !status.is_success() {
            let call = call.split('?').next().unwrap_or(call);
            let text = self.redacted(text);
            return Err(format!("{call} failed: {} {}: {text}", status.as_u16(), status.canonical_reason().unwrap_or("")).into());
        }
        Ok(text)
    }

    /// What a server said, without the token: a server can repeat what it was sent.
    fn redacted(&self, text: String) -> String {
        self.token.as_ref().map_or(text.clone(), |token| text.replace(token, "<token>"))
    }

    /// Whether the node has pinned all of `cid`.
    fn pinned(&self, cid: &Cid, left: Duration) -> Result<Option<()>, Fail> {
        let mut response = self.rpc(&format!("pin/ls?arg={cid}&type=recursive"), Some(left)).send_empty()?;
        let status = response.status();
        if matches!(status.as_u16(), 401 | 403) {
            return Err(format!("pin/ls failed: {status} for {cid}").into());
        }
        // Providers report absent pins with different errors. Only a confirmed pin skips a send.
        if !status.is_success() {
            return Ok(None);
        }
        let answer: Value = serde_json::from_str(&response.body_mut().read_to_string()?)?;
        Ok((answer["Keys"][cid.to_string()]["Type"] == "recursive").then_some(()))
    }

    /// A retry can reuse an independent pin, but must still read back the bytes.
    fn retain(&self, cid: &Cid, wait: Duration, send: impl FnOnce() -> Result<(), Fail>) -> Result<(), Fail> {
        if self.pinned(cid, self.timeout)?.is_some() {
            return Ok(());
        }
        send()?;
        poll(Instant::now() + wait, &format!("recursive pin of {cid}"), |left| self.pinned(cid, left.min(self.timeout)))
    }
}

/// Stream a successful gateway response, retrying unavailable content in `poll`.
fn get(url: &str, within: Duration, part_timeout: Option<Duration>) -> Result<Option<ureq::Body>, Fail> {
    let config = ureq::Agent::config_builder().http_status_as_error(false);
    // A large Parquet transfer can outlast the wait for the gateway. Bound stalls between reads.
    let config = match part_timeout {
        Some(idle) => config
            .timeout_resolve(Some(within))
            .timeout_connect(Some(within))
            .timeout_recv_response(Some(within))
            .timeout_per_read(Some(idle)),
        None => config.timeout_global(Some(within)),
    };
    let agent: ureq::Agent = config.build().into();
    let response = agent.get(url).call()?;
    Ok(response.status().is_success().then(|| response.into_body()))
}

/// Try `step` every two seconds until it gives a value or the time is up.
fn poll<T>(deadline: Instant, what: &str, mut step: impl FnMut(Duration) -> Result<Option<T>, Fail>) -> Result<T, Fail> {
    let mut reason = String::new();
    loop {
        let left = deadline.saturating_duration_since(Instant::now()).max(Duration::from_millis(1));
        match step(left) {
            Ok(Some(value)) => return Ok(value),
            Ok(None) => {}
            Err(error) => reason = format!(": {error}"),
        }
        if Instant::now() >= deadline {
            return Err(format!("Timed out waiting for {what}{reason}").into());
        }
        std::thread::sleep(Duration::from_secs(2).min(deadline.saturating_duration_since(Instant::now())));
    }
}

/// The JSON objects of an NDJSON answer.
fn lines(text: &str) -> Result<Vec<Value>, Fail> {
    let kept = text.lines().filter(|line| line.trim_start().starts_with('{'));
    Ok(kept.map(serde_json::from_str).collect::<Result<_, _>>()?)
}

/// Compare the full CID. A matching digest under DAG-JSON would expose links again.
fn same(a: &str, b: &Cid) -> bool {
    Cid::try_from(a).is_ok_and(|a| a == *b)
}

pub struct Imported {
    pub root: Cid,
    pub blocks: u64,
    pub chunks: usize,
    pub gateway_url: String,
    pub uploaded_at: String,
}

fn retryable_error(error: &Fail) -> bool {
    // Do not retry 4xx client errors from Kubo/Filebase; retry 5xx and transport failures. The rest of the
    // text can quote the server.
    !error.to_string().starts_with("dag/import failed: 4")
}

fn dag_import(pin_roots: bool) -> String {
    format!("dag/import?pin-roots={pin_roots}&stats=true")
}

fn import(file: &Path, car: &Car, root: &Cid, unpinned: Option<usize>, target: &Target, attempts: usize) -> Result<u64, Fail> {
    let call = dag_import(unpinned.is_none());
    let mut attempt = 0;
    let text = loop {
        attempt += 1;
        match target.post(&call, file, car.size(), Stream { car, at: 0 }) {
            Ok(text) => break text,
            Err(error) if attempt < attempts && retryable_error(&error) => {
                std::thread::sleep(Duration::from_millis(250 * (1u64 << (attempt - 1))));
            }
            Err(error) => return Err(error),
        }
    };
    imported(&text, root, unpinned)
}

/// The block count of an import whose answer names `root`.
fn imported(text: &str, root: &Cid, unpinned: Option<usize>) -> Result<u64, Fail> {
    let answers = lines(text)?;
    let reported: Vec<&Value> = answers.iter().filter_map(|answer| answer.get("Root")).collect();
    let count = answers.iter().find_map(|answer| answer["Stats"]["BlockCount"].as_u64());
    // Kubo reports only statistics for chunks imported with pin-roots=false.
    if let Some(expected) = unpinned.filter(|_| reported.is_empty()) {
        if answers.len() != 1 || count != Some(expected as u64) {
            return Err(format!("dag/import block count mismatch (expected {expected}); response: {text}").into());
        }
        return Ok(expected as u64);
    }
    let [node] = reported[..] else {
        return Err(format!("dag/import returned {} roots, expected one; response: {text}", reported.len()).into());
    };
    let named = node["Cid"]["/"].as_str().unwrap_or_default();
    if let Some(problem) = node["PinErrorMsg"].as_str().filter(|problem| !problem.is_empty()) {
        return Err(format!("Pinning {named} failed: {problem}").into());
    }
    if !same(named, root) {
        return Err(format!("dag/import reported root {named} but the CAR root is {root}").into());
    }
    Ok(count.unwrap_or(0))
}

fn write_chunk(path: &Path, archive: &Car, header_root: &Cid, blocks: &[(Cid, Place)]) -> Result<Car, Fail> {
    let mut out = BufWriter::new(File::create(path)?);
    out.write_all(&car::header(&[*header_root]))?;
    for (cid, place) in blocks {
        car::put(&mut out, cid, &archive.bytes(*place)?)?;
    }
    out.flush()?;
    Car::open(path)
}

/// Check the whole archive before the first POST, even when importing it in chunks.
fn sources(car: &Car) -> Result<(), Fail> {
    let (mut held, mut linked) = (HashSet::new(), Vec::new());
    for entry in car.blocks() {
        let (cid, place) = entry?;
        held.insert(cid);
        // Raw blocks can hold JSON entities as well as binary data.
        let value = match serde_json::from_slice::<Value>(&car.bytes(place)?) {
            Ok(value) => value,
            Err(error) if cid.codec() == DAG_JSON => return Err(format!("{cid}: {error}").into()),
            Err(_) => continue,
        };
        for doc in crate::archive::documents(&value) {
            let source = crate::archive::require_link(doc).map_err(|error| format!("{cid}: {error}"))?;
            if source.is_some() && cid.codec() != DAG_JSON {
                return Err(format!("block {cid} contains an individual source and must use dag-json").into());
            }
            linked.extend(source.map(|source| (cid, source)));
        }
    }
    if let Some((record, source)) = linked.iter().find(|(_, source)| !held.contains(source)) {
        return Err(format!(
            "record {record} is in the CAR without its source {source}. After hash --drop-sources, a CAR can only be sent as \
             packages, with --by-year and --package"
        )
        .into());
    }
    Ok(())
}

/// Bring a CAR of `size` bytes to Filebase in parts, and wait for the pin of its root.
fn in_parts(target: &Target, url: &str, root: &Cid, layout: Sha256, size: u64, read: &s3::Bytes) -> Result<(), Fail> {
    let store = Store::new(url, target.token.as_deref())?;
    let layout = cid::multibase::Base::Base16Lower.encode(&layout.finalize()[..8]);
    let within = |speed| target.timeout + Duration::from_secs(size / speed);
    let agents =
        Agents { parts: target.patient(url, target.timeout), end: target.patient(url, within(READ)), patience: s3::LONG };
    // A pinned root is not sent again.
    target.retain(root, within(PIN), || {
        // Neither is a CAR that an earlier run brought there: only its pin is missing.
        if store.holds(&agents, root, &layout, size)? {
            return Ok(());
        }
        store.send(&agents, root, &layout, size, read)
    })
}

/// Import a CAR and read its root block back through the gateway.
/// A CAR too large for one request to Filebase goes through its S3 API in parts.
/// When `chunk_bytes` is set and the CAR is larger than that limit, non-root blocks are uploaded in
/// chunk CARs (`pin-roots=false`, retried on transient failures) before importing and pinning the
/// single root CAR (`pin-roots=true`).
pub fn car(file: &Path, target: &Target, chunk_bytes: Option<u64>) -> Result<Imported, Fail> {
    let archive = Car::open(file)?;
    let [root] = archive.roots[..] else {
        return Err(format!("Expected one root in {}, found {}", file.display(), archive.roots.len()).into());
    };
    if root.hash().code() != 0x12 {
        return Err(format!(
            "Unsupported root hash: {root} uses multihash code {}, only sha2-256 roots can be verified",
            root.hash().code()
        )
        .into());
    }
    sources(&archive)?;
    let large = target.parts.as_ref().filter(|(_, above)| chunk_bytes.is_none() && archive.size() > *above);
    if let Some((url, _)) = large {
        let (mut blocks, mut layout) = (0, Sha256::new());
        for entry in archive.blocks() {
            let (cid, place) = entry?;
            layout.update(cid.to_bytes());
            layout.update((place.0 as u64).to_le_bytes());
            blocks += 1;
        }
        in_parts(target, url, &root, layout, archive.size(), &|from, to| s3::read(&archive, from, to))?;
        return verify(target, root, blocks, 1);
    }
    let (blocks, chunks) = match chunk_bytes.filter(|limit| archive.size() > *limit) {
        None => (import(file, &archive, &root, None, target, 1)?, 1),
        Some(limit) => {
            let scratch = Work::new("upload-chunk")?;
            let chunk_path = scratch.0.join("chunk.car");
            let mut pending: Vec<(Cid, Place)> = Vec::new();
            let mut pending_bytes = 0u64;
            let mut root_place: Option<Place> = None;
            let mut total_blocks = 0u64;
            let mut chunk_count = 0usize;
            for entry in archive.blocks() {
                let (cid, place) = entry?;
                if cid == root {
                    root_place.get_or_insert(place);
                    continue;
                }
                let section = (place.1 - place.0) as u64 + 64;
                if !pending.is_empty() && pending_bytes.saturating_add(section) > limit {
                    let chunk_root = pending.last().expect("non-empty chunk").0;
                    let chunk = write_chunk(&chunk_path, &archive, &chunk_root, &pending)?;
                    total_blocks += import(&chunk_path, &chunk, &chunk_root, Some(pending.len()), target, 3)?;
                    chunk_count += 1;
                    pending.clear();
                    pending_bytes = 0;
                }
                pending.push((cid, place));
                pending_bytes = pending_bytes.saturating_add(section);
            }
            let Some(root_place) = root_place else {
                return Err(format!("Root block {root} is not in {}", file.display()).into());
            };
            let root_section = (root_place.1 - root_place.0) as u64 + 64;
            if !pending.is_empty() && pending_bytes.saturating_add(root_section) > limit {
                let chunk_root = pending.last().expect("non-empty chunk").0;
                let chunk = write_chunk(&chunk_path, &archive, &chunk_root, &pending)?;
                total_blocks += import(&chunk_path, &chunk, &chunk_root, Some(pending.len()), target, 3)?;
                chunk_count += 1;
                pending.clear();
            }
            pending.push((root, root_place));
            let chunk = write_chunk(&chunk_path, &archive, &root, &pending)?;
            total_blocks += import(&chunk_path, &chunk, &root, None, target, 3)?;
            chunk_count += 1;
            (total_blocks, chunk_count)
        }
    };
    verify(target, root, blocks, chunks)
}

/// Import one package of a county CAR, read out of that CAR while it is sent. Source archives that it lacks are first
/// brought into the file `fetch`, which is deleted once the package is sent.
pub fn package(
    file: &Path,
    target: &Target,
    (field, name): (&str, &str),
    fetch: Option<(&Path, u64)>,
) -> Result<(Imported, usize), Fail> {
    let archive = Car::open(file)?;
    let mut packages = Packages::new(&archive, field)?;
    let lacking = packages.lacking(name)?;
    let fetched = match fetch.filter(|_| !lacking.is_empty()) {
        Some((path, keep)) => {
            if path.exists() && path.canonicalize()? == file.canonicalize()? {
                return Err("--fetch-sources must not name the county CAR".into());
            }
            let space = Space::new(keep, [(path.to_path_buf(), 0)])?;
            Some(fetched::restore(target, &lacking, path, &space).map_err(|error| space.explain(error))?)
        }
        None if lacking.is_empty() => None,
        None => {
            return Err(format!(
                "{} records of package {name} are in the CAR without their sources, as after hash --drop-sources. \
                 --fetch-sources gets them from the gateway",
                lacking.len()
            )
            .into())
        }
    };
    if let Some(fetched) = &fetched {
        packages.fetched(fetched)?;
    }
    let package = packages.stream(name)?;
    let root = package.root;
    let blocks = match target.parts.as_ref().filter(|(_, above)| package.size > *above) {
        Some((url, _)) => {
            in_parts(target, url, &root, package.layout(), package.size, &|from, to| package.part(from, to))?;
            package.blocks
        }
        None => {
            let name = file.with_file_name(format!("{name}.car"));
            imported(&target.post(&dag_import(true), &name, package.size, package)?, &root, None)?
        }
    };
    let sent = verify(target, root, blocks, 1)?;
    if let Some((path, _)) = fetch.filter(|(path, _)| path.is_file()) {
        std::fs::remove_file(path).map_err(|error| format!("cannot delete {}: {error}", path.display()))?;
    }
    Ok((sent, lacking.len()))
}

fn verify(target: &Target, root: Cid, blocks: u64, chunks: usize) -> Result<Imported, Fail> {
    let uploaded_at = now();
    let gateway_url = format!("{}/ipfs/{root}", target.gateway);
    let deadline = Instant::now() + target.timeout;
    let bytes = poll(deadline, &format!("{gateway_url} to resolve"), |left| {
        Ok(get(&format!("{gateway_url}?format=raw"), left, None)?
            .map(|mut body| body.with_config().limit(1 << 30).read_to_vec())
            .transpose()?)
    })?;
    let served = cids::of(root.codec(), &bytes);
    if served.hash() != root.hash() {
        return Err(format!("Gateway bytes for {root} hash to {served}, not the root").into());
    }
    Ok(Imported { root, blocks, chunks, gateway_url, uploaded_at })
}

pub struct Tables {
    pub imported: Imported,
    /// The root of the county CAR, or the CID of the list of its packages.
    pub county_root: Cid,
    pub parts: usize,
}

/// Verify every Parquet file through its own CID before publishing the table list.
pub fn tables(dir: &Path, target: &Target) -> Result<Tables, Fail> {
    let index = dir.join("tables.car");
    let archive = Car::open(&index)?;
    let blocks: Vec<_> = archive.blocks().collect::<Result<_, _>>()?;
    let ([root], [(cid, place)]) = (&archive.roots[..], &blocks[..]) else {
        return Err(format!("{} must hold one CountyTables block", index.display()).into());
    };
    let bytes = &*archive.bytes(*place)?;
    if root != cid || !matches!(root.codec(), RAW | DAG_JSON) || cids::of(root.codec(), bytes) != *root {
        return Err(format!("{} does not match its CountyTables root {root}", index.display()).into());
    }
    if root.codec() == RAW {
        let manifest = dir.join("tables.json");
        if std::fs::read(&manifest).map_err(|error| format!("{}: {error}", manifest.display()))? != bytes {
            return Err(format!("{} does not match {} root {root}", manifest.display(), index.display()).into());
        }
    }
    let document: Value = serde_json::from_slice(bytes).map_err(|error| format!("{root}: {error}"))?;
    let link = |value: &Value| value["/"].as_str().and_then(|text| Cid::try_from(text).ok());
    let (Some("CountyTables"), Some(county_root), Some(listed)) =
        (document["label"].as_str(), link(&document["county_root"]), document["tables"].as_object())
    else {
        return Err(format!("{} does not hold a CountyTables root", index.display()).into());
    };
    // The root of a CAR is DAG-JSON. Tables that name a raw block name the list of its packages.
    let list = (county_root.codec() == RAW).then(|| packages(dir, &county_root)).transpose()?;
    // Every part is checked on disk before anything is sent.
    let mut parts = Vec::new();
    for (table, entry) in listed {
        let Some(entries) = entry["parts"].as_array() else {
            return Err(format!("{} records no parts list for {table}", index.display()).into());
        };
        for (at, part) in entries.iter().enumerate() {
            let file = dir.join(table).join(format!("part-{at:05}.parquet"));
            let Some(cid) = link(&part["cid"]) else {
                return Err(format!("{} records no CID for {table} part {at}", index.display()).into());
            };
            let source = File::open(&file).map_err(|error| format!("{}: {error}", file.display()))?;
            let size = source.metadata()?.len();
            let recorded = part["bytes"].as_u64().ok_or_else(|| format!("missing byte count for {}", file.display()))?;
            if size != recorded {
                return Err(format!("{} is {size} bytes but {} records {recorded}", file.display(), index.display()).into());
            }
            let actual = unixfs::cid(source).map_err(|error| format!("{}: {error}", file.display()))?;
            if actual != cid {
                return Err(format!("{} has CID {actual} but the index records {cid}", file.display()).into());
            }
            parts.push((file, cid, recorded));
        }
    }
    let mut seen = HashSet::new();
    for (file, cid, recorded) in parts.iter().filter(|part| seen.insert(part.1)) {
        target.retain(cid, target.timeout, || {
            let text = target
                .post("add?pin=true&cid-version=1&raw-leaves=true&chunker=size-262144", file, *recorded, File::open(file)?)
                .map_err(|error| format!("{}: {error}", file.display()))?;
            let answers = lines(&text)?;
            let hash = answers.iter().find_map(|answer| answer["Hash"].as_str());
            if !hash.is_some_and(|hash| same(hash, cid)) {
                return Err(format!(
                    "add returned {} for {} but the index records {cid}",
                    hash.unwrap_or("no CID"),
                    file.display()
                )
                .into());
            }
            Ok(())
        })?;
        let url = format!("{}/ipfs/{cid}", target.gateway);
        let served = poll(Instant::now() + target.timeout, &url, |left| {
            get(&url, left, Some(target.timeout))?
                .map(|body| unixfs::cid(body.into_reader().take(recorded.saturating_add(1))))
                .transpose()
        })?;
        if served != *cid {
            return Err(format!("Gateway bytes for {cid} hash to {served}, not the recorded part").into());
        }
    }
    if let Some((file, list)) = &list {
        target.retain(&county_root, target.timeout, || import(file, list, &county_root, None, target, 1).map(drop))?;
        verify(target, county_root, 1, 1)?;
    }
    target.retain(root, target.timeout, || match import(&index, &archive, root, None, target, 1) {
        Ok(_) => Ok(()),
        Err(error) if root.codec() == DAG_JSON && error.to_string().contains("dag/import failed: 400") => {
            Err(format!("{error}. For a legacy tables CAR, rerun export-tables with --atlas-page to publish a new raw root")
                .into())
        }
        Err(error) => Err(error),
    })?;
    let imported = verify(target, *root, 1, 1)?;
    Ok(Tables { imported, county_root, parts: parts.len() })
}

/// The list of packages beside the tables that name it, checked against their `county_root`.
fn packages(dir: &Path, county_root: &Cid) -> Result<(PathBuf, Car), Fail> {
    let file = dir.join("packages.car");
    let list = Car::open(&file).map_err(|error| format!("{}: {error}", file.display()))?;
    let blocks: Vec<_> = list.blocks().collect::<Result<_, _>>()?;
    let whole = match (&list.roots[..], &blocks[..]) {
        ([root], [(cid, place)]) => root == county_root && cid == root && cids::of(RAW, &list.bytes(*place)?) == *root,
        _ => false,
    };
    match whole {
        true => Ok((file, list)),
        false => Err(format!("{} is not the list of packages {county_root} that the tables name", file.display()).into()),
    }
}
