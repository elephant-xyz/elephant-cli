//! `hash --drop-sources`: a county CAR without the source archives of years that are published, and what reads it.

mod support;

use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::os::unix::fs::MetadataExt;
use std::sync::{Arc, Mutex};
use support::http::{ok, serve, status, Reply, Request, Server};
use support::{incompressible_pdf, make_pdf_tar_gz, read_car_blocks, section, Ran, Scratch};

const LOANS: [&str; 4] = ["2025000001", "2025000002", "2026000001", "2026000002"];
const SOURCE: usize = 3_000_000;
const MISSING: [&str; 4] = ["--by-year", "recording_date", "--missing-sources", "2025"];

/// A loan with a source of 3 MB that only `seed` sets apart.
fn loan(scratch: &Scratch, dir: &str, number: &str, seed: u64) {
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
    let pdf = make_pdf_tar_gz(&incompressible_pdf(seed, SOURCE));
    std::fs::write(scratch.path(&name).join("source.tar.gz"), pdf).unwrap();
}

fn hash(scratch: &Scratch, out: &str, extra: &[&str]) -> Ran {
    let fixed = ["--json", "hash", "--output-csv", "hash.csv", "--output-car", out, "--identity-field", "loan_identifier"];
    scratch.run(&[&fixed[..], extra].concat())
}

fn good(ran: Ran) -> Value {
    assert_eq!(ran.code, 0, "{} {}", ran.stderr, ran.stdout);
    ran.json()
}

fn root(ran: &Value) -> String {
    ran["car"]["root"].as_str().unwrap().to_string()
}

/// `whole.car` with all loans, and its root.
fn scratch(extra: &[&str]) -> (Scratch, String) {
    let scratch = Scratch::new();
    scratch.copy("lexicon-mortgage", "schemas");
    for (at, number) in LOANS.iter().enumerate() {
        loan(&scratch, "whole", number, at as u64 * 2 + 1);
    }
    let whole = root(&good(hash(&scratch, "whole.car", &[&["whole"], extra].concat())));
    (scratch, whole)
}

fn drop_years(scratch: &Scratch, from: &str, root: &str, out: &str, years: &str, extra: &[&str]) -> Ran {
    let base = ["--base-car", from, "--base-cid", root, "--by-year", "recording_date", "--drop-sources", years];
    hash(scratch, out, &[&base[..], extra].concat())
}

fn validate(scratch: &Scratch, car: &str, extra: &[&str]) -> Ran {
    scratch.run(&[&["--json", "validate", car, "--output-csv", "errors.csv"], extra].concat())
}

fn stored(scratch: &Scratch, name: &str) -> u64 {
    scratch.path(name).metadata().unwrap().blocks() * 512
}

/// A gateway that serves records and what they link to out of a CAR and of what is uploaded. `broken` can spoil an answer.
fn gateway(car: &std::path::Path, broken: impl Fn(usize, Reply) -> Reply + Send + 'static) -> Server {
    let (_, blocks) = read_car_blocks(car);
    let blocks: BTreeMap<String, Vec<u8>> = blocks.into_iter().map(|(cid, block)| (cid, block.bytes)).collect();
    let state = Arc::new(Mutex::new((blocks, 0)));
    serve(move |request| {
        let (path, query) = request.path.split_once('?').unwrap_or((&request.path, ""));
        let (blocks, asked) = &mut *state.lock().unwrap();
        if path == "/api/v0/dag/import" {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("sent.car"), sent(request)).unwrap();
            let (root, sent) = read_car_blocks(&dir.path().join("sent.car"));
            let root = root.to_string();
            blocks.extend(sent.into_iter().map(|(cid, block)| (cid, block.bytes)));
            return ok(format!("{}\n", json!({ "Root": { "Cid": { "/": root }, "PinErrorMsg": "" } })));
        }
        let Some(bytes) = blocks.get(path.trim_start_matches("/ipfs/")) else {
            return status(404);
        };
        if query != "format=car" {
            return ok(bytes.clone());
        }
        let first = cid::Cid::try_from(path.trim_start_matches("/ipfs/")).unwrap();
        let mut body = header(&first);
        let mut stack = vec![first];
        while let Some(cid) = stack.pop() {
            let bytes = &blocks[&cid.to_string()];
            body.extend(section(&cid, bytes));
            match cid.codec() {
                0x71 => unreachable!(),
                0x70 => stack.extend(blocks.keys().filter_map(|other| {
                    let other = cid::Cid::try_from(other.as_str()).unwrap();
                    let id = other.to_bytes();
                    bytes.windows(id.len()).any(|part| part == id).then_some(other)
                })),
                0x0129 => links(&serde_json::from_slice(bytes).unwrap(), &mut stack),
                _ => {}
            }
        }
        *asked += 1;
        broken(*asked, ok(body))
    })
}

fn links(value: &Value, into: &mut Vec<cid::Cid>) {
    match value {
        Value::Object(fields) if fields.len() == 1 && fields.contains_key("/") => {
            into.extend(fields["/"].as_str().and_then(|text| cid::Cid::try_from(text).ok()));
        }
        Value::Object(fields) => fields.values().for_each(|value| links(value, into)),
        Value::Array(items) => items.iter().for_each(|value| links(value, into)),
        _ => {}
    }
}

fn header(root: &cid::Cid) -> Vec<u8> {
    let dir = tempfile::tempdir().unwrap();
    support::write_car(&dir.path().join("empty.car"), root, &[]);
    std::fs::read(dir.path().join("empty.car")).unwrap()
}

fn sent(request: &Request) -> Vec<u8> {
    let start = request.body.windows(4).position(|end| end == b"\r\n\r\n").unwrap() + 4;
    let end = request.body.windows(4).rposition(|end| end == b"\r\n--").unwrap();
    request.body[start..end].to_vec()
}

fn upload(scratch: &Scratch, node: &Server, car: &str, extra: &[&str]) -> Ran {
    scratch.run(&[&["--json", "upload", car, "--api", &node.url, "--gateway", &node.url, "--timeout", "3"], extra].concat())
}

const YEAR: [&str; 4] = ["--by-year", "recording_date", "--package", "2025"];

/// Whether a copy in this directory can share its blocks with the original until one of them changes.
fn clones(scratch: &Scratch) -> bool {
    std::fs::write(scratch.path("one"), "clone").unwrap();
    let flag = if cfg!(target_os = "macos") { "-c" } else { "--reflink=always" };
    let copied = std::process::Command::new("cp").args([flag, "one", "two"]).current_dir(&scratch.0).output().unwrap();
    copied.status.success()
}

#[test]
fn a_year_leaves_its_sources_behind_and_the_root_stays() {
    for extra in [&[][..], &["--compress-car"]] {
        let (scratch, whole) = scratch(extra);
        let before = std::fs::read(scratch.path("whole.car")).unwrap();
        let ran = good(drop_years(&scratch, "whole.car", &whole, "slim.car", "2025", extra));
        assert_eq!(root(&ran), whole);
        assert_eq!((&ran["records"]["total"], &ran["records"]["preserved"]), (&json!(4), &json!(4)));
        assert_eq!(ran["records"]["without_sources"], json!({ "2025": 2 }));
        // Two of four sources of 3 MB are gone from the disk.
        let (full, slim) = (stored(&scratch, "whole.car"), stored(&scratch, "slim.car"));
        assert!(slim < full * 11 / 20, "{slim} of {full}");
        assert!(std::fs::read(scratch.path("whole.car")).unwrap() == before);

        // Nobody takes it for a complete CAR.
        let refused = validate(&scratch, "slim.car", &["--expected-root", &whole]);
        assert_eq!((refused.code, &refused.json()["valid"]), (1, &json!(false)));
        let other = ["--by-year", "recording_date", "--missing-sources", "2026"];
        assert_eq!(validate(&scratch, "slim.car", &other).code, 1);
        let checked = good(validate(&scratch, "slim.car", &[&MISSING[..], &["--expected-root", &whole]].concat()));
        assert_eq!((&checked["data_groups"], &checked["without_sources"]), (&json!(4), &json!({ "2025": 2 })));
        assert_eq!(checked["blocks"], ran["car"]["blocks"]);

        // The tables and the packages come from the records alone.
        let export = |car: &str, to: &str| {
            let ran = scratch.run(&["--json", "export-tables", car, "--output", to, "--by-year", "recording_date"]);
            let ran = good(ran);
            (ran["root"].clone(), ran["packages"].clone())
        };
        assert_eq!(export("slim.car", "slim"), export("whole.car", "whole-tables"));
    }
}

#[test]
fn the_next_build_goes_on_without_them() {
    let (scratch, whole) = scratch(&["--compress-car"]);
    good(drop_years(&scratch, "whole.car", &whole, "slim.car", "2025", &["--compress-car"]));
    // A new loan, and a changed one of the year without sources.
    loan(&scratch, "new", "2026000003", 21);
    loan(&scratch, "new", "2025000002", 23);
    let build = |out: &str, car: &str, extra: &[&str]| {
        hash(&scratch, out, &[&["new", "--compress-car", "--base-car", car, "--base-cid", &whole], extra].concat())
    };
    let expected = good(build("expected.car", "whole.car", &[]));
    let refused = build("next.car", "slim.car", &[]);
    assert_eq!(refused.code, 2);
    assert!(refused.stderr.contains("missing referenced source block"), "{}", refused.stderr);
    let next = good(build("next.car", "slim.car", &MISSING));
    assert_eq!(root(&next), root(&expected));
    assert_eq!((&next["records"]["added"], &next["records"]["updated"]), (&json!(1), &json!(1)));
    assert_eq!(next["records"]["without_sources"], json!({ "2025": 1 }), "the changed loan has its source");
    good(validate(&scratch, "next.car", &MISSING));
    if clones(&scratch) {
        // It has the sources of four loans, and holes where the others were.
        let (length, held) = (scratch.path("next.car").metadata().unwrap().len(), stored(&scratch, "next.car"));
        assert!(length > 17_000_000 && held < 13_000_000, "{held} of {length}");
    }

    // The year can go again once it is published, together with another one.
    let again = good(drop_years(&scratch, "next.car", &root(&next), "again.car", "2025,2026", &["--compress-car"]));
    assert_eq!((root(&again), &again["records"]["without_sources"]), (root(&next), &json!({ "2025": 2, "2026": 3 })));
    assert!(stored(&scratch, "again.car") < 1_000_000);
}

#[test]
fn a_source_that_another_year_needs_stays() {
    let (scratch, _) = scratch(&[]);
    loan(&scratch, "whole", "2026000002", 1);
    let whole = root(&good(hash(&scratch, "whole.car", &["whole"])));
    let slim = good(drop_years(&scratch, "whole.car", &whole, "slim.car", "2025", &[]));
    assert_eq!(slim["records"]["without_sources"], json!({ "2025": 1 }));
    good(validate(&scratch, "slim.car", &MISSING));
}

#[test]
fn refuses_what_it_cannot_drop() {
    let (scratch, whole) = scratch(&[]);
    for (years, reason) in [("25", "takes years such as 2025"), ("2025,", "takes years such as 2025")] {
        let ran = drop_years(&scratch, "whole.car", &whole, "slim.car", years, &[]);
        assert_eq!(ran.code, 2);
        assert!(ran.stderr.contains(reason), "{}", ran.stderr);
    }
    let ran = drop_years(&scratch, "whole.car", &whole, "whole.car", "2025", &[]);
    assert_eq!(ran.code, 2, "the base is never the output");
    let ran = hash(&scratch, "slim.car", &["whole", "--by-year", "recording_date", "--drop-sources", "2025"]);
    assert_eq!(ran.code, 2, "there is nothing to drop without a base");
    assert!(!scratch.path("slim.car").exists());
}

#[test]
fn sends_a_year_only_with_all_its_sources() {
    let (scratch, whole) = scratch(&["--compress-car"]);
    let node = gateway(&plain(&scratch), |_, reply| reply);
    good(upload(&scratch, &node, "whole.car", &YEAR));
    let posts = |node: &Server| node.requests().into_iter().filter(|request| request.method == "POST").collect::<Vec<_>>();
    let complete = sent(&posts(&node)[0]);

    good(drop_years(&scratch, "whole.car", &whole, "slim.car", "2025", &["--compress-car"]));
    for (extra, reason) in [(&[][..], "without its source"), (&YEAR[..], "2 records of package 2025 are in the CAR without")] {
        let refused = upload(&scratch, &node, "slim.car", extra);
        assert_eq!(refused.code, 2);
        assert!(refused.stderr.contains(reason), "{}", refused.stderr);
    }
    assert_eq!(posts(&node).len(), 1);
    // The other year needs nothing.
    good(upload(&scratch, &node, "slim.car", &["--by-year", "recording_date", "--package", "2026"]));

    // The gateway stops after the first record. A rerun asks only for the other one.
    let short = gateway(&plain(&scratch), |asked, reply| if asked == 1 { reply } else { status(429) });
    let fetch = [&YEAR[..], &["--fetch-sources", "year.car"]].concat();
    let failed = upload(&scratch, &short, "slim.car", &fetch);
    assert_eq!(failed.code, 2);
    assert!(failed.stderr.contains("429"), "{}", failed.stderr);
    assert!(posts(&short).is_empty());
    // Half a block at its end is what a killed run leaves.
    let mut half = std::fs::read(scratch.path("year.car")).unwrap();
    half.extend([0x80, 0x80, 0x10, 1, 0x55]);
    std::fs::write(scratch.path("year.car"), half).unwrap();
    let node = gateway(&plain(&scratch), |_, reply| reply);
    let sent_again = good(upload(&scratch, &node, "slim.car", &fetch));
    assert_eq!(sent_again["records_with_fetched_sources"], json!(2));
    assert!(sent(&posts(&node)[0]) == complete);
    assert_eq!(node.requests().iter().filter(|request| request.path.ends_with("format=car")).count(), 1);
    assert!(!scratch.path("year.car").exists());
}

/// `whole.car` without compression, for a gateway to read.
fn plain(scratch: &Scratch) -> std::path::PathBuf {
    good(hash(scratch, "plain.car", &["whole"]));
    scratch.path("plain.car")
}

#[test]
fn reads_a_published_year_back() {
    let (scratch, whole) = scratch(&[]);
    let year = [&YEAR[..], &["--read-back"]].concat();
    // An answer that says to wait is asked for again.
    let node = gateway(&plain(&scratch), |asked, reply| if asked == 1 { status(429) } else { reply });
    good(upload(&scratch, &node, "whole.car", &YEAR));
    let read = good(upload(&scratch, &node, "whole.car", &year));
    assert_eq!((&read["read_back"], &read["records"]), (&json!(true), &json!(2)));
    assert!(read["bytes"].as_u64().unwrap() > 2 * SOURCE as u64);
    let packages = good(scratch.run(&["--json", "export-tables", "whole.car", "--output", "t", "--by-year", "recording_date"]));
    assert_eq!(read["root"], packages["packages"]["2025"]["root"]);
    assert_eq!(node.requests().iter().filter(|request| request.method == "POST").count(), 1, "it sends nothing");
    // Also when the CAR has no sources of that year to compare with.
    good(drop_years(&scratch, "whole.car", &whole, "slim.car", "2025", &[]));
    good(upload(&scratch, &node, "slim.car", &year));

    type Spoil = fn(Reply) -> Reply;
    let spoiled: [(&str, Spoil); 3] = [
        ("hash", |mut reply| {
            let at = reply.body.len() - 1;
            reply.body[at] ^= 1;
            reply
        }),
        ("car ends inside a block", |mut reply| {
            reply.body.truncate(reply.body.len() - 10);
            reply
        }),
        ("404", |_| status(404)),
    ];
    for (reason, spoil) in spoiled {
        let node = gateway(&plain(&scratch), move |_, reply| spoil(reply));
        good(upload(&scratch, &node, "whole.car", &YEAR));
        let ran = upload(&scratch, &node, "whole.car", &year);
        assert_eq!(ran.code, 2);
        assert!(ran.stderr.contains(reason), "{reason}: {}", ran.stderr);
    }
}
