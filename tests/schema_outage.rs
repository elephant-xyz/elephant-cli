//! A schema or a linked block that no gateway serves says nothing about the input: the command
//! could not run (exit 2), and the same input gets its verdict once the gateway is back.

mod support;

use serde_json::{json, Value};
use support::gateway::Gateway;
use support::{fixtures, link, node, Ran, Scratch};

/// The Property Management data group schema.
const GROUP: &str = "bafkreigqszh64fy5ra7lrkjytsaefr5iauv36fta2vkscniom4echf2v4y";

fn manifest() -> Vec<u8> {
    std::fs::read(fixtures().join("lexicon/manifest.json")).unwrap()
}

fn schema(cid: &str) -> Value {
    serde_json::from_slice(&std::fs::read(fixtures().join(format!("lexicon/{cid}.json"))).unwrap()).unwrap()
}

/// The group schema, the relationship schema it names, and the class schema that one names.
fn nested() -> [String; 3] {
    let relation = &schema(GROUP)["properties"]["relationships"]["properties"]["property_has_property_management"]["cid"];
    let relation = relation.as_str().unwrap().to_string();
    let class = schema(&relation)["properties"]["to"]["cid"].as_str().unwrap().to_string();
    [GROUP.to_string(), relation, class]
}

fn cold(gateway: &Gateway, scratch: &Scratch, input: &str) -> Ran {
    scratch.run_with(&["--json", "validate", input, "--output-csv", "errors.csv"], &gateway.env())
}

/// The command could not run, for want of `cid`; it gave no verdict and wrote no findings.
fn unavailable(ran: &Ran, cid: &str) {
    let report = ran.json();
    assert_eq!(ran.code, 2, "{report}");
    assert_eq!(report["error_kind"], "dependency_unavailable", "{report}");
    let error = report["error"].as_str().unwrap();
    assert!(error.contains(&format!("Failed to fetch from any IPFS gateway: {cid}")), "{error}");
    assert!(report.get("valid").is_none(), "{report}");
}

#[test]
fn a_missing_schema_at_any_depth_is_no_verdict_and_a_retry_gets_one() {
    for cid in nested() {
        let scratch = Scratch::new();
        scratch.copy("validate/clean", "clean");
        scratch.copy("validate/bad-value", "bad");
        let gateway = Gateway::new(manifest(), vec![]);
        gateway.fail(&cid);
        for input in ["clean", "bad"] {
            unavailable(&cold(&gateway, &scratch, input), &cid);
            assert!(!scratch.path("errors.csv").exists());
        }
        gateway.recover();
        let ran = cold(&gateway, &scratch, "clean");
        assert_eq!((ran.code, &ran.json()["valid"]), (0, &json!(true)), "{}", ran.stderr);
        let ran = cold(&gateway, &scratch, "bad");
        assert_eq!((ran.code, &ran.json()["error_count"]), (1, &json!(1)), "{}", ran.stderr);
        assert!(ran.json().get("error_kind").is_none());
    }
}

#[test]
fn a_linked_block_no_gateway_serves_is_no_verdict() {
    let scratch = Scratch::new();
    scratch.copy("validate/clean", "clean");
    let company = node(&serde_json::from_str(&scratch.text("clean/company.json")).unwrap());
    std::fs::remove_file(scratch.path("clean/company.json")).unwrap();
    let relation = json!({ "from": { "/": "./property.json" }, "to": link(&company.cid) });
    std::fs::write(scratch.path("clean/relationship_property_has_company.json"), relation.to_string()).unwrap();
    let cid = company.cid.to_string();
    let gateway = Gateway::new(manifest(), vec![company]);
    gateway.fail(&cid);
    unavailable(&cold(&gateway, &scratch, "clean"), &cid);
    gateway.recover();
    let ran = cold(&gateway, &scratch, "clean");
    assert_eq!(ran.code, 0, "{}{}", ran.stdout, ran.stderr);
}

#[test]
fn a_batch_and_a_county_car_stop_without_a_verdict() {
    let scratch = Scratch::new();
    scratch.lexicon();
    scratch.copy("validate/clean", "clean");
    scratch.copy("validate/batch", "batch");
    let ran = scratch.run(&["hash", "clean", "--output-car", "county.car"]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    for (input, code) in [("batch", 1), ("county.car", 0)] {
        let gateway = Gateway::new(manifest(), vec![]);
        for cid in nested() {
            let _ = std::fs::remove_dir_all(scratch.path("schemas"));
            gateway.fail(&cid);
            unavailable(&cold(&gateway, &scratch, input), &cid);
        }
        gateway.recover();
        let ran = cold(&gateway, &scratch, input);
        assert_eq!((ran.code, ran.json()["valid"] == true), (code, code == 0), "{}", ran.stderr);
    }
}

#[test]
fn concurrent_cold_validations_fail_without_a_verdict_and_pass_on_retry() {
    let scratch = Scratch::new();
    scratch.copy("validate/clean", "clean");
    let gateway = Gateway::new(manifest(), vec![]);
    let [_, relation, _] = nested();
    let five = || -> Vec<Ran> {
        std::thread::scope(|scope| {
            let runs: Vec<_> = (0..5)
                .map(|at| {
                    let (scratch, gateway) = (&scratch, &gateway);
                    scope.spawn(move || {
                        let csv = format!("errors-{at}.csv");
                        scratch.run_with(&["--json", "validate", "clean", "--output-csv", &csv], &gateway.env())
                    })
                })
                .collect();
            runs.into_iter().map(|run| run.join().unwrap()).collect()
        })
    };
    gateway.fail(&relation);
    five().iter().for_each(|ran| unavailable(ran, &relation));
    gateway.recover();
    five().iter().for_each(|ran| assert_eq!((ran.code, &ran.json()["valid"]), (0, &json!(true)), "{}", ran.stderr));
}

/// Bytes that hash to their CID but are no data group schema: retrying cannot help.
#[test]
fn a_schema_that_is_served_but_unusable_is_still_a_finding() {
    for (body, message) in [("not json", "Processing error: schema "), ("{}", "is not a valid data group schema")] {
        let scratch = Scratch::new();
        scratch.copy("validate/clean", "clean");
        let block = support::text(body);
        let mut listed: Value = serde_json::from_slice(&manifest()).unwrap();
        listed["Property_Management"]["ipfsCid"] = json!(block.cid.to_string());
        let gateway = Gateway::new(listed.to_string().into_bytes(), vec![block]);
        let ran = cold(&gateway, &scratch, "clean");
        assert_eq!((ran.code, &ran.json()["valid"]), (1, &json!(false)), "{}", ran.stderr);
        assert!(ran.json().get("error_kind").is_none());
        assert!(scratch.rows("errors.csv")[0][4].contains(message), "{}", scratch.text("errors.csv"));
    }
}

#[test]
fn a_manifest_outage_and_an_unusable_input_differ_by_kind() {
    let scratch = Scratch::new();
    scratch.copy("validate/clean", "clean");
    std::fs::create_dir(scratch.path("empty")).unwrap();
    support::pack("transform/seed/input", &scratch.path("seed.zip"));
    let gateway = Gateway::new(b"{}".to_vec(), vec![]);
    let ran = scratch.run_with(&["--json", "transform", "--input-zip", "seed.zip"], &gateway.env());
    assert_eq!((ran.code, &ran.json()["error_kind"]), (2, &json!("dependency_unavailable")), "{}", ran.stdout);
    let ran = cold(&gateway, &scratch, "clean");
    assert_eq!((ran.code, &ran.json()["error_kind"]), (2, &json!("dependency_unavailable")), "{}", ran.stdout);
    let ran = cold(&gateway, &scratch, "empty");
    assert_eq!(ran.code, 2);
    assert!(ran.json()["error"].is_string() && ran.json().get("error_kind").is_none(), "{}", ran.stdout);
}
