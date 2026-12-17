//! One deterministic tar.gz per individual source. Never use a capture name as a path.
use crate::{cids, property::Property};
use flate2::{Compression, GzBuilder};
use serde_json::Value;
use std::borrow::Cow;

// Reserve 1 MiB for tar headers and worst-case DEFLATE overhead on incompressible input.
pub const MAX_ARCHIVE_BYTES: usize = 256 << 20;
const MAX_SOURCE_BYTES: usize = 255 << 20;

pub fn filename(name: &str, mime: &str) -> Result<&'static str, String> {
    Ok(match mime {
        "application/pdf" => "document.pdf",
        "application/json" if matches!(name, "receipt" | "receipt.json") => "receipt.json",
        "application/json" => "document.json",
        "text/html" => "document.html",
        "text/csv" => "document.csv",
        "text/tab-separated-values" => "document.tsv",
        "text/xml" => "document.xml",
        "text/plain" => "document.txt",
        _ => return Err(format!("unsupported source type {mime}")),
    })
}

pub fn encode(name: &str, mime: &str, bytes: &[u8]) -> Result<Vec<u8>, String> {
    if bytes.len() > MAX_SOURCE_BYTES {
        return Err(format!("capture {name} exceeds {MAX_SOURCE_BYTES} bytes"));
    }
    let mut header = tar::Header::new_ustar();
    header.set_size(bytes.len() as u64);
    header.set_mode(0o644);
    header.set_mtime(0);
    header.set_uid(0);
    header.set_gid(0);
    let gzip = GzBuilder::new().mtime(0).operating_system(255).write(Vec::new(), Compression::new(6));
    let mut archive = tar::Builder::new(gzip);
    let file = filename(name, mime)?;
    archive
        .append_data(&mut header, file, bytes)
        .and_then(|_| archive.into_inner()?.finish())
        .map_err(|error| format!("cannot archive {name}: {error}"))
}

pub fn individual(value: &Value) -> bool {
    value["scope"] == "individual" && (value.get("content_type").is_some() || value.get("content_encoding").is_some())
}

/// Enforce the source format even when an older schema would accept inline bytes.
pub fn pointer(doc: &Value) -> Result<Option<&str>, String> {
    if !individual(doc) {
        return Ok(None);
    }
    crate::canonical::link(&doc["content"])
        .filter(|_| doc["content_encoding"] == "tar.gz")
        .map(Some)
        .ok_or_else(|| "individual source content must link to a tar.gz archive".into())
}

pub fn require_link(doc: &Value) -> Result<Option<cid::Cid>, String> {
    pointer(doc)?
        .map(|link| {
            cid::Cid::try_from(link)
                .ok()
                .filter(|cid| cid.to_string() == link)
                .ok_or_else(|| "individual source content must link to a tar.gz archive by CID".into())
        })
        .transpose()
}

/// A linked block can be a source itself. A packed block holds its sources in entities.
pub fn documents(value: &Value) -> impl Iterator<Item = &Value> {
    std::iter::once(value).chain(value["entities"].as_object().into_iter().flat_map(|e| e.values()))
}

/// The transform ZIP names a staged file; the hashed ZIP stores it by its UnixFS CID.
pub fn local<'a>(property: &'a Property, pointer: &str, folder: &str) -> Result<(String, Cow<'a, [u8]>), String> {
    let final_link = cids::parses(pointer);
    let name = if final_link {
        format!("{pointer}.tar.gz")
    } else {
        format!("{folder}{}", pointer.strip_prefix("./").unwrap_or(pointer))
    };
    if !name.ends_with(".tar.gz") {
        return Err(format!("expected a .tar.gz file at {pointer}"));
    }
    let bytes = property.read(&name).ok_or_else(|| format!("cannot read {name}"))?;
    if bytes.len() > MAX_ARCHIVE_BYTES {
        return Err(format!("{name} exceeds the source archive size limit"));
    }
    let key = crate::unixfs::cid(bytes.as_ref()).map_err(|err| format!("{name}: {err}"))?.to_string();
    if final_link && key != pointer {
        return Err(format!("{name}: archive has CID {key}, expected {pointer}"));
    }
    Ok((key, bytes))
}

/// Read a single regular member without ever extracting a path from an untrusted archive.
pub fn decode(file: &str, bytes: &[u8], mut output: impl std::io::Write) -> Result<(), crate::Fail> {
    use std::io::Read;
    let mut gzip = flate2::bufread::GzDecoder::new(bytes);
    let mut archive = tar::Archive::new(&mut gzip);
    let mut entries = archive.entries()?.raw(true);
    let mut entry = entries.next().ok_or("empty source archive")??;
    if !entry.header().entry_type().is_file() || entry.path_bytes().as_ref() != file.as_bytes() {
        return Err(format!("source archive must contain only {file}").into());
    }
    let size = entry.size();
    if size == 0 || size > MAX_SOURCE_BYTES as u64 {
        return Err(format!("invalid size {size} for {file}").into());
    }
    if std::io::copy(&mut entry, &mut output)? != size {
        return Err(format!("incomplete source file {file}").into());
    }
    // Read through the gzip CRC. Tar ends with two zero blocks plus less than
    // one 10 KiB record of combined file and record padding.
    let limit = 1024 + 10_240;
    let mut tail = Vec::new();
    gzip.by_ref().take(limit as u64).read_to_end(&mut tail)?;
    if !(1024..limit).contains(&tail.len())
        || (size as usize + tail.len()) % 512 != 0
        || tail.iter().any(|&b| b != 0)
        || !gzip.into_inner().is_empty()
    {
        return Err(format!("invalid trailer or extra entries after {file}").into());
    }
    Ok(())
}

pub fn member(doc: &Value) -> Result<&'static str, String> {
    let name = doc["name"].as_str().ok_or("missing source name")?;
    let mime = doc["content_type"].as_str().ok_or("missing content_type")?;
    filename(name, mime)
}

pub fn check(file: &str, bytes: &[u8]) -> Result<(), String> {
    decode(file, bytes, std::io::sink()).map_err(|e| format!("invalid tar.gz source {file}: {e}"))
}
