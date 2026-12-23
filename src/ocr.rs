//! `ocr(bytes)` for transform scripts: the text of a scanned PDF or an image, page by page.
//!
//! On Apple silicon Macs, build.rs compiles the Vision and LiveText reader in src/mac-ocr.swift.
//! The binary embeds it and writes it to the user's cache on first use. Read a few pages at a
//! time, stopping the reader at the handler's deadline.

use serde_json::{Map, Value};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// The macOS reader, built by build.rs from src/mac-ocr.swift.
const READER: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/mac-ocr"));
/// The most pages one document may have.
const PAGES: usize = 1000;
/// How often a running program is checked against the deadline.
const POLL: Duration = Duration::from_millis(20);

/// What the bytes are, read from their first bytes.
fn kind(bytes: &[u8]) -> Option<&'static str> {
    let starts = |magic: &[u8]| bytes.starts_with(magic);
    if starts(b"%PDF-") {
        return Some("pdf");
    }
    let image = starts(b"\x89PNG\r\n\x1a\n")
        || starts(b"\xff\xd8\xff")
        || starts(b"II*\0")
        || starts(b"MM\0*")
        || starts(b"GIF87a")
        || starts(b"GIF89a")
        || starts(b"BM")
        || (starts(b"RIFF") && bytes.get(8..12) == Some(b"WEBP"));
    image.then_some("image")
}

/// Run a program until it ends, the process is interrupted, or the deadline passes,
/// answering with what it printed.
///
/// Its output goes to `<out>` and `<out>.err` rather than to pipes, so a program that prints a lot
/// cannot stall while this waits. Stdin is kept open as a pipe until the child finishes so even an
/// abrupt kill of this process delivers EOF to `mac-ocr`. On interruption or deadline expiry the
/// program is killed and waited for.
fn program(command: &mut Command, out: &Path, deadline: Instant) -> Result<String, String> {
    if crate::signal::interrupted() {
        let label = crate::signal::label(crate::signal::caught().unwrap_or(0));
        return Err(format!("ocr stopped `mac-ocr` on {label}"));
    }
    let now = Instant::now();
    if now >= deadline {
        return Err("ocr stopped `mac-ocr` at the time limit".to_string());
    }
    let remaining_ms = deadline.saturating_duration_since(now).as_millis().clamp(1, u64::MAX as u128) as u64;
    let fail = |error: std::io::Error| format!("ocr: {}: {error}", out.display());
    let err = out.with_extension("err");
    let mut child = command
        .args(["--timeout-ms", &remaining_ms.to_string()])
        .stdin(Stdio::piped())
        .stdout(std::fs::File::create(out).map_err(fail)?)
        .stderr(std::fs::File::create(&err).map_err(fail)?)
        .spawn()
        .map_err(|error| format!("ocr could not run its macOS reader: {error}"))?;
    let stdin = child.stdin.take();
    let status = loop {
        if let Some(status) = child.try_wait().map_err(|error| format!("ocr: `mac-ocr`: {error}"))? {
            break status;
        }
        if crate::signal::interrupted() {
            drop(stdin);
            let _ = child.kill();
            let _ = child.wait();
            let label = crate::signal::label(crate::signal::caught().unwrap_or(0));
            return Err(format!("ocr stopped `mac-ocr` on {label}"));
        }
        if Instant::now() >= deadline {
            drop(stdin);
            let _ = child.kill();
            let _ = child.wait();
            return Err("ocr stopped `mac-ocr` at the time limit".to_string());
        }
        std::thread::sleep(POLL);
    };
    drop(stdin);
    if !status.success() {
        let said = std::fs::read_to_string(&err).unwrap_or_default();
        let said = said.trim();
        return Err(format!(
            "ocr: `mac-ocr` failed ({status}){}",
            if said.is_empty() { String::new() } else { format!(": {said}") }
        ));
    }
    Ok(String::from_utf8_lossy(&std::fs::read(out).map_err(fail)?).into_owned())
}

/// How many pages to read: all of them, or the first `limit`. Refused when there is none, or more
/// than `PAGES`.
fn counted(count: usize, limit: Option<usize>, what: &str) -> Result<usize, String> {
    let count = limit.map_or(count, |limit| count.min(limit));
    if count == 0 {
        return Err(format!("ocr: the {what} has no pages"));
    }
    if count > PAGES {
        return Err(format!("ocr: the {what} has {count} pages; ocr reads at most {PAGES}"));
    }
    Ok(count)
}

/// Read up to `limit` pages. Each page maps the available engines to their text.
pub fn pages(bytes: &[u8], limit: Option<usize>, deadline: Instant) -> Result<Vec<Map<String, Value>>, String> {
    let began = Instant::now();
    let Some(kind) = kind(bytes) else {
        let head: String = bytes.iter().take(8).map(|byte| format!("{byte:02x}")).collect();
        return Err(format!(
            "ocr needs the bytes of a PDF or an image (PNG, JPEG, TIFF, GIF, BMP or WebP); {}",
            if bytes.is_empty() { "it was given no bytes".to_string() } else { format!("these start with {head}") }
        ));
    };
    // removed when it goes out of scope, whatever happened in it
    let scratch = crate::property::Work::new("ocr").map_err(|error| format!("ocr: {error}"))?;
    let source = scratch.0.join(if kind == "pdf" { "document.pdf" } else { "image" });
    std::fs::write(&source, bytes).map_err(|error| format!("ocr: cannot write {}: {error}", source.display()))?;
    // written once per build, named for its contents, under the user's cache directory
    let digest = <sha2::Sha256 as sha2::Digest>::digest(READER);
    let name: String = digest.iter().take(8).map(|byte| format!("{byte:02x}")).collect();
    let cache = std::env::var_os("HOME")
        .map(|home| PathBuf::from(home).join("Library/Caches/elephant-cli"))
        .unwrap_or_else(std::env::temp_dir);
    let reader = cache.join(format!("mac-ocr-{name}"));
    if !reader.is_file() {
        let fail = |error: std::io::Error| format!("ocr: cannot write its macOS reader to {}: {error}", cache.display());
        std::fs::create_dir_all(&cache).map_err(fail)?;
        let staged = cache.join(format!("mac-ocr-{name}.{}", std::process::id()));
        std::fs::write(&staged, READER).map_err(fail)?;
        std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755)).map_err(fail)?;
        std::fs::rename(&staged, &reader).map_err(fail)?;
    }
    let counted_text = program(Command::new(&reader).arg("--count").arg(&source), &scratch.0.join("count.txt"), deadline)?;
    let what = if kind == "pdf" { "PDF" } else { "image" };
    let count = counted_text.trim().parse::<usize>().map_err(|_| format!("ocr: could not count the {what}'s pages"))?;
    let count = counted(count, limit, what)?;
    // the reader renders a batch in memory: a few pages at a time
    let step = std::thread::available_parallelism().map_or(1, usize::from).min(8);
    let mut pages: Vec<Map<String, Value>> = Vec::with_capacity(count);
    let mut live = true;
    for first in (1..=count).step_by(step) {
        let wanted: Vec<String> = (first..=(first + step - 1).min(count)).map(|page| page.to_string()).collect();
        let mut command = Command::new(&reader);
        command.args(["--pages", &wanted.join(",")]).arg(&source);
        let answer = program(&mut command, &scratch.0.join(format!("read-{first}.json")), deadline)?;
        let answer: Value =
            serde_json::from_str(&answer).map_err(|error| format!("ocr: the macOS reader answered no JSON: {error}"))?;
        live &= answer["livetext"] == Value::Bool(true);
        let read = answer["pages"].as_array().filter(|read| read.len() == wanted.len());
        let read = read.ok_or(format!("ocr: the macOS reader read the wrong number of pages {first} to {}", wanted.len()))?;
        for page in read {
            let text = |engine: &str| page[engine].as_str().map(|text| (engine.to_string(), Value::String(text.to_string())));
            pages.push(Map::from_iter(text("vision").into_iter().chain(text("livetext"))));
        }
    }
    // LiveText for some pages only would be read as a disagreement: all pages, or none
    if !live {
        pages.iter_mut().for_each(|page| drop(page.remove("livetext")));
    }
    let used: Vec<&str> = pages.first().map(|page| page.keys().map(String::as_str).collect()).unwrap_or_default();
    elephant_cli::diag::writeln(&format!(
        "ocr: {} {} in {:.2}s ({})",
        pages.len(),
        if pages.len() == 1 { "page" } else { "pages" },
        began.elapsed().as_secs_f64(),
        used.join(", ")
    ));
    Ok(pages)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn knows_pdfs_and_images_by_their_first_bytes() {
        assert_eq!(kind(b"%PDF-1.7\n"), Some("pdf"));
        assert_eq!(kind(b"\x89PNG\r\n\x1a\n...."), Some("image"));
        assert_eq!(kind(b"\xff\xd8\xff\xe0"), Some("image"));
        assert_eq!(kind(b"RIFF\0\0\0\0WEBPVP8 "), Some("image"));
        assert_eq!(kind(b"RIFF\0\0\0\0WAVEfmt "), None);
        assert_eq!(kind(b"<html>"), None);
        assert_eq!(kind(b""), None);
    }

    #[test]
    fn refuses_bytes_that_are_neither_a_pdf_nor_an_image() {
        let later = Instant::now() + Duration::from_secs(60);
        let refused = pages(b"<html><body>not a scan</body></html>", None, later).unwrap_err();
        assert!(refused.contains("needs the bytes of a PDF or an image"), "{refused}");
        assert!(refused.contains("3c68746d"), "{refused}");
        assert!(pages(b"", None, later).unwrap_err().contains("given no bytes"));
    }

    #[test]
    fn reads_the_first_pages_asked_for() {
        assert_eq!(counted(18, Some(4), "PDF"), Ok(4));
        assert_eq!(counted(2, Some(4), "PDF"), Ok(2));
        assert_eq!(counted(1500, Some(4), "PDF"), Ok(4));
        assert_eq!(counted(18, None, "PDF"), Ok(18));
        assert!(counted(1500, None, "PDF").unwrap_err().contains("at most 1000"));
        assert!(counted(0, Some(4), "PDF").unwrap_err().contains("no pages"));
    }
}
