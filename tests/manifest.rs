//! County manifest v1 reader, validation, handler lookup, caching, and exact revision pinning.

mod support;

use elephant_cli::manifest::{Manifest, SourceMode};
use elephant_cli::scripts::{HandlerKind, Name, Origin, Remote, Store};
use support::http::{ok, serve, status, Reply, Request};
use support::{mock_github, tar_gz_from_dir, write_file, FIRST, REPO, SECOND};

const MINIMAL_MANIFEST: &str = "\
version: 1
sources:
  assessor: {mode: direct, host: assessor.example.org}
datasets:
  parcels: {sources: [assessor]}
transforms:
  property: {dataset: parcels}
publications:
  County: [property]
";

#[test]
fn loads_local_county_manifest_and_looks_up_sources_and_transforms() {
    let root = support::fixtures().join("manifest-configurations");
    let store = Store::from_local(&root, None).expect("local manifest configurations should load");
    assert_eq!(store.origin(), &Origin::Local { root: root.clone() });
    assert_eq!(store.origin().commit(), None, "local checkout must not claim a false revision");

    let loaded = store.manifest("az", "pinal").expect("AZ/Pinal manifest should load");
    assert_eq!(loaded.state, "AZ");
    assert_eq!(loaded.county, "Pinal");
    assert_eq!(loaded.path, "states/AZ/Pinal/manifest.yaml");
    assert_eq!(loaded.sha256.len(), 64);
    assert_eq!(loaded.origin.commit(), None);
    assert_eq!(loaded.manifest.version, 1);
    assert_eq!(loaded.manifest.sources["assessor"].mode, SourceMode::Direct);
    assert_eq!(loaded.manifest.sources["assessor"].host, "assessor.example.org");
    assert_eq!(loaded.manifest.datasets["parcels"].sources, vec!["assessor"]);
    assert_eq!(loaded.manifest.datasets["parcels"].assemble, None);
    assert_eq!(loaded.manifest.transforms["property"].dataset, "parcels");
    assert_eq!(loaded.manifest.publications["County"], vec!["property"]);
    assert_eq!(loaded.manifest.publications["Tax"], vec!["taxes"]);
    assert!(loaded.manifest.publication_identities.is_empty());

    let source = store.source("AZ", "Pinal", "assessor").expect("assessor source handler should load");
    assert_eq!(source.path, "states/AZ/Pinal/sources/assessor/prepare/handler.js");
    assert_eq!(
        source.kind,
        HandlerKind::Source {
            id: "assessor".into(),
            mode: SourceMode::Direct,
            host: "assessor.example.org".into(),
            browser: None
        }
    );
    assert!(std::str::from_utf8(&source.bytes).unwrap().contains("export async function fetch"));

    let property = store.transform("AZ", "Pinal", "property").expect("property transform should load");
    assert_eq!(property.path, "states/AZ/Pinal/transforms/property/handler.js");
    assert_eq!(
        property.kind,
        HandlerKind::Transform { id: "property".into(), dataset: "parcels".into(), publication: "County".into() }
    );
    assert!(std::str::from_utf8(&property.bytes).unwrap().contains("County"));

    let taxes = store.transform("az", "PINAL", "taxes").expect("taxes transform should load");
    assert_eq!(taxes.path, "states/AZ/Pinal/transforms/taxes/handler.js");
    assert_eq!(taxes.kind, HandlerKind::Transform { id: "taxes".into(), dataset: "parcels".into(), publication: "Tax".into() });
}

#[test]
fn resolves_assemblers_spaced_names_and_packs_handler_zip() {
    let root = support::fixtures().join("manifest-configurations");
    let store = Store::from_local(&root, None).expect("local manifest configurations should load");

    let loaded = store.manifest("ca", "San Diego").expect("CA/San Diego manifest should load");
    assert_eq!(loaded.state, "CA");
    assert_eq!(loaded.county, "San_Diego");
    assert_eq!(loaded.manifest.sources["roll_bulk"].mode, SourceMode::Bulk);
    assert_eq!(
        loaded.manifest.publication("property_improvement"),
        Some(("Property Improvement", ["improvement_a".to_string(), "improvement_b".to_string()].as_slice()))
    );
    assert_eq!(
        loaded.manifest.publication("Property Improvement"),
        Some(("Property Improvement", ["improvement_a".to_string(), "improvement_b".to_string()].as_slice()))
    );

    let by_permit = store
        .dataset_assembler("CA", "San Diego", "permits_merged")
        .expect("dataset assembler lookup should succeed")
        .expect("permits_merged should have an assembler");
    assert_eq!(by_permit.path, "states/CA/San_Diego/assemblers/by_permit/handler.js");
    assert_eq!(by_permit.kind, HandlerKind::Assembler { id: "by_permit".into() });
    assert_eq!(by_permit.origin.commit(), None);

    let single_bulk = store
        .dataset_assembler("CA", "San_Diego", "roll_split")
        .expect("single-source bulk assembler lookup should succeed")
        .expect("roll_split should have split_roll assembler");
    assert_eq!(single_bulk.kind, HandlerKind::Assembler { id: "split_roll".into() });

    let passthrough =
        store.dataset_assembler("CA", "San_Diego", "permits_direct").expect("passthrough dataset should return None");
    assert!(passthrough.is_none());

    let improvement = store.transform("ca", "san diego", "improvement_a").expect("improvement_a should load");
    assert_eq!(
        improvement.kind,
        HandlerKind::Transform {
            id: "improvement_a".into(),
            dataset: "permits_merged".into(),
            publication: "Property Improvement".into(),
        }
    );
}

fn minimal_county(scratch: &support::Scratch, yaml: &str) -> std::path::PathBuf {
    let root = scratch.path("conf");
    write_file(&root, "states/AZ/Pinal/manifest.yaml", yaml);
    write_file(&root, "states/AZ/Pinal/sources/assessor/prepare/handler.js", "export async function fetch() {}\n");
    write_file(&root, "states/AZ/Pinal/transforms/property/handler.js", "export async function handler() {}\n");
    write_file(&root, "states/AZ/Pinal/transforms/taxes/handler.js", "export async function handler() {}\n");
    root
}

#[test]
fn rejects_malformed_manifests_unknown_dependencies_and_ambiguous_bindings() {
    let cases: &[(&str, &str, &str)] = &[
        ("empty", "   \n# comment only\n", "empty"),
        ("malformed yaml", "version: [1, 2\n", "invalid YAML"),
        (
            "multi document",
            "---\nversion: 1\n---\nversion: 1\n",
            "single YAML document",
        ),
        (
            "anchors and aliases",
            "version: 1\nsources:\n  assessor: &src {mode: direct, host: assessor.example.org}\ndatasets:\n  parcels: {sources: [assessor]}\ntransforms:\n  property: {dataset: parcels}\npublications:\n  County: [property]\n",
            "anchors",
        ),
        (
            "duplicate yaml key",
            "version: 1\nsources:\n  assessor: {mode: direct, host: assessor.example.org}\n  assessor: {mode: list, host: other.example.org}\ndatasets:\n  parcels: {sources: [assessor]}\ntransforms:\n  property: {dataset: parcels}\npublications:\n  County: [property]\n",
            "duplicate key",
        ),
        (
            "unsupported version",
            "version: 2\nsources:\n  assessor: {mode: direct, host: assessor.example.org}\ndatasets:\n  parcels: {sources: [assessor]}\ntransforms:\n  property: {dataset: parcels}\npublications:\n  County: [property]\n",
            "unsupported manifest version 2",
        ),
        (
            "string version",
            "version: \"1\"\nsources:\n  assessor: {mode: direct, host: assessor.example.org}\ndatasets:\n  parcels: {sources: [assessor]}\ntransforms:\n  property: {dataset: parcels}\npublications:\n  County: [property]\n",
            "integer",
        ),
        (
            "unknown top-level field",
            "version: 1\nextra: true\nsources:\n  assessor: {mode: direct, host: assessor.example.org}\ndatasets:\n  parcels: {sources: [assessor]}\ntransforms:\n  property: {dataset: parcels}\npublications:\n  County: [property]\n",
            "unknown field \"extra\"",
        ),
        (
            "invalid source id uppercase",
            "version: 1\nsources:\n  Assessor: {mode: direct, host: assessor.example.org}\ndatasets:\n  parcels: {sources: [Assessor]}\ntransforms:\n  property: {dataset: parcels}\npublications:\n  County: [property]\n",
            "invalid source id",
        ),
        (
            "invalid source id path traversal",
            "version: 1\nsources:\n  \"../evil\": {mode: direct, host: assessor.example.org}\ndatasets:\n  parcels: {sources: [\"../evil\"]}\ntransforms:\n  property: {dataset: parcels}\npublications:\n  County: [property]\n",
            "invalid source id",
        ),
        (
            "invalid source mode",
            "version: 1\nsources:\n  assessor: {mode: stream, host: assessor.example.org}\ndatasets:\n  parcels: {sources: [assessor]}\ntransforms:\n  property: {dataset: parcels}\npublications:\n  County: [property]\n",
            "unsupported mode",
        ),
        (
            "host is bare id not hostname",
            "version: 1\nsources:\n  assessor: {mode: direct, host: assessor}\ndatasets:\n  parcels: {sources: [assessor]}\ntransforms:\n  property: {dataset: parcels}\npublications:\n  County: [property]\n",
            "invalid hostname",
        ),
        (
            "host is url not hostname",
            "version: 1\nsources:\n  assessor: {mode: direct, host: \"https://assessor.example.org\"}\ndatasets:\n  parcels: {sources: [assessor]}\ntransforms:\n  property: {dataset: parcels}\npublications:\n  County: [property]\n",
            "invalid hostname",
        ),
        (
            "unknown source in dataset",
            "version: 1\nsources:\n  assessor: {mode: direct, host: assessor.example.org}\ndatasets:\n  parcels: {sources: [missing_src]}\ntransforms:\n  property: {dataset: parcels}\npublications:\n  County: [property]\n",
            "unknown source \"missing_src\"",
        ),
        (
            "duplicate source in dataset",
            "version: 1\nsources:\n  assessor: {mode: direct, host: assessor.example.org}\ndatasets:\n  parcels: {sources: [assessor, assessor], assemble: merge}\ntransforms:\n  property: {dataset: parcels}\npublications:\n  County: [property]\n",
            "duplicate source \"assessor\"",
        ),
        (
            "multi-source dataset requires assemble",
            "version: 1\nsources:\n  a: {mode: list, host: a.example.org}\n  b: {mode: list, host: b.example.org}\ndatasets:\n  parcels: {sources: [a, b]}\ntransforms:\n  property: {dataset: parcels}\npublications:\n  County: [property]\n",
            "requires an assemble handler",
        ),
        (
            "boolean assemble rejected",
            "version: 1\nsources:\n  assessor: {mode: direct, host: assessor.example.org}\ndatasets:\n  parcels: {sources: [assessor], assemble: false}\ntransforms:\n  property: {dataset: parcels}\npublications:\n  County: [property]\n",
            "string",
        ),
        (
            "unknown dataset in transform",
            "version: 1\nsources:\n  assessor: {mode: direct, host: assessor.example.org}\ndatasets:\n  parcels: {sources: [assessor]}\ntransforms:\n  property: {dataset: nope}\npublications:\n  County: [property]\n",
            "unknown dataset \"nope\"",
        ),
        (
            "unknown transform in publication",
            "version: 1\nsources:\n  assessor: {mode: direct, host: assessor.example.org}\ndatasets:\n  parcels: {sources: [assessor]}\ntransforms:\n  property: {dataset: parcels}\npublications:\n  County: [property, ghost]\n",
            "unknown transform \"ghost\"",
        ),
        (
            "duplicate transform in publication",
            "version: 1\nsources:\n  assessor: {mode: direct, host: assessor.example.org}\ndatasets:\n  parcels: {sources: [assessor]}\ntransforms:\n  property: {dataset: parcels}\npublications:\n  County: [property, property]\n",
            "duplicate transform \"property\"",
        ),
        (
            "transform in two publications",
            "version: 1\nsources:\n  assessor: {mode: direct, host: assessor.example.org}\ndatasets:\n  parcels: {sources: [assessor]}\ntransforms:\n  property: {dataset: parcels}\npublications:\n  County: [property]\n  Tax: [property]\n",
            "multiple publications",
        ),
        (
            "unbound transform",
            "version: 1\nsources:\n  assessor: {mode: direct, host: assessor.example.org}\ndatasets:\n  parcels: {sources: [assessor]}\ntransforms:\n  property: {dataset: parcels}\n  taxes: {dataset: parcels}\npublications:\n  County: [property]\n",
            "not bound to any publication",
        ),
        (
            "colliding publication names",
            "version: 1\nsources:\n  assessor: {mode: direct, host: assessor.example.org}\ndatasets:\n  parcels: {sources: [assessor]}\ntransforms:\n  property: {dataset: parcels}\n  taxes: {dataset: parcels}\npublications:\n  Sales History: [property]\n  sales history: [taxes]\n",
            "ambiguous publication",
        ),
    ];

    for (label, yaml, expected) in cases {
        let scratch = support::Scratch::new();
        let root = minimal_county(&scratch, yaml);
        let store = Store::from_local(&root, None).expect("tree read should succeed");
        let error = store.manifest("AZ", "Pinal").expect_err(&format!("case '{label}' must fail validation")).to_string();
        assert!(error.contains(expected), "case '{label}' error '{error}' did not contain '{expected}'");
    }
}

#[test]
fn enforces_publication_group_schema() {
    let overlong = format!("\"{}\":", "A".repeat(65));
    for (label, replacement) in [
        ("underscore in declaration key", "Sales_History:"),
        ("reserved Seed", "Seed:"),
        ("reserved seed lowercase", "seed:"),
        ("reserved SEED uppercase", "SEED:"),
        ("punctuation", "County!:"),
        ("hyphen", "Tax-Roll:"),
        ("repeated spaces", "\"Bad  Group\":"),
        ("leading space", "\" County\":"),
        ("trailing space", "\"County \":"),
        ("leading digit", "1County:"),
        ("overlong 65 chars", overlong.as_str()),
        ("trailing newline", "\"County\\n\":"),
    ] {
        let yaml = MINIMAL_MANIFEST.replace("County:", replacement);
        let error = Manifest::parse(&yaml).expect_err(&format!("publication group case '{label}' must fail")).to_string();
        assert!(error.contains("invalid publication data group"), "case '{label}' gave unexpected error: {error}");
    }

    // Valid schema boundary group names remain accepted
    let max_group = "A".repeat(64);
    for group in [max_group.as_str(), "Tax 2024", "Seed Data", "Sales History"] {
        let yaml = MINIMAL_MANIFEST.replace("County:", &format!("{group}:"));
        let parsed = Manifest::parse(&yaml).unwrap_or_else(|error| panic!("valid group '{group}' must parse: {error}"));
        assert!(parsed.publications.contains_key(group));
    }
}

#[test]
fn enforces_lowercase_fqdn_hostname_schema_and_length_bounds() {
    let label_64 = format!("{}.org", "a".repeat(64));
    let tld_64 = format!("a.{}", "b".repeat(64));
    let host_254 = format!("{}.{}.{}.{}.org", "a".repeat(63), "b".repeat(63), "c".repeat(63), "d".repeat(58));
    assert_eq!(host_254.len(), 254);

    for (label, host) in [
        ("mixed-case host", "Assessor.example.org"),
        ("uppercase TLD", "assessor.example.ORG"),
        ("alphanumeric TLD", "example.a7"),
        ("hyphenated TLD", "example.a-b"),
        ("numeric IP", "127.0.0.1"),
        ("single-char TLD / too short", "a.b"),
        ("leading dot", ".example.org"),
        ("trailing dot", "example.org."),
        ("empty label", "a..example.org"),
        ("leading hyphen label", "-a.example.org"),
        ("trailing hyphen label", "a-.example.org"),
        ("underscore in host", "my_host.example.org"),
        ("port suffix", "\"assessor.example.org:443\""),
        ("path suffix", "\"assessor.example.org/search\""),
        ("trailing newline", "\"assessor.example.org\\n\""),
        ("label exceeds 63 chars", label_64.as_str()),
        ("TLD exceeds 63 chars", tld_64.as_str()),
        ("host exceeds 253 chars", host_254.as_str()),
    ] {
        let yaml = MINIMAL_MANIFEST.replace("assessor.example.org", host);
        let error = Manifest::parse(&yaml).expect_err(&format!("hostname case '{label}' must fail")).to_string();
        assert!(error.contains("invalid hostname"), "case '{label}' gave unexpected error: {error}");
    }

    // Valid schema boundary hostnames remain accepted
    let label_63 = format!("{}.org", "a".repeat(63));
    let tld_63 = format!("a.{}", "b".repeat(63));
    let host_253 = format!("{}.{}.{}.{}.org", "a".repeat(63), "b".repeat(63), "c".repeat(63), "d".repeat(57));
    assert_eq!(host_253.len(), 253);

    for host in
        ["a.bc", "123.example.org", "services1.arcgis.com", "a-1.b-2.gov", label_63.as_str(), tld_63.as_str(), host_253.as_str()]
    {
        let yaml = MINIMAL_MANIFEST.replace("assessor.example.org", host);
        let parsed = Manifest::parse(&yaml).unwrap_or_else(|error| panic!("valid hostname '{host}' must parse: {error}"));
        assert_eq!(parsed.sources["assessor"].host, host);
    }
}

#[test]
fn rejects_unreferenced_sources_and_datasets_without_extra_restrictions_on_valid_ids() {
    let unreferenced_source =
        MINIMAL_MANIFEST.replace("datasets:", "  backup_assessor: {mode: direct, host: backup.example.org}\ndatasets:");
    let err = Manifest::parse(&unreferenced_source).unwrap_err().to_string();
    assert!(err.contains("backup_assessor") && err.contains("not referenced by any dataset"), "{err}");

    let unreferenced_dataset = MINIMAL_MANIFEST.replace("transforms:", "  unused_parcels: {sources: [assessor]}\ntransforms:");
    let err = Manifest::parse(&unreferenced_dataset).unwrap_err().to_string();
    assert!(err.contains("unused_parcels") && err.contains("not referenced by any transform"), "{err}");

    // Valid YAML 1.2 plain IDs (`on`, `yes`) and 64-char logical IDs remain accepted
    let id_64 = format!("a{}", "b".repeat(63));
    for id in ["on", "yes", id_64.as_str()] {
        let yaml = MINIMAL_MANIFEST.replace("assessor:", &format!("{id}:")).replace("[assessor]", &format!("[{id}]"));
        let parsed = Manifest::parse(&yaml).unwrap_or_else(|error| panic!("valid logical id '{id}' must parse: {error}"));
        assert!(parsed.sources.contains_key(id));
    }
}

#[test]
fn rejects_missing_or_empty_handlers_path_traversal_and_stray_assemblers() {
    let valid_yaml = "\
version: 1
sources:
  assessor: {mode: direct, host: assessor.example.org}
datasets:
  parcels: {sources: [assessor], assemble: by_parcel}
transforms:
  property: {dataset: parcels}
publications:
  County: [property]
";

    // Missing assembler handler file
    let scratch = support::Scratch::new();
    let root = minimal_county(&scratch, valid_yaml);
    let store = Store::from_local(&root, None).unwrap();
    let error = store.manifest("AZ", "Pinal").unwrap_err().to_string();
    assert!(error.contains("assemblers/by_parcel/handler.js"), "{error}");

    // Whitespace-only placeholder handler file is rejected
    write_file(&root, "states/AZ/Pinal/assemblers/by_parcel/handler.js", "   \n\t\n");
    let store = Store::from_local(&root, None).unwrap();
    let error = store.manifest("AZ", "Pinal").unwrap_err().to_string();
    assert!(error.contains("assemblers/by_parcel/handler.js"), "{error}");

    // Valid assembler + stray unreferenced assembler on disk cannot be looked up
    write_file(&root, "states/AZ/Pinal/assemblers/by_parcel/handler.js", "export async function assemble() {}\n");
    write_file(&root, "states/AZ/Pinal/assemblers/orphan/handler.js", "export async function assemble() {}\n");
    let store = Store::from_local(&root, None).unwrap();
    assert!(store.manifest("AZ", "Pinal").is_ok());
    let orphan_err = store.dataset_assembler("AZ", "Pinal", "orphan").unwrap_err().to_string();
    assert!(orphan_err.contains("has no dataset \"orphan\""), "{orphan_err}");

    // Path traversal arguments cannot match any walked manifest or validated id
    assert!(store.manifest("../AZ", "Pinal").unwrap_err().to_string().contains("has no manifest.yaml"));
    assert!(store.manifest("AZ", "..").unwrap_err().to_string().contains("has no manifest.yaml"));
    assert!(store.source("AZ", "Pinal", "../assessor").unwrap_err().to_string().contains("has no source"));
    assert!(store.transform("AZ", "Pinal", "../property").unwrap_err().to_string().contains("has no transform"));
    assert!(store.dataset_assembler("AZ", "Pinal", "../parcels").unwrap_err().to_string().contains("has no dataset"));

    // Symlink inside states/ is skipped (never followed or loaded), without breaking unrelated counties
    #[cfg(unix)]
    {
        let scratch = support::Scratch::new();
        let root = minimal_county(&scratch, valid_yaml);
        let outside = scratch.path("outside.js");
        std::fs::write(&outside, "export async function assemble() {}\n").unwrap();
        let link_dir = root.join("states/AZ/Pinal/assemblers/by_parcel");
        std::fs::create_dir_all(&link_dir).unwrap();
        std::os::unix::fs::symlink(&outside, link_dir.join("handler.js")).unwrap();
        let store = Store::from_local(&root, None).expect("stray symlink must not abort reading unrelated counties");
        let error = store.manifest("AZ", "Pinal").unwrap_err().to_string();
        assert!(error.contains("missing or empty handler states/AZ/Pinal/assemblers/by_parcel/handler.js"), "{error}");
    }
}

#[test]
fn reads_only_the_named_county() {
    let scratch = support::Scratch::new();
    let root = minimal_county(&scratch, MINIMAL_MANIFEST);
    write_file(&root, "states/AZ/Pima/manifest.yaml", MINIMAL_MANIFEST);
    write_file(&root, "states/FL/Santa_Rosa/Tax/tax.example.org/transform/handler.js", "export function handler() {}\n");
    let missing = |store: &Store| store.manifest("AZ", "Pima").unwrap_err().to_string();

    let all = missing(&Store::from_local(&root, None).unwrap());
    assert!(all.contains("missing or empty handler states/AZ/Pima/"), "{all}");
    let one = Store::from_local(&root, Some(("az", "PINAL"))).unwrap();
    assert!(one.manifest("AZ", "Pinal").is_ok());
    assert!(missing(&one).contains("has no manifest.yaml for AZ/Pima"), "another county was read");

    let name = Name { state: "FL", county: "santa rosa", group: "tax", source: "tax.example.org" };
    let legacy = Store::from_local(&root, Some((name.state, name.county))).unwrap();
    assert!(legacy.find(&name, "transform").is_ok());

    // An error still names the counties that are there.
    let unknown = Name { county: "Nowhere", ..name };
    let error = Store::from_local(&root, Some(("FL", "Nowhere"))).unwrap().find(&unknown, "transform").err().unwrap().to_string();
    assert!(error.contains("has no county \"Nowhere\" in FL; it has: Santa_Rosa"), "{error}");
    let only_manifest = Name { state: "AZ", county: "Pinal", ..name };
    let error = one.find(&only_manifest, "transform").err().unwrap().to_string();
    assert!(error.contains("has no state \"AZ\"; it has: FL"), "{error}");
}

#[cfg(unix)]
#[test]
fn rejects_symlinked_states_root_and_enforces_handler_path_boundaries() {
    let scratch = support::Scratch::new();
    let root = minimal_county(&scratch, MINIMAL_MANIFEST);

    // Symlinked states/ root pointing to a valid states/ tree must be rejected and never traversed
    let alt_root = scratch.path("alt-root");
    std::fs::create_dir_all(&alt_root).unwrap();
    std::os::unix::fs::symlink(root.join("states"), alt_root.join("states")).unwrap();
    let error = Store::from_local(&alt_root, None).expect_err("symlinked states/ root must be rejected").to_string();
    assert!(error.contains("symlink"), "{error}");

    // Dangling symlinked states/ root must also be rejected as a symlink
    let dangling_root = scratch.path("dangling-root");
    std::fs::create_dir_all(&dangling_root).unwrap();
    std::os::unix::fs::symlink(scratch.path("does-not-exist"), dangling_root.join("states")).unwrap();
    let error = Store::from_local(&dangling_root, None).expect_err("dangling states/ symlink must be rejected").to_string();
    assert!(error.contains("symlink"), "{error}");

    // Symlinked state and county directories are never followed, while real counties remain readable
    std::os::unix::fs::symlink(root.join("states/AZ"), root.join("states/NV")).unwrap();
    std::os::unix::fs::symlink(root.join("states/AZ/Pinal"), root.join("states/AZ/Linked_County")).unwrap();
    let store = Store::from_local(&root, None).unwrap();
    assert!(store.manifest("AZ", "Pinal").is_ok());
    assert!(store.manifest("NV", "Pinal").unwrap_err().to_string().contains("has no manifest.yaml"));
    assert!(store.manifest("AZ", "Linked_County").unwrap_err().to_string().contains("has no manifest.yaml"));

    // Symlinked manifest.yaml (pointing outside or to a sibling county) is never read
    let sibling_manifest = scratch.path("sibling-manifest.yaml");
    std::fs::write(&sibling_manifest, MINIMAL_MANIFEST).unwrap();
    let manifest_link = root.join("states/AZ/Pinal/manifest.yaml");
    std::fs::remove_file(&manifest_link).unwrap();
    std::os::unix::fs::symlink(&sibling_manifest, &manifest_link).unwrap();
    let store = Store::from_local(&root, None).unwrap();
    assert!(store.manifest("AZ", "Pinal").unwrap_err().to_string().contains("has no manifest.yaml"));
    std::fs::remove_file(&manifest_link).unwrap();
    std::fs::write(&manifest_link, MINIMAL_MANIFEST).unwrap();

    // Symlinked transforms/ directory is never followed
    let outside_transforms = scratch.path("outside-transforms");
    write_file(&outside_transforms, "property/handler.js", "export async function handler() {}\n");
    let transforms_dir = root.join("states/AZ/Pinal/transforms");
    std::fs::remove_dir_all(&transforms_dir).unwrap();
    std::os::unix::fs::symlink(&outside_transforms, &transforms_dir).unwrap();
    let store = Store::from_local(&root, None).unwrap();
    assert!(store.manifest("AZ", "Pinal").unwrap_err().to_string().contains("transforms/property/handler.js"));
}

fn remote_opts(cache: std::path::PathBuf, url: &str, reference: Option<&str>, offline: bool) -> Remote {
    Remote {
        cache,
        reference: reference.map(str::to_string),
        offline,
        api_url: url.to_string(),
        archive_url: url.to_string(),
        token: None,
    }
}

#[test]
fn downloads_manifests_once_and_handles_old_cache_online_and_offline() {
    let scratch = support::Scratch::new();
    let server = mock_github(FIRST, support::fixtures().join("manifest-configurations"));
    let cache = scratch.path("cache");
    let store =
        Store::from_remote(&remote_opts(cache.clone(), &server.url, None, false), None).expect("initial download should work");
    assert_eq!(store.origin().commit(), Some(FIRST));
    let pinal = store.manifest("AZ", "Pinal").expect("downloaded manifest should load");
    assert_eq!(pinal.origin.commit(), Some(FIRST));
    let by_permit = store
        .dataset_assembler("CA", "San Diego", "permits_merged")
        .expect("downloaded assembler lookup should work")
        .expect("permits_merged should have an assembler");
    assert_eq!(by_permit.origin.commit(), Some(FIRST));

    // Second load hits v2 cache without downloading again
    let _again =
        Store::from_remote(&remote_opts(cache.clone(), &server.url, None, false), None).expect("cached load should work");
    let downloads = || server.requests().iter().filter(|req| req.path.contains("/tar.gz/")).count();
    assert_eq!(downloads(), 1, "v2 cache must not re-download");

    // Old cache (handlers-only, .complete only, no manifest.yaml, no v2 cache marker)
    let old_cache = scratch.path("old-cache");
    write_file(
        &old_cache,
        &format!("{FIRST}/states/FL/Osceola/County/search.property-appraiser.org/prepare/handler.js"),
        "export async function list() { return []; }\n",
    );
    write_file(&old_cache, &format!("{FIRST}/.complete"), FIRST);

    // Offline against old cache: legacy lookup works, manifest lookup refuses cleanly with upgrade hint
    let offline_old = Store::from_remote(&remote_opts(old_cache.clone(), &server.url, Some(FIRST), true), None)
        .expect("offline old cache should load for legacy scripts");
    let legacy = offline_old
        .find(&Name { state: "FL", county: "Osceola", group: "County", source: "search.property-appraiser.org" }, "prepare")
        .expect("legacy script should still resolve from old cache");
    assert_eq!(legacy.describe()["commit"], serde_json::json!(FIRST));
    let old_err = offline_old.manifest("AZ", "Pinal").unwrap_err().to_string();
    assert!(old_err.contains("predates") || old_err.contains("refresh"), "{old_err}");

    // Online against old cache: detects old cache, re-downloads once, replaces atomically, loads manifest
    let before = downloads();
    let upgraded = Store::from_remote(&remote_opts(old_cache.clone(), &server.url, Some(FIRST), false), None)
        .expect("online load should upgrade old cache");
    assert_eq!(downloads(), before + 1, "old cache must trigger one refresh download");
    assert!(upgraded.manifest("AZ", "Pinal").is_ok());

    // Subsequent online load uses upgraded cache without downloading again
    let _after = Store::from_remote(&remote_opts(old_cache, &server.url, Some(FIRST), false), None).unwrap();
    assert_eq!(downloads(), before + 1, "upgraded cache must not re-download");
}

#[test]
fn legacy_selectors_stay_isolated_from_v1_manifest_folders() {
    let scratch = support::Scratch::new();
    let root = scratch.path("mixed");
    write_file(
        &root,
        "states/FL/Osceola/County/search.property-appraiser.org/prepare/handler.js",
        "export async function list() { return []; }\n",
    );
    write_file(
        &root,
        "states/FL/Osceola/manifest.yaml",
        "\
version: 1
sources:
  assessor: {mode: direct, host: search.property-appraiser.org}
datasets:
  parcels: {sources: [assessor]}
transforms:
  property: {dataset: parcels}
publications:
  County: [property]
",
    );
    write_file(
        &root,
        "states/FL/Osceola/sources/assessor/prepare/handler.js",
        "export async function fetch() { return { v1: true }; }\n",
    );
    write_file(
        &root,
        "states/FL/Osceola/transforms/property/handler.js",
        "export async function handler() { return { v1: true }; }\n",
    );
    write_file(
        &root,
        "states/AZ/Pinal/manifest.yaml",
        "\
version: 1
sources:
  assessor: {mode: direct, host: assessor.example.org}
datasets:
  parcels: {sources: [assessor]}
transforms:
  property: {dataset: parcels}
publications:
  County: [property]
",
    );
    write_file(&root, "states/AZ/Pinal/sources/assessor/prepare/handler.js", "export async function fetch() {}\n");
    write_file(&root, "states/AZ/Pinal/transforms/property/handler.js", "export async function handler() {}\n");

    let store = Store::from_local(&root, None).unwrap();

    // Legacy lookup works on Osceola's legacy script
    let legacy = store
        .find(&Name { state: "FL", county: "Osceola", group: "County", source: "search.property-appraiser.org" }, "prepare")
        .expect("legacy script must remain accessible alongside v1 manifest");
    assert_eq!(
        legacy.describe()["path"],
        serde_json::json!("states/FL/Osceola/County/search.property-appraiser.org/prepare/handler.js")
    );

    // v1 `sources/` folder must NOT be exposed as a legacy data group
    let leaked = store
        .find(&Name { state: "FL", county: "Osceola", group: "sources", source: "assessor" }, "prepare")
        .err()
        .expect("v1 sources/ folder must not match legacy selector")
        .to_string();
    assert!(leaked.contains("has no data group \"sources\""), "{leaked}");
    assert!(leaked.contains("it has: County"), "{leaked}");
    assert!(!leaked.contains("it has: County, sources"), "{leaked}");

    // Manifest-only county (AZ/Pinal) must not appear in legacy state listing
    let az_legacy = store
        .find(&Name { state: "AZ", county: "Pinal", group: "County", source: "assessor.example.org" }, "prepare")
        .err()
        .expect("manifest-only county must not match legacy selector")
        .to_string();
    assert!(az_legacy.contains("has no state \"AZ\"; it has: FL"), "{az_legacy}");

    // v1 manifest lookups work on both mixed and manifest-only counties
    assert_eq!(store.source("FL", "Osceola", "assessor").unwrap().path, "states/FL/Osceola/sources/assessor/prepare/handler.js");
    assert_eq!(
        store.transform("FL", "Osceola", "property").unwrap().kind,
        HandlerKind::Transform { id: "property".into(), dataset: "parcels".into(), publication: "County".into() }
    );
    assert_eq!(store.source("AZ", "Pinal", "assessor").unwrap().path, "states/AZ/Pinal/sources/assessor/prepare/handler.js");
}

#[test]
fn exact_pin_cannot_load_a_different_commit_even_with_old_or_newer_caches() {
    let scratch = support::Scratch::new();
    let tree = support::fixtures().join("manifest-configurations");
    let server = mock_github(FIRST, tree);
    let down = serve(|_: &Request| status(503));
    let cache = scratch.path("cache");

    // Populate cache with FIRST (v2) via main
    let first_store = Store::from_remote(&remote_opts(cache.clone(), &server.url, None, false), None).unwrap();
    assert_eq!(first_store.origin().commit(), Some(FIRST));

    // Exact pin to uncached SECOND offline must fail and never load FIRST
    let err = Store::from_remote(&remote_opts(cache.clone(), &server.url, Some(SECOND), true), None).unwrap_err().to_string();
    assert!(err.contains(SECOND), "{err}");
    assert!(err.contains("refusing to fall back"), "{err}");

    // Exact pin to uncached SECOND online when GitHub is down must fail and never load FIRST
    let err = Store::from_remote(&remote_opts(cache.clone(), &down.url, Some(SECOND), false), None).unwrap_err().to_string();
    assert!(!err.contains(FIRST), "error must not fall back to FIRST: {err}");

    // Explicit non-SHA ref never fetched before must not fall back to cached FIRST (offline or GitHub down)
    let err =
        Store::from_remote(&remote_opts(cache.clone(), &server.url, Some("release-v1"), true), None).unwrap_err().to_string();
    assert!(err.contains("release-v1") && err.contains("refusing to fall back"), "{err}");
    assert!(Store::from_remote(&remote_opts(cache.clone(), &down.url, Some("release-v1"), false), None).is_err());

    // Once that explicit branch ref is cached, offline and GitHub-down both use that exact ref's commit
    let branch_tree = support::fixtures().join("manifest-configurations");
    let branch_server = serve(move |request: &Request| -> Reply {
        if request.path == format!("/repos/{REPO}/commits/release-v1") {
            return ok(SECOND);
        }
        if request.path == format!("/{REPO}/tar.gz/{SECOND}") {
            return ok(tar_gz_from_dir(SECOND, &branch_tree));
        }
        status(404)
    });
    let resolved_branch =
        Store::from_remote(&remote_opts(cache.clone(), &branch_server.url, Some("release-v1"), false), None).unwrap();
    assert_eq!(resolved_branch.origin().commit(), Some(SECOND));
    let offline_branch = Store::from_remote(&remote_opts(cache.clone(), &down.url, Some("release-v1"), true), None).unwrap();
    assert_eq!(offline_branch.origin().commit(), Some(SECOND));
    let down_branch = Store::from_remote(&remote_opts(cache.clone(), &down.url, Some("release-v1"), false), None).unwrap();
    assert_eq!(down_branch.origin().commit(), Some(SECOND));

    // Invalid ref with path traversal is rejected before touching cache or network
    let err = Store::from_remote(&remote_opts(cache.clone(), &server.url, Some("../evil"), true), None).unwrap_err().to_string();
    assert!(err.contains("invalid ELEPHANT_CLI_CONFIGURATIONS_REF"), "{err}");

    // Uppercase hex exact pin matches lowercase cached commit offline without hitting network
    let upper_hex = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
    let lower_hex = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let hex_tree = support::fixtures().join("manifest-configurations");
    let hex_server = serve(move |request: &Request| -> Reply {
        if request.path == format!("/{REPO}/tar.gz/{lower_hex}") {
            return ok(tar_gz_from_dir(lower_hex, &hex_tree));
        }
        status(404)
    });
    let downloaded = Store::from_remote(&remote_opts(cache.clone(), &hex_server.url, Some(upper_hex), false), None).unwrap();
    assert_eq!(downloaded.origin().commit(), Some(lower_hex));
    let offline_upper = Store::from_remote(&remote_opts(cache.clone(), &down.url, Some(upper_hex), true), None).unwrap();
    assert_eq!(offline_upper.origin().commit(), Some(lower_hex));
    assert!(offline_upper.manifest("AZ", "Pinal").is_ok());

    // Old cache for pinned FIRST + v2 cache for SECOND: pinned FIRST offline cannot fall back to SECOND
    let mixed_cache = scratch.path("mixed-cache");
    let _second = Store::from_remote(&remote_opts(mixed_cache.clone(), &server.url, Some(SECOND), false), None).unwrap();
    write_file(&mixed_cache, "refs/main", SECOND);
    write_file(
        &mixed_cache,
        &format!("{FIRST}/states/FL/Osceola/County/search.property-appraiser.org/prepare/handler.js"),
        "export async function list() { return []; }\n",
    );
    write_file(&mixed_cache, &format!("{FIRST}/.complete"), FIRST);

    let pinned_old = Store::from_remote(&remote_opts(mixed_cache.clone(), &down.url, Some(FIRST), true), None).unwrap();
    assert_eq!(pinned_old.origin().commit(), Some(FIRST));
    let err = pinned_old.manifest("AZ", "Pinal").unwrap_err().to_string();
    assert!(err.contains("predates"), "{err}");

    // Online pinned to old FIRST when GitHub is down keeps legacy working on exact FIRST without loading SECOND
    let pinned_old_down = Store::from_remote(&remote_opts(mixed_cache, &down.url, Some(FIRST), false), None)
        .expect("old cache of the exact pinned commit should keep legacy scripts working when GitHub is down");
    assert_eq!(pinned_old_down.origin().commit(), Some(FIRST));
    assert!(pinned_old_down
        .find(&Name { state: "FL", county: "Osceola", group: "County", source: "search.property-appraiser.org" }, "prepare")
        .is_ok());
    let err = pinned_old_down.manifest("AZ", "Pinal").unwrap_err().to_string();
    assert!(err.contains("predates"), "{err}");
}

#[test]
fn rejects_unknown_lookup_ids_missing_manifest_and_unsafe_tar_entries() {
    let root = support::fixtures().join("manifest-configurations");
    let store = Store::from_local(&root, None).unwrap();

    let src_err = store.source("AZ", "Pinal", "unknown_src").unwrap_err().to_string();
    assert!(src_err.contains("has no source \"unknown_src\"") && src_err.contains("assessor"), "{src_err}");

    let tf_err = store.transform("AZ", "Pinal", "unknown_tf").unwrap_err().to_string();
    assert!(tf_err.contains("has no transform \"unknown_tf\"") && tf_err.contains("property"), "{tf_err}");

    let ds_err = store.dataset_assembler("AZ", "Pinal", "unknown_ds").unwrap_err().to_string();
    assert!(ds_err.contains("has no dataset \"unknown_ds\"") && ds_err.contains("parcels"), "{ds_err}");

    let missing_county = store.manifest("FL", "Osceola").unwrap_err().to_string();
    assert!(missing_county.contains("has no manifest.yaml for FL/Osceola"), "{missing_county}");

    // Archive with duplicate manifest entry is rejected rather than silently overwritten
    let scratch = support::Scratch::new();
    let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    let mut tar = tar::Builder::new(gz);
    let body = b"version: 1\n";
    for _ in 0..2 {
        let mut header = tar::Header::new_gnu();
        header.set_size(body.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        tar.append_data(&mut header, format!("cli-configurations-{FIRST}/states/AZ/Pinal/manifest.yaml"), &body[..]).unwrap();
    }
    let dup_bytes = tar.into_inner().unwrap().finish().unwrap();
    let dup_server = serve(move |request: &Request| -> Reply {
        if request.path == format!("/{REPO}/tar.gz/{FIRST}") {
            return ok(dup_bytes.clone());
        }
        status(404)
    });
    let err = Store::from_remote(&remote_opts(scratch.path("cache"), &dup_server.url, Some(FIRST), false), None)
        .unwrap_err()
        .to_string();
    assert!(err.contains("cannot unpack") || err.contains("exists"), "{err}");
}

#[test]
fn parses_optional_publication_identities_preserving_field_order() {
    assert!(Manifest::parse(MINIMAL_MANIFEST).expect("minimal manifest should parse").publication_identities.is_empty());

    let yaml = "\
version: 1
sources:
  assessor: {mode: direct, host: assessor.example.org}
datasets:
  parcels: {sources: [assessor]}
transforms:
  property: {dataset: parcels}
  sales: {dataset: parcels}
  taxes: {dataset: parcels}
publications:
  County: [property]
  Sales History: [sales]
  Tax: [taxes]
publication_identities:
  County: [parcel_identifier]
  Sales History: [sale_date, parcel_identifier, Instrument_Number, instrument_number]
";
    let parsed = Manifest::parse(yaml).expect("manifest with publication_identities should parse");
    assert_eq!(parsed.publication_identities.len(), 2);
    assert_eq!(parsed.publication_identities["County"], vec!["parcel_identifier"]);
    assert_eq!(
        parsed.publication_identities["Sales History"],
        vec!["sale_date", "parcel_identifier", "Instrument_Number", "instrument_number"]
    );
    assert!(!parsed.publication_identities.contains_key("Tax"));
}

#[test]
fn validates_publication_identities_keys_types_field_names_and_duplicates() {
    let base = "\
version: 1
sources:
  assessor: {mode: direct, host: assessor.example.org}
datasets:
  parcels: {sources: [assessor]}
transforms:
  property: {dataset: parcels}
  sales: {dataset: parcels}
publications:
  County: [property]
  Sales History: [sales]
";
    let field_129 = format!("publication_identities:\n  County: [{}]\n", "a".repeat(129));
    let cases: &[(&str, &str, &str)] = &[
        ("empty explicit map", "publication_identities: {}\n", "must not be empty"),
        ("null map", "publication_identities: null\n", "must be a mapping"),
        ("empty scalar map", "publication_identities:\n", "must be a mapping"),
        ("list instead of map", "publication_identities: [parcel_identifier]\n", "must be a mapping"),
        ("scalar instead of map", "publication_identities: parcel_identifier\n", "must be a mapping"),
        ("unknown group", "publication_identities:\n  Tax: [parcel_identifier]\n", "unknown publication \"Tax\""),
        ("reserved Seed group", "publication_identities:\n  Seed: [parcel_identifier]\n", "unknown publication \"Seed\""),
        (
            "wrong case for declared group",
            "publication_identities:\n  county: [parcel_identifier]\n",
            "must exactly match declared publication \"County\"",
        ),
        (
            "underscore alias for spaced group",
            "publication_identities:\n  Sales_History: [parcel_identifier]\n",
            "must exactly match declared publication \"Sales History\"",
        ),
        (
            "lowercase alias for spaced group",
            "publication_identities:\n  sales history: [parcel_identifier]\n",
            "must exactly match declared publication \"Sales History\"",
        ),
        ("duplicate group key", "publication_identities:\n  County: [a]\n  County: [b]\n", "duplicate key"),
        ("numeric group key", "publication_identities:\n  123: [parcel_identifier]\n", "mapping keys must be strings"),
        ("empty field array", "publication_identities:\n  County: []\n", "at least one field"),
        ("scalar instead of array", "publication_identities:\n  County: parcel_identifier\n", "must be a list"),
        ("map instead of array", "publication_identities:\n  County: {field: parcel_identifier}\n", "must be a list"),
        ("null instead of array", "publication_identities:\n  County: null\n", "must be a list"),
        ("unquoted null item", "publication_identities:\n  County: [null]\n", "must be a string"),
        ("unquoted tilde item", "publication_identities:\n  County: [~]\n", "must be a string"),
        ("unquoted bool item", "publication_identities:\n  County: [true]\n", "must be a string"),
        ("unquoted int item", "publication_identities:\n  County: [123]\n", "must be a string"),
        ("unquoted hex int item", "publication_identities:\n  County: [0x10]\n", "must be a string"),
        ("unquoted octal int item", "publication_identities:\n  County: [0o7]\n", "must be a string"),
        ("unquoted sci float item", "publication_identities:\n  County: [1e5]\n", "must be a string"),
        ("nested list item", "publication_identities:\n  County: [[parcel_identifier]]\n", "must be a string"),
        ("nested map item", "publication_identities:\n  County: [{field: parcel_identifier}]\n", "must be a string"),
        ("empty field string", "publication_identities:\n  County: [\"\"]\n", "invalid identity field"),
        ("whitespace field", "publication_identities:\n  County: [\"parcel id\"]\n", "invalid identity field"),
        ("leading space field", "publication_identities:\n  County: [\" parcel_id\"]\n", "invalid identity field"),
        ("hyphen field", "publication_identities:\n  County: [parcel-id]\n", "invalid identity field"),
        ("dot field", "publication_identities:\n  County: [parcel.id]\n", "invalid identity field"),
        ("slash field", "publication_identities:\n  County: [\"parcel/id\"]\n", "invalid identity field"),
        ("newline field", "publication_identities:\n  County: [\"parcel_id\\n\"]\n", "invalid identity field"),
        ("non-ascii field", "publication_identities:\n  County: [\"parçel_id\"]\n", "invalid identity field"),
        ("overlong 129-char field", field_129.as_str(), "invalid identity field"),
        (
            "duplicate field",
            "publication_identities:\n  County: [parcel_identifier, tax_year, parcel_identifier]\n",
            "duplicate identity field \"parcel_identifier\"",
        ),
    ];

    for (label, suffix, expected) in cases {
        let yaml = format!("{base}{suffix}");
        let err = Manifest::parse(&yaml).expect_err(&format!("case '{label}' must fail")).to_string();
        assert!(err.contains(expected), "case '{label}' error '{err}' did not contain '{expected}'");
    }

    // Valid schema boundary field names (1-char, 128-char, digits/underscores, quoted YAML primitives, case-distinct)
    let field_128 = "A".repeat(128);
    let boundary_yaml = format!(
        "{base}publication_identities:\n  County: [a, _, \"0\", \"123\", \"true\", \"null\", {field_128}, Parcel_ID, parcel_id]\n"
    );
    let parsed = Manifest::parse(&boundary_yaml).expect("valid boundary identity fields should parse");
    assert_eq!(
        parsed.publication_identities["County"],
        vec!["a", "_", "0", "123", "true", "null", field_128.as_str(), "Parcel_ID", "parcel_id"]
    );
}

const PRIORITY_BASE: &str = "\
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
  County: [roll_county, county]
  Tax: [tax]
publication_identities:
  County: [parcel_identifier]
  Tax: [parcel_identifier]
";

#[test]
fn parses_optional_publication_priority_preferred_first_and_prunes_it_with_the_selected_groups() {
    assert!(Manifest::parse(PRIORITY_BASE).expect("priority is optional").publication_priority.is_empty());

    let yaml = format!(
        "{PRIORITY_BASE}publication_priority:\n  County:\n    - {{transform: county, hosts: [search.property-appraiser.org, epc-assets.example.com]}}\n    - {{transform: roll_county, hosts: [files.property-appraiser.org]}}\n"
    );
    let parsed = Manifest::parse(&yaml).expect("evidence hosts may differ from the source hosts");
    let listed: Vec<(&str, Vec<&str>)> = parsed.publication_priority["County"]
        .iter()
        .map(|entry| (entry.transform.as_str(), entry.hosts.iter().map(String::as_str).collect()))
        .collect();
    assert_eq!(
        listed,
        [
            ("county", vec!["search.property-appraiser.org", "epc-assets.example.com"]),
            ("roll_county", vec!["files.property-appraiser.org"]),
        ]
    );
    assert_eq!(parsed.select("manifest.yaml", &["county".into()]).unwrap().publication_priority, parsed.publication_priority);
    assert!(parsed.select("manifest.yaml", &["Tax".into()]).unwrap().publication_priority.is_empty());
}

#[test]
fn validates_publication_priority_keys_entries_transforms_and_hosts() {
    let both = |first: &str, second: &str| {
        format!("  County: [{{transform: county, hosts: {first}}}, {{transform: roll_county, hosts: {second}}}]\n")
    };
    let long_label = format!("[{}.example.org]", "a".repeat(64));
    let long_host = format!("[{}example.org]", "abcdefghi.".repeat(25));
    let cases: Vec<(&str, String, &str)> = vec![
        ("empty map", " {}\n".into(), "must not be empty"),
        ("null map", " null\n".into(), "must be a mapping"),
        ("list instead of map", " [County]\n".into(), "must be a mapping"),
        ("unknown group", "\n  Mortgage: []\n".into(), "unknown publication \"Mortgage\""),
        ("alias group", "\n  county: []\n".into(), "must exactly match declared publication \"County\""),
        ("scalar entries", "\n  County: county\n".into(), "must be a list"),
        ("empty entries", "\n  County: []\n".into(), "at least two transforms"),
        ("one entry", "\n  Tax: [{transform: tax, hosts: [a.org]}]\n".into(), "at least two transforms"),
        ("scalar entry", "\n  County: [county, roll_county]\n".into(), "must be a mapping"),
        (
            "unknown entry field",
            "\n  County: [{transform: county, hosts: [a.org], rank: 1}, {transform: roll_county, hosts: [b.org]}]\n".into(),
            "unknown field \"rank\"",
        ),
        (
            "missing hosts",
            "\n  County: [{transform: county}, {transform: roll_county, hosts: [b.org]}]\n".into(),
            "missing \"hosts\"",
        ),
        (
            "missing transform",
            "\n  County: [{hosts: [a.org]}, {transform: roll_county, hosts: [b.org]}]\n".into(),
            "missing \"transform\"",
        ),
        (
            "transform of another group",
            "\n  County: [{transform: county, hosts: [a.org]}, {transform: tax, hosts: [b.org]}]\n".into(),
            "transform \"tax\" is not in publication \"County\"",
        ),
        (
            "duplicate transform",
            "\n  County: [{transform: county, hosts: [a.org]}, {transform: county, hosts: [b.org]}]\n".into(),
            "duplicate transform \"county\"",
        ),
        ("scalar hosts", format!("\n{}", both("a.org", "[b.org]")), "must be a list"),
        ("empty hosts", format!("\n{}", both("[]", "[b.org]")), "at least one host"),
        ("numeric host", format!("\n{}", both("[1.5]", "[b.org]")), "must be a string"),
        ("same host twice in an entry", format!("\n{}", both("[a.org, a.org]", "[b.org]")), "host \"a.org\" twice"),
        ("same host in two entries", format!("\n{}", both("[a.org]", "[b.org, a.org]")), "host \"a.org\" twice"),
        ("wildcard host", format!("\n{}", both("[\"*.a.org\"]", "[b.org]")), "invalid hostname"),
        ("uppercase host", format!("\n{}", both("[A.org]", "[b.org]")), "invalid hostname"),
        ("single label", format!("\n{}", both("[localhost]", "[b.org]")), "invalid hostname"),
        ("host with port", format!("\n{}", both("[\"a.org:443\"]", "[b.org]")), "invalid hostname"),
        ("trailing dot", format!("\n{}", both("[a.org.]", "[b.org]")), "invalid hostname"),
        ("leading hyphen", format!("\n{}", both("[-a.example.org]", "[b.org]")), "invalid hostname"),
        ("non-ascii host", format!("\n{}", both("[façade.org]", "[b.org]")), "invalid hostname"),
        ("64-char label", format!("\n{}", both(&long_label, "[b.org]")), "invalid hostname"),
        ("overlong host", format!("\n{}", both(&long_host, "[b.org]")), "invalid hostname"),
    ];
    for (label, priority, expected) in &cases {
        let yaml = format!("{PRIORITY_BASE}publication_priority:{priority}");
        let err = Manifest::parse(&yaml).expect_err(&format!("case '{label}' must fail")).to_string();
        assert!(err.contains(expected), "case '{label}' error '{err}' did not contain '{expected}'");
    }

    // Every published transform must be ranked, and a priority needs an identity to compare records by.
    let three = PRIORITY_BASE
        .replace("  tax: {dataset: parcels}\n", "  tax: {dataset: parcels}\n  extra: {dataset: parcels}\n")
        .replace("[roll_county, county]", "[roll_county, county, extra]");
    let ranked = format!("publication_priority:\n{}", both("[a.org]", "[b.org]"));
    let err = Manifest::parse(&format!("{three}{ranked}")).expect_err("unranked transform").to_string();
    assert!(err.contains("does not rank transform \"extra\""), "{err}");
    let bare = PRIORITY_BASE.replace("  County: [parcel_identifier]\n", "");
    let err = Manifest::parse(&format!("{bare}{ranked}")).expect_err("no identity").to_string();
    assert!(err.contains("requires publication_identities for \"County\""), "{err}");
}
