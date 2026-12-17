//! The county scripts bundled into the binary, which `--state --county --data-group --source` run.
//!
//! They are one commit of elephant-xyz/cli-configurations, which keeps every script at
//! `states/<STATE>/<County>/<Data_group>/<source host>/<step>/handler.js`: `prepare` (list and fetch, with
//! optional `params.json` defaults) and `transform`. `scripts/vendor-county-scripts.py` copies that tree to
//! `assets/county-scripts/` with a `lock.json` naming the repository, the commit and each file's sha256;
//! build.rs embeds them. Each step names its script with the four flags, one per folder, so the CLI picks
//! nothing itself; each file is checked against its sha256 before it runs.
//!
//! County and data group folders use `_` for spaces (`San_Diego`, `Property_Improvement`); the flags match
//! either spelling and any case. A prepare script's `params.json` is passed under the caller's `--params`.

use crate::Fail;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::Path;

include!(concat!(env!("OUT_DIR"), "/county_scripts.rs"));

/// The four flags that name a bundled script, one per folder of its path.
pub struct Name<'a> {
    pub state: &'a str,
    pub county: &'a str,
    pub group: &'a str,
    pub source: &'a str,
}

/// The script bundled for one state, county, data group, source and step.
pub struct Found {
    /// The folders as bundled: state, county, data group, source.
    folders: [String; 4],
    step: String,
    /// The repository and commit the scripts come from.
    origin: (String, String),
    path: String,
    sha256: String,
    params: Value,
    /// The script's `handler.js`.
    bytes: &'static [u8],
}

fn lock() -> Result<Value, Fail> {
    Ok(serde_json::from_str(LOCK).map_err(|error| format!("the bundled lock.json is not JSON: {error}"))?)
}

fn sha(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|byte| format!("{byte:02x}")).collect()
}

/// A flag and a folder name agree: any case, `_` or space.
fn same(flag: &str, folder: &str) -> bool {
    flag.trim().replace(' ', "_").eq_ignore_ascii_case(folder)
}

/// The `step` (prepare or transform) script that `name` names, checked against its sha256. A level that
/// names no bundled folder is refused with the folders bundled there.
pub fn find(name: &Name, step: &str) -> Result<Found, Fail> {
    let lock = lock()?;
    let files = lock["files"].as_object().ok_or("the bundled lock.json lists no files")?;
    // every bundled script's folders, as [state, county, data group, source, step]
    let scripts: Vec<Vec<&str>> = files
        .keys()
        .filter_map(|path| path.strip_prefix("states/")?.strip_suffix("/handler.js"))
        .map(|rest| rest.split('/').collect::<Vec<_>>())
        .filter(|parts| parts.len() == 5)
        .collect();
    let levels = [("state", name.state), ("county", name.county), ("data group", name.group), ("source", name.source)];
    let mut folders: Vec<String> = Vec::new();
    for (at, (label, flag)) in levels.iter().enumerate() {
        let under: Vec<&Vec<&str>> =
            scripts.iter().filter(|parts| folders.iter().zip(parts.iter()).all(|(chosen, part)| chosen == part)).collect();
        let mut known: Vec<&str> = under.iter().map(|parts| parts[at]).collect();
        known.sort_unstable();
        known.dedup();
        let Some(folder) = known.iter().find(|folder| same(flag, folder)) else {
            let place = match folders.is_empty() {
                true => String::new(),
                false => format!(" in {}", folders.join("/")),
            };
            return Err(format!("no bundled {label} \"{flag}\"{place}; bundled: {}", known.join(", ")).into());
        };
        folders.push((*folder).to_string());
    }
    let base = format!("states/{}", folders.join("/"));
    let path = format!("{base}/{step}/handler.js");
    let Some(pinned) = files.get(&path).and_then(Value::as_str) else {
        let steps: Vec<&str> =
            scripts.iter().filter(|parts| parts[..4].join("/") == folders.join("/")).map(|parts| parts[4]).collect();
        return Err(format!("{base} has no {step} script; it has: {}", steps.join(", ")).into());
    };
    let bundled = |path: &str| FILES.iter().find(|(file, _)| *file == path).map(|(_, bytes)| *bytes);
    let bytes =
        bundled(&path).ok_or_else(|| format!("{path} is not bundled; run scripts/vendor-county-scripts.py and rebuild"))?;
    if sha(bytes) != pinned {
        return Err(format!("the bundled {path} does not match its sha256 in lock.json; rebuild the CLI").into());
    }
    let defaults = format!("{base}/{step}/params.json");
    let params = match bundled(&defaults) {
        Some(bytes) => {
            if files.get(&defaults).and_then(Value::as_str) != Some(sha(bytes).as_str()) {
                return Err(format!("the bundled {defaults} does not match its sha256 in lock.json; rebuild the CLI").into());
            }
            serde_json::from_slice(bytes).map_err(|error| format!("the bundled {defaults} is not JSON: {error}"))?
        }
        None => json!({}),
    };
    let text = |key: &str| lock[key].as_str().unwrap_or_default().to_string();
    let [state, county, group, source] = [0, 1, 2, 3].map(|at| folders[at].clone());
    Ok(Found {
        folders: [state, county, group, source],
        step: step.to_string(),
        origin: (text("repository"), text("commit")),
        path,
        sha256: pinned.to_string(),
        params,
        bytes,
    })
}

impl Found {
    /// The `script` member of a command's JSON result: what ran, so a run can be repeated.
    pub fn describe(&self) -> Value {
        let [state, county, group, source] = &self.folders;
        json!({
            "state": state,
            "county": county,
            "data_group": group,
            "source": source,
            "step": self.step,
            "repository": self.origin.0,
            "commit": self.origin.1,
            "path": self.path,
            "sha256": self.sha256,
        })
    }

    /// One line for a command's text report.
    pub fn line(&self) -> String {
        let commit = &self.origin.1;
        format!("  Script:         {} ({} {})\n", self.path, self.origin.0, &commit[..commit.len().min(7)])
    }

    /// The data group's label: its folder with spaces for `_` (`Property_Improvement` is `Property Improvement`).
    pub fn group(&self) -> String {
        self.folders[2].replace('_', " ")
    }

    /// The script's default parameters (its `params.json`), which the caller's `--params` override.
    pub fn params(&self) -> Value {
        self.params.clone()
    }

    /// Write the script as the one-file ZIP (`handler.js` at its root) that `--prepare-zip` or
    /// `--transform-zip` would name, in `dir`, and return its path.
    pub fn zip(&self, dir: &Path) -> Result<std::path::PathBuf, Fail> {
        use std::io::Write;
        let path = dir.join("script.zip");
        let mut writer = zip::ZipWriter::new(std::fs::File::create(&path)?);
        writer.start_file("handler.js", zip::write::SimpleFileOptions::default())?;
        writer.write_all(self.bytes)?;
        writer.finish()?;
        Ok(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_bundled_script_matches_its_sha256() {
        let lock = lock().unwrap();
        for path in lock["files"].as_object().unwrap().keys().filter(|path| path.ends_with("/handler.js")) {
            let parts: Vec<&str> = path.trim_start_matches("states/").split('/').collect();
            let name = Name { state: parts[0], county: parts[1], group: parts[2], source: parts[3] };
            let found = find(&name, parts[4]).unwrap_or_else(|error| panic!("{path}: {error}"));
            assert_eq!(&found.path, path);
        }
    }

    #[test]
    fn matches_a_folder_in_any_case_with_spaces_or_underscores() {
        assert!(same("Property Improvement", "Property_Improvement"));
        assert!(same("san diego", "San_Diego"));
        assert!(same("tx", "TX"));
        assert!(!same("Property", "Property_Improvement"));
    }
}
