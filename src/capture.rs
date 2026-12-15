//! Host-side `source_document` encoding and staging for `--embed-captures`.
//!
//! Turns captured source files (HTML, JSON, CSV/TSV, XML, plain text) into
//! deterministic `source_document` lexicon entities (`scope: "individual"`):
//! small payloads (`<= 4096` UTF-8 bytes) stay plain UTF-8 (`identity`), while
//! larger payloads are compressed with deterministic gzip (`mtime = 0`,
//! `os = 255`, level 6) and encoded as standard base64 so packed data groups
//! stay well under the 1 MiB packed block ceiling with zero extra IPFS blocks.

use crate::canonical::stringify;
use cid::multibase::Base;
use flate2::{Compression, GzBuilder};
use serde_json::{json, Map, Value};
use std::borrow::Cow;
use std::collections::{BTreeMap, HashSet};
use std::io::Write;
use std::path::Path;

/// Raw UTF-8 byte ceiling kept uncompressed (`content_encoding: "identity"`).
pub const INLINE_GZIP_THRESHOLD: usize = 4096;
const GZIP_LEVEL: u32 = 6;
const MAX_STEM_LEN: usize = 128;

/// Infer a lexicon `source_document.content_type` enum value from the capture's
/// declared `type` and/or file path extension.
pub fn content_type(declared: Option<&str>, path: &str) -> &'static str {
    let normalize = |token: &str| match token.trim().to_ascii_lowercase().as_str() {
        "html" | "htm" | "text/html" => Some("text/html"),
        "json" | "ndjson" | "application/json" => Some("application/json"),
        "csv" | "text/csv" => Some("text/csv"),
        "tsv" | "text/tab-separated-values" => Some("text/tab-separated-values"),
        "xml" | "text/xml" | "application/xml" => Some("text/xml"),
        "txt" | "text" | "text/plain" => Some("text/plain"),
        _ => None,
    };
    if let Some(found) = declared.and_then(normalize) {
        return found;
    }
    if let Some((_, ext)) = path.rsplit_once('.') {
        if let Some(found) = normalize(ext) {
            return found;
        }
    }
    "text/plain"
}

/// Deterministic snake_case entity stem for a capture name (`source_document_<slug>`),
/// avoiding collisions with `used`.
pub fn entity_stem(capture_name: &str, used: &mut HashSet<String>) -> String {
    let mut slug = String::new();
    let mut prev_sep = true;
    for ch in capture_name.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            prev_sep = false;
        } else if !prev_sep {
            slug.push('_');
            prev_sep = true;
        }
    }
    let slug = slug.trim_matches('_');
    let slug = if slug.is_empty() { "capture" } else { slug };
    let prefix = "source_document_";
    let max_slug = MAX_STEM_LEN - prefix.len() - 12;
    let trimmed = if slug.len() > max_slug { slug[..max_slug].trim_end_matches('_') } else { slug };
    let base = format!("{prefix}{}", if trimmed.is_empty() { "capture" } else { trimmed });
    if used.insert(base.clone()) {
        return base;
    }
    for suffix in 2u32.. {
        let candidate = format!("{base}_{suffix}");
        if used.insert(candidate.clone()) {
            return candidate;
        }
    }
    unreachable!("u32 suffix space exhausted")
}

/// Deterministic gzip compression (`mtime = 0`, `os = 255`, fixed level 6) -> standard base64.
pub fn gzip_base64(bytes: &[u8]) -> Result<String, String> {
    let mut encoder = GzBuilder::new().mtime(0).operating_system(255).write(Vec::new(), Compression::new(GZIP_LEVEL));
    encoder.write_all(bytes).map_err(|error| format!("gzip compression failed: {error}"))?;
    let compressed = encoder.finish().map_err(|error| format!("gzip finish failed: {error}"))?;
    Ok(Base::Base64Pad.encode(&compressed))
}

/// Build an individual `source_document` entity JSON value from raw capture bytes.
pub fn encode_individual(name: &str, declared_type: Option<&str>, path: &str, bytes: &[u8]) -> Result<Value, String> {
    if name.trim().is_empty() {
        return Err("Capture name must not be empty".to_string());
    }
    if bytes.is_empty() {
        return Err(format!("Capture \"{name}\" is empty and cannot be embedded as a source_document"));
    }
    let text = String::from_utf8_lossy(bytes);
    let mime = content_type(declared_type, path);
    let (encoding, content) = if text.len() <= INLINE_GZIP_THRESHOLD {
        ("identity", text.into_owned())
    } else {
        ("gzip", gzip_base64(text.as_bytes())?)
    };
    Ok(json!({
        "name": name,
        "scope": "individual",
        "content_type": mime,
        "content_encoding": encoding,
        "content": content,
    }))
}

/// Build a canonical GET `source_http_request` JSON object from a full URL string.
pub fn source_request_from_url(raw_url: &str) -> Result<Value, String> {
    let parsed = url::Url::parse(raw_url).map_err(|error| format!("Invalid capture sourceUrl \"{raw_url}\": {error}"))?;
    let mut query: Map<String, Value> = Map::new();
    for (key, value) in parsed.query_pairs() {
        let values = query.entry(key.to_string()).or_insert_with(|| json!([]));
        values.as_array_mut().expect("query list").push(json!(value));
    }
    let path = parsed.path().strip_suffix('/').unwrap_or(parsed.path());
    let mut request = Map::new();
    request.insert("method".to_string(), json!("GET"));
    request.insert("url".to_string(), json!(format!("{}{path}", parsed.origin().ascii_serialization())));
    if !query.is_empty() {
        request.insert("multiValueQueryString".to_string(), Value::Object(query));
    }
    Ok(Value::Object(request))
}

/// Where staged files go: a directory (`transform`) or an in-memory map of file name to bytes (`package`,
/// which keeps a data group of tens of thousands of work records off the file system).
pub trait Store {
    fn put(&mut self, name: &str, bytes: Vec<u8>) -> std::io::Result<()>;
    fn get(&self, name: &str) -> Option<Cow<'_, [u8]>>;
}

impl Store for &Path {
    fn put(&mut self, name: &str, bytes: Vec<u8>) -> std::io::Result<()> {
        std::fs::write(self.join(name), bytes)
    }
    fn get(&self, name: &str) -> Option<Cow<'_, [u8]>> {
        std::fs::read(self.join(name)).ok().map(Cow::Owned)
    }
}

impl Store for BTreeMap<String, Vec<u8>> {
    fn put(&mut self, name: &str, bytes: Vec<u8>) -> std::io::Result<()> {
        self.insert(name.to_string(), bytes);
        Ok(())
    }
    fn get(&self, name: &str) -> Option<Cow<'_, [u8]>> {
        self.get(name).map(|bytes| Cow::Borrowed(bytes.as_slice()))
    }
}

/// Captures staged as `source_document` JSON entities before running a handler.
pub struct Staged {
    /// Capture name (`captures[].name`) -> entity stem (without `.json`).
    pub by_name: BTreeMap<String, String>,
    /// Entity stems in manifest order.
    pub stems: Vec<String>,
}

/// Stage every capture listed in `captures.json` into `data/<stem>.json`.
/// `read` loads the raw bytes for a capture's relative `path`.
pub fn stage_manifest<'a>(
    captures: &Value,
    data: &mut impl Store,
    reserved: &mut HashSet<String>,
    entities: &mut HashSet<String>,
    mut read: impl FnMut(&str) -> Result<Cow<'a, [u8]>, String>,
) -> Result<Staged, String> {
    let listed = captures["captures"].as_array().ok_or_else(|| "captures.json must contain a \"captures\" array".to_string())?;
    if listed.is_empty() {
        return Err("captures.json has no captures to embed".to_string());
    }
    let mut used: HashSet<String> = reserved.iter().chain(entities.iter()).cloned().collect();
    let mut by_name = BTreeMap::new();
    let mut stems = Vec::with_capacity(listed.len());
    for entry in listed {
        let name = entry["name"].as_str().ok_or_else(|| "captures.json entry is missing a string \"name\"".to_string())?;
        let path = entry["path"].as_str().ok_or_else(|| format!("Capture \"{name}\" is missing a string \"path\""))?;
        let declared = entry["type"].as_str();
        let bytes = read(path)?;
        let doc = encode_individual(name, declared, path, &bytes)?;
        let stem = entity_stem(name, &mut used);
        data.put(&format!("{stem}.json"), stringify(&doc).into_bytes())
            .map_err(|error| format!("Failed writing staged capture {stem}.json: {error}"))?;
        reserved.insert(stem.clone());
        entities.insert(stem.clone());
        by_name.insert(name.to_string(), stem.clone());
        stems.push(stem);
    }
    Ok(Staged { by_name, stems })
}

fn target_stem(data: &impl Store, rel_file: &str, end: &str) -> Option<String> {
    let bytes = data.get(rel_file)?;
    let value: Value = serde_json::from_slice(&bytes).ok()?;
    let pointer = value[end]["/"].as_str()?;
    pointer.strip_prefix("./").and_then(|name| name.strip_suffix(".json")).map(str::to_string)
}

fn unique_rel_stem(base: &str, used: &mut HashSet<String>) -> String {
    let capped = if base.len() > MAX_STEM_LEN - 12 { base[..MAX_STEM_LEN - 12].trim_end_matches('_') } else { base };
    if used.insert(capped.to_string()) {
        return capped.to_string();
    }
    for suffix in 2u32.. {
        let candidate = format!("{capped}_{suffix}");
        if used.insert(candidate.clone()) {
            return candidate;
        }
    }
    unreachable!("u32 suffix space exhausted")
}

pub const SOURCE_LINK: &str = "source_http_request_has_source_document";

pub fn requires_source(schema: &Value) -> bool {
    schema["properties"]["relationships"]["required"].as_array().is_some_and(|keys| keys.iter().any(|key| key == SOURCE_LINK))
}

/// Work records describe what was read. They cannot stand in for a request link.
#[allow(clippy::too_many_arguments)]
pub fn autolink(
    staged: &Staged,
    data: &mut impl Store,
    data_group_label: &str,
    group_schema: &Value,
    captures: &Value,
    input_source_request: Option<&Value>,
    written: &mut HashSet<String>,
    entities: &mut HashSet<String>,
    relations: &mut Vec<(String, Vec<String>)>,
) -> Result<(), String> {
    // 1. Track which staged source_document stems were already linked by the handler.
    let mut linked_docs: HashSet<String> = HashSet::new();
    let mut request_stems: Vec<String> = Vec::new();
    let mut seen_requests: HashSet<String> = HashSet::new();
    for (kind, files) in relations.iter() {
        if kind == SOURCE_LINK {
            for file in files {
                if let Some(stem) = target_stem(data, file, "to") {
                    linked_docs.insert(stem);
                }
            }
        }
        if kind.ends_with("_has_source_http_request") {
            for file in files {
                if let Some(stem) = target_stem(data, file, "to") {
                    if seen_requests.insert(stem.clone()) {
                        request_stems.push(stem);
                    }
                }
            }
        }
    }

    let unlinked: Vec<&String> = staged.stems.iter().filter(|stem| !linked_docs.contains(stem.as_str())).collect();
    if unlinked.is_empty() {
        return Ok(());
    }

    // 2. Verify the target data-group schema declares source_http_request_has_source_document.
    let rel_key = SOURCE_LINK;
    if !group_schema["properties"]["relationships"]["properties"][rel_key].is_object() {
        return Err(format!(
            "Data group \"{data_group_label}\" schema does not declare \"{rel_key}\"; update the lexicon schema cache to use --embed-captures"
        ));
    }

    // 3. Find or stage the source_http_request entity to link from.
    let mut used: HashSet<String> = written.iter().chain(entities.iter()).cloned().collect();
    if request_stems.is_empty() {
        let request_doc = match input_source_request {
            Some(doc) => doc.clone(),
            None => {
                let raw_url = captures["sourceUrl"].as_str().ok_or_else(|| {
                    "Cannot auto-link embedded captures: handler emitted no source_http_request, input has no source_http_request.json, and captures.json has no sourceUrl".to_string()
                })?;
                source_request_from_url(raw_url)?
            }
        };
        let req_stem = unique_rel_stem("source_http_request", &mut used);
        data.put(&format!("{req_stem}.json"), stringify(&request_doc).into_bytes())
            .map_err(|error| format!("Failed writing staged {req_stem}.json: {error}"))?;
        written.insert(req_stem.clone());
        entities.insert(req_stem.clone());
        request_stems.push(req_stem);
    }

    // 4. Emit source_http_request_has_source_document relationships.
    for req_stem in &request_stems {
        for doc_stem in &unlinked {
            let rel_stem = unique_rel_stem(&format!("rel_{req_stem}_has_{doc_stem}"), &mut used);
            let rel_file = format!("{rel_stem}.json");
            let body = json!({
                "from": { "/": format!("./{req_stem}.json") },
                "to": { "/": format!("./{doc_stem}.json") },
            });
            data.put(&rel_file, stringify(&body).into_bytes())
                .map_err(|error| format!("Failed writing staged relationship {rel_file}: {error}"))?;
            written.insert(rel_stem);
            match relations.iter_mut().find(|(known, _)| known == rel_key) {
                Some((_, files)) => files.push(rel_file),
                None => relations.push((rel_key.to_string(), vec![rel_file])),
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::read::GzDecoder;
    use std::io::Read;

    #[test]
    fn encodes_small_capture_as_identity_and_large_capture_as_deterministic_gzip() {
        let small = b"<html><body>hi</body></html>";
        let doc = encode_individual("property-detail", Some("html"), "captures/property-detail.html", small).unwrap();
        assert_eq!(doc["name"], "property-detail");
        assert_eq!(doc["scope"], "individual");
        assert_eq!(doc["content_type"], "text/html");
        assert_eq!(doc["content_encoding"], "identity");
        assert_eq!(doc["content"], "<html><body>hi</body></html>");
        assert!(doc.get("archive_ipfs_url").is_none());

        let big_html = format!("<!doctype html><html><body>{}</body></html>", "<p>Parcel 12345</p>".repeat(400));
        assert!(big_html.len() > INLINE_GZIP_THRESHOLD);
        let first =
            encode_individual("property-detail", Some("html"), "captures/property-detail.html", big_html.as_bytes()).unwrap();
        let second =
            encode_individual("property-detail", Some("html"), "captures/property-detail.html", big_html.as_bytes()).unwrap();
        assert_eq!(first, second, "gzip encoding must be deterministic");
        assert_eq!(first["content_encoding"], "gzip");

        let b64 = first["content"].as_str().unwrap();
        let gz_bytes = Base::Base64Pad.decode(b64).unwrap();
        // Verify deterministic RFC 1952 header: mtime = 0 (bytes 4..8), OS = 255 (byte 9)
        assert_eq!(&gz_bytes[4..8], &[0, 0, 0, 0]);
        assert_eq!(gz_bytes[9], 255);
        let mut decoded = String::new();
        GzDecoder::new(gz_bytes.as_slice()).read_to_string(&mut decoded).unwrap();
        assert_eq!(decoded, big_html);
    }

    #[test]
    fn maps_content_types_and_deduplicates_stems() {
        assert_eq!(content_type(Some("html"), "x"), "text/html");
        assert_eq!(content_type(None, "captures/10101001D.json"), "application/json");
        assert_eq!(content_type(None, "real_acct.csv"), "text/csv");
        assert_eq!(content_type(None, "rows.tsv"), "text/tab-separated-values");
        assert_eq!(content_type(None, "data.xml"), "text/xml");
        assert_eq!(content_type(None, "unknown.bin"), "text/plain");

        let mut used = HashSet::new();
        assert_eq!(entity_stem("property-detail", &mut used), "source_document_property_detail");
        assert_eq!(entity_stem("property_detail", &mut used), "source_document_property_detail_2");
        assert_eq!(entity_stem("01000100010.html", &mut used), "source_document_01000100010_html");
    }

    #[test]
    fn rejects_empty_capture() {
        let err = encode_individual("empty", Some("html"), "captures/empty.html", b"").unwrap_err();
        assert!(err.contains("empty"));
    }
}
