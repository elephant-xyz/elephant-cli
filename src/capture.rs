//! Stage one tar.gz per capture and link its `source_document` to the source request.

use crate::canonical::stringify;
use crate::js::MemFs;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashSet};

const MAX_STEM_LEN: usize = 128;
/// The MIME type carried as raw bytes rather than text.
pub const PDF: &str = "application/pdf";

/// Map a capture type or file extension token to `(canonical_ext, lexicon_mime)`.
pub fn kind(token: &str) -> Option<(&'static str, &'static str)> {
    match token.trim().to_ascii_lowercase().as_str() {
        "html" | "htm" | "text/html" => Some(("html", "text/html")),
        "json" | "ndjson" | "application/json" => Some(("json", "application/json")),
        "csv" | "text/csv" => Some(("csv", "text/csv")),
        "tsv" | "text/tab-separated-values" => Some(("tsv", "text/tab-separated-values")),
        "xml" | "text/xml" | "application/xml" => Some(("xml", "text/xml")),
        "txt" | "text" | "text/plain" => Some(("txt", "text/plain")),
        "pdf" | "application/pdf" => Some(("pdf", PDF)),
        "png" | "image/png" => Some(("png", "text/plain")),
        "jpg" | "jpeg" | "image/jpeg" => Some(("jpg", "text/plain")),
        "bin" | "application/octet-stream" => Some(("bin", "text/plain")),
        _ => None,
    }
}

/// Resolve `(canonical_ext, lexicon_mime)` from a capture's declared `type` or file path extension.
pub fn kind_for(declared: Option<&str>, path: &str) -> Option<(&'static str, &'static str)> {
    declared.and_then(kind).or_else(|| path.rsplit_once('.').and_then(|(_, ext)| kind(ext)))
}

/// Infer a lexicon `source_document.content_type` enum value from the capture's
/// declared `type` and/or file path extension.
pub fn content_type(declared: Option<&str>, path: &str) -> &'static str {
    kind_for(declared, path).map_or("text/plain", |(_, mime)| mime)
}

/// Deterministic snake_case entity stem for a capture name (`source_document_<slug>`),
/// avoiding collisions with `used`.
fn entity_stem(capture_name: &str, used: &mut HashSet<String>) -> String {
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
    /// Capture name (`captures[].name`) -> entity stem (without `.json`).
    pub by_name: BTreeMap<String, String>,
    /// Entity stems in manifest order.
    pub stems: Vec<String>,
    /// Indices into stems, grouped by source request. Older manifests use the shared default.
    requests: BTreeMap<Option<String>, Vec<usize>>,
}

fn resolve(path: &str) -> Option<String> {
    let invalid = path.is_empty()
        || path.len() > 4096
        || path.starts_with('/')
        || path.ends_with('/')
        || path.ends_with("/.")
        || path == "."
        || path.split(['/', '\\']).any(|part| part == "..");
    if invalid {
        return None;
    }
    let parts: Vec<&str> = path.split('/').filter(|part| !part.is_empty() && *part != ".").collect();
    (!parts.is_empty()).then(|| format!("input/{}", parts.join("/")))
}

/// Read a capture at its relative path in the prepared input.
pub fn read(fs: &MemFs, path: &str) -> Result<Vec<u8>, String> {
    resolve(path)
        .and_then(|rel| fs.read(&rel).ok().map(|bytes| bytes.to_vec()))
        .ok_or_else(|| format!("Invalid capture path: {path}"))
}

/// Stage every capture listed in `captures.json` beside its source document without cloning capture bytes.
pub fn stage_manifest(captures: &Value, fs: &mut MemFs, used: &mut HashSet<String>) -> Result<Staged, String> {
    let listed = captures["captures"].as_array().ok_or_else(|| "captures.json must contain a \"captures\" array".to_string())?;
    if listed.is_empty() {
        return Err("captures.json has no captures to embed".to_string());
    }
    let mut by_name = BTreeMap::new();
    let mut stems = Vec::with_capacity(listed.len());
    let mut requests = BTreeMap::new();
    for entry in listed {
        let name = entry["name"].as_str().ok_or_else(|| "captures.json entry is missing a string \"name\"".to_string())?;
        let path = entry["path"].as_str().ok_or_else(|| format!("Capture \"{name}\" is missing a string \"path\""))?;
        let mime = content_type(entry["type"].as_str(), path);
        let rel = resolve(path).ok_or_else(|| format!("Invalid capture path: {path}"))?;
        let (stem, file, archive, doc) = {
            let bytes = fs.read(&rel).map_err(|_| format!("Invalid capture path: {path}"))?;
            if name.trim().is_empty() {
                return Err("Capture name must not be empty".to_string());
            }
            if bytes.is_empty() {
                return Err(format!("Capture \"{name}\" is empty and cannot be embedded as a source_document"));
            }
            let stem = entity_stem(name, used);
            let file = format!("{stem}.tar.gz");
            let archive = crate::archive::encode(name, mime, bytes)?;
            let doc = json!({
                "name": name,
                "scope": "individual",
                "content_type": mime,
                "content_encoding": "tar.gz",
                "content": {"/": format!("./{file}")},
            });
            (stem, file, archive, doc)
        };
        fs.write(&format!("data/{file}"), archive).map_err(|error| format!("Failed writing {file}: {error}"))?;
        fs.write(&format!("data/{stem}.json"), stringify(&doc).into_bytes())
            .map_err(|error| format!("Failed writing staged capture {stem}.json: {error}"))?;
        by_name.entry(name.to_string()).or_insert_with(|| stem.clone());
        requests.entry(entry.get("request").map(stringify)).or_insert_with(Vec::new).push(stems.len());
        stems.push(stem);
    }
    Ok(Staged { by_name, stems, requests })
}

fn target_stem(fs: &MemFs, rel_file: &str, end: &str) -> Option<String> {
    let bytes = fs.read(&format!("data/{rel_file}")).ok()?;
    let value: Value = serde_json::from_slice(bytes).ok()?;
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
    fs: &mut MemFs,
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
                if let Some(stem) = target_stem(fs, file, "to") {
                    linked_docs.insert(stem);
                }
            }
        }
        if kind.ends_with("_has_source_http_request") {
            for file in files {
                if let Some(stem) = target_stem(fs, file, "to") {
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

    // Only captures without a request inherit the handler's requests or the input's default.
    let mut used: HashSet<String> = written.iter().chain(entities.iter()).cloned().collect();
    for (i, (request, captures_for_request)) in staged.requests.iter().enumerate() {
        let unlinked: Vec<_> =
            captures_for_request.iter().map(|&i| &staged.stems[i]).filter(|stem| !linked_docs.contains(*stem)).collect();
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
            fs.write(&format!("data/{req_stem}.json"), body.into_bytes())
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
                fs.write(&format!("data/{rel_file}"), stringify(&body).into_bytes())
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
}
