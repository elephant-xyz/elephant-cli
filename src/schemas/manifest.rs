//! The Lexicon manifest maps schema names to their type and CID.
use super::store;
use cid::Cid;
use elephant_cli::diag;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::fs;
use std::path::Path;
use std::time::{Duration, SystemTime};

const MAX_AGE: u64 = 24 * 60 * 60;
const BACKOFF: u64 = 60;

#[derive(Default, Deserialize, Serialize)]
struct Check {
    /// Hash the URL so credentials in an override stay out of the metadata.
    source: String,
    sha256: Option<String>,
    /// Unix seconds. A failed attempt must never advance last_success.
    last_attempt: u64,
    last_success: Option<u64>,
    retry_after: Option<u64>,
    etag: Option<String>,
}

fn now() -> u64 {
    SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default().as_secs()
}

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn parse(bytes: &[u8]) -> Result<Value, String> {
    let manifest: Value = serde_json::from_slice(bytes).map_err(|error| error.to_string())?;
    let entries = manifest.as_object().ok_or("expected an object of schema names")?;
    let mut groups = entries.iter().filter(|(_, entry)| entry["type"] == "dataGroup").peekable();
    if groups.peek().is_none() {
        return Err("schema manifest contains no data groups".into());
    }
    for (name, entry) in groups {
        let cid = entry["ipfsCid"].as_str().ok_or_else(|| format!("missing ipfsCid for {name}"))?;
        Cid::try_from(cid).map_err(|error| format!("invalid ipfsCid for {name}: {error}"))?;
    }
    Ok(manifest)
}

impl Check {
    fn read(dir: &Path) -> Self {
        fs::read(dir.join("manifest.meta.json")).ok().and_then(|bytes| serde_json::from_slice(&bytes).ok()).unwrap_or_default()
    }

    /// A different URL, a legacy cache or an interrupted pair of renames
    /// requires an unconditional request. Never send an ETag for other bytes.
    fn cached(&self, dir: &Path, source: &str) -> Option<Value> {
        if self.source != source || self.last_success? > now() {
            return None;
        }
        let bytes = fs::read(dir.join("manifest.json")).ok()?;
        if digest(&bytes) != self.sha256.as_deref()? {
            return None;
        }
        parse(&bytes).ok()
    }

    fn save(&self, dir: &Path) -> Result<(), String> {
        store(&dir.join("manifest.meta.json"), &serde_json::to_vec(self).map_err(|error| error.to_string())?)
    }

    fn age(&self) -> Option<u64> {
        now().checked_sub(self.last_success?).filter(|age| *age < MAX_AGE)
    }

    fn reusable(&self, refresh: u64) -> bool {
        let Some(age) = self.age() else { return false };
        let Some(retry) = self.retry_after else { return age < refresh };
        let Some(wait) = retry.checked_sub(now()).filter(|wait| (1..=BACKOFF).contains(wait)) else { return false };
        diag::writeln(&format!(
            "warning: using cached schema manifest verified {age}s ago after a failed refresh. Next check in {wait}s"
        ));
        true
    }

    /// Only a valid 200 or a conditional 304 renews the verification.
    fn refresh(&mut self, url: &str, file: Option<&Path>, cached: Option<Value>) -> Result<Value, String> {
        let response = fetch(url, cached.as_ref().and(self.etag.as_deref()));
        self.last_attempt = now();
        let manifest = match response {
            Ok(Some((bytes, tag))) => {
                let manifest = parse(&bytes)?;
                let Some(file) = file else { return Ok(manifest) };
                if let Err(error) = store(file, &bytes) {
                    diag::writeln(&format!("warning: {error}"));
                    return Ok(manifest);
                }
                self.source = digest(url.as_bytes());
                self.sha256 = Some(digest(&bytes));
                self.etag = tag;
                manifest
            }
            Ok(None) => cached.ok_or("HTTP 304 without a cached manifest")?,
            Err(error) if transient(&error) => {
                // Failure at a different URL leaves the verified copy and its retry time intact.
                let manifest = cached.ok_or_else(|| format!("{error}. No verified schema manifest for this URL"))?;
                let age = self
                    .age()
                    .ok_or_else(|| format!("{error}. The cached schema manifest was not verified in the last 24 hours"))?;
                self.retry_after = Some(self.last_attempt + BACKOFF);
                diag::writeln(&format!(
                    "warning: schema manifest refresh failed ({error}). Using cached manifest verified {age}s ago"
                ));
                return Ok(manifest);
            }
            Err(error) => return Err(error.to_string()),
        };
        self.retry_after = None;
        self.last_success = Some(self.last_attempt);
        Ok(manifest)
    }
}

fn interval(raw: Option<&str>) -> Result<u64, String> {
    let Some(value) = raw else {
        return Ok(15 * 60);
    };
    let minutes =
        value.parse::<u64>().map_err(|_| "ELEPHANT_SCHEMA_REFRESH_MINUTES must be a non-negative whole number of minutes")?;
    Ok(minutes.saturating_mul(60))
}

fn transient(error: &ureq::Error) -> bool {
    use ureq::Error::*;
    matches!(error, StatusCode(408 | 429 | 500..=599) | Timeout(_) | Io(_) | HostNotFound | ConnectionFailed)
}

type Download = (Vec<u8>, Option<String>);

/// None means the server revalidated the ETag we sent.
fn fetch(url: &str, etag: Option<&str>) -> Result<Option<Download>, ureq::Error> {
    let agent = ureq::Agent::config_builder().timeout_global(Some(Duration::from_secs(30))).build().new_agent();
    // A wildcard would verify only that a resource exists. Accept a single
    // strong or weak entity tag, including when reading cached metadata.
    let valid = |tag: &&str| {
        let quoted = tag.strip_prefix("W/").unwrap_or(tag);
        quoted
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .is_some_and(|s| s.bytes().all(|b| b.is_ascii_graphic() && b != b'"'))
    };
    let etag = etag.filter(valid);
    let mut request = agent.get(url).header("accept", "application/json");
    if let Some(tag) = etag {
        request = request.header("if-none-match", tag);
    }
    let mut response = request.call()?;
    let tag = response.headers().get("etag");
    match response.status().as_u16() {
        // A conflicting validator cannot renew the cached bytes. Retry once without a condition.
        304 if etag.is_some() && tag.is_some_and(|h| h.to_str().ok() != etag) => fetch(url, None),
        304 if etag.is_some() => Ok(None),
        200 => {
            let tag = tag.and_then(|h| h.to_str().ok()).filter(valid).map(str::to_owned);
            Ok(Some((response.body_mut().with_config().limit(64 << 20).read_to_vec()?, tag)))
        }
        status => Err(ureq::Error::StatusCode(status)),
    }
}

fn lock(dir: &Path) -> Result<fs::File, String> {
    fs::create_dir_all(dir).map_err(|error| format!("{}: {error}", dir.display()))?;
    // Lock a stable inode, never one of the files replaced by store(). Waiters
    // check freshness under the lock and see the preceding process's update.
    let path = dir.join("manifest.lock");
    let failed = |error| format!("cannot lock {}: {error}", path.display());
    let lock = fs::File::options().create(true).truncate(false).write(true).open(&path).map_err(failed)?;
    fs4::FileExt::lock(&lock).map_err(failed)?;
    Ok(lock)
}

pub(super) fn load(config: &super::SchemaConfig) -> Result<Value, String> {
    let dir = &config.dir;
    let file = dir.join("manifest.json");
    if config.offline {
        let bytes = fs::read(&file).map_err(|error| format!("--offline is set; no copy in {}: {error}", file.display()))?;
        return parse(&bytes).map_err(|error| format!("{}: {error}", file.display()));
    }

    let url = config.manifest_url.as_str();
    if !url.starts_with("http://") && !url.starts_with("https://") {
        let bytes = fs::read(url).map_err(|error| format!("{url}: {error}"))?;
        let manifest = parse(&bytes).map_err(|error| format!("{url}: {error}"))?;
        // Only identical bytes can still match a previous HTTP verification.
        if let Err(error) = store(&file, &bytes) {
            diag::writeln(&format!("warning: {error}"));
        }
        return Ok(manifest);
    }

    let source = digest(url.as_bytes());
    let refresh = interval(config.refresh_minutes.as_deref())?;
    let check = Check::read(dir);
    if let Some(manifest) = check.cached(dir, &source).filter(|_| check.reusable(refresh)) {
        return Ok(manifest);
    }

    let lock = lock(dir).inspect_err(|error| diag::writeln(&format!("warning: {error}"))).ok();
    let mut check = Check::read(dir);
    let cached = match check.cached(dir, &source) {
        Some(manifest) if check.reusable(refresh) => return Ok(manifest),
        cached => cached,
    };
    let Some(_lock) = lock else { return check.refresh(url, None, cached) };
    let result = check.refresh(url, Some(&file), cached);
    if let Err(error) = check.save(dir) {
        diag::writeln(&format!("warning: {error}"));
    }
    result
}
