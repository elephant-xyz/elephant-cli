//! `elephant-cli upload`: a county CAR or a tables directory to a Kubo RPC
//! node, checked against a stand-in node that records what it is sent.

mod support;

use cid::multihash::Multihash;
use cid::Cid;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use support::http::{ok, serve, status, Reply, Request, Server};
use support::Scratch;

// ipfs-unixfs-importer CID for the 262145-byte vector in src/unixfs.rs.
const MULTI: &str = "bafybeich6cqd6yabw3cku6edwmz4rvwe275nx2l6ootvc2bpbt5bdvarua";
const COUNTY: &str = "baguqeerai2wamycgxkpzd7wyncncl4srp4ykab4aw62bcb3mvcrlkknzo57a";

#[derive(Clone, Copy, PartialEq)]
enum Fault {
    None,
    /// The node says it imported some other root.
    OtherRoot,
    WrongCodec,
    /// The gateway serves bytes that are not the root block.
    WrongBytes,
    /// The gateway never has the root.
    NotServed,
    /// The node computes another CID for every part.
    OtherPart,
    CorruptPart,
    SlowPart,
    IndirectPart,
    UnpinnedRoot,
    LostResponse,
    Filebase,
}

fn raw(bytes: &[u8]) -> Cid {
    Cid::new_v1(0x55, Multihash::<64>::wrap(0x12, &Sha256::digest(bytes)).unwrap())
}

/// The file inside a one-field multipart body.
fn file(request: &Request) -> Vec<u8> {
    let boundary = request.header("content-type").unwrap().split("boundary=").nth(1).unwrap();
    let start = request.body.windows(4).position(|window| window == b"\r\n\r\n").unwrap() + 4;
    let end = request.body.len() - format!("\r\n--{boundary}--\r\n").len();
    request.body[start..end].to_vec()
}

/// The root a CAR's header names and its blocks.
fn blocks(car: &[u8]) -> (Cid, Vec<(Cid, Vec<u8>)>) {
    let varint = |at: &mut usize| {
        let mut value = 0usize;
        let mut shift = 0;
        loop {
            let byte = car[*at];
            *at += 1;
            value |= usize::from(byte & 0x7f) << shift;
            shift += 7;
            if byte & 0x80 == 0 {
                return value;
            }
        }
    };
    let mut at = 0;
    let header = varint(&mut at);
    let tag = car[at..at + header].windows(3).position(|window| window == [0xd8, 0x2a, 0x58]).unwrap() + at;
    let root = Cid::try_from(&car[tag + 5..tag + 4 + usize::from(car[tag + 3])]).unwrap();
    at += header;
    let mut found = Vec::new();
    while at < car.len() {
        let length = varint(&mut at);
        let mut section = &car[at..at + length];
        let cid = Cid::read_bytes(&mut section).unwrap();
        found.push((cid, section.to_vec()));
        at += length;
    }
    (root, found)
}

/// A stand-in for a Kubo node and its gateway.
fn node(fault: Fault) -> Server {
    let stored: Arc<Mutex<HashMap<String, Vec<u8>>>> = Arc::new(Mutex::new(HashMap::new()));
    let handler = move |request: &Request| -> Reply {
        let mut stored = stored.lock().unwrap();
        let path = request.path.split('?').next().unwrap();
        if request.method == "POST" && path == "/api/v0/dag/import" {
            let (root, found) = blocks(&file(request));
            let block = found.iter().find(|(cid, _)| *cid == root).unwrap().1.clone();
            // Filebase checks the imported CAR in isolation, even when the bucket has the parts.
            if fault == Fault::Filebase && root.codec() == support::DAG_JSON && found.len() == 1 {
                let document: Value = serde_json::from_slice(&block).unwrap();
                let links = document["tables"]["tax"]["parts"].as_array().unwrap().len() + 1;
                return Reply { status: 400, ..ok(format!("missing {links} links")) };
            }
            let new = stored.insert(root.to_string(), block).is_none();
            if new && fault == Fault::LostResponse {
                return status(502);
            }
            let named = match fault {
                Fault::OtherRoot => raw(b"other"),
                Fault::WrongCodec => Cid::new_v1(0x0129, *root.hash()),
                _ => root,
            }
            .to_string();
            return ok(format!(
                "{}\n{}\n",
                json!({ "Root": { "Cid": { "/": named }, "PinErrorMsg": "" } }),
                json!({ "Stats": { "BlockCount": found.len(), "BlockBytesCount": 1 } })
            ));
        }
        if request.method == "POST" && path == "/api/v0/add" {
            let bytes = file(request);
            let cid = match (fault, bytes.len()) {
                (Fault::OtherPart, _) => Cid::new_v1(0x0129, *raw(&bytes).hash()),
                (_, 262_145) => Cid::try_from(MULTI).unwrap(),
                _ => raw(&bytes),
            };
            stored.insert(cid.to_string(), bytes);
            return ok(format!("{}\n", json!({ "Name": "part", "Hash": cid.to_string(), "Size": "1" })));
        }
        if request.method == "POST" && path == "/api/v0/pin/ls" {
            let Some(cid) = request.path.strip_prefix("/api/v0/pin/ls?arg=").and_then(|arg| arg.strip_suffix("&type=recursive"))
            else {
                return status(400);
            };
            let Some(bytes) = stored.get(cid) else {
                return Reply { status: 500, ..ok("no such object in this bucket") };
            };
            if fault == Fault::UnpinnedRoot && bytes.starts_with(b"{") {
                return ok(r#"{"Keys":{}}"#);
            }
            let kind = if fault == Fault::IndirectPart { "indirect" } else { "recursive" };
            return ok(json!({"Keys": {cid:{"Type":kind}}}).to_string());
        }
        let Some(block) = stored.get(path.trim_start_matches("/ipfs/")).filter(|_| fault != Fault::NotServed) else {
            return status(404);
        };
        let mut bytes = block.clone();
        if fault == Fault::WrongBytes || (fault == Fault::CorruptPart && stored.len() == 2) {
            bytes[0] ^= 1;
        }
        ok(bytes)
    };
    if fault != Fault::SlowPart {
        return serve(handler);
    }
    let mut slow = true;
    support::http::serve_with_body(handler, move |stream, bytes| {
        use std::io::Write;
        if slow && bytes.starts_with(b"PAR1") {
            slow = false;
            for chunk in bytes.chunks(bytes.len().div_ceil(8)) {
                std::thread::sleep(std::time::Duration::from_millis(50));
                stream.write_all(chunk)?;
            }
            return Ok(());
        }
        stream.write_all(bytes)
    })
}

fn county(scratch: &Scratch) {
    scratch.copy("export-tables", "in");
}

#[test]
fn refuses_inline_sources_and_unresolved_links_before_sending_anything() {
    let scratch = Scratch::new();
    let server = node(Fault::None);
    // The linked document occurs after the first chunk boundary.
    support::legacy_car(&scratch);
    let doc = json!({"scope":"individual","name":"page","content":"<p>inline</p>"});
    let group = support::node(&json!({"label":"County","entities":{support::node(&doc).cid.to_string():doc}}));
    support::write_car(&scratch.path("packed.car"), &group.cid, std::slice::from_ref(&group));
    let local = support::text(
        r#"{"scope":"individual","name":"page","content_type":"text/html","content_encoding":"tar.gz","content":{"/":"./page.tar.gz"}}"#,
    );
    support::write_car(&scratch.path("local.car"), &local.cid, std::slice::from_ref(&local));
    for file in ["legacy.car", "packed.car", "local.car"] {
        for chunk in [&[][..], &["--chunk-bytes", "1"]] {
            let mut args = vec!["upload", file, "--api", &server.url, "--gateway", &server.url];
            args.extend(chunk);
            let run = scratch.run(&args);
            assert!(server.requests().is_empty(), "{args:?}");
            assert_eq!(run.code, 2);
            assert!(run.stderr.contains("individual source") && run.stderr.contains("tar.gz"), "{}", run.stderr);
        }
    }
}

#[test]
fn uploads_a_county_with_an_individual_source_archive() {
    let scratch = Scratch::new();
    scratch.lexicon_source_document();
    scratch.copy("transform/v2/input", "prepared");
    scratch.embed_captures();
    let server = node(Fault::None);
    let run = scratch.run(&["upload", "county.car", "--api", &server.url, "--gateway", &server.url]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    assert_eq!(file(&server.requests()[0]), std::fs::read(scratch.path("county.car")).unwrap());
}

#[test]
fn a_compressed_car_is_sent_uncompressed() {
    let scratch = Scratch::new();
    county(&scratch);
    let car = std::fs::read(scratch.path("in/county.car")).unwrap();
    let send = |bytes: &[u8], chunks: &[&str]| {
        std::fs::write(scratch.path("county.car"), bytes).unwrap();
        let node = node(Fault::None);
        let ran = scratch.run(&[&["upload", "county.car", "--api", &node.url, "--gateway", &node.url][..], chunks].concat());
        assert_eq!(ran.code, 0, "{}", ran.stderr);
        node.requests().iter().filter(|sent| sent.method == "POST").map(file).collect::<Vec<_>>()
    };
    let compressed = support::frames(&car, 1000, true);
    assert!(send(&compressed, &[]) == [car.clone()]);
    let chunks = ["--chunk-bytes", "2k"];
    assert!(send(&compressed, &chunks) == send(&car, &chunks));
}

#[test]
fn imports_a_car_and_reads_its_root_back() {
    let scratch = Scratch::new();
    county(&scratch);
    let node = node(Fault::None);
    let ran = scratch.run(&[
        "--json",
        "upload",
        "in/county.car",
        "--api",
        &format!("{}/", node.url),
        "--gateway",
        &node.url,
        "--token",
        "secret",
        "--output-json",
        "upload.json",
    ]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    let summary = ran.json();
    assert_eq!((&summary["api"], &summary["root"], &summary["blocks"]), (&json!(node.url), &json!(COUNTY), &json!(22)));
    assert_eq!(summary["gateway_url"], format!("{}/ipfs/{COUNTY}", node.url));
    assert_eq!(summary["command"], "upload");
    // --output-json keeps the record 1.x wrote
    let record: Value = serde_json::from_str(&scratch.text("upload.json")).unwrap();
    assert_eq!((&record["gatewayUrl"], &record["uploadedAt"]), (&summary["gateway_url"], &summary["uploaded_at"]));
    assert!(record.get("command").is_none(), "{record}");
    let asked = node.requests();
    assert_eq!(asked[0].path, "/api/v0/dag/import?pin-roots=true&stats=true");
    assert_eq!(asked[0].header("authorization"), Some("Bearer secret"));
    assert_eq!(file(&asked[0]), std::fs::read(scratch.path("in/county.car")).unwrap());
    assert!(String::from_utf8_lossy(&asked[0].body).contains("name=\"file\"; filename=\"county.car\""));
    assert_eq!((asked[1].method.as_str(), asked[1].path.as_str()), ("GET", format!("/ipfs/{COUNTY}?format=raw").as_str()));
    assert_eq!(asked[1].header("authorization"), None, "the gateway gets no token");
}

fn export(scratch: &Scratch) -> Value {
    scratch.lexicon();
    county(scratch);
    let run = scratch.run(&[
        "--json",
        "export-tables",
        "in/county.car",
        "--output",
        "tables",
        "--atlas-page",
        "in/existing.before.json",
    ]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    run.json()
}

fn upload(scratch: &Scratch, node: &Server) -> support::Ran {
    let api = node.url.as_str();
    scratch.run_with(
        &["--json", "upload", "tables", "--output-json", "sent.json", "--timeout", "0.2"],
        &[("IPFS_API", api), ("ELEPHANT_CAR_GATEWAY", api), ("IPFS_API_TOKEN", "secret")],
    )
}

fn write_manifest(scratch: &Scratch, document: &Value) -> Cid {
    let manifest = support::text(&document.to_string());
    std::fs::write(scratch.path("tables/tables.json"), &manifest.bytes).unwrap();
    support::write_car(&scratch.path("tables/tables.car"), &manifest.cid, std::slice::from_ref(&manifest));
    manifest.cid
}

#[test]
fn adds_every_part_of_a_tables_directory_and_checks_each_cid() {
    let scratch = Scratch::new();
    let exported = export(&scratch);
    let node = node(Fault::None);
    let ran = upload(&scratch, &node);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    let summary = ran.json();
    assert_eq!((&summary["root"], &summary["county_root"], &summary["parts"]), (&exported["root"], &json!(COUNTY), &json!(8)));
    let asked = node.requests();
    let adds: Vec<&Request> = asked.iter().filter(|request| request.path.starts_with("/api/v0/add")).collect();
    assert_eq!(adds.len(), 8);
    assert!(adds.iter().all(|add| add.path == "/api/v0/add?pin=true&cid-version=1&raw-leaves=true&chunker=size-262144"));
    let root = exported["root"].as_str().unwrap();
    let (readback, checked) = asked.split_last().unwrap();
    let (pin, before) = checked.split_last().unwrap();
    assert_eq!(pin.path, format!("/api/v0/pin/ls?arg={root}&type=recursive"));
    assert_eq!(readback.path, format!("/ipfs/{root}?format=raw"));
    let (import, parts) = before.split_last().unwrap();
    assert_eq!(import.path, "/api/v0/dag/import?pin-roots=true&stats=true");
    let manifest = scratch.text("tables/tables.json");
    let cid = raw(manifest.as_bytes());
    assert_eq!(blocks(&file(import)), (cid, vec![(cid, manifest.into_bytes())]));
    for add in adds {
        let path = format!("/ipfs/{}", raw(&file(add)));
        assert!(parts.iter().any(|r| r.method == "GET" && r.path == path && r.header("range").is_none()), "{path}");
    }
}

#[test]
fn filebase_rejects_the_legacy_car_but_accepts_the_same_manifest_as_one_raw_block() {
    let scratch = Scratch::new();
    std::fs::create_dir_all(scratch.path("tables/tax")).unwrap();
    let parts: Vec<_> = (0..20)
        .map(|n| {
            let bytes = format!("part {n}");
            std::fs::write(scratch.path(&format!("tables/tax/part-{n:05}.parquet")), &bytes).unwrap();
            json!({"bytes":bytes.len(),"cid":support::link(&raw(bytes.as_bytes())),"rows":1})
        })
        .collect();
    let document = json!({"codec":"zstd","county_root":{"/":COUNTY},"label":"CountyTables","part_size_bytes":1073741824,
        "tables":{"tax":{"parts":parts,"rows":20}},"version":1});
    let legacy = support::node(&document);
    let index = scratch.path("tables/tables.car");
    support::write_car(&index, &legacy.cid, std::slice::from_ref(&legacy));
    // Legacy directories keep the DAG-JSON CID on a node with the linked county.
    let kubo = node(Fault::None);
    let old = upload(&scratch, &kubo);
    assert_eq!(old.json()["root"], legacy.cid.to_string(), "{}", old.stderr);
    let filebase = node(Fault::Filebase);
    let failed = upload(&scratch, &filebase);
    assert_eq!(failed.code, 2);
    assert!(failed.stderr.contains("400") && failed.stderr.contains("missing 21 links"), "{}", failed.stderr);
    assert!(failed.stderr.contains("export-tables"), "{}", failed.stderr);
    let manifest = write_manifest(&scratch, &document);
    let retried = upload(&scratch, &filebase);
    assert_eq!(retried.code, 0, "{}", retried.stderr);
    assert_eq!(retried.json()["root"], manifest.to_string());
    assert_eq!(retried.json()["county_root"], COUNTY);
    let requests = filebase.requests();
    assert_eq!(requests.iter().filter(|r| r.path.contains("/add?")).count(), 20);
    assert_eq!(requests.iter().filter(|r| r.path.contains("/dag/import")).count(), 2);
    assert!(!requests.iter().any(|r| r.path.contains(COUNTY)));
}

#[test]
fn verifies_a_repeated_multichunk_part_once_but_counts_both_references() {
    let scratch = Scratch::new();
    std::fs::create_dir_all(scratch.path("tables/tax")).unwrap();
    let bytes: Vec<u8> = (0..262_145).map(|at| ((at * 31 + 7) % 251) as u8).collect();
    for n in 0..2 {
        std::fs::write(scratch.path(&format!("tables/tax/part-{n:05}.parquet")), &bytes).unwrap();
    }
    let part = json!({"bytes":bytes.len(), "cid":{"/":MULTI},"rows":1});
    let document = json!({"codec":"zstd","county_root":{"/":COUNTY},"label":"CountyTables","part_size_bytes":1073741824,
        "tables":{"tax":{"parts":[part,part],"rows":2}},"version":1});
    write_manifest(&scratch, &document);
    let node = node(Fault::None);
    let sent = upload(&scratch, &node);
    assert_eq!(sent.code, 0, "{}", sent.stderr);
    assert_eq!(sent.json()["parts"], 2);
    let requests = node.requests();
    assert_eq!(requests.iter().filter(|r| r.path.contains("/add?")).count(), 1);
    assert_eq!(requests.iter().filter(|r| r.path == format!("/ipfs/{MULTI}")).count(), 1);
}

#[test]
fn a_part_can_take_longer_than_the_timeout_while_bytes_keep_arriving() {
    let scratch = Scratch::new();
    export(&scratch);
    // The first part takes 400 ms to download. No read stalls for the 200 ms timeout.
    let sent = upload(&scratch, &node(Fault::SlowPart));
    assert_eq!(sent.code, 0, "{}", sent.stderr);
}

#[test]
fn stops_before_publishing_when_a_later_part_has_the_right_size_but_wrong_bytes() {
    let scratch = Scratch::new();
    export(&scratch);
    let node = node(Fault::CorruptPart);
    let ran = upload(&scratch, &node);
    assert_eq!(ran.code, 2, "{}", ran.stdout);
    let second = raw(&std::fs::read(scratch.path("tables/address_has_parcel/part-00000.parquet")).unwrap());
    assert!(ran.stderr.contains(&format!("Gateway bytes for {second}")), "{}", ran.stderr);
    assert!(!node.requests().iter().any(|r| r.path.contains("dag/import")));
    assert!(!scratch.path("sent.json").exists());
}

#[test]
fn requires_independent_pins_even_when_the_gateway_has_the_bytes() {
    let scratch = Scratch::new();
    export(&scratch);
    for fault in [Fault::IndirectPart, Fault::UnpinnedRoot] {
        let node = node(fault);
        let ran = upload(&scratch, &node);
        assert_eq!(ran.code, 2, "{}", ran.stdout);
        assert!(ran.stderr.contains("recursive pin"), "{}", ran.stderr);
        assert_eq!(node.requests().iter().any(|r| r.path.contains("dag/import")), fault == Fault::UnpinnedRoot);
        assert!(!scratch.path("sent.json").exists());
    }
}

#[test]
fn a_denied_pin_lookup_cannot_trigger_a_blind_reupload() {
    let scratch = Scratch::new();
    export(&scratch);
    let peer = serve(|_| status(403));
    let ran = upload(&scratch, &peer);
    assert_eq!(ran.code, 2);
    assert!(ran.stderr.contains("pin/ls failed: 403"), "{}", ran.stderr);
    assert_eq!(peer.requests().len(), 1);
    assert!(peer.requests()[0].body.is_empty());
}

#[test]
fn retry_after_lost_import_response_rechecks_all_bytes_without_resending_pinned_content() {
    let scratch = Scratch::new();
    let exported = export(&scratch);
    let node = node(Fault::LostResponse);
    let upload = || upload(&scratch, &node);
    let lost = upload();
    assert_eq!(lost.code, 2, "{}", lost.stdout);
    assert!(lost.stderr.contains("502"), "{}", lost.stderr);
    assert!(!scratch.path("sent.json").exists());
    let first = node.requests().len();
    let retried = upload();
    assert_eq!(retried.code, 0, "{}", retried.stderr);
    let record: Value = serde_json::from_str(&scratch.text("sent.json")).unwrap();
    assert_eq!(record["root"], exported["root"]);
    assert_eq!(record["countyRoot"], COUNTY);
    assert_eq!(record["gatewayUrl"], format!("{}/ipfs/{}", node.url, record["root"].as_str().unwrap()));
    let asked = node.requests();
    let retry = &asked[first..];
    assert!(retry.iter().all(|r| r.body.is_empty()));
    assert_eq!(retry.iter().filter(|r| r.method == "GET").count(), 9);
    for r in retry {
        assert_eq!(r.header("authorization"), (r.method == "POST").then_some("Bearer secret"));
    }
}

#[test]
fn fails_when_the_node_or_the_gateway_disagrees() {
    let scratch = Scratch::new();
    county(&scratch);
    for (fault, reason) in [
        (Fault::OtherRoot, format!("but the CAR root is {COUNTY}")),
        (Fault::WrongBytes, format!("Gateway bytes for {COUNTY} hash to ")),
        (Fault::NotServed, format!("/ipfs/{COUNTY} to resolve")),
    ] {
        let node = node(fault);
        let ran =
            scratch.run(&["--json", "upload", "in/county.car", "--api", &node.url, "--gateway", &node.url, "--timeout", "0.2"]);
        assert_eq!(ran.code, 2);
        assert!(ran.stderr.contains(&reason), "{}", ran.stderr);
        assert!(ran.json()["error"].as_str().unwrap().starts_with("Upload failed: "));
    }
}

#[test]
fn refuses_the_right_hash_under_the_wrong_codec() {
    let scratch = Scratch::new();
    export(&scratch);
    for (fault, reason) in
        [(Fault::OtherPart, "but the index records bafkrei"), (Fault::WrongCodec, "but the CAR root is bafkrei")]
    {
        let node = node(fault);
        let ran = upload(&scratch, &node);
        assert_eq!(ran.code, 2);
        assert!(ran.stderr.contains(reason), "{}", ran.stderr);
        if fault == Fault::OtherPart {
            assert_eq!(node.requests().iter().filter(|r| !r.body.is_empty()).count(), 1, "the first mismatch stops the upload");
        }
    }
}

#[test]
fn detects_changes_to_the_export_before_contacting_the_node() {
    let scratch = Scratch::new();
    export(&scratch);
    let node = node(Fault::None);
    for name in ["tables.json", "tables.car", "tax/part-00000.parquet"] {
        let file = scratch.path("tables").join(name);
        let original = std::fs::read(&file).unwrap();
        let mut corrupt = original.clone();
        // Keep both copies parseable while changing a byte in version or in the part.
        let at = corrupt.len() - 2;
        corrupt[at] ^= 1;
        std::fs::write(&file, corrupt).unwrap();
        let run = upload(&scratch, &node);
        assert_eq!(run.code, 2, "{name}: {}", run.stdout);
        assert!(run.stderr.contains(name), "{}", run.stderr);
        assert!(node.requests().is_empty(), "{name}");
        std::fs::write(file, original).unwrap();
    }
}

#[test]
fn refuses_an_unreadable_part_list_before_pinning_the_manifest() {
    let scratch = Scratch::new();
    std::fs::create_dir_all(scratch.path("tables")).unwrap();
    write_manifest(
        &scratch,
        &json!({"label":"CountyTables","version":1,"county_root":{"/":COUNTY},
        "tables":{"tax":{"parts":{},"rows":1}}}),
    );
    let peer = node(Fault::None);
    let sent = upload(&scratch, &peer);
    assert_eq!(sent.code, 2, "{}", sent.stdout);
    assert!(sent.stderr.contains("tax"), "{}", sent.stderr);
    assert!(peer.requests().is_empty());
}

#[test]
fn checks_parts_on_disk_before_sending_anything() {
    let scratch = Scratch::new();
    export(&scratch);
    std::fs::write(scratch.path("tables/tax/part-00000.parquet"), b"cut short").unwrap();
    let node = node(Fault::None);
    let ran = upload(&scratch, &node);
    assert_eq!(ran.code, 2);
    assert!(ran.stderr.contains("part-00000.parquet is 9 bytes but"), "{}", ran.stderr);
    assert!(node.requests().is_empty());
}

#[test]
fn builds_the_filebase_token_from_its_three_variables() {
    let scratch = Scratch::new();
    county(&scratch);
    let node = node(Fault::None);
    let env = [
        ("IPFS_API", node.url.as_str()),
        ("ELEPHANT_CAR_GATEWAY", node.url.as_str()),
        ("FILEBASE_ACCESS_KEY", "ak"),
        ("FILEBASE_SECRET_KEY", "sk"),
        ("FILEBASE_BUCKET", "bucket"),
    ];
    let ran = scratch.run_with(&["upload", "in/county.car"], &env);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    // base64 of "ak:sk:bucket"
    assert_eq!(node.requests()[0].header("authorization"), Some("Bearer YWs6c2s6YnVja2V0"));
    assert!(ran.stdout.starts_with("Upload completed\n  api: http://127.0.0.1"), "{}", ran.stdout);
}

#[test]
fn refuses_inputs_and_options_it_cannot_use() {
    let scratch = Scratch::new();
    county(&scratch);
    for (args, reason) in [
        (vec!["upload", "in"], "is neither a .car file nor a tables directory written by export-tables"),
        (vec!["upload", "in/county.car", "--timeout", "5m"], "--timeout must be a number of seconds greater than zero, got 5m"),
        (vec!["upload", "in/county.car", "--api", "localhost:5001/"], "--api must be a URL with a scheme, got localhost:5001"),
        (vec!["upload", "in/county.car", "--chunk-bytes", "0"], "--chunk-bytes must be a positive byte count"),
        (vec!["upload", "in/county.car", "--s3-above", "0"], "--s3-above must be a positive byte count"),
        (vec!["upload", "in/county.car", "--s3-api", "s3.local"], "--s3-api must be a URL with a scheme, got s3.local"),
    ] {
        let ran = scratch.run(&args);
        assert_eq!(ran.code, 2, "{args:?}");
        assert!(ran.stderr.contains(reason), "{args:?}: {}", ran.stderr);
    }
}

#[test]
fn uploads_a_car_in_chunks_retries_transient_502_and_pins_only_the_root() {
    let scratch = Scratch::new();
    county(&scratch);

    let stored: Arc<Mutex<HashMap<String, Vec<u8>>>> = Arc::new(Mutex::new(HashMap::new()));
    let imports: Arc<Mutex<Vec<(String, usize)>>> = Arc::new(Mutex::new(Vec::new()));
    let imports_seen = imports.clone();
    let failed_once = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let server = serve(move |request| -> Reply {
        let mut stored = stored.lock().unwrap();
        let path = request.path.split('?').next().unwrap();
        if request.method == "POST" && path == "/api/v0/dag/import" {
            // Simulate a transient 502 on the very first chunk upload to verify retry recovery.
            if !failed_once.swap(true, std::sync::atomic::Ordering::SeqCst) {
                return status(502);
            }
            let (root, found) = blocks(&file(request));
            for (cid, bytes) in &found {
                stored.insert(cid.to_string(), bytes.clone());
            }
            imports_seen.lock().unwrap().push((request.path.clone(), found.len()));
            let stats = json!({ "Stats": { "BlockCount": found.len(), "BlockBytesCount": 1 } });
            // Kubo reports only statistics when it imports a chunk without pinning.
            if request.path.contains("pin-roots=false") {
                return ok(format!("{stats}\n"));
            }
            let pinned = json!({ "Root": { "Cid": { "/": root.to_string() }, "PinErrorMsg": "" } });
            return ok(format!("{pinned}\n{stats}\n"));
        }
        let cid = path.trim_start_matches("/ipfs/");
        match stored.get(cid) {
            Some(block) => ok(block.clone()),
            None => status(404),
        }
    });

    // Small chunk cap (2k) forces county.car into multiple chunks.
    let ran = scratch.run(&[
        "--json",
        "upload",
        "in/county.car",
        "--api",
        &server.url,
        "--gateway",
        &server.url,
        "--chunk-bytes",
        "2k",
    ]);
    assert_eq!(ran.code, 0, "stderr={} stdout={}", ran.stderr, ran.stdout);
    let summary = ran.json();
    assert_eq!(summary["root"], COUNTY);
    let chunks = summary["chunks"].as_u64().unwrap() as usize;
    assert!(chunks >= 2, "expected multiple chunks, got {summary}");

    let calls = imports.lock().unwrap().clone();
    assert_eq!(calls.len(), chunks);
    // Every chunk before the last must pass pin-roots=false; only the final root CAR pins.
    for (call, _) in &calls[..calls.len() - 1] {
        assert!(call.contains("pin-roots=false"), "non-final chunk should not pin: {call}");
    }
    assert!(calls.last().unwrap().0.contains("pin-roots=true"), "final chunk must pin root");
    let imported_blocks: u64 = calls.iter().map(|(_, n)| *n as u64).sum();
    assert_eq!(summary["blocks"], json!(imported_blocks));
}

#[test]
fn rejects_a_short_chunk_import_and_missing_final_root() {
    let scratch = Scratch::new();
    county(&scratch);
    for (limit, expected) in [("1", "block count mismatch (expected 1)"), ("1g", "0 roots, expected one")] {
        let server = serve(|request| {
            let (_, found) = blocks(&file(request));
            let count = if request.path.contains("pin-roots=false") { 0 } else { found.len() };
            ok(json!({"Stats":{"BlockCount":count}}).to_string())
        });
        let run =
            scratch.run(&["upload", "in/county.car", "--api", &server.url, "--gateway", &server.url, "--chunk-bytes", limit]);
        assert_eq!(run.code, 2);
        assert!(run.stderr.contains(expected), "{}", run.stderr);
        assert_eq!(server.requests().len(), 1);
    }
}

#[test]
fn reports_what_the_node_answered_before_it_closed_the_connection() {
    let scratch = Scratch::new();
    let block = support::text(&"x".repeat(30_000_000));
    support::write_car(&scratch.path("large.car"), &block.cid, std::slice::from_ref(&block));
    let refusal = "HTTP/1.1 413 Too Large\r\nx-request-id: 7\r\ncontent-length: 25\r\n\r\nat most 20 GB for secret";
    for (answer, expected) in
        [(refusal, "x-request-id: 7\r\ncontent-length: 25\r\n\r\nat most 20 GB for <token>"), ("", "no answer came")]
    {
        let url = support::http::cut_off(1_000_000, answer);
        let ran = scratch.run(&["upload", "large.car", "--api", &url, "--token", "secret"]);
        assert_eq!(ran.code, 2);
        assert!(ran.stderr.contains(expected), "{}", ran.stderr);
        assert!(ran.stderr.contains("the connection broke after "), "{}", ran.stderr);
    }
}

/// base64 of `access:s3cret:bucket`, as the RPC API of Filebase takes it.
const TOKEN: &str = "YWNjZXNzOnMzY3JldDpidWNrZXQ=";

/// What goes wrong at the S3 API of Filebase.
#[derive(Clone, Copy, PartialEq)]
enum Trouble {
    None,
    /// The second part fails once.
    Part,
    /// The first part gets no answer, once.
    Silent,
    /// The first part came too slowly, once with each of these answers.
    Slow,
    /// The keys may not write.
    Denied,
    /// The end of the upload fails inside a 200 answer, once.
    Busy,
    /// The end of the upload takes effect, but its answer is lost.
    Lost,
    /// The parts do not fit together, and the first request to drop them fails.
    Refused,
    /// The CAR arrives, and its root is never pinned.
    Unpinned,
    /// The CAR arrives, and its root is pinned only when a later run has looked for it.
    Late,
    /// The CAR is there, and Filebase could not pin it.
    Failed,
}

/// The parts of one unfinished upload.
type Parts = std::collections::BTreeMap<usize, Vec<u8>>;

/// A stand-in for Filebase: its S3 API, `pin/ls` and its gateway. It imports what the parts join to.
/// `earlier` are the unfinished uploads that it holds for the first object it is asked for.
fn filebase(trouble: Trouble, earlier: Vec<(&'static str, Parts)>) -> Server {
    let uploads: Mutex<Vec<(String, Parts)>> =
        Mutex::new(earlier.into_iter().map(|(id, parts)| (id.to_string(), parts)).collect());
    let objects: Mutex<HashMap<String, Vec<u8>>> = Mutex::default();
    let stored: Mutex<HashMap<String, Vec<u8>>> = Mutex::default();
    let count = std::sync::atomic::AtomicUsize::new(0);
    let nth = move || count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let looked = std::sync::atomic::AtomicBool::new(false);
    let says = |status: u16, code: &str| Reply { status, ..ok(format!("<Error><Code>{code}</Code><Key>access</Key></Error>")) };
    serve(move |request| {
        let (path, query) = request.path.split_once('?').unwrap_or((&request.path, ""));
        if let Some(cid) = path.strip_prefix("/ipfs/") {
            return stored.lock().unwrap().get(cid).map_or(status(404), |block| ok(block.clone()));
        }
        if path == "/api/v0/pin/ls" {
            let cid = query.strip_prefix("arg=").unwrap().strip_suffix("&type=recursive").unwrap();
            let there = stored.lock().unwrap().contains_key(cid);
            let late =
                trouble == Trouble::Unpinned || trouble == Trouble::Late && !looked.load(std::sync::atomic::Ordering::SeqCst);
            return if there && !late { ok(json!({"Keys": {cid: {"Type": "recursive"}}}).to_string()) } else { status(500) };
        }
        let digest: String = Sha256::digest(&request.body).iter().map(|byte| format!("{byte:02x}")).collect();
        assert_eq!(request.header("x-amz-content-sha256"), Some(digest.as_str()));
        assert!(request.header("authorization").unwrap().starts_with("AWS4-HMAC-SHA256 Credential=access/"));
        if trouble == Trouble::Denied {
            return says(403, "AccessDenied");
        }
        let mut uploads = uploads.lock().unwrap();
        if path == "/bucket" {
            let key = query.strip_prefix("prefix=").unwrap().strip_suffix("&uploads=").unwrap().replace("%2F", "/");
            let one = |key: &str, id: &str| format!("<Upload><Key>{key}</Key><UploadId>{id}</UploadId></Upload>");
            let listed: String = uploads.iter().map(|(id, _)| one(&key, id)).collect();
            // The prefix also finds other objects.
            return ok(format!(
                "<ListMultipartUploadsResult>{}{listed}</ListMultipartUploadsResult>",
                one(&format!("{key}2"), "other")
            ));
        }
        assert!(path.starts_with("/bucket/import/"), "{path}");
        let id = query.split_once("uploadId=").map(|(_, id)| id.replace("%2F", "/").replace("%2B", "+"));
        let at = uploads.iter().position(|(known, _)| Some(known) == id.as_ref());
        match (request.method.as_str(), at) {
            ("HEAD", _) if trouble == Trouble::Failed => {
                Reply { headers: vec![("x-amz-meta-pinning-status".to_string(), "failed".to_string())], ..ok(vec![0; 2_000]) }
            }
            ("HEAD", _) => objects.lock().unwrap().get(path).map_or(status(404), |car| {
                looked.store(true, std::sync::atomic::Ordering::SeqCst);
                ok(car.clone())
            }),
            ("POST", _) if query == "uploads=" => {
                uploads.push(("a/b+c".to_string(), Parts::new()));
                ok("<InitiateMultipartUploadResult><UploadId>a/b+c</UploadId></InitiateMultipartUploadResult>")
            }
            (_, None) => says(404, "NoSuchUpload"),
            // One part to a page.
            ("GET", Some(at)) => {
                let after: usize = query.strip_prefix("part-number-marker=").unwrap().split_once('&').unwrap().0.parse().unwrap();
                let mut rest = uploads[at].1.range(after + 1..);
                let part = rest.next().map_or(String::new(), |(number, bytes)| {
                    let size = bytes.len();
                    format!(
                        "<Part><PartNumber>{number}</PartNumber><ETag>&quot;{number}&quot;</ETag><Size>{size}</Size></Part>\
                         <NextPartNumberMarker>{number}</NextPartNumberMarker>"
                    )
                });
                ok(format!("<ListPartsResult>{part}<IsTruncated>{}</IsTruncated></ListPartsResult>", rest.next().is_some()))
            }
            ("PUT", Some(at)) => {
                let number: usize = query.strip_prefix("partNumber=").unwrap().split_once('&').unwrap().0.parse().unwrap();
                match trouble {
                    Trouble::Part if number == 2 && nth() == 0 => return status(500),
                    Trouble::Silent if nth() == 0 => std::thread::sleep(std::time::Duration::from_millis(1500)),
                    Trouble::Slow => match nth() {
                        0 => return says(400, "RequestTimeout"),
                        1 => return status(408),
                        _ => {}
                    },
                    _ => {}
                }
                uploads[at].1.insert(number, request.body.clone());
                Reply { headers: vec![("ETag".to_string(), format!("\"{number}\""))], ..ok("") }
            }
            ("POST", Some(at)) => {
                if trouble == Trouble::Refused {
                    return says(400, "InvalidPart");
                }
                if trouble == Trouble::Busy && nth() == 0 {
                    return says(200, "ServiceUnavailable");
                }
                let listed: String = (1..=uploads[at].1.len())
                    .map(|at| format!("<Part><PartNumber>{at}</PartNumber><ETag>\"{at}\"</ETag></Part>"))
                    .collect();
                let body = format!("<CompleteMultipartUpload>{listed}</CompleteMultipartUpload>");
                assert_eq!(String::from_utf8_lossy(&request.body).replace("&quot;", "\""), body);
                let car: Vec<u8> = uploads.remove(at).1.into_values().flatten().collect();
                let (root, found) = blocks(&car);
                assert!(path.starts_with(&format!("/bucket/import/{root}-")), "{path}");
                stored.lock().unwrap().extend(found.into_iter().map(|(cid, bytes)| (cid.to_string(), bytes)));
                objects.lock().unwrap().insert(path.to_string(), car);
                if trouble == Trouble::Lost {
                    status(504)
                } else {
                    ok("<CompleteMultipartUploadResult/>")
                }
            }
            ("DELETE", Some(_)) if trouble == Trouble::Refused && nth() == 0 => status(503),
            ("DELETE", Some(at)) => {
                uploads.remove(at);
                status(204)
            }
            _ => status(400),
        }
    })
}

/// Upload `file` to `server` through S3 when it has more than `above` bytes.
fn send(scratch: &Scratch, server: &Server, file: &str, above: &str) -> support::Ran {
    let url = server.url.as_str();
    let to = ["--api", url, "--gateway", url, "--s3-api", url, "--token", TOKEN];
    scratch.run(&[&["--json", "upload", file, "--timeout", "1", "--s3-above", above][..], &to].concat())
}

/// The methods of the requests to the S3 API, after the two that look for what an earlier run left.
fn methods(server: &Server) -> Vec<String> {
    let asked: Vec<_> = stored(server).into_iter().map(|(method, _)| method).collect();
    assert_eq!(asked[..2], ["HEAD", "GET"]);
    asked[2..].to_vec()
}

/// Method and query of the requests to the S3 API.
fn stored(server: &Server) -> Vec<(String, String)> {
    let asked = server.requests().into_iter().filter(|request| request.path.starts_with("/bucket"));
    asked
        .map(|request| (request.method, request.path.split_once('?').map_or(String::new(), |(_, query)| query.to_string())))
        .collect()
}

#[test]
fn sends_a_car_too_large_for_one_request_in_parts() {
    let scratch = Scratch::new();
    let block = support::text(&"0123456789abcdef-".repeat(9_000_000));
    support::write_car(&scratch.path("large.car"), &block.cid, std::slice::from_ref(&block));
    let car = std::fs::read(scratch.path("large.car")).unwrap();
    let server = filebase(Trouble::Part, vec![]);
    let ran = send(&scratch, &server, "large.car", "100m");
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    let summary = ran.json();
    assert_eq!((&summary["root"], &summary["blocks"]), (&json!(block.cid.to_string()), &json!(1)));
    let asked = server.requests();
    let opened = asked.iter().find(|request| request.path.ends_with("?uploads=")).unwrap();
    assert_eq!(opened.header("x-amz-meta-import"), Some("car"));
    // Only the part that failed is sent again.
    let mut parts: Vec<_> =
        asked.iter().filter(|request| request.method == "PUT").map(|r| (r.path.clone(), r.body.len())).collect();
    parts.sort();
    let (whole, rest) = (64 << 20, car.len() - (128 << 20));
    assert_eq!(parts.iter().map(|(_, size)| *size).collect::<Vec<_>>(), [whole, whole, whole, rest]);
    assert_eq!(parts[1], parts[2]);
    assert!(asked.iter().all(|request| !request.path.contains("dag/import")));
    // The root is pinned now: nothing is sent again.
    let before = stored(&server).len();
    assert_eq!(send(&scratch, &server, "large.car", "100m").code, 0);
    assert_eq!(stored(&server).len(), before);
}

#[test]
fn sends_the_parts_of_a_compressed_car_uncompressed() {
    let scratch = Scratch::new();
    county(&scratch);
    let car = std::fs::read(scratch.path("in/county.car")).unwrap();
    std::fs::write(scratch.path("county.car"), support::frames(&car, 1000, true)).unwrap();
    let server = filebase(Trouble::None, vec![]);
    let ran = send(&scratch, &server, "county.car", "1");
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert_eq!((&ran.json()["root"], &ran.json()["blocks"]), (&json!(COUNTY), &json!(22)));
    assert!(server.requests().iter().find(|request| request.method == "PUT").unwrap().body == car);
}

#[test]
fn a_car_that_fits_one_request_is_imported_as_before() {
    let scratch = Scratch::new();
    county(&scratch);
    let size = std::fs::metadata(scratch.path("in/county.car")).unwrap().len();
    let node = node(Fault::None);
    let ran = send(&scratch, &node, "in/county.car", &size.to_string());
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert!(node.requests()[0].path.starts_with("/api/v0/dag/import") && stored(&node).is_empty());
}

/// The size is that of the uncompressed CAR: this file has less than 1 MiB.
#[test]
fn a_car_over_1_gib_goes_in_parts_without_an_option() {
    let scratch = Scratch::new();
    let block = support::text(&"0123456789".repeat(100_000));
    support::write_car(&scratch.path("one.car"), &block.cid, std::slice::from_ref(&block));
    let car = std::fs::read(scratch.path("one.car")).unwrap();
    let (header, section) = car.split_at(1 + car[0] as usize);
    // The same block 1,100 times.
    let mut large = support::frames(header, header.len(), true);
    large.extend(support::frames(section, section.len(), true).repeat(1_100));
    std::fs::write(scratch.path("large.car"), large).unwrap();
    let server = filebase(Trouble::Denied, vec![]);
    let url = server.url.as_str();
    let ran = scratch.run(&["upload", "large.car", "--api", url, "--s3-api", url, "--token", TOKEN, "--timeout", "1"]);
    assert_eq!(ran.code, 2);
    assert!(ran.stderr.contains("S3 upload of"), "{}", ran.stderr);
    assert_eq!(methods(&server), ["POST"]);
}

#[test]
fn an_upload_in_parts_survives_what_can_pass() {
    let scratch = Scratch::new();
    county(&scratch);
    for (trouble, expected) in [
        (Trouble::Busy, &["POST", "PUT", "POST", "POST"][..]),
        (Trouble::Lost, &["POST", "PUT", "POST", "POST"]),
        (Trouble::Slow, &["POST", "PUT", "PUT", "PUT", "POST"]),
        (Trouble::Silent, &["POST", "PUT", "PUT", "POST"]),
    ] {
        let server = filebase(trouble, vec![]);
        let ran = send(&scratch, &server, "in/county.car", "1");
        assert_eq!(ran.code, 0, "{}", ran.stderr);
        assert_eq!(methods(&server), expected);
    }
}

#[test]
fn an_upload_in_parts_reports_what_cannot_pass() {
    let scratch = Scratch::new();
    county(&scratch);
    for (trouble, expected, asked) in [
        (Trouble::Denied, "could not start: HTTP 403: <Error><Code>AccessDenied</Code><Key><key></Key>", &["POST"][..]),
        // Nothing can be done with these parts, so none stays.
        (
            Trouble::Refused,
            "could not be finished: HTTP 400: <Error><Code>InvalidPart</Code>",
            &["POST", "PUT", "POST", "DELETE", "DELETE"],
        ),
        (Trouble::Unpinned, "Timed out waiting for recursive pin of", &["POST", "PUT", "POST"]),
    ] {
        let server = filebase(trouble, vec![]);
        let ran = send(&scratch, &server, "in/county.car", "1");
        assert_eq!(ran.code, 2);
        assert!(ran.stderr.contains(expected), "{}", ran.stderr);
        assert!(!ran.stderr.contains("s3cret") && !ran.stderr.contains(TOKEN), "{}", ran.stderr);
        assert_eq!(methods(&server), asked);
    }
}

#[test]
fn goes_on_with_the_parts_that_an_earlier_run_sent() {
    let scratch = Scratch::new();
    let block = support::text(&"0123456789abcdef-".repeat(9_000_000));
    support::write_car(&scratch.path("large.car"), &block.cid, std::slice::from_ref(&block));
    let car = std::fs::read(scratch.path("large.car")).unwrap();
    // The second part has the size of another CLI's parts.
    let parts =
        Parts::from([(1, car[..64 << 20].to_vec()), (2, car[64 << 20..100 << 20].to_vec()), (3, car[128 << 20..].to_vec())]);
    let server = filebase(Trouble::None, vec![("x/1", parts), ("x/2", Parts::from([(1, vec![0; 9])]))]);
    let ran = send(&scratch, &server, "large.car", "100m");
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    let changes: Vec<_> = stored(&server).into_iter().filter(|(method, _)| !matches!(method.as_str(), "GET" | "HEAD")).collect();
    let expected = [("PUT", "partNumber=2&uploadId=x%2F1"), ("POST", "uploadId=x%2F1"), ("DELETE", "uploadId=x%2F2")];
    assert_eq!(changes, expected.map(|(method, query)| (method.to_string(), query.to_string())));
}

#[test]
fn sends_a_large_package_in_parts_and_goes_on_with_them() {
    let scratch = Scratch::new();
    scratch.copy("lexicon-mortgage", "schemas");
    for (seed, number) in [(1, "2025000001"), (3, "2025000002"), (5, "2026000001")] {
        for dir in ["whole", &number[..4]] {
            let name = format!("{dir}/{number}");
            scratch.copy("seedless/mortgage", &name);
            for file in ["loan.json", "source_http_request.json"] {
                let path = scratch.path(&name).join(file);
                let text = std::fs::read_to_string(&path).unwrap().replace("2020000001", number);
                std::fs::write(path, text.replace("2020-01-01", &format!("{}-01-02", &number[..4]))).unwrap();
            }
            let document = scratch.path(&name).join("source_document.json");
            let mut value: Value = serde_json::from_slice(&std::fs::read(&document).unwrap()).unwrap();
            value["name"] = json!("deed");
            value["content_type"] = json!("application/pdf");
            std::fs::write(document, value.to_string()).unwrap();
            let pdf = support::make_pdf_tar_gz(&support::incompressible_pdf(seed, 40_000_000));
            std::fs::write(scratch.path(&name).join("source.tar.gz"), pdf).unwrap();
        }
    }
    let hash = |dir: &str, car: &str, extra: &[&str]| {
        let ran = scratch.run(&[&["--json", "hash", dir, "--output-csv", "hash.csv", "--output-car", car], extra].concat());
        assert_eq!(ran.code, 0, "{}", ran.stderr);
        ran.json()["car"]["root"].clone()
    };
    let root = hash("2025", "2025.car", &[]);
    hash("whole", "whole.car", &[]);
    hash("whole", "packed.car", &["--compress-car"]);
    // The year alone as `hash` writes it: 80 MB, so two parts.
    let year = std::fs::read(scratch.path("2025.car")).unwrap();
    let (first, second) = year.split_at(64 << 20);
    let put = |file: &str, server: &Server| {
        let url = server.url.as_str();
        let package = ["--by-year", "recording_date", "--package", "2025", "--s3-above", "1m", "--timeout", "5"];
        let to = ["--api", url, "--gateway", url, "--s3-api", url, "--token", TOKEN];
        let ran = scratch.run(&[&["--json", "upload", file][..], &package, &to].concat());
        assert_eq!(ran.code, 0, "{}", ran.stderr);
        let count = blocks(&year).1.len();
        assert_eq!((&ran.json()["root"], &ran.json()["blocks"]), (&root, &json!(count)));
        assert!(server.requests().iter().all(|request| !request.path.contains("dag/import")));
        let mut parts: Vec<_> = server.requests().into_iter().filter(|request| request.method == "PUT").collect();
        parts.sort_by(|a, b| a.path.cmp(&b.path));
        parts.into_iter().map(|request| request.body).collect::<Vec<_>>()
    };
    for file in ["whole.car", "packed.car"] {
        let server = filebase(Trouble::None, vec![]);
        assert!(put(file, &server) == [first, second], "{file}");
        // The root is pinned now: nothing is sent again.
        assert_eq!(put(file, &server).len(), 2);
        // An upload that was cut has the first part.
        let server = filebase(Trouble::None, vec![("x/1", Parts::from([(1, first.to_vec())]))]);
        assert!(put(file, &server) == [second], "{file}");
    }
}

#[test]
fn a_car_that_waits_for_its_pin_is_not_sent_again() {
    let scratch = Scratch::new();
    county(&scratch);
    let server = filebase(Trouble::Late, vec![]);
    assert_eq!(send(&scratch, &server, "in/county.car", "1").code, 2);
    let before = stored(&server).len();
    let ran = send(&scratch, &server, "in/county.car", "1");
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert!(stored(&server)[before..].iter().all(|(method, _)| method == "HEAD"));
}

#[test]
fn a_car_that_filebase_could_not_pin_is_sent_again() {
    let scratch = Scratch::new();
    county(&scratch);
    let server = filebase(Trouble::Failed, vec![]);
    let ran = send(&scratch, &server, "in/county.car", "1");
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert_eq!(methods(&server), ["POST", "PUT", "POST"]);
}

#[test]
fn an_upload_in_parts_needs_the_keys_of_filebase() {
    let scratch = Scratch::new();
    county(&scratch);
    let server = filebase(Trouble::None, vec![]);
    let url = server.url.as_str();
    for token in [&[][..], &["--token", "secret"], &["--token", "YTpiOg=="]] {
        let args = ["upload", "in/county.car", "--api", url, "--s3-api", url, "--s3-above", "1"];
        let ran = scratch.run(&[&args[..], token].concat());
        assert_eq!(ran.code, 2);
        assert!(ran.stderr.contains("needs FILEBASE_ACCESS_KEY"), "{}", ran.stderr);
    }
    assert!(server.requests().is_empty());
}

/// The line of a home: 40 Mbit/s, 20 ms there and back, and a router that queues whatever comes. The test
/// runs a second time in network namespaces of its own: one for the CLI, one for the router, one for the
/// node and for another program that waits for answers over the same line. Reno fills the queue within the
/// first second; cubic, the usual one, gets there too, but after a longer upload.
#[cfg(target_os = "linux")]
#[test]
fn an_upload_leaves_the_line_usable_and_fills_it() {
    use std::process::Command;
    use std::time::{Duration, Instant};

    const NAME: &str = "an_upload_leaves_the_line_usable_and_fills_it";
    const LINE: &str = r#"
        mount -t tmpfs tmpfs /run && ip netns add home && ip netns add router || exit 99
        ip link add name out type veth peer name in netns router
        ip -n home link add name out type veth peer name home netns router
        ip addr add 10.9.1.1/24 dev out; ip link set out up; ip route add 10.9.0.0/24 via 10.9.1.2
        ip -n home addr add 10.9.0.1/24 dev out; ip -n home link set out up; ip -n home route add default via 10.9.0.2
        ip -n router addr add 10.9.1.2/24 dev in; ip -n router link set in up
        ip -n router addr add 10.9.0.2/24 dev home; ip -n router link set home up
        ip netns exec router sysctl -qw net.ipv4.ip_forward=1
        ip netns exec home sysctl -qw net.ipv4.tcp_congestion_control=reno net.ipv4.tcp_wmem="4096 65536 16777216"
        sysctl -qw net.ipv4.tcp_rmem="4096 131072 33554432"
        tc -n router qdisc add dev in root tbf rate 40mbit burst 32k latency 5s || exit 99
        tc -n router qdisc add dev home root netem delay 20ms limit 100000 || exit 99
        unset ELEPHANT_UPLOAD_UNPACED; export ALL_PROXY=http://10.9.1.1:1 NO_PROXY=10.9.1.1
        exec "$@""#;
    if std::env::var_os("ELEPHANT_TEST_LINE").is_none() {
        let ran = Command::new("timeout")
            .args(["60", "unshare", "-Urnm", "sh", "-c", LINE, "sh"])
            .arg(std::env::current_exe().unwrap())
            .args(["--exact", NAME, "--nocapture"])
            .env("ELEPHANT_TEST_LINE", "1")
            .status()
            .unwrap();
        // Some containers forbid the namespaces or have no `tc`. CI has to allow it.
        if matches!(ran.code(), Some(1 | 99 | 127)) && std::env::var_os("CI").is_none() {
            return eprintln!("skipped: no network namespace with a slow line ({ran})");
        }
        return assert!(ran.success());
    }

    let scratch = Scratch::new();
    let block = support::text(&"x".repeat(20_000_000));
    support::write_car(&scratch.path("large.car"), &block.cid, std::slice::from_ref(&block));
    let send = |flags: &[&str]| {
        let node = support::http::serve_at("10.9.1.1:0", |_| status(400));
        let started = Instant::now();
        let mut cli = Command::new("ip")
            .args(["netns", "exec", "home", env!("CARGO_BIN_EXE_elephant-cli"), "upload", "large.car"])
            .args(["--api", &node.url])
            .args(flags)
            .current_dir(&scratch.0)
            .spawn()
            .unwrap();
        let mut waits = Vec::new();
        while node.requests().is_empty() {
            let ended = cli.try_wait().unwrap().is_some();
            assert!(!ended || !node.requests().is_empty(), "the upload ended early");
            let asked = Instant::now();
            // Nothing listens there: the refusal takes one round trip.
            std::net::TcpStream::connect("10.9.0.1:9").unwrap_err();
            waits.push(asked.elapsed());
            std::thread::sleep(Duration::from_millis(20));
        }
        let took = started.elapsed();
        cli.wait().unwrap();
        let longest = *waits.iter().max().unwrap();
        eprintln!("{flags:?}: {took:?}, {} answers for others, the slowest after {longest:?}", waits.len());
        (took, longest)
    };
    // 20 MB take 4 s when nothing else is on the line.
    let (_, queued) = send(&["--unpaced"]);
    assert!(queued > Duration::from_secs(1), "this line has no queue to avoid: others wait {queued:?}");
    let (took, longest) = send(&[]);
    assert!(took < Duration::from_millis(5500), "the upload took {took:?}");
    assert!(longest < Duration::from_millis(500), "others wait {longest:?}");
}
