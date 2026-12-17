//! The county scripts bundled into the binary, and `scripts`, which lists them.
//!
//! `assets/county-scripts/lock.json` pins, per county and command, the script for each data group:
//! `prepare` workflows (list/fetch, from elephant-xyz/county-scripts) and `transform` handlers (from
//! elephant-xyz/Counties-trasform-scripts), plus the transform handlers every county shares (Mortgage,
//! built from county-scripts). Each has a commit and sha256, and each county its facts (state, name,
//! FIPS). `scripts/vendor-county-scripts.py` copies the pinned files next to it and build.rs embeds them,
//! so `--county <slug> --data-group <label>` stands in for `--prepare-zip` or `--transform-zip`. Each file
//! is checked against its pin before it runs.
//!
//! A prepare workflow can carry default `params`: one Texas script serves five counties and needs to be
//! told which, and its document types. The CLI passes them, under the caller's `--params`.
//!
//! A data group can have several transform scripts, one per source platform (Property Improvement: a
//! county's permits come from many cities and agencies, each laid out differently). Each lists the URL
//! prefixes of the sources it reads (`match`), and the one whose prefix the input's `captures.json`
//! `sourceUrl` starts with runs: `prepare` writes that URL, so nothing names the source on the command line.

use crate::Fail;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::Path;

include!(concat!(env!("OUT_DIR"), "/county_scripts.rs"));

/// The script bundled for one county, command and data group.
pub struct Found {
    pub county: String,
    pub group: String,
    command: String,
    fips: String,
    source: Value,
    /// With several scripts for the data group: the one picked, and the input's sourceUrl it matched.
    script: Option<(String, String)>,
    /// The script's `handler.js`.
    bytes: &'static [u8],
}

fn lock() -> Result<Value, Fail> {
    Ok(serde_json::from_str(LOCK).map_err(|error| format!("the bundled lock.json is not JSON: {error}"))?)
}

fn sha(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The data groups a county has a `command` script for: its own, then those every county shares.
fn groups<'a>(lock: &'a Value, county: &'a Value, command: &str) -> Vec<(&'a String, &'a Value)> {
    let own = county[command].as_object().into_iter().flatten();
    let shared = lock["shared"][command].as_object().into_iter().flatten();
    own.chain(shared).collect()
}

/// Whether `url` starts with `pattern`, a URL prefix whose host may begin `*.` for any subdomain.
fn matches(pattern: &str, url: &str) -> bool {
    let split = |text: &str| -> Option<(String, String)> {
        let rest = text.strip_prefix("https://")?;
        let (host, path) = rest.split_once('/').map_or((rest, ""), |(host, path)| (host, path));
        Some((host.to_ascii_lowercase(), format!("/{path}")))
    };
    let (Some((want, prefix)), Some((host, path))) = (split(pattern), split(url)) else {
        return false;
    };
    let host_fits = match want.strip_prefix("*.") {
        Some(domain) => host.ends_with(&format!(".{domain}")),
        None => host == want,
    };
    host_fits && path.starts_with(&prefix)
}

/// Of a data group's several scripts, the one whose URL prefixes the input's `sourceUrl` starts with.
fn pick(county: &str, group: &str, scripts: &serde_json::Map<String, Value>, url: Option<&str>) -> Result<(String, Value), Fail> {
    let listed: Vec<String> = scripts
        .iter()
        .map(|(name, pin)| {
            let prefixes: Vec<&str> = pin["match"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
            format!("{name} ({})", prefixes.join(", "))
        })
        .collect();
    let Some(url) = url else {
        return Err(format!(
            "captures.json has no sourceUrl: {county} {group} has one script per source platform and picks it by the URL the input was fetched from; scripts: {}",
            listed.join("; ")
        )
        .into());
    };
    let fits: Vec<(&String, &Value)> = scripts
        .iter()
        .filter(|(_, pin)| {
            pin["match"].as_array().into_iter().flatten().filter_map(Value::as_str).any(|pattern| matches(pattern, url))
        })
        .collect();
    match fits.as_slice() {
        [(name, pin)] => Ok(((*name).clone(), (*pin).clone())),
        [] => Err(format!("no {county} {group} script matches {url}; scripts: {}", listed.join("; ")).into()),
        many => {
            let names: Vec<&str> = many.iter().map(|(name, _)| name.as_str()).collect();
            Err(format!(
                "{url} matches more than one {county} {group} script ({}); the lock must give each source to one",
                names.join(", ")
            )
            .into())
        }
    }
}

/// The `command` (prepare or transform) script for `county` and `group`, checked against its pin. `url` is
/// the input's `captures.json` `sourceUrl`, which picks among a data group's several transform scripts.
pub fn find(county: &str, command: &str, group: &str, url: Option<&str>) -> Result<Found, Fail> {
    let lock = lock()?;
    let counties = lock["counties"].as_object().ok_or("the bundled lock.json lists no counties")?;
    let Some(entry) = counties.get(county) else {
        let known: Vec<&str> = counties.keys().map(String::as_str).collect();
        return Err(format!("unknown county \"{county}\"; the bundled ones are: {}", known.join(", ")).into());
    };
    let (folder, source) = match (entry[command].get(group), lock["shared"][command].get(group)) {
        (Some(source), _) => (format!("{county}/{command}/{group}/"), source.clone()),
        (None, Some(source)) => (format!("shared/{command}/{group}/"), source.clone()),
        (None, None) => {
            let has: Vec<&str> = groups(&lock, entry, command).into_iter().map(|(group, _)| group.as_str()).collect();
            let has = match has.is_empty() {
                true => "none".to_string(),
                false => has.join(", "),
            };
            return Err(format!("{county} has no {command} script for data group \"{group}\"; it has: {has}").into());
        }
    };
    let (folder, source, script) = match source["scripts"].as_object() {
        Some(scripts) => {
            let (name, pin) = pick(county, group, scripts, url)?;
            (format!("{folder}{name}/"), pin, Some((name, url.unwrap_or_default().to_string())))
        }
        None => (folder, source, None),
    };
    let path = format!("{folder}handler.js");
    let bytes = FILES
        .iter()
        .find(|(name, _)| *name == path)
        .map(|(_, bytes)| *bytes)
        .ok_or_else(|| format!("{path} is not bundled; run scripts/vendor-county-scripts.py and rebuild"))?;
    if source["sha256"].as_str() != Some(sha(bytes).as_str()) {
        return Err(format!("the bundled {path} does not match its pin in lock.json; rebuild the CLI").into());
    }
    Ok(Found {
        county: county.to_string(),
        group: group.to_string(),
        command: command.to_string(),
        fips: entry["fips"].as_str().unwrap_or_default().to_string(),
        source,
        script,
        bytes,
    })
}

impl Found {
    /// The `script` member of a command's JSON result: what ran, so a run can be repeated.
    pub fn describe(&self) -> Value {
        let mut described = json!({
            "county": self.county,
            "command": self.command,
            "data_group": self.group,
            "repository": self.source["repository"],
            "commit": self.source["commit"],
            "version": self.source["version"],
            "path": self.source["path"],
            "sha256": self.source["sha256"],
        });
        if let Some((name, url)) = &self.script {
            described["script"] = json!(name);
            described["source_url"] = json!(url);
        }
        described
    }

    /// One line for a command's text report.
    pub fn line(&self) -> String {
        let commit = self.source["commit"].as_str().unwrap_or_default();
        format!(
            "  Script:         {} {}{} ({} {} {})\n",
            self.county,
            self.group,
            self.script.as_ref().map(|(name, _)| format!(" {name}")).unwrap_or_default(),
            self.source["repository"].as_str().unwrap_or_default(),
            self.source["path"].as_str().unwrap_or_default(),
            &commit[..commit.len().min(7)]
        )
    }

    /// The workflow parameters this county's script needs, which the caller's `--params` override.
    pub fn params(&self) -> Value {
        match &self.source["params"] {
            Value::Object(params) => Value::Object(params.clone()),
            _ => json!({}),
        }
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

    /// Refuse an input whose receipt names another county: its FIPS must be this county's.
    pub fn check(&self, receipt: Option<Vec<u8>>) -> Result<(), Fail> {
        let Some(bytes) = receipt else {
            return Ok(());
        };
        let parsed: Value = serde_json::from_slice(&bytes).map_err(|error| format!("receipt.json is not JSON: {error}"))?;
        let Some(fips) = parsed["fips"].as_str() else {
            return Ok(());
        };
        if fips == self.fips {
            return Ok(());
        }
        Err(format!("receipt.json is for FIPS {fips}, but {} is FIPS {}", self.county, self.fips).into())
    }
}

/// The `sourceUrl` of a prepared input's `captures.json`, if it has one.
pub fn source_url(captures: Option<Vec<u8>>) -> Option<String> {
    let parsed: Value = serde_json::from_slice(&captures?).ok()?;
    parsed["sourceUrl"].as_str().map(str::to_string)
}

/// A file of a prepared input ZIP, if it has it.
pub fn in_zip(file: &Path, name: &str) -> Result<Option<Vec<u8>>, Fail> {
    use std::io::Read;
    let opened = std::fs::File::open(file).map_err(|error| format!("cannot read {}: {error}", file.display()))?;
    let mut archive = zip::ZipArchive::new(opened).map_err(|error| format!("{} is not a ZIP file: {error}", file.display()))?;
    let Ok(mut entry) = archive.by_name(name) else {
        return Ok(None);
    };
    let mut bytes = Vec::new();
    entry.read_to_end(&mut bytes)?;
    Ok(Some(bytes))
}

/// `scripts`: every bundled county, its facts, and its script for each command and data group.
pub fn list() -> Result<(Value, String), Fail> {
    let lock = lock()?;
    let counties = lock["counties"].as_object().ok_or("the bundled lock.json lists no counties")?;
    let describe = |pin: &Value| match pin["scripts"].as_object() {
        Some(scripts) => {
            let each: serde_json::Map<String, Value> = scripts
                .iter()
                .map(|(name, pin)| {
                    let described = json!({ "repository": pin["repository"], "commit": pin["commit"], "path": pin["path"], "match": pin["match"] });
                    (name.clone(), described)
                })
                .collect();
            json!({ "scripts": each })
        }
        None => json!({ "repository": pin["repository"], "commit": pin["commit"], "path": pin["path"] }),
    };
    let listed: Vec<Value> = counties
        .iter()
        .map(|(slug, county)| {
            let mut described =
                json!({ "county": slug, "state": county["state"], "name": county["name"], "fips": county["fips"] });
            for command in ["prepare", "transform"] {
                let pins: serde_json::Map<String, Value> =
                    groups(&lock, county, command).into_iter().map(|(group, pin)| (group.clone(), describe(pin))).collect();
                described[command] = Value::Object(pins);
            }
            described
        })
        .collect();
    let text: String = listed
        .iter()
        .map(|county| {
            let named = |command: &str| -> String {
                let names: Vec<String> = county[command]
                    .as_object()
                    .into_iter()
                    .flatten()
                    .map(|(group, pin)| match pin["scripts"].as_object() {
                        Some(scripts) => format!("{group} ({})", scripts.keys().cloned().collect::<Vec<_>>().join(", ")),
                        None => group.clone(),
                    })
                    .collect();
                names.join(", ")
            };
            format!(
                "{:<18} {:<5} prepare: {:<10} transform: {}\n",
                county["county"].as_str().unwrap_or_default(),
                county["fips"].as_str().unwrap_or_default(),
                named("prepare"),
                named("transform")
            )
        })
        .collect();
    Ok((json!({ "command": "scripts", "counties": listed }), format!("Bundled county scripts\n{text}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_bundled_county_command_data_group_and_script_matches_its_pin() {
        let lock = lock().unwrap();
        for (county, entry) in lock["counties"].as_object().unwrap() {
            for command in ["prepare", "transform"] {
                for (group, pin) in groups(&lock, entry, command) {
                    let urls: Vec<Option<String>> = match pin["scripts"].as_object() {
                        Some(scripts) => scripts
                            .values()
                            .map(|script| script["match"][0].as_str().map(|url| url.replace("*.", "x.")))
                            .collect(),
                        None => vec![None],
                    };
                    for url in urls {
                        find(county, command, group, url.as_deref())
                            .unwrap_or_else(|error| panic!("{county} {command} {group}: {error}"));
                    }
                }
            }
        }
    }

    #[test]
    fn matches_a_url_by_host_and_path_prefix() {
        assert!(matches("https://aca-prod.accela.com/COSA", "https://aca-prod.accela.com/COSA/Cap/CapHome.aspx?module=Building"));
        assert!(matches(
            "https://*.smartgovcommunity.com/PermittingPublic/",
            "https://ci-converse-tx.smartgovcommunity.com/PermittingPublic/X"
        ));
        assert!(!matches(
            "https://*.smartgovcommunity.com/PermittingPublic/",
            "https://smartgovcommunity.com.evil.example/PermittingPublic/"
        ));
        assert!(!matches("https://aca-prod.accela.com/COSA", "https://aca-prod.accela.com/OTHER"));
        assert!(!matches("https://aca-prod.accela.com/COSA", "http://aca-prod.accela.com/COSA"));
    }
}
