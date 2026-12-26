//! Shared test support: a scratch directory, the CLI under test, and builders
//! for blocks and CAR files. The builders are written independently of the
//! crate's own CAR code so a test never checks the code against itself.
#![allow(dead_code)]

pub mod browser;
pub mod county;
pub mod gateway;
pub mod http;

use cid::multihash::Multihash;
use cid::Cid;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU32, Ordering};

pub const DAG_JSON: u64 = 0x0129;
pub const RAW: u64 = 0x55;

/// A scratch directory, removed when dropped.
pub struct Scratch(pub PathBuf);

static NEXT: AtomicU32 = AtomicU32::new(0);

impl Scratch {
    pub fn new() -> Scratch {
        let name = format!("elephant-cli-test-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed));
        let path = std::env::temp_dir().join(name);
        std::fs::create_dir_all(&path).unwrap();
        Scratch(path)
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }

    pub fn text(&self, name: &str) -> String {
        std::fs::read_to_string(self.path(name)).unwrap()
    }

    /// Run the CLI offline, with this directory as cwd and `schemas/` as the schema cache.
    pub fn run(&self, args: &[&str]) -> Ran {
        self.run_with(args, &[])
    }

    /// Build a Command for the CLI offline, with this directory as cwd and `schemas/` as the schema cache.
    pub fn command(&self, args: &[&str], env: &[(&str, &str)]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_elephant-cli"));
        cmd.args(args)
            .current_dir(&self.0)
            .env("ELEPHANT_SCHEMA_CACHE_DIR", self.path("schemas"))
            .env_remove("ELEPHANT_SCHEMA_REFRESH_MINUTES")
            .env("ELEPHANT_OFFLINE", "1")
            .env("NO_COLOR", "1")
            .envs(env.iter().copied());
        cmd
    }

    /// As `run`, with extra environment variables (which may switch the network back on).
    pub fn run_with(&self, args: &[&str], env: &[(&str, &str)]) -> Ran {
        Ran::from(self.command(args, env).output().unwrap())
    }

    /// Embed the captures in prepared/ and build a CAR for the table export tests.
    pub fn embed_captures(&self) {
        zip_dir(&self.path("prepared"), &self.path("prepared.zip"));
        let handler = r#"export async function handler({ input, writeJson, writeRelationship }) {
            await writeJson('property', { ...input.parcel, property_type: 'SingleFamily', property_legal_description_text: null });
            await writeJson('source_http_request', input.source_http_request);
            await writeRelationship({ type: 'property_has_source_http_request', name: 'rel_request',
                                      from: 'property', to: 'source_http_request' });
        }"#;
        zip_of(&[("handler.js", handler)], &self.path("handler.zip"));
        let transformed = self.run(&[
            "transform",
            "--input-zip",
            "prepared.zip",
            "--transform-zip",
            "handler.zip",
            "--embed-captures",
            "--output-zip",
            "transformed.zip",
        ]);
        assert_eq!(transformed.code, 0, "{}", transformed.stderr);
        let hashed = self.run(&["hash", "transformed.zip", "--output-car", "county.car"]);
        assert_eq!(hashed.code, 0, "{}", hashed.stderr);
    }

    /// The data rows of a CSV the CLI wrote.
    pub fn rows(&self, name: &str) -> Vec<Vec<String>> {
        csv(&self.text(name))
    }

    /// Assert that no CSV files were created in this scratch directory.
    pub fn assert_no_csv(&self) {
        let csvs: Vec<_> = std::fs::read_dir(&self.0)
            .unwrap()
            .flatten()
            .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "csv"))
            .collect();
        assert!(csvs.is_empty(), "unexpected CSV files created: {csvs:?}");
    }

    /// Structured validation error objects converted from a standalone `validate` CSV report.
    pub fn validation_errors(&self, csv_name: &str) -> Vec<Value> {
        self.rows(csv_name)
            .into_iter()
            .map(|row| {
                let file_path = Path::new(&row[2]).file_name().unwrap().to_string_lossy().into_owned();
                json!({
                    "property_cid": row[0],
                    "data_group_cid": row[1],
                    "file_path": file_path,
                    "error_path": row[3],
                    "error_message": row[4],
                    "current_value": row[5],
                })
            })
            .collect()
    }

    /// Copy a directory of fixtures (relative to `tests/fixtures`) into this scratch directory.
    pub fn copy(&self, fixture: &str, name: &str) {
        fn tree(from: &Path, to: &Path) {
            std::fs::create_dir_all(to).unwrap();
            for entry in std::fs::read_dir(from).unwrap() {
                let entry = entry.unwrap();
                let target = to.join(entry.file_name());
                if entry.file_type().unwrap().is_dir() {
                    tree(&entry.path(), &target);
                } else {
                    std::fs::copy(entry.path(), target).unwrap();
                }
            }
        }
        tree(&fixtures().join(fixture), &self.path(name));
    }

    /// Fill the schema cache with the lexicon snapshot the fixtures were made against.
    pub fn lexicon(&self) {
        self.copy("lexicon", "schemas");
    }

    /// Fill the schema cache with the source_http_request-class lexicon snapshot.
    pub fn lexicon_v2(&self) {
        self.copy("lexicon-source-class", "schemas");
    }

    /// Fill the schema cache with the linked source_document lexicon snapshot.
    pub fn lexicon_source_document(&self) {
        self.copy("lexicon-source-document", "schemas");
        self.ledger_schema();
    }

    // The County and Mortgage snapshots predate ledger v1. Overlay just the published work schema
    // (bafkreidjrhm5qdailrsg4bxvea56q56lfcuipsr3pkppmri5dw7klfmgqi) in the scratch cache.
    pub fn ledger_schema(&self) {
        let manifest: Value = serde_json::from_str(&self.text("schemas/manifest.json")).unwrap();
        let work = manifest["work"]["ipfsCid"].as_str().unwrap();
        std::fs::copy(fixtures().join("ledger/work.json"), self.path(&format!("schemas/{work}.json"))).unwrap();
    }
}

/// Build a deterministic tar.gz holding a single member `document.pdf` with `bytes`.
pub fn make_pdf_tar_gz(bytes: &[u8]) -> Vec<u8> {
    let mut header = tar::Header::new_ustar();
    header.set_size(bytes.len() as u64);
    header.set_mode(0o644);
    header.set_mtime(0);
    header.set_uid(0);
    header.set_gid(0);
    let gzip = flate2::GzBuilder::new().mtime(0).operating_system(255).write(Vec::new(), flate2::Compression::new(6));
    let mut archive = tar::Builder::new(gzip);
    archive.append_data(&mut header, "document.pdf", bytes).unwrap();
    archive.into_inner().unwrap().finish().unwrap()
}

/// Generate pseudo-random incompressible bytes of length `len` so gzip output exceeds 256 KiB (multi-chunk UnixFS).
pub fn incompressible_pdf(seed: u64, len: usize) -> Vec<u8> {
    let mut state = seed | 1;
    let mut out = Vec::with_capacity(len);
    out.extend_from_slice(b"%PDF-1.4\n");
    while out.len() < len {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        out.push((state >> 33) as u8);
    }
    out
}

/// Write a valid standalone County record with an embedded individual PDF source_document (.tar.gz).
pub fn write_record_with_source(scratch: &Scratch, dir: &str, parcel_id: &str, legal_desc: &str, tar_gz: &[u8]) {
    let base = scratch.path(dir);
    std::fs::create_dir_all(&base).unwrap();
    let address_json = std::fs::read_to_string(fixtures().join("transform/v2/input/address.json")).unwrap();
    std::fs::write(base.join("address.json"), &address_json).unwrap();
    std::fs::write(
        base.join("property.json"),
        serde_json::to_vec(&json!({
            "parcel_identifier": parcel_id,
            "property_legal_description_text": legal_desc,
            "property_type": "SingleFamily"
        }))
        .unwrap(),
    )
    .unwrap();
    std::fs::write(
        base.join("source_req.json"),
        serde_json::to_vec(&json!({ "method": "GET", "url": format!("https://county.example.com/p/{parcel_id}") })).unwrap(),
    )
    .unwrap();
    std::fs::write(base.join("capture.tar.gz"), tar_gz).unwrap();
    std::fs::write(
        base.join("source_doc.json"),
        serde_json::to_vec(&json!({
            "name": "deed",
            "scope": "individual",
            "content_type": "application/pdf",
            "content_encoding": "tar.gz",
            "content": { "/": "./capture.tar.gz" }
        }))
        .unwrap(),
    )
    .unwrap();
    std::fs::write(base.join("rel_pa.json"), r#"{"from":{"/":"./property.json"},"to":{"/":"./address.json"}}"#).unwrap();
    std::fs::write(base.join("rel_ps.json"), r#"{"from":{"/":"./property.json"},"to":{"/":"./source_req.json"}}"#).unwrap();
    std::fs::write(base.join("rel_sd.json"), r#"{"from":{"/":"./source_req.json"},"to":{"/":"./source_doc.json"}}"#).unwrap();
    std::fs::write(
        base.join("county.json"),
        r#"{"label":"County","relationships":{"property_has_address":{"/":"./rel_pa.json"},"property_has_source_http_request":[{"/":"./rel_ps.json"}],"source_http_request_has_source_document":[{"/":"./rel_sd.json"}]}}"#,
    )
    .unwrap();
}

/// One frame with its size and a checksum.
pub fn frame(bytes: &[u8]) -> Vec<u8> {
    let mut packer = zstd::bulk::Compressor::new(3).unwrap();
    packer.include_checksum(true).unwrap();
    packer.compress(bytes).unwrap()
}

/// Compress each `size` bytes of a CAR on their own. With `heads`, a frame that zstd skips comes before each.
pub fn frames(car: &[u8], size: usize, heads: bool) -> Vec<u8> {
    let mut out = Vec::new();
    for piece in car.chunks(size) {
        let frame = frame(piece);
        if heads {
            out.extend(0x184d_2a50u32.to_le_bytes());
            out.extend(4u32.to_le_bytes());
            out.extend((frame.len() as u32).to_le_bytes());
        }
        out.extend(frame);
    }
    out
}

/// Entry names and contents of a ZIP file.
pub fn entries(file: &Path) -> std::collections::BTreeMap<String, Vec<u8>> {
    use std::io::Read;
    let mut archive = zip::ZipArchive::new(std::fs::File::open(file).unwrap()).unwrap();
    (0..archive.len())
        .map(|at| {
            let mut entry = archive.by_index(at).unwrap();
            let mut bytes = Vec::new();
            entry.read_to_end(&mut bytes).unwrap();
            (entry.name().unwrap().to_string(), bytes)
        })
        .collect()
}

/// Pack a directory as a ZIP; its files sit at the root of the archive.
pub fn zip_dir(dir: &Path, to: &Path) {
    use std::io::Write;
    fn add(writer: &mut zip::ZipWriter<std::fs::File>, dir: &Path, prefix: &str) {
        let mut found: Vec<_> = std::fs::read_dir(dir).unwrap().map(|entry| entry.unwrap().path()).collect();
        found.sort();
        for path in found {
            let name = format!("{prefix}{}", path.file_name().unwrap().to_string_lossy());
            if path.is_dir() {
                add(writer, &path, &format!("{name}/"));
                continue;
            }
            writer.start_file(name, zip::write::SimpleFileOptions::default()).unwrap();
            writer.write_all(&std::fs::read(path).unwrap()).unwrap();
        }
    }
    let mut writer = zip::ZipWriter::new(std::fs::File::create(to).unwrap());
    add(&mut writer, dir, "");
    writer.finish().unwrap();
}

/// Pack a fixture directory (relative to `tests/fixtures`) as a ZIP.
pub fn pack(fixture: &str, to: &Path) {
    zip_dir(&fixtures().join(fixture), to);
}

/// Pack files given as (name, content) pairs as a ZIP.
pub fn zip_of(files: &[(&str, &str)], to: &Path) {
    let pairs: Vec<(&str, &[u8])> = files.iter().map(|&(name, content)| (name, content.as_bytes())).collect();
    zip_bytes(&pairs, to);
}

/// Pack files given as (name, raw bytes) pairs as a ZIP.
pub fn zip_bytes(files: &[(&str, &[u8])], to: &Path) {
    use std::io::Write;
    let mut writer = zip::ZipWriter::new(std::fs::File::create(to).unwrap());
    for (name, content) in files {
        writer.start_file(*name, zip::write::SimpleFileOptions::default()).unwrap();
        writer.write_all(content).unwrap();
    }
    writer.finish().unwrap();
}

pub fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests").join("fixtures")
}

/// The data rows of CSV text: fields may be quoted, with `""` for a quote.
pub fn csv(text: &str) -> Vec<Vec<String>> {
    let mut rows = Vec::new();
    let mut row = Vec::new();
    let mut field = String::new();
    let mut quoted = false;
    let mut chars = text.chars().peekable();
    while let Some(next) = chars.next() {
        match next {
            '"' if quoted && chars.peek() == Some(&'"') => {
                field.push('"');
                chars.next();
            }
            '"' => quoted = !quoted,
            ',' if !quoted => row.push(std::mem::take(&mut field)),
            '\n' if !quoted => {
                row.push(std::mem::take(&mut field));
                rows.push(std::mem::take(&mut row));
            }
            other => field.push(other),
        }
    }
    if !field.is_empty() || !row.is_empty() {
        row.push(field);
        rows.push(row);
    }
    rows.into_iter().skip(1).collect()
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub struct Ran {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl From<Output> for Ran {
    fn from(output: Output) -> Ran {
        Ran {
            code: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        }
    }
}

impl Ran {
    /// stdout parsed as the single JSON document `--json` prints.
    pub fn json(&self) -> Value {
        serde_json::from_str(&self.stdout)
            .unwrap_or_else(|error| panic!("stdout is not JSON ({error}):\n{}\nstderr:\n{}", self.stdout, self.stderr))
    }
}

#[derive(Clone)]
pub struct Block {
    pub cid: Cid,
    pub bytes: Vec<u8>,
}

fn block(codec: u64, bytes: Vec<u8>) -> Block {
    let hash = Multihash::<64>::wrap(0x12, &Sha256::digest(&bytes)).unwrap();
    Block { cid: Cid::new_v1(codec, hash), bytes }
}

/// A dag-json block holding `value`; links are written as `{"/": "<cid>"}`.
pub fn node(value: &Value) -> Block {
    block(DAG_JSON, serde_json::to_vec(value).unwrap())
}

/// A raw block holding text.
pub fn text(value: &str) -> Block {
    block(RAW, value.as_bytes().to_vec())
}

pub fn link(cid: &Cid) -> Value {
    json!({ "/": cid.to_string() })
}

/// A County group using the old schema and an individual gzip+base64 HTML capture.
pub fn legacy_car(scratch: &Scratch) {
    source_car(
        scratch,
        &json!({
            "content":"H4sIAAAAAAAAE7MpsPNJTU9MrrTRL7ADAF3jbLQNAAAA",
            "content_encoding":"gzip","content_type":"text/html","name":"detail","scope":"individual"
        }),
    );
}

pub fn source_car(scratch: &Scratch, source: &Value) {
    scratch.copy("lexicon-pdf-source-document", "schemas");
    county_with_source(scratch, node(source));
}

pub fn county_with_source(scratch: &Scratch, doc: Block) {
    let manifest: Value = serde_json::from_str(&scratch.text("schemas/manifest.json")).unwrap();
    let schema = manifest["County"]["ipfsCid"].as_str().unwrap();
    let request = node(&json!({"method":"GET","url":"https://example.com/parcel"}));
    let relation = node(&json!({"from":link(&request.cid),"to":link(&doc.cid)}));
    let group =
        node(&json!({"label":"County","relationships":{"source_http_request_has_source_document":[link(&relation.cid)]}}));
    let shard = node(&json!({"properties":[{"data_groups":{(schema):link(&group.cid)},"group_cid":link(&group.cid)}]}));
    let index = node(&json!({"label":"CountyIndex","properties":1,"shards":[link(&shard.cid)],"version":1}));
    let root = index.cid;
    write_car(&scratch.path("legacy.car"), &root, &[group, relation, request, doc, shard, index]);
}

fn varint(mut value: usize, into: &mut Vec<u8>) {
    while value >= 0x80 {
        into.push((value as u8 & 0x7f) | 0x80);
        value >>= 7;
    }
    into.push(value as u8);
}

/// Write a CARv1 file with one root and the blocks in the order given.
pub fn write_car(file: &Path, root: &Cid, blocks: &[Block]) {
    let root = root.to_bytes();
    let mut header = vec![0xa2, 0x65];
    header.extend(b"roots");
    header.extend([0x81, 0xd8, 0x2a, 0x58, root.len() as u8 + 1, 0x00]);
    header.extend(&root);
    header.push(0x67);
    header.extend(b"version");
    header.push(0x01);
    let mut out = Vec::new();
    varint(header.len(), &mut out);
    out.extend(header);
    out.extend(blocks.iter().flat_map(|block| section(&block.cid, &block.bytes)));
    std::fs::write(file, out).unwrap();
}

/// One block as it sits in a CAR.
pub fn section(cid: &Cid, bytes: &[u8]) -> Vec<u8> {
    let (cid, mut out) = (cid.to_bytes(), Vec::new());
    varint(cid.len() + bytes.len(), &mut out);
    out.extend(cid);
    out.extend(bytes);
    out
}

pub fn unvarint(bytes: &[u8], at: &mut usize) -> usize {
    let mut value = 0;
    let mut shift = 0;
    loop {
        let byte = bytes[*at];
        *at += 1;
        value |= usize::from(byte & 0x7f) << shift;
        if byte < 0x80 {
            return value;
        }
        shift += 7;
    }
}

/// Every block (any codec) of a CARv1 file by CID string, and its root CID.
pub fn read_car_blocks(file: &Path) -> (Cid, std::collections::BTreeMap<String, Block>) {
    let bytes = std::fs::read(file).unwrap();
    let mut at = 0;
    let header = unvarint(&bytes, &mut at);
    // the root follows tag 42 and a byte-string head (0x58, length) and the 0x00 multibase prefix
    let head = &bytes[at..at + header];
    let tag = head.windows(2).position(|pair| pair == [0xd8, 0x2a]).unwrap();
    let len = usize::from(head[tag + 3]);
    let root = Cid::try_from(&head[tag + 5..tag + 4 + len]).unwrap();
    at += header;
    let mut blocks = std::collections::BTreeMap::new();
    while at < bytes.len() {
        let len = unvarint(&bytes, &mut at);
        let mut cursor = std::io::Cursor::new(&bytes[at..at + len]);
        let cid = Cid::read_bytes(&mut cursor).unwrap();
        let body = bytes[at + cursor.position() as usize..at + len].to_vec();
        blocks.insert(cid.to_string(), Block { cid, bytes: body });
        at += len;
    }
    (root, blocks)
}

/// The dag-json blocks of a CARv1 file by CID, and its root: the CountyIndex.
pub fn read_car(file: &Path) -> (Value, std::collections::BTreeMap<String, Value>) {
    let (root, raw) = read_car_blocks(file);
    let blocks: std::collections::BTreeMap<String, Value> = raw
        .into_iter()
        .filter(|(_, block)| block.cid.codec() == DAG_JSON)
        .map(|(key, block)| (key, serde_json::from_slice(&block.bytes).unwrap()))
        .collect();
    let index = blocks[&root.to_string()].clone();
    (index, blocks)
}

pub const REPO: &str = "elephant-xyz/cli-configurations";
pub const FIRST: &str = "1111111111111111111111111111111111111111";
pub const SECOND: &str = "2222222222222222222222222222222222222222";

pub fn write_file(base: &Path, rel: &str, contents: &str) {
    let path = base.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, contents).unwrap();
}

pub fn tar_gz_from_dir(commit: &str, dir: &Path) -> Vec<u8> {
    let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    let mut tar = tar::Builder::new(gz);
    tar.append_dir_all(format!("cli-configurations-{commit}"), dir).unwrap();
    tar.into_inner().unwrap().finish().unwrap()
}

pub fn mock_github(head: &'static str, dir: PathBuf) -> http::Server {
    http::serve(move |request: &http::Request| -> http::Reply {
        if request.path == format!("/repos/{REPO}/commits/main") {
            return http::ok(head);
        }
        for commit in [FIRST, SECOND] {
            if request.path == format!("/repos/{REPO}/commits/{commit}") {
                return http::ok(commit);
            }
            if request.path == format!("/{REPO}/tar.gz/{commit}") {
                return http::ok(tar_gz_from_dir(commit, &dir));
            }
        }
        http::status(404)
    })
}

/// `configurations/states/FL/Lee`: County comes from the site (preferred, two hosts) and from the roll, Tax has no priority.
pub fn priority_county(scratch: &Scratch) {
    let base = scratch.path("configurations/states/FL/Lee");
    write_file(
        &base,
        "manifest.yaml",
        "\
version: 1
sources:
  site: {mode: direct, host: www.leepa.org}
  roll: {mode: bulk, host: www.leepa.org}
datasets:
  parcels: {sources: [site]}
  rolls: {sources: [roll]}
transforms:
  county: {dataset: parcels}
  roll_county: {dataset: rolls}
  tax: {dataset: parcels}
publications:
  County: [county, roll_county]
  Tax: [tax]
publication_identities:
  County: [parcel_identifier]
  Tax: [parcel_identifier]
publication_priority:
  County:
    - {transform: county, hosts: [search.property-appraiser.org, assets.property-appraiser.org]}
    - {transform: roll_county, hosts: [files.property-appraiser.org]}
",
    );
    for folder in
        ["sources/site/prepare", "sources/roll/prepare", "transforms/county", "transforms/roll_county", "transforms/tax"]
    {
        write_file(&base, &format!("{folder}/handler.js"), "export async function handler() {}\n");
    }
}
