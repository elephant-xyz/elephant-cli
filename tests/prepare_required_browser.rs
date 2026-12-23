//! Manifest sources with `browser: {required: true, engine: camoucat}`: the CLI launches Camoucat itself.

mod support;

use serde_json::json;
use support::{write_file, Ran, Scratch};

fn county(dir: &Scratch, browser: &str) {
    let base = "conf/states/AZ/Pinal";
    write_file(
        &dir.0,
        &format!("{base}/manifest.yaml"),
        &format!(
            "\
version: 1
sources:
  reports: {{mode: list, host: reports.example.org{browser}}}
  assessor: {{mode: direct, host: assessor.example.org}}
datasets:
  permits: {{sources: [reports]}}
  parcels: {{sources: [assessor]}}
transforms:
  permit: {{dataset: permits}}
  property: {{dataset: parcels}}
publications:
  Permit: [permit]
  County: [property]
"
        ),
    );
    for path in ["sources/assessor/prepare", "sources/reports/prepare", "transforms/permit", "transforms/property"] {
        write_file(&dir.0, &format!("{base}/{path}/handler.js"), "export async function fetch() {}\n");
    }
}

fn plan(dir: &Scratch) -> Ran {
    let conf = dir.path("conf");
    let args =
        ["--json", "prepare", "--plan", "--state", "AZ", "--county", "Pinal", "--data-group", "Permit", "--data-group", "County"];
    dir.run_with(&args, &[("ELEPHANT_CLI_CONFIGURATIONS", conf.to_str().unwrap())])
}

#[test]
fn plan_carries_the_required_browser_only_on_the_source_that_declares_it() {
    let dir = Scratch::new();
    county(&dir, ", browser: {required: true, engine: camoucat}");
    let ran = plan(&dir);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert_eq!(
        ran.json()["sources"],
        json!({
            "assessor": {"mode": "direct", "host": "assessor.example.org"},
            "reports": {
                "mode": "list",
                "host": "reports.example.org",
                "browser": {"required": true, "engine": "camoucat"}
            }
        })
    );
}

#[test]
fn rejects_every_other_browser_declaration() {
    for (browser, reason) in [
        ("", "must be a mapping"),
        ("camoucat", "must be a mapping"),
        ("{}", "missing \"required\""),
        ("{required: true}", "missing \"engine\""),
        ("{engine: camoucat}", "missing \"required\""),
        ("{required: false, engine: camoucat}", "required must be true"),
        ("{required: \"true\", engine: camoucat}", "required must be true"),
        ("{required: true, engine: chrome}", "unsupported engine \"chrome\"; expected camoucat"),
        ("{required: true, engine: Camoucat}", "unsupported engine \"Camoucat\""),
        ("{required: true, engine: camoucat, pythonPath: /opt/python}", "unknown field \"pythonPath\""),
        ("{required: true, engine: camoucat, proxy: x}", "unknown field \"proxy\""),
    ] {
        let dir = Scratch::new();
        county(&dir, &format!(", browser: {browser}"));
        let ran = plan(&dir);
        assert_eq!(ran.code, 2, "{browser}: {}", ran.stdout);
        assert!(ran.stderr.contains("source \"reports\" browser"), "{browser}: {}", ran.stderr);
        assert!(ran.stderr.contains(reason), "{browser}: {}", ran.stderr);
    }
}
