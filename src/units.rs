//! `units` and `learn-selectors`: the source units of county pages.
//!
//! A source unit is one value a page holds, named by its canonical path:
//! XPath for HTML, JSONPath for JSON (`docs/source-units.md`). The paths come
//! from `assets/units.js` on the embedded engine, the same code county scripts
//! get as `require('units')`, so what a page holds and what a script maps can
//! be compared path for path.
//!
//! - `units` lists every unit of one page, and with a selector set marks each
//!   kept or stripped.
//! - `learn-selectors` reads sample pages of one county and writes the selector
//!   set: the parts (path and value) that appear identically on at least the
//!   threshold share of them.

use crate::js;
use crate::Fail;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

/// What a page held: its kind and its units, each `{ path, value, kept }`.
pub struct Page {
    pub kind: String,
    pub units: Vec<Value>,
}

/// What `learn-selectors` learned.
pub struct Learned {
    pub kind: String,
    pub samples: usize,
    pub threshold: f64,
    pub parts: usize,
}

fn read(file: &Path) -> Result<String, Fail> {
    let bytes = std::fs::read(file).map_err(|error| format!("cannot read {}: {error}", file.display()))?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// The units of one page, marked kept unless a selector set strips them.
pub fn page(file: &Path, selectors: Option<&Path>) -> Result<Page, Fail> {
    let text = read(file)?;
    let parts = match selectors {
        None => json!([]),
        Some(set) => {
            let set: Value =
                serde_json::from_str(&read(set)?).map_err(|error| format!("{} is not a selector set: {error}", set.display()))?;
            set.get("parts").filter(|parts| parts.is_array()).cloned().ok_or("the selector set has no `parts` list")?
        }
    };
    let found = js::units("strip", &json!([text, parts])).map_err(|error| format!("{}: {error}", file.display()))?;
    let kind = found["kind"].as_str().unwrap_or_default().to_string();
    let units = found["units"].as_array().cloned().unwrap_or_default();
    Ok(Page { kind, units })
}

/// The sample pages: the files given, and the `.html`, `.htm` and `.json` files directly inside the directories given, by name.
fn samples(inputs: &[PathBuf]) -> Result<Vec<PathBuf>, Fail> {
    let mut files = Vec::new();
    for input in inputs {
        if input.is_file() {
            files.push(input.clone());
            continue;
        }
        let mut inside: Vec<PathBuf> = std::fs::read_dir(input)
            .map_err(|error| format!("cannot read {}: {error}", input.display()))?
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                let page =
                    path.extension().is_some_and(|ext| ["html", "htm", "json"].iter().any(|kind| ext.eq_ignore_ascii_case(kind)));
                page && path.is_file()
            })
            .collect();
        inside.sort();
        files.extend(inside);
    }
    Ok(files)
}

/// Learn the selector set of a county from its sample pages and write it to `output`.
pub fn learn(inputs: &[PathBuf], threshold: Option<f64>, output: &Path) -> Result<Learned, Fail> {
    if let Some(given) = threshold.filter(|given| !(*given > 0.0 && *given <= 1.0)) {
        return Err(format!("--threshold {given} is not a share between 0 (exclusive) and 1").into());
    }
    let files = samples(inputs)?;
    if files.len() < 2 {
        return Err(format!("learning needs at least 2 sample pages, got {}", files.len()).into());
    }
    let texts = files.iter().map(|file| read(file)).collect::<Result<Vec<_>, _>>()?;
    let learned = js::units("learn", &json!([texts, threshold]))?;
    let set = json!({
        "kind": learned["kind"],
        "samples": learned["samples"],
        "threshold": learned["threshold"],
        "parts": learned["parts"],
    });
    if let Some(parent) = output.parent().filter(|parent| !parent.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    let text = serde_json::to_string_pretty(&set)? + "\n";
    std::fs::write(output, text).map_err(|error| format!("cannot write {}: {error}", output.display()))?;
    Ok(Learned {
        kind: learned["kind"].as_str().unwrap_or_default().to_string(),
        samples: files.len(),
        threshold: learned["threshold"].as_f64().unwrap_or_default(),
        parts: learned["parts"].as_array().map_or(0, Vec::len),
    })
}
