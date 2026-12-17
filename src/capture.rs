//! Host-side `source_document` encoding and staging for `--embed-captures`.
//!
//! Turns captured source files (HTML, JSON, CSV/TSV, XML, plain text, PDF) into
//! deterministic `source_document` lexicon entities (`scope: "individual"`):
//! small text payloads (`<= 4096` UTF-8 bytes) stay plain UTF-8 (`identity`), while
//! larger payloads are compressed with deterministic gzip (`mtime = 0`,
//! `os = 255`, level 6) and encoded as standard base64 so packed data groups
//! stay well under the 1 MiB packed block ceiling with zero extra IPFS blocks.
//!
//! A PDF is binary: its raw bytes are always gzipped, never read as text. One over
//! `PART_BYTES` is carried in parts, each its own `source_document` named
//! `<name>#part-<n>-of-<count>` holding the gzip of the next `PART_BYTES` of the file,
//! so every block stays under the 2 MiB IPFS limit and the PDF needs no pin of its own.

use crate::canonical::stringify;
use cid::multibase::Base;
use flate2::{Compression, GzBuilder};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashSet};
use std::io::Write;
use std::path::Path;

/// Raw UTF-8 byte ceiling kept uncompressed (`content_encoding: "identity"`).
pub const INLINE_GZIP_THRESHOLD: usize = 4096;
const GZIP_LEVEL: u32 = 6;
const MAX_STEM_LEN: usize = 128;
/// Raw bytes of a PDF carried by one `source_document`: a scan barely compresses, so its gzip
/// in base64 is about 700 KiB, inside a 1 MiB packed block with room for the rest.
pub const PART_BYTES: usize = 512 * 1024;
/// The MIME type carried as raw bytes rather than text.
pub const PDF: &str = "application/pdf";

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
        "pdf" | "application/pdf" => Some(PDF),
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

/// Build the individual `source_document` entities of a capture from its raw bytes: one, or for a
/// PDF over `PART_BYTES`, one per part in order.
pub fn encode_individual(name: &str, declared_type: Option<&str>, path: &str, bytes: &[u8]) -> Result<Vec<Value>, String> {
    if name.trim().is_empty() {
        return Err("Capture name must not be empty".to_string());
    }
    if bytes.is_empty() {
        return Err(format!("Capture \"{name}\" is empty and cannot be embedded as a source_document"));
    }
    let mime = content_type(declared_type, path);
    let document = |name: &str, encoding: &str, content: String| {
        json!({
            "name": name,
            "scope": "individual",
            "content_type": mime,
            "content_encoding": encoding,
            "content": content,
        })
    };
    if mime == PDF {
        let chunks: Vec<&[u8]> = bytes.chunks(PART_BYTES).collect();
        if let [whole] = chunks[..] {
            return Ok(vec![document(name, "gzip", gzip_base64(whole)?)]);
        }
        let count = chunks.len();
        return chunks
            .iter()
            .enumerate()
            .map(|(at, chunk)| Ok(document(&format!("{name}#part-{}-of-{count}", at + 1), "gzip", gzip_base64(chunk)?)))
            .collect();
    }
    let text = String::from_utf8_lossy(bytes);
    if text.len() <= INLINE_GZIP_THRESHOLD {
        return Ok(vec![document(name, "identity", text.into_owned())]);
    }
    Ok(vec![document(name, "gzip", gzip_base64(text.as_bytes())?)])
}

/// The capture name and 1-based part of a `source_document` name: `mortgage#part-2-of-9` is
/// (`mortgage`, 2, 9), and a name without a part suffix is the whole file, (`name`, 1, 1).
pub fn part(name: &str) -> (&str, usize, usize) {
    let Some((base, suffix)) = name.rsplit_once("#part-") else {
        return (name, 1, 1);
    };
    let Some((at, count)) = suffix.split_once("-of-") else {
        return (name, 1, 1);
    };
    match (at.parse::<usize>(), count.parse::<usize>()) {
        (Ok(at), Ok(count)) if at >= 1 && at <= count => (base, at, count),
        _ => (name, 1, 1),
    }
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

/// Captures staged as `source_document` JSON entities before running a handler.
pub struct Staged {
    /// Capture name (`captures[].name`) -> entity stem (without `.json`); for a capture carried in
    /// parts, the stem of its first part.
    pub by_name: BTreeMap<String, String>,
    /// Entity stems in manifest order, every part of a capture in order.
    pub stems: Vec<String>,
    /// Indices into stems, grouped by source request. Older manifests use the shared default.
    requests: BTreeMap<Option<String>, Vec<usize>>,
}

/// Read a capture at its relative path in the prepared input.
pub fn read(input: &Path, path: &str) -> Result<Vec<u8>, String> {
    let inside = !path.starts_with('/') && !path.split(['/', '\\']).any(|part| part == "..");
    let bytes = inside.then_some(path).and_then(|path| std::fs::read(input.join(path)).ok());
    bytes.ok_or_else(|| format!("Invalid capture path: {path}"))
}

/// Stage every capture listed in `captures.json` into `data/<stem>.json`.
pub fn stage_manifest(
    captures: &Value,
    input: &Path,
    data: &Path,
    reserved: &mut HashSet<String>,
    entities: &mut HashSet<String>,
) -> Result<Staged, String> {
    let listed = captures["captures"].as_array().ok_or_else(|| "captures.json must contain a \"captures\" array".to_string())?;
    if listed.is_empty() {
        return Err("captures.json has no captures to embed".to_string());
    }
    let mut used: HashSet<String> = reserved.iter().chain(entities.iter()).cloned().collect();
    let mut by_name = BTreeMap::new();
    let mut stems = Vec::with_capacity(listed.len());
    let mut requests = BTreeMap::new();
    for entry in listed {
        let name = entry["name"].as_str().ok_or_else(|| "captures.json entry is missing a string \"name\"".to_string())?;
        let path = entry["path"].as_str().ok_or_else(|| format!("Capture \"{name}\" is missing a string \"path\""))?;
        let declared = entry["type"].as_str();
        let bytes = read(input, path)?;
        let parts = requests.entry(entry.get("request").map(stringify)).or_insert_with(Vec::new);
        for doc in encode_individual(name, declared, path, &bytes)? {
            let stem = entity_stem(doc["name"].as_str().unwrap_or(name), &mut used);
            std::fs::write(data.join(format!("{stem}.json")), stringify(&doc))
                .map_err(|error| format!("Failed writing staged capture {stem}.json: {error}"))?;
            reserved.insert(stem.clone());
            entities.insert(stem.clone());
            by_name.entry(name.to_string()).or_insert_with(|| stem.clone());
            parts.push(stems.len());
            stems.push(stem);
        }
    }
    Ok(Staged { by_name, stems, requests })
}

fn target_stem(data: &Path, rel_file: &str, end: &str) -> Option<String> {
    let bytes = std::fs::read(data.join(rel_file)).ok()?;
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

const SOURCE_LINK: &str = "source_http_request_has_source_document";

/// Link each embedded source document the handler left unlinked to its source request.
#[allow(clippy::too_many_arguments)]
pub fn autolink(
    staged: &Staged,
    data: &Path,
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

    if staged.stems.iter().all(|stem| linked_docs.contains(stem)) {
        return Ok(());
    }

    // 2. Verify the target data-group schema declares source_http_request_has_source_document.
    let rel_key = SOURCE_LINK;
    if !group_schema["properties"]["relationships"]["properties"][rel_key].is_object() {
        return Err(format!(
            "Data group \"{data_group_label}\" schema does not declare \"{rel_key}\"; update the lexicon schema cache to use --embed-captures"
        ));
    }

    // A capture's request applies to every part. Only captures without one inherit
    // the handler's requests or the input's default.
    let mut used: HashSet<String> = written.iter().chain(entities.iter()).cloned().collect();
    for (i, (request, parts)) in staged.requests.iter().enumerate() {
        let unlinked: Vec<_> = parts.iter().map(|&i| &staged.stems[i]).filter(|stem| !linked_docs.contains(*stem)).collect();
        if unlinked.is_empty() {
            continue;
        }
        let sources = if request.is_none() && !request_stems.is_empty() {
            std::mem::take(&mut request_stems)
        } else {
            let body = match (request, input_source_request) {
                (Some(body), _) => body.clone(),
                (None, Some(doc)) => stringify(doc),
                (None, None) => {
                    let raw_url = captures["sourceUrl"].as_str().ok_or_else(|| {
                        "Cannot auto-link embedded captures: handler emitted no source_http_request, input has no source_http_request.json, and captures.json has no sourceUrl".to_string()
                    })?;
                    stringify(&source_request_from_url(raw_url)?)
                }
            };
            let base = if request.is_none() { "source_http_request".to_string() } else { format!("source_http_request_{i}") };
            let req_stem = unique_rel_stem(&base, &mut used);
            std::fs::write(data.join(format!("{req_stem}.json")), body)
                .map_err(|error| format!("Failed writing staged {req_stem}.json: {error}"))?;
            written.insert(req_stem.clone());
            entities.insert(req_stem.clone());
            vec![req_stem]
        };
        for req_stem in sources {
            for doc_stem in &unlinked {
                let rel_stem = unique_rel_stem(&format!("rel_{req_stem}_has_{doc_stem}"), &mut used);
                let rel_file = format!("{rel_stem}.json");
                let body = json!({
                    "from": { "/": format!("./{req_stem}.json") },
                    "to": { "/": format!("./{doc_stem}.json") },
                });
                std::fs::write(data.join(&rel_file), stringify(&body))
                    .map_err(|error| format!("Failed writing staged relationship {rel_file}: {error}"))?;
                written.insert(rel_stem);
                match relations.iter_mut().find(|(known, _)| known == rel_key) {
                    Some((_, files)) => files.push(rel_file),
                    None => relations.push((rel_key.to_string(), vec![rel_file])),
                }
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
        let [doc] = &encode_individual("property-detail", Some("html"), "captures/property-detail.html", small).unwrap()[..]
        else {
            panic!("one document");
        };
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
        assert_eq!(first.len(), 1);
        assert_eq!(first[0]["content_encoding"], "gzip");

        let b64 = first[0]["content"].as_str().unwrap();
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
        assert_eq!(content_type(None, "captures/mortgage.pdf"), "application/pdf");
        assert_eq!(content_type(Some("pdf"), "captures/mortgage"), "application/pdf");

        let mut used = HashSet::new();
        assert_eq!(entity_stem("property-detail", &mut used), "source_document_property_detail");
        assert_eq!(entity_stem("property_detail", &mut used), "source_document_property_detail_2");
        assert_eq!(entity_stem("01000100010.html", &mut used), "source_document_01000100010_html");
    }

    #[test]
    fn carries_pdf_bytes_gzipped_and_in_parts_past_part_bytes() {
        let unzip = |doc: &Value| {
            let gz = Base::Base64Pad.decode(doc["content"].as_str().unwrap()).unwrap();
            let mut raw = Vec::new();
            GzDecoder::new(gz.as_slice()).read_to_end(&mut raw).unwrap();
            raw
        };
        // Not UTF-8, and small: still gzip, never identity, never lossy.
        let small = b"%PDF-1.4\n\xff\xfe\x00\x80%%EOF\n".to_vec();
        let docs = encode_individual("mortgage", None, "captures/mortgage.pdf", &small).unwrap();
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0]["name"], "mortgage");
        assert_eq!(docs[0]["content_type"], "application/pdf");
        assert_eq!(docs[0]["content_encoding"], "gzip");
        assert_eq!(unzip(&docs[0]), small);

        let big: Vec<u8> = (0..2 * PART_BYTES + 7).map(|at| (at * 31 % 251) as u8).collect();
        let docs = encode_individual("mortgage", None, "captures/mortgage.pdf", &big).unwrap();
        let names: Vec<&str> = docs.iter().map(|doc| doc["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["mortgage#part-1-of-3", "mortgage#part-2-of-3", "mortgage#part-3-of-3"]);
        let joined: Vec<u8> = docs.iter().flat_map(unzip).collect();
        assert_eq!(joined, big);

        assert_eq!(part("mortgage#part-2-of-3"), ("mortgage", 2, 3));
        assert_eq!(part("mortgage"), ("mortgage", 1, 1));
        assert_eq!(part("odd#part-4-of-3"), ("odd#part-4-of-3", 1, 1));
    }

    #[test]
    fn rejects_empty_capture() {
        let err = encode_individual("empty", Some("html"), "captures/empty.html", b"").unwrap_err();
        assert!(err.contains("empty"));
    }
}
