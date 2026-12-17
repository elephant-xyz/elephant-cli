//! The county scripts bundled into the binary, which `--county` runs.
//!
//! They come from one commit of elephant-xyz/county-scripts, which keeps every `prepare` workflow and
//! `transform` handler under `counties/<county>/<source>/`: one folder per county and per source, named from
//! the source's URL, whose `source.json` says which data groups it serves and which script each uses.
//! `scripts/vendor-county-scripts.py` builds that commit and copies its index to
//! `assets/county-scripts/lock.json` (repository, commit, and per county its facts and sources) and each
//! script to `assets/county-scripts/<sha256>.js`; build.rs embeds them, so `--county <slug> --data-group
//! <label>` stands in for `--prepare-zip` or `--transform-zip`. Each file is checked against its sha256
//! before it runs.
//!
//! A prepare workflow can carry default `params`: one Texas script serves five counties and needs to be
//! told which, and its document types. The CLI passes them, under the caller's `--params`.
//!
//! A county can have several sources for one data group (a county's permits come from many cities and
//! agencies, each laid out differently). Each lists the URL prefixes of what it serves (`match`), and the
//! transform whose prefix the input's `captures.json` `sourceUrl` starts with runs: `prepare` writes that
//! URL, so nothing names the source on the command line. A county has one prepare source per data group.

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
    /// The repository and commit the scripts come from.
    origin: (String, String),
    /// The source folder (`<host>[_<path>]`) and its `source.json` entry.
    source: (String, Value),
    /// The script's entry: `path` in the repository, `sha256`, `params`.
    script: Value,
    /// With several sources for the data group: the input's sourceUrl that picked this one.
    picked: Option<String>,
    /// The script's `handler.js`.
    bytes: &'static [u8],
}

fn lock() -> Result<Value, Fail> {
    Ok(serde_json::from_str(LOCK).map_err(|error| format!("the bundled lock.json is not JSON: {error}"))?)
}

fn sha(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|byte| format!("{byte:02x}")).collect()
}

/// A county's sources that have a `command` script for `group`, with that script.
fn sources<'a>(county: &'a Value, command: &str, group: &str) -> Vec<(&'a String, &'a Value, &'a Value)> {
    let all = county["sources"].as_object().into_iter().flatten();
    all.filter_map(|(name, source)| source["groups"][group].get(command).map(|script| (name, source, script))).collect()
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

/// Of a data group's several sources, the one whose URL prefixes the input's `sourceUrl` starts with.
fn pick<'a>(
    county: &str,
    group: &str,
    found: &[(&'a String, &'a Value, &'a Value)],
    url: Option<&str>,
) -> Result<(&'a String, &'a Value, &'a Value), Fail> {
    let prefixes = |source: &Value| -> Vec<String> {
        source["match"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect()
    };
    let listed: Vec<String> = found.iter().map(|(name, source, _)| format!("{name} ({})", prefixes(source).join(", "))).collect();
    let Some(url) = url else {
        return Err(format!(
            "captures.json has no sourceUrl: {county} {group} has one script per source and picks it by the URL the input was fetched from; sources: {}",
            listed.join("; ")
        )
        .into());
    };
    let fits: Vec<_> =
        found.iter().filter(|(_, source, _)| prefixes(source).iter().any(|pattern| matches(pattern, url))).collect();
    match fits.as_slice() {
        [one] => Ok(**one),
        [] => Err(format!("no {county} {group} source matches {url}; sources: {}", listed.join("; ")).into()),
        many => {
            let names: Vec<&str> = many.iter().map(|(name, _, _)| name.as_str()).collect();
            Err(format!(
                "{url} matches more than one {county} {group} source ({}); county-scripts must give each URL to one",
                names.join(", ")
            )
            .into())
        }
    }
}

/// The `command` (prepare or transform) script for `county` and `group`, checked against its sha256. `url`
/// is the input's `captures.json` `sourceUrl`, which picks among a data group's several sources.
pub fn find(county: &str, command: &str, group: &str, url: Option<&str>) -> Result<Found, Fail> {
    let lock = lock()?;
    let counties = lock["counties"].as_object().ok_or("the bundled lock.json lists no counties")?;
    let Some(entry) = counties.get(county) else {
        let known: Vec<&str> = counties.keys().map(String::as_str).collect();
        return Err(format!("unknown county \"{county}\"; the bundled ones are: {}", known.join(", ")).into());
    };
    let found = sources(entry, command, group);
    let (name, source, script, picked) = match found.as_slice() {
        [] => {
            let mut has: Vec<&str> = entry["sources"]
                .as_object()
                .into_iter()
                .flatten()
                .flat_map(|(_, source)| source["groups"].as_object().into_iter().flatten())
                .filter(|(_, commands)| commands.get(command).is_some())
                .map(|(group, _)| group.as_str())
                .collect();
            has.sort_unstable();
            has.dedup();
            let has = match has.is_empty() {
                true => "none".to_string(),
                false => has.join(", "),
            };
            return Err(format!("{county} has no {command} script for data group \"{group}\"; it has: {has}").into());
        }
        [(name, source, script)] => (*name, *source, *script, None),
        _ => {
            let (name, source, script) = pick(county, group, &found, url)?;
            (name, source, script, url.map(str::to_string))
        }
    };
    let sha256 = script["sha256"].as_str().unwrap_or_default();
    let file = format!("{sha256}.js");
    let bytes = FILES
        .iter()
        .find(|(bundled, _)| *bundled == file)
        .map(|(_, bytes)| *bytes)
        .ok_or_else(|| format!("{file} is not bundled; run scripts/vendor-county-scripts.py and rebuild"))?;
    if sha(bytes) != sha256 {
        return Err(format!("the bundled {file} does not match its sha256 in lock.json; rebuild the CLI").into());
    }
    let text = |key: &str| lock[key].as_str().unwrap_or_default().to_string();
    Ok(Found {
        county: county.to_string(),
        group: group.to_string(),
        command: command.to_string(),
        fips: entry["fips"].as_str().unwrap_or_default().to_string(),
        origin: (text("repository"), text("commit")),
        source: (name.clone(), source.clone()),
        script: script.clone(),
        picked,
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
            "source": self.source.0,
            "source_url": self.source.1["url"],
            "repository": self.origin.0,
            "commit": self.origin.1,
            "path": self.script["path"],
            "sha256": self.script["sha256"],
        });
        if let Some(url) = &self.picked {
            described["matched_url"] = json!(url);
        }
        described
    }

    /// One line for a command's text report.
    pub fn line(&self) -> String {
        let commit = &self.origin.1;
        format!(
            "  Script:         {} {} {} ({} {} {})\n",
            self.county,
            self.group,
            self.source.0,
            self.origin.0,
            self.script["path"].as_str().unwrap_or_default(),
            &commit[..commit.len().min(7)]
        )
    }

    /// The workflow parameters this county's script needs, which the caller's `--params` override.
    pub fn params(&self) -> Value {
        match &self.script["params"] {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_bundled_county_command_data_group_and_source_matches_its_sha256() {
        let lock = lock().unwrap();
        for (county, entry) in lock["counties"].as_object().unwrap() {
            for (name, source) in entry["sources"].as_object().unwrap() {
                for (group, commands) in source["groups"].as_object().unwrap() {
                    for command in commands.as_object().unwrap().keys() {
                        let url = source["match"][0].as_str().map(|url| url.replace("*.", "x."));
                        let found = find(county, command, group, url.as_deref())
                            .unwrap_or_else(|error| panic!("{county} {name} {command} {group}: {error}"));
                        assert_eq!(&found.source.0, name);
                    }
                }
            }
        }
    }

    #[test]
    fn picks_the_source_whose_prefix_the_input_url_starts_with() {
        let county = json!({"sources": {
            "a.example.gov": {"match": ["https://a.example.gov/"], "groups": {"Property Improvement": {"transform": {"path": "a"}}}},
            "b.example.gov_permits": {"match": ["https://b.example.gov/permits/", "https://*.cloud.example/b/"], "groups": {"Property Improvement": {"transform": {"path": "b"}}}},
        }});
        let found = sources(&county, "transform", "Property Improvement");
        let picked = |url: Option<&str>| pick("x-tx", "Property Improvement", &found, url).map(|(name, _, _)| name.clone());
        assert_eq!(picked(Some("https://b.example.gov/permits/1.csv")).unwrap(), "b.example.gov_permits");
        assert_eq!(picked(Some("https://city.cloud.example/b/2")).unwrap(), "b.example.gov_permits");
        assert_eq!(picked(Some("https://a.example.gov/x")).unwrap(), "a.example.gov");
        let none = picked(Some("https://c.example.gov/")).unwrap_err().to_string();
        assert!(
            none.contains("no x-tx Property Improvement source matches https://c.example.gov/")
                && none.contains("a.example.gov ("),
            "{none}"
        );
        assert!(picked(None).unwrap_err().to_string().contains("captures.json has no sourceUrl"));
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
