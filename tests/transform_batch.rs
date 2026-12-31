//! PROTOTYPE: `transform` on a list of prepared ZIPs writes one `.batch` archive, which `hash` reads.
//! The truth is what the same binary gives for each record alone.

mod support;

use serde_json::{json, Value};
use std::path::Path;
use support::{entries, fixtures, zip_of, Scratch};

/// The payload of a record decides what the handler does with it.
const HANDLER: &str = r#"export async function handler({ input, readCapture, writeJson, writeRelationship }) {
    const { kind, id } = JSON.parse(await readCapture('page'));
    if (kind === 'throw') throw new Error('broken record');
    if (kind === 'hang') for (;;) {}
    await writeJson('property', { parcel_identifier: id, property_type: kind === 'invalid' ? 'Bogus' : 'SingleFamily',
                                  property_legal_description_text: null });
    await writeJson('address', input.address);
    await writeRelationship({ type: 'property_has_address', name: 'rel_addr', from: 'property', to: 'address' });
}"#;

const FLAGS: [&str; 7] =
    ["--transform-zip", "handler.zip", "--data-group", "County", "--embed-captures", "--validate", "--timeout-ms=1500"];

fn prepare(scratch: &Scratch, records: &[(&str, &str)]) {
    scratch.lexicon_source_document();
    zip_of(&[("handler.js", HANDLER)], &scratch.path("handler.zip"));
    let address = std::fs::read_to_string(fixtures().join("transform/v2/input/address.json")).unwrap();
    std::fs::create_dir_all(scratch.path("in")).unwrap();
    std::fs::create_dir_all(scratch.path("alone")).unwrap();
    let mut list = String::new();
    for (name, kind) in records {
        let file = format!("in/{name}.zip");
        list += &format!("{file}\n");
        if *kind == "garbage" {
            std::fs::write(scratch.path(&file), b"not a zip").unwrap();
            continue;
        }
        let request = json!({ "method": "GET", "url": format!("https://example.com/{name}") });
        let captures = json!({ "version": 2, "captures": [
            { "name": "page", "path": "captures/page.json", "type": "json", "request": request }
        ] });
        let page = json!({ "kind": kind, "id": name }).to_string();
        zip_of(
            &[("captures.json", &captures.to_string()), ("captures/page.json", &page), ("address.json", &address)],
            &scratch.path(&file),
        );
    }
    std::fs::write(scratch.path("list.txt"), list).unwrap();
}

fn transform(scratch: &Scratch, input: &str, output: &str) -> (i32, Value) {
    let ran = scratch.run(&[&["--json", "transform", "--input-zip", input, "--output-zip", output], &FLAGS[..]].concat());
    (ran.code, ran.json())
}

fn names(archive: &Path) -> Vec<String> {
    entries(archive).into_keys().collect()
}

#[test]
fn every_record_of_a_batch_gets_the_result_and_the_bytes_it_gets_alone() {
    let scratch = Scratch::new();
    let kinds = [("a", "ok"), ("b", "invalid"), ("c", "throw"), ("d", "garbage"), ("e", "hang"), ("f", "ok")];
    prepare(&scratch, &kinds);
    let (code, report) = transform(&scratch, "list.txt", "out.batch");
    assert_eq!(code, 1, "{report}");
    assert_eq!(
        (&report["command"], &report["input"], &report["output_zip"]),
        (&json!("transform"), &json!("list.txt"), &json!("out.batch"))
    );

    let results = report["results"].as_array().unwrap();
    assert_eq!(results.len(), kinds.len());
    let archive = entries(&scratch.path("out.batch"));
    for ((name, _), result) in kinds.iter().zip(results) {
        let output = format!("{name}.zip");
        let (code, mut alone) = transform(&scratch, &format!("in/{output}"), &format!("alone/{output}"));
        if code == 0 {
            // In the archive the output is named by its entry.
            alone["output_zip"] = json!(output);
        }
        assert_eq!((&result["exit_code"], &result["report"]), (&json!(code), &alone), "{name}");
        assert_eq!(archive.get(&output), std::fs::read(scratch.path(&format!("alone/{output}"))).ok().as_ref(), "{name}");
    }
    assert_eq!(names(&scratch.path("out.batch")), ["a.zip", "f.zip", "results.json"]);
    assert_eq!(serde_json::from_slice::<Value>(&archive["results.json"]).unwrap(), report["results"]);
}

#[test]
fn hash_of_batch_archives_writes_the_car_of_the_single_outputs() {
    let scratch = Scratch::new();
    let kinds = [("a", "ok"), ("b", "invalid"), ("c", "ok"), ("d", "ok"), ("e", "ok")];
    prepare(&scratch, &kinds);
    std::fs::create_dir_all(scratch.path("batches")).unwrap();
    for (at, half) in kinds.chunks(3).enumerate() {
        let list: String = half.iter().map(|(name, _)| format!("in/{name}.zip\n")).collect();
        std::fs::write(scratch.path("half.txt"), list).unwrap();
        transform(&scratch, "half.txt", &format!("batches/{at}.batch"));
    }
    transform(&scratch, "list.txt", "all.batch");
    for name in ["a", "c", "d", "e"] {
        assert_eq!(transform(&scratch, &format!("in/{name}.zip"), &format!("alone/{name}.zip")).0, 0);
    }

    for flags in [&[][..], &["--identity-field", "parcel_identifier"][..]] {
        let car = |input: &str| {
            let ran =
                scratch.run(&[&["--json", "hash", input, "--output-car", "out.car", "--output-csv", "out.csv"], flags].concat());
            assert_eq!(ran.code, 0, "{input}: {}{}", ran.stdout, ran.stderr);
            let cids: Vec<_> = scratch.rows("out.csv").into_iter().map(|row| row[..3].to_vec()).collect();
            (std::fs::read(scratch.path("out.car")).unwrap(), cids)
        };
        let single = car("alone");
        assert_eq!(single.1.len(), 4);
        assert!(car("all.batch") == single, "one archive");
        assert!(car("batches") == single, "a folder of archives");
    }
    let checked = scratch.run(&["--json", "validate", "all.batch"]);
    assert_eq!((checked.code, &checked.json()["valid"]), (0, &json!(true)), "{}", checked.stdout);
}
