//! The county scripts built into the binary, which `--state --county --data-group --source` run.
//!
//! They come from elephant-xyz/cli-configurations, which keeps every script at
//! `states/<STATE>/<County>/<Data_group>/<source host>/<step>/handler.js`: `prepare` (list and fetch) and
//! `transform`. build.rs fetches the commit `cli-configurations.commit`
//! names and embeds the scripts; nothing is copied into this repository. Each step names its script with
//! the four flags, one per folder, so the CLI picks nothing itself.
//!
//! County and data group folders use `_` for spaces (`San_Diego`, `Property_Improvement`); the flags match
//! either spelling and any case.
//!
//! `ELEPHANT_CLI_CONFIGURATIONS`, set to a local checkout of cli-configurations, replaces the built-in scripts
//! with that checkout's when the CLI runs, so a script can be tried before it is merged and built in.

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

/// The script built in for one state, county, data group, source and step.
pub struct Found {
    /// The folders as bundled: state, county, data group, source.
    folders: [String; 4],
    step: String,
    /// The repository and commit the scripts come from.
    origin: (String, String),
    path: String,
    sha256: String,
    /// The script's `handler.js`.
    bytes: Vec<u8>,
}

fn sha(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|byte| format!("{byte:02x}")).collect()
}

/// A flag and a folder name agree: any case, `_` or space.
fn same(flag: &str, folder: &str) -> bool {
    flag.trim().replace(' ', "_").eq_ignore_ascii_case(folder)
}

/// Scripts by their path in the repository (`states/.../handler.js`).
type Files = Vec<(String, Vec<u8>)>;

/// Every non-empty `handler.js` under `dir`'s `states/`, by its path from `dir`.
fn local(root: &Path, dir: &Path) -> Result<Files, Fail> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).map_err(|error| format!("cannot read {}: {error}", dir.display()))? {
        let path = entry?.path();
        if path.is_dir() {
            found.extend(local(root, &path)?);
            continue;
        }
        let bytes = std::fs::read(&path)?;
        if path.file_name().is_some_and(|name| name == "handler.js") && !bytes.iter().all(u8::is_ascii_whitespace) {
            let relative = path.strip_prefix(root).unwrap_or(&path).to_string_lossy().replace('\\', "/");
            found.push((relative, bytes));
        }
    }
    Ok(found)
}

/// The scripts to choose from, and the repository and commit they come from: a local checkout named by
/// `ELEPHANT_CLI_CONFIGURATIONS`, or the scripts built in.
fn available() -> Result<(Files, (String, String)), Fail> {
    match std::env::var("ELEPHANT_CLI_CONFIGURATIONS") {
        Ok(dir) if !dir.is_empty() => {
            let root = Path::new(&dir);
            Ok((local(root, &root.join("states"))?, (dir.clone(), "local".to_string())))
        }
        _ => Ok((
            FILES.iter().map(|(path, bytes)| (path.to_string(), bytes.to_vec())).collect(),
            (REPOSITORY.to_string(), COMMIT.to_string()),
        )),
    }
}

/// The `step` (prepare or transform) script that `name` names. A level that names no built-in folder is
/// refused with the folders built in there.
pub fn find(name: &Name, step: &str) -> Result<Found, Fail> {
    let (files, origin) = available()?;
    // every script's folders, as [state, county, data group, source, step]
    let scripts: Vec<Vec<&str>> = files
        .iter()
        .filter_map(|(path, _)| path.strip_prefix("states/")?.strip_suffix("/handler.js"))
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
            let listed = match known.is_empty() {
                true => "none".to_string(),
                false => known.join(", "),
            };
            return Err(format!("no built-in {label} \"{flag}\"{place}; built in: {listed}").into());
        };
        folders.push((*folder).to_string());
    }
    let base = format!("states/{}", folders.join("/"));
    let path = format!("{base}/{step}/handler.js");
    let Some((_, bytes)) = files.iter().find(|(file, _)| *file == path) else {
        let steps: Vec<&str> =
            scripts.iter().filter(|parts| parts[..4].join("/") == folders.join("/")).map(|parts| parts[4]).collect();
        return Err(format!("{base} has no {step} script; it has: {}", steps.join(", ")).into());
    };
    let [state, county, group, source] = [0, 1, 2, 3].map(|at| folders[at].clone());
    Ok(Found {
        folders: [state, county, group, source],
        step: step.to_string(),
        origin,
        sha256: sha(bytes),
        path,
        bytes: bytes.clone(),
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

    /// Write the script as the one-file ZIP (`handler.js` at its root) that `--prepare-zip` or
    /// `--transform-zip` would name, in `dir`, and return its path.
    pub fn zip(&self, dir: &Path) -> Result<std::path::PathBuf, Fail> {
        use std::io::Write;
        let path = dir.join("script.zip");
        let mut writer = zip::ZipWriter::new(std::fs::File::create(&path)?);
        writer.start_file("handler.js", zip::write::SimpleFileOptions::default())?;
        writer.write_all(&self.bytes)?;
        writer.finish()?;
        Ok(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_built_in_script_is_found_by_its_folders() {
        for (path, _) in FILES.iter().filter(|(path, _)| path.ends_with("/handler.js")) {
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
