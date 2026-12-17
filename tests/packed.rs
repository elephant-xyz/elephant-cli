//! Packed data groups: `hash` writes one block per data group unless `--linked`, and
//! `validate` and `export-tables` read it as they read the linked layout.
//!
//! The vectors under tests/fixtures/packed (and the CIDs below) came from
//! elephant-cli 1.x plus a reference packer, not from this crate: vector 1 is
//! tests/fixtures/hash/single/property, vector 2 adds a list of two tax
//! relationships to it.

mod support;

use parquet::file::reader::{FileReader, SerializedFileReader};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use support::{entries, fixtures, link, node, write_car, zip_dir, Scratch};

const PROPERTY: &str = "baguqeeraslstwpvmi2374m2of5bczxuiq2wkblbbbnwyvxr4fgmpm5dojefq";
const SEED: &str = "bafkreibhurphpjdq33ysit57jtzmdldgngepsdbsw4vm7esawth2ezgaxu";
const COUNTY: &str = "bafkreia6tjziby3upxmidymud5iusd32urrztslgrudkwysc7ydmxoekuq";

/// Input fixture, linked County CID, packed County CID, JSON files in the linked hashed ZIP.
const VECTORS: [(&str, &str, &str, &str, usize); 2] = [
    (
        "hash/single/property",
        "packed/vector-1/packed.json",
        "baguqeerad7ribhalqwds5cm4l4mpclt7cr4qbuyrv3rxex4n5bwvga4pewja",
        "baguqeera23v62rlo33fvnrvqrdnmuikiya4l7gfqrka2ibejfvtroigtaweq",
        7,
    ),
    (
        "packed/vector-2/property",
        "packed/vector-2/packed.json",
        "baguqeerap73zkcd4lmiy2blzhbmh6hwdivicucv7nfi5kqvrh5y2kvg4z5mq",
        "baguqeeratngekt6ads2xrr7m6h5wnub7oikbjjeivydruacc2euzpxmi5uba",
        11,
    ),
];

/// Run `hash` on `property` in the scratch directory, with `extra` options; outputs go to `out/`.
fn hash(scratch: &Scratch, extra: &[&str]) -> support::Ran {
    let mut args = vec![
        "hash",
        "property",
        "--output-zip",
        "out/hashed.zip",
        "--output-csv",
        "out/hash.csv",
        "--output-car",
        "out/county.car",
    ];
    args.extend(extra);
    scratch.run(&args)
}

#[test]
fn packs_a_data_group_into_the_block_the_reference_packer_wrote() {
    for (input, packed, linked, cid, files) in VECTORS {
        let scratch = Scratch::new();
        scratch.lexicon();
        scratch.copy(input, "property");
        let golden = std::fs::read(fixtures().join(packed)).unwrap();

        let ran = hash(&scratch, &[]);
        assert_eq!(ran.code, 0, "{}", ran.stderr);
        // the Seed data group stays linked: its CID is the property CID
        let seed = [PROPERTY, SEED, PROPERTY, "seed.json", ""].map(str::to_string).to_vec();
        assert_eq!(
            scratch.rows("out/hash.csv"),
            [seed.clone(), [PROPERTY, COUNTY, cid, "county.json", ""].map(str::to_string).to_vec()]
        );
        let zipped = entries(&scratch.path("out/hashed.zip"));
        assert_eq!(zipped.len(), 5, "{input}: {:?}", zipped.keys());
        assert_eq!(zipped[&format!("{PROPERTY}/{cid}.json")], golden, "{input}");
        assert!(ran.stdout.contains("CAR written: out/county.car (7 blocks, root "), "{}", ran.stdout);
        let car = std::fs::read(scratch.path("out/county.car")).unwrap();
        assert!(car.windows(golden.len()).any(|window| window == golden), "{input}: the packed block is in the CAR");

        // with --linked the layout is the one elephant-cli 1.58.1 wrote
        let ran = hash(&scratch, &["--linked"]);
        assert_eq!(ran.code, 0, "{}", ran.stderr);
        assert_eq!(
            scratch.rows("out/hash.csv"),
            [seed, [PROPERTY, COUNTY, linked, "county.json", ""].map(str::to_string).to_vec()]
        );
        assert_eq!(entries(&scratch.path("out/hashed.zip")).len(), files, "{input}");
        assert!(ran.stdout.contains(&format!("CAR written: out/county.car ({} blocks, root ", files + 2)), "{}", ran.stdout);
    }
}

#[test]
fn packs_every_property_of_a_directory() {
    let scratch = Scratch::new();
    scratch.lexicon();
    scratch.copy(VECTORS[0].0, "property/one");
    scratch.copy(VECTORS[1].0, "property/two");
    let ran = scratch.run(&[
        "hash",
        "property",
        "--output-zip",
        "out",
        "--output-csv",
        "out/hash.csv",
        "--output-car",
        "out/county.car",
    ]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    let cids: Vec<String> = scratch.rows("out/hash.csv").into_iter().map(|row| row[2].clone()).collect();
    assert_eq!(cids, [PROPERTY, VECTORS[0].3, PROPERTY, VECTORS[1].3]);
    for (name, vector) in [("one", VECTORS[0]), ("two", VECTORS[1])] {
        let zipped = entries(&scratch.path("out").join(format!("{name}.zip")));
        assert_eq!(zipped.len(), 5, "{name}");
        assert_eq!(zipped[&format!("{PROPERTY}/{}.json", vector.3)], std::fs::read(fixtures().join(vector.1)).unwrap());
    }
    // five blocks per property, the shard and the index
    assert!(ran.stdout.contains("CAR written: out/county.car (12 blocks, root "), "{}", ran.stdout);
    assert!(ran.stdout.contains("Properties processed: 2, succeeded: 2, failed: 0"), "{}", ran.stdout);
}

/// What `hash` wrote packed (the default) and with `--linked`: the CSV and the county CAR.
fn both(scratch: &Scratch) -> [(String, Vec<u8>); 2] {
    [&[][..], &["--linked"]].map(|extra| {
        let ran = hash(scratch, extra);
        assert_eq!(ran.code, 0, "{}", ran.stderr);
        (scratch.text("out/hash.csv"), std::fs::read(scratch.path("out/county.car")).unwrap())
    })
}

#[test]
fn leaves_a_data_group_linked_when_an_entity_holds_a_link() {
    let scratch = Scratch::new();
    scratch.lexicon();
    scratch.copy(VECTORS[0].0, "property");
    let property = scratch.text("property/property.json").replacen('{', "{\"parcel\": {\"/\": \"./parcel.json\"},", 1);
    std::fs::write(scratch.path("property/property.json"), property).unwrap();
    let [packed, linked] = both(&scratch);
    assert!(packed == linked, "{}\n{}", packed.0, linked.0);
}

#[test]
fn leaves_a_data_group_linked_when_a_relationship_holds_another_link() {
    let scratch = Scratch::new();
    scratch.lexicon();
    scratch.copy(VECTORS[0].0, "property");
    let relation =
        "{\"from\": {\"/\": \"./property.json\"}, \"to\": {\"/\": \"./address.json\"}, \"also\": [{\"/\": \"./parcel.json\"}]}";
    std::fs::write(scratch.path("property/relationship_property_has_address.json"), relation).unwrap();
    let [packed, linked] = both(&scratch);
    assert!(packed == linked, "{}\n{}", packed.0, linked.0);
}

#[test]
fn packs_a_block_of_exactly_one_mebibyte_and_leaves_a_bigger_one_linked() {
    // vector 1 packs into 858 bytes; `"pad":"...",` adds 9 and the padding
    for (padding, packed) in [(1_048_576 - 858 - 9, true), (1_048_576 - 858 - 9 + 1, false)] {
        let scratch = Scratch::new();
        scratch.lexicon();
        scratch.copy(VECTORS[0].0, "property");
        let pad = format!("{{\"pad\": \"{}\",", "x".repeat(padding));
        std::fs::write(scratch.path("property/property.json"), scratch.text("property/property.json").replacen('{', &pad, 1))
            .unwrap();
        let ran = hash(&scratch, &[]);
        assert_eq!(ran.code, 0, "{}", ran.stderr);
        let rows = scratch.rows("out/hash.csv");
        assert_eq!(rows[0][2], PROPERTY);
        let zipped = entries(&scratch.path("out/hashed.zip"));
        let root = &zipped[&format!("{PROPERTY}/{}.json", rows[1][2])];
        assert_eq!(root.starts_with(b"{\"entities\":"), packed, "{padding}");
        if packed {
            assert_eq!((root.len(), zipped.len()), (1_048_576, 5));
            continue;
        }
        assert_eq!(zipped.len(), 7);
        let linked = hash(&scratch, &["--linked"]);
        assert_eq!((linked.code, scratch.rows("out/hash.csv")), (0, rows));
    }
}

/// The findings of `validate` on `input`, without where the root is (`file_path`) and the timestamp.
fn findings(scratch: &Scratch, input: &str) -> (i32, Vec<Vec<String>>) {
    let ran = scratch.run(&["validate", input, "--output-csv", "errors.csv"]);
    let rows = scratch.rows("errors.csv").into_iter().map(|mut row| {
        row.pop();
        row.remove(2);
        row
    });
    (ran.code, rows.collect())
}

#[test]
fn validates_a_packed_county_car_like_the_linked_one() {
    // `validate/clean` passes the lexicon; vector 2 has findings in a single relationship and in a list
    for (input, count) in [("validate/clean", 0), (VECTORS[1].0, 7)] {
        let scratch = Scratch::new();
        scratch.lexicon();
        scratch.copy(input, "property");
        let mut found = Vec::new();
        for extra in [&[][..], &["--linked"]] {
            assert_eq!(hash(&scratch, extra).code, 0);
            found.push(findings(&scratch, "out/county.car"));
        }
        assert_eq!(found[0], found[1], "{input}");
        assert_eq!((found[0].0, found[0].1.len()), (i32::from(count > 0), count), "{input}: {:?}", found[0].1);
        // the packed archive, the one validated last but one, counts both data groups
        assert_eq!(hash(&scratch, &[]).code, 0);
        let summary = scratch.run(&["--json", "validate", "out/county.car", "--output-csv", "errors.csv"]).json();
        assert_eq!((&summary["blocks"], &summary["properties"], &summary["data_groups"]), (&json!(7), &json!(1), &json!(2)));
        assert_eq!(summary["errors"]["lexicon"], count);
    }
}

/// Vector 1's packed block with one thing wrong, and the finding that names it: path and message.
fn corrupted() -> Vec<(Value, String, String)> {
    let packed: Value = serde_json::from_slice(&std::fs::read(fixtures().join(VECTORS[0].1)).unwrap()).unwrap();
    let property = "baguqeera2vep6rq3g4gdjfxkn65fx6g3ztgqoszjbezh5afdikupr23oqzha";
    let address = "baguqeerag55b2l2jd6rdhr7xeyv4bo7skhrry6ng5tj7zm4refxtc6x7numq";
    // an entity of vector 2, under its own CID
    let tax = "baguqeera6ppe63pulpxcwz3l352jgvjooxu5cahinzupqzkob2p5xfhi3hjq";
    let mut cases = Vec::new();

    let mut listed = packed.clone();
    listed["entities"] = json!([]);
    cases.push((listed, "/entities".to_string(), "entities must be an object".to_string()));

    let mut renamed = packed.clone();
    renamed["entities"][address]["county_name"] = json!("Leon");
    // the CID of the changed entity, worked out outside this crate (sha2-256 of its sorted compact JSON, dag-json)
    cases.push((
        renamed,
        format!("/entities/{address}"),
        format!(
            "entity key {address} is not the CID of its value, baguqeeraiur6ovat3colhffjk4bl6mv4q4lb72e2xafrnaotbxybggzyadjq"
        ),
    ));

    let mut dangling = packed.clone();
    dangling["relationships"]["property_has_address"]["to"] = json!(tax);
    dangling["entities"].as_object_mut().unwrap().remove(address);
    cases.push((dangling, "/relationships/property_has_address/to".to_string(), format!("to {tax} is not a key of entities")));

    let mut mixed = packed.clone();
    mixed["relationships"]["property_has_address"]["to"] = json!({"/":address});
    cases.push((mixed, "/relationships/property_has_address/to".to_string(), "to must be a string key of entities".to_string()));

    let mut spare = packed.clone();
    spare["entities"][tax] =
        json!({ "property_assessed_value_amount": 250000.5, "request_identifier": "10203040", "tax_year": 2023 });
    cases.push((spare, format!("/entities/{tax}"), format!("entity {tax} is not referenced by any relationship")));
    assert!(property != address);
    cases
}

#[test]
fn reports_a_badly_packed_root_in_a_county_car() {
    for (packed, path, message) in corrupted() {
        let scratch = Scratch::new();
        scratch.lexicon();
        let root = node(&packed);
        let entry = json!({ "property_cid": link(&root.cid), "data_groups": { COUNTY: link(&root.cid) } });
        let shard = node(&json!({ "properties": [entry] }));
        let index = node(&json!({ "label": "CountyIndex", "version": 1, "properties": 1, "shards": [link(&shard.cid)] }));
        write_car(&scratch.path("county.car"), &index.cid, &[root.clone(), shard, index.clone()]);
        let (code, rows) = findings(&scratch, "county.car");
        let wanted = [root.cid.to_string(), COUNTY.to_string(), path, message, String::new()].to_vec();
        assert_eq!(code, 1);
        assert!(rows.contains(&wanted), "{wanted:?} is not among {rows:?}");
    }
}

/// A property whose County data group is the packed root `county`, next to vector 1's linked Seed data group.
fn property(scratch: &Scratch, county: &[u8]) {
    scratch.copy(VECTORS[0].0, "property");
    for name in ["property.json", "relationship_property_has_address.json"] {
        std::fs::remove_file(scratch.path("property").join(name)).unwrap();
    }
    std::fs::write(scratch.path("property/county.json"), county).unwrap();
}

#[test]
fn validates_a_packed_root_in_a_property_like_the_linked_one() {
    let scratch = Scratch::new();
    scratch.lexicon();
    // the linked property, its list of relationships in the order the hashed root has
    scratch.copy(VECTORS[1].0, "property");
    let county = scratch.text("property/county.json");
    let (first, second) = (county.find("2024").unwrap(), county.find("2023").unwrap());
    let swapped = format!("{}2023{}2024{}", &county[..first], &county[first + 4..second], &county[second + 4..]);
    std::fs::write(scratch.path("property/county.json"), swapped).unwrap();
    // without the value: a file prints as it was written, a packed entity in canonical form
    let found = |input: &str| -> (i32, Vec<Vec<String>>) {
        let (code, rows) = findings(&scratch, input);
        (code, rows.into_iter().map(|row| row[..4].to_vec()).collect())
    };
    let linked = found("property");
    assert_eq!((linked.0, linked.1.len()), (1, 7), "{:?}", linked.1);

    std::fs::remove_dir_all(scratch.path("property")).unwrap();
    property(&scratch, &std::fs::read(fixtures().join(VECTORS[1].1)).unwrap());
    assert_eq!(found("property"), linked);
    zip_dir(&scratch.path("property"), &scratch.path("property.zip"));
    std::fs::remove_dir_all(scratch.path("property")).unwrap();
    assert_eq!(found("property.zip"), linked);
}

#[test]
fn reports_a_badly_packed_root_in_a_property() {
    for (packed, path, message) in corrupted() {
        let scratch = Scratch::new();
        scratch.lexicon();
        property(&scratch, &serde_json::to_vec(&packed).unwrap());
        zip_dir(&scratch.path("property"), &scratch.path("property.zip"));
        let wanted = ["property".to_string(), COUNTY.to_string(), path, message, String::new()].to_vec();
        for input in ["property", "property.zip"] {
            let (code, rows) = findings(&scratch, input);
            assert_eq!(code, 1);
            assert!(rows.contains(&wanted), "{input}: {wanted:?} is not among {rows:?}");
        }
    }
}

/// Every table of a tables directory: its column names and its rows as JSON, over all parts in order.
fn tables(dir: &std::path::Path) -> BTreeMap<String, (Vec<String>, Vec<Value>)> {
    let mut found = BTreeMap::new();
    for entry in std::fs::read_dir(dir).unwrap().map(|entry| entry.unwrap()).filter(|entry| entry.path().is_dir()) {
        let mut parts: Vec<_> = std::fs::read_dir(entry.path()).unwrap().map(|part| part.unwrap().path()).collect();
        parts.sort();
        let mut columns = Vec::new();
        let mut rows = Vec::new();
        for part in parts {
            let reader = SerializedFileReader::new(std::fs::File::open(part).unwrap()).unwrap();
            let schema = reader.metadata().file_metadata().schema_descr();
            columns = schema.columns().iter().map(|column| column.name().to_string()).collect();
            rows.extend(reader.get_row_iter(None).unwrap().map(|row| row.unwrap().to_json_value()));
        }
        found.insert(entry.file_name().to_string_lossy().into_owned(), (columns, rows));
    }
    found
}

#[test]
fn exports_the_same_tables_from_a_packed_county_car() {
    for (input, _, linked, packed, _) in VECTORS {
        let scratch = Scratch::new();
        scratch.lexicon();
        scratch.copy(input, "property");
        let mut exported = Vec::new();
        for extra in [&["--linked"][..], &[]] {
            assert_eq!(hash(&scratch, extra).code, 0);
            let output = format!("tables{}", extra.len());
            let ran = scratch.run(&["export-tables", "out/county.car", "--output", &output]);
            assert_eq!(ran.code, 0, "{input}: {}", ran.stderr);
            exported.push(tables(&scratch.path(&output)));
        }
        let [mut from_linked, mut from_packed] = <[_; 2]>::try_from(exported).unwrap();
        // the index names each property's data groups: the County root is the one block that differs
        let row = |county: &str| json!({ "property_cid": PROPERTY, SEED: PROPERTY, COUNTY: county });
        assert_eq!(from_linked.remove("properties").unwrap().1, [row(linked)], "{input}");
        assert_eq!(from_packed.remove("properties").unwrap().1, [row(packed)], "{input}");
        assert!(from_linked.contains_key("property_has_address") && from_linked.contains_key("property"), "{input}");
        assert_eq!(from_packed, from_linked, "{input}");
    }
}

#[test]
fn hashes_a_property_that_holds_a_packed_root_to_the_same_cid() {
    let scratch = Scratch::new();
    scratch.lexicon();
    property(&scratch, &std::fs::read(fixtures().join(VECTORS[0].1)).unwrap());
    for extra in [&["--linked"][..], &[]] {
        let mut args = vec!["--json", "hash", "property", "--output-zip", "out/hashed.zip", "--output-csv", "out/hash.csv"];
        args.extend(extra);
        let ran = scratch.run(&args);
        assert_eq!(ran.code, 0, "{}", ran.stderr);
        let cids: Vec<String> = scratch.rows("out/hash.csv").into_iter().map(|row| row[2].clone()).collect();
        assert_eq!(cids, [PROPERTY, VECTORS[0].3]);
        // it is written packed, whoever packed it
        assert_eq!((&ran.json()["packed"], &ran.json()["not_packed"]), (&json!(1), &json!(0)), "{}", ran.stdout);
        assert!(ran.stderr.is_empty(), "{}", ran.stderr);
    }
}

#[test]
fn leaves_a_data_group_linked_when_its_packed_block_would_not_be_dag_json() {
    // 1.x gives a block with a key every JavaScript object inherits a raw CID, and no reader takes a raw
    // data-group root; elephant-cli 1.x leaves such a data group linked, so this crate does too
    let scratch = Scratch::new();
    scratch.lexicon();
    scratch.copy(VECTORS[0].0, "property");
    let address = scratch.text("property/address.json").replace("\"folio\"", "\"constructor\": [\"x\"], \"folio\"");
    std::fs::write(scratch.path("property/address.json"), address).unwrap();
    let [packed, linked] = both(&scratch);
    assert!(packed == linked, "{}\n{}", packed.0, linked.0);
}

#[test]
fn says_which_data_groups_it_packed_and_which_it_could_not() {
    let scratch = Scratch::new();
    scratch.lexicon();
    scratch.copy(VECTORS[0].0, "property");
    // a second Seed root is no more a candidate than the first
    std::fs::copy(scratch.path("property/seed.json"), scratch.path("property/seed2.json")).unwrap();
    let run = |extra: &[&str]| {
        let mut args = vec!["--json", "hash", "property", "--output-zip", "out/hashed.zip", "--output-csv", "out/hash.csv"];
        args.extend(extra);
        scratch.run(&args)
    };
    let counts = |ran: &support::Ran| {
        [ran.json()["packed"].clone(), ran.json()["not_packed"].clone(), ran.json()["not_packed_first"].clone()]
    };
    let ran = run(&[]);
    assert_eq!(counts(&ran), [json!(1), json!(0), json!([])], "{}", ran.stdout);
    assert!(ran.stderr.is_empty(), "{}", ran.stderr);
    assert_eq!(counts(&run(&["--linked"])), [json!(0), json!(0), json!([])]);

    // an entity that links a file: the data group stays linked, and the run says so
    let property = scratch.text("property/property.json").replacen('{', "{\"parcel\": {\"/\": \"./parcel.json\"},", 1);
    std::fs::write(scratch.path("property/property.json"), property).unwrap();
    let ran = run(&[]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert_eq!(counts(&ran), [json!(0), json!(1), json!(["property: county.json"])]);
    assert_eq!(ran.stderr, "warning: 1 data groups could not be packed and stay linked: property: county.json\n");
    let ran = scratch.run(&["hash", "property", "--output-zip", "out/hashed.zip", "--output-csv", "out/hash.csv"]);
    assert!(ran.stdout.contains("  Data groups packed:  0\n"), "{}", ran.stdout);
}

#[test]
fn names_the_first_twenty_data_groups_it_could_not_pack() {
    let scratch = Scratch::new();
    scratch.lexicon();
    for at in 0..22 {
        let name = format!("county/p{at:02}");
        scratch.copy(VECTORS[0].0, &name);
        let property =
            scratch.text(&format!("{name}/property.json")).replacen('{', "{\"parcel\": {\"/\": \"./parcel.json\"},", 1);
        std::fs::write(scratch.path(&name).join("property.json"), property).unwrap();
    }
    let ran = scratch.run(&["--json", "hash", "county", "--output-zip", "out", "--output-csv", "out/hash.csv"]);
    let summary = ran.json();
    assert_eq!((&summary["packed"], &summary["not_packed"]), (&json!(0), &json!(22)));
    let first: Vec<String> = (0..20).map(|at| format!("p{at:02}: county.json")).collect();
    assert_eq!(summary["not_packed_first"], json!(first));
    assert_eq!(
        ran.stderr,
        format!("warning: 22 data groups could not be packed and stay linked: {}, and 2 more\n", first.join(", "))
    );
}

#[test]
fn fails_a_root_that_came_packed_but_still_holds_something_to_resolve() {
    // resolving it would change an entity under the key that names it
    let scratch = Scratch::new();
    scratch.lexicon();
    let mut packed: Value = serde_json::from_slice(&std::fs::read(fixtures().join(VECTORS[0].1)).unwrap()).unwrap();
    packed["entities"]["baguqeerag55b2l2jd6rdhr7xeyv4bo7skhrry6ng5tj7zm4refxtc6x7numq"]["ipfs_url"] = json!("photo.png");
    property(&scratch, &serde_json::to_vec(&packed).unwrap());
    std::fs::write(scratch.path("property/photo.png"), "not really a picture").unwrap();
    for extra in [&["--linked"][..], &[]] {
        let mut args = vec!["--json", "hash", "property", "--output-zip", "out/hashed.zip", "--output-csv", "out/hash.csv"];
        args.extend(extra);
        let ran = scratch.run(&args);
        let summary = ran.json();
        assert_eq!((ran.code, &summary["data_groups"], &summary["packed"]), (1, &json!(1), &json!(0)), "{}", ran.stdout);
        assert_eq!(
            summary["errors"],
            json!(["property: county.json: Processing error: a packed root has to be final, and this one holds a file pointer or an ipfs_url to resolve"])
        );
    }
}

#[test]
fn refuses_a_seed_root_that_came_packed() {
    // the CID of the linked Seed root is the property CID
    let scratch = Scratch::new();
    scratch.lexicon();
    scratch.copy(VECTORS[0].0, "property");
    let seed = json!({ "entities": {}, "label": "Seed", "relationships": { "address_has_parcel": null } });
    std::fs::write(scratch.path("property/seed.json"), serde_json::to_vec(&seed).unwrap()).unwrap();
    for extra in [&["--linked"][..], &[]] {
        let ran = hash(&scratch, extra);
        assert_eq!(ran.code, 2, "{}", ran.stdout);
        assert!(ran.stderr.contains("the Seed data group in seed.json is packed"), "{}", ran.stderr);
        assert!(!scratch.path("out/hash.csv").exists());
    }
}

#[test]
fn refuses_a_packed_root_with_a_raw_cid_where_the_linked_root_has_one_too() {
    // a relationship key every JavaScript object inherits: the linked root itself is no dag-json block
    let scratch = Scratch::new();
    scratch.lexicon();
    scratch.copy(VECTORS[0].0, "property");
    let county = scratch.text("property/county.json").replace("\"relationships\": {", "\"relationships\": {\"toString\": null,");
    std::fs::write(scratch.path("property/county.json"), county).unwrap();
    let mut found = Vec::new();
    for extra in [&["--linked"][..], &[]] {
        assert_eq!(hash(&scratch, extra).code, 0);
        assert!(scratch.rows("out/hash.csv")[1][2].starts_with("bafkrei"));
        // the linked archive also has the blocks nothing reaches any more
        let (code, rows) = findings(&scratch, "out/county.car");
        found.push((code, rows.into_iter().filter(|row| row[2] != "orphans").collect::<Vec<_>>()));
    }
    assert_eq!(found[1], found[0]);
    assert_eq!(found[1].1.len(), 1, "{:?}", found[1].1);
    assert_eq!(found[1].1[0][2..4], ["lexicon", "data-group root is not a dag-json block"]);
}

#[test]
fn leaves_a_data_group_linked_when_a_block_is_not_filed_under_the_cid_of_its_canonical_json() {
    // canonical JSON drops `__proto__`, but this crate chooses the block's codec before that (1.x after it):
    // the entity has a raw CID that its canonical bytes, read back, would not get
    let scratch = Scratch::new();
    scratch.lexicon();
    scratch.copy(VECTORS[0].0, "property");
    let address = scratch.text("property/address.json").replacen('{', "{\"__proto__\": {\"constructor\": 1},", 1);
    std::fs::write(scratch.path("property/address.json"), address).unwrap();
    let [packed, linked] = both(&scratch);
    assert!(packed == linked, "{}\n{}", packed.0, linked.0);
}

fn receipt() -> (Scratch, Vec<u8>, &'static str) {
    // Python tarfile pads this 9,216-byte JSON string to two 10 KiB records.
    // The 10,752 bytes after the file are all zero. Kubo supplied the CID.
    let encoded = "H4sIAAAAAAACE+3NQQqCUBiF0X8p4gLi9TD3I+FABxZq0PJ71CScJ0jnTD64kzv31364r6dxuU3xI6lom+bdYtOcv7bPfk65vUSVYgePZe3mch//qX4CAAAAAAAAAAAHVQcAAAAAAAAAAAAAh/ICHQib+gBQAAA=";
    let archive = cid::multibase::Base::Base64Pad.decode(encoded).unwrap();
    let cid = "bafkreieq2w6f526yxbl4pi2l2e5ibcw6auzhe5dsmdwk7iwvxfvzg736wy";
    let scratch = Scratch::new();
    scratch.lexicon_source_document();
    let property = scratch.path("property");
    std::fs::create_dir(&property).unwrap();
    let doc = json!({"name":"receipt","scope":"individual","content_type":"application/json","content_encoding":"tar.gz","content":{"/":"./payload.tar.gz"}});
    std::fs::write(property.join("payload.tar.gz"), &archive).unwrap();
    std::fs::write(property.join("doc.json"), doc.to_string()).unwrap();
    std::fs::write(property.join("request.json"), r#"{"url":"https://example.org","method":"GET"}"#).unwrap();
    std::fs::write(property.join("link.json"), r#"{"from":{"/":"./request.json"},"to":{"/":"./doc.json"}}"#).unwrap();
    std::fs::write(
        property.join("county.json"),
        r#"{"label":"County","relationships":{"source_http_request_has_source_document":[{"/":"./link.json"}]}}"#,
    )
    .unwrap();

    (scratch, archive, cid)
}

#[test]
fn accepts_tar_record_padding_when_validating_and_decoding() {
    let (scratch, _, _) = receipt();
    let hashed = hash(&scratch, &[]);
    assert_eq!(hashed.code, 0, "{}", hashed.stderr);
    let checked = scratch.run(&["validate", "out/county.car", "--output-csv", "errors.csv"]);
    assert_eq!(checked.code, 0, "{}", scratch.text("errors.csv"));
    let exported = scratch.run(&["export-tables", "out/county.car", "--output", "tables", "--decode-source-documents"]);
    assert_eq!(exported.code, 0, "{}", exported.stderr);
    assert_eq!(tables(&scratch.path("tables"))["source_document"].1[0]["content"], format!("\"{}\"", "x".repeat(9214)));
}

#[test]
fn packs_the_document_and_keeps_its_archive_in_both_outputs() {
    let (scratch, archive, cid) = receipt();
    for (mode, packed) in [(&["--json"][..], 1), (&["--json", "--linked"][..], 0)] {
        let ran = hash(&scratch, mode);
        assert_eq!(ran.code, 0, "{} {}", ran.stdout, ran.stderr);
        assert_eq!(ran.json()["packed"], packed);
        let group = scratch.rows("out/hash.csv")[0][2].clone();
        let zipped = entries(&scratch.path("out/hashed.zip"));
        assert_eq!(zipped[&format!("{group}/{cid}.tar.gz")], archive);
        let (_, blocks) = support::read_car(&scratch.path("out/county.car"));
        let root = &blocks[&group];
        let relation = &root["relationships"]["source_http_request_has_source_document"][0];
        let doc = if packed == 1 {
            &root["entities"][relation["to"].as_str().unwrap()]
        } else {
            &blocks[blocks[relation["/"].as_str().unwrap()]["to"]["/"].as_str().unwrap()]
        };
        assert_eq!(doc["content"], json!({"/":cid}));
        let car = std::fs::read(scratch.path("out/county.car")).unwrap();
        assert!(car.windows(archive.len()).any(|bytes| bytes == archive));
        let mut cmd = vec!["hash", "out/hashed.zip", "--output-car", "again.car", "--output-zip", "again.zip"];
        cmd.extend(mode);
        let reopened = scratch.run(&cmd);
        assert_eq!(reopened.code, 0, "{} {}", reopened.stdout, reopened.stderr);
        assert!(std::fs::read(scratch.path("again.car")).unwrap() == car, "re-hashing {mode:?} dropped linked blocks");
    }
}

#[test]
fn stores_a_shared_source_archive_once_per_shard() {
    let (scratch, archive, _) = receipt();
    let property = scratch.path("property");
    let county = scratch.path("county");
    std::fs::create_dir(&county).unwrap();
    for name in ["first.zip", "second.zip"] {
        zip_dir(&property, &county.join(name));
    }
    let run = scratch.run(&["--json", "hash", "county", "--output-car", "county.car"]);
    assert_eq!(run.code, 0, "{} {}", run.stdout, run.stderr);
    assert_eq!(run.json()["properties"], 2);
    let car = std::fs::read(scratch.path("county.car")).unwrap();
    assert_eq!(car.windows(archive.len()).filter(|b| *b == archive).count(), 1);
}

#[test]
fn rejects_a_document_without_its_source_archive() {
    let (scratch, _, _) = receipt();
    std::fs::remove_file(scratch.path("property/payload.tar.gz")).unwrap();
    let run = hash(&scratch, &[]);
    assert_eq!(run.code, 1, "{}", run.stdout);
    assert!(run.stderr.contains("payload.tar.gz"), "{}", run.stderr);

    let mut doc: Value = serde_json::from_str(&scratch.text("property/doc.json")).unwrap();
    doc.as_object_mut().unwrap().remove("content");
    std::fs::write(scratch.path("property/doc.json"), doc.to_string()).unwrap();
    let run = hash(&scratch, &[]);
    assert_eq!(run.code, 1, "{}", run.stdout);
    assert!(run.stderr.contains("content"), "{}", run.stderr);
}
