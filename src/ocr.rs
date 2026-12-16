//! `ocr(bytes)` for transform scripts: the text of a scanned PDF or an image, page by page.
//!
//! Two engines, one per platform:
//! - **macOS**: Apple Vision and, when it works, LiveText, read by `src/mac-ocr.swift`, the mining
//!   node's reader (elephant-xyz/mining-node#7). build.rs compiles it and the binary embeds it, so
//!   it needs nothing installed; on first use it is written to a cache directory and run from there.
//!   A page's text is in the reading order of the mortgage package's `orderPage`.
//! - **Linux** (and macOS with `ELEPHANT_OCR_ENGINE=tesseract`): Tesseract, run as the `tesseract`
//!   program, with poppler's `pdfinfo` counting a PDF's pages and `pdftoppm` rendering them
//!   (`apt-get install tesseract-ocr poppler-utils`, or `brew install tesseract poppler`).
//!
//! Each page is a map from engine to text: `vision` and `livetext`, or `tesseract`. What a
//! document may cost is bounded: at most `PAGES` pages (or the first pages the caller asks for),
//! each rendered with its long side at most `SIDE` pixels, a batch of pages at a time. Every program is stopped at the caller's deadline,
//! and the scratch directory goes with it.

use serde_json::{Map, Value};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// The most pages one document may have.
const PAGES: usize = 1000;
/// The long side of a rendered page, in pixels: 300 dpi for a letter page, less for a larger one.
const SIDE: &str = "3300";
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

/// Run a program until it ends or the deadline passes, answering with what it printed.
///
/// Its output goes to `<out>` and `<out>.err` rather than to pipes, so a program that prints a lot
/// cannot stall while this waits. At the deadline the program is killed and waited for.
fn program(name: &str, command: &mut Command, out: &Path, deadline: Instant) -> Result<String, String> {
    let fail = |error: std::io::Error| format!("ocr: {}: {error}", out.display());
    let err = out.with_extension("err");
    let mut child = command
        .stdin(Stdio::null())
        .stdout(std::fs::File::create(out).map_err(fail)?)
        .stderr(std::fs::File::create(&err).map_err(fail)?)
        .spawn()
        .map_err(|error| match error.kind() {
            std::io::ErrorKind::NotFound if name == "mac-ocr" => format!("ocr could not run its macOS reader: {error}"),
            std::io::ErrorKind::NotFound => {
                let (brew, apt) = if name == "tesseract" { ("tesseract", "tesseract-ocr") } else { ("poppler", "poppler-utils") };
                format!("ocr needs `{name}` on PATH: install it with `brew install {brew}` (macOS) or `apt-get install {apt}` (Linux)")
            }
            _ => format!("ocr could not run `{name}`: {error}"),
        })?;
    let status = loop {
        if let Some(status) = child.try_wait().map_err(|error| format!("ocr: `{name}`: {error}"))? {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("ocr stopped `{name}` at the time limit"));
        }
        std::thread::sleep(POLL);
    };
    if !status.success() {
        let said = std::fs::read_to_string(&err).unwrap_or_default();
        let said = said.trim();
        return Err(format!(
            "ocr: `{name}` failed ({status}){}",
            if said.is_empty() { String::new() } else { format!(": {said}") }
        ));
    }
    Ok(String::from_utf8_lossy(&std::fs::read(out).map_err(fail)?).into_owned())
}

/// The text Tesseract reads in one image, one string per page of it (a TIFF may hold several).
///
/// Read from Tesseract's TSV, which lists every page, a blank one too: its plain text leaves out a
/// blank page altogether. Words are joined by spaces, lines by a newline, paragraphs by a blank line.
fn read(image: &Path, deadline: Instant) -> Result<Vec<String>, String> {
    // one thread per Tesseract: pages already run side by side
    let mut command = Command::new("tesseract");
    command.arg(image).args(["stdout", "tsv"]).env("OMP_THREAD_LIMIT", "1");
    let tsv = program("tesseract", &mut command, &image.with_extension("tsv"), deadline)?;
    let mut pages: Vec<String> = Vec::new();
    let mut last = (0, 0, 0);
    for row in tsv.lines().skip(1) {
        let cells: Vec<&str> = row.split('\t').collect();
        let number = |at: usize| cells.get(at).and_then(|cell| cell.parse::<u32>().ok()).unwrap_or(0);
        if number(0) == 1 {
            pages.push(String::new());
            continue;
        }
        let word = cells.get(11).map_or("", |word| word.trim());
        let Some(page) = pages.last_mut().filter(|_| number(0) == 5 && !word.is_empty()) else {
            continue;
        };
        let at = (number(2), number(3), number(4));
        let gap = match page.is_empty() {
            true => "",
            false if (at.0, at.1) != (last.0, last.1) => "\n\n",
            false if at != last => "\n",
            false => " ",
        };
        page.push_str(gap);
        page.push_str(word);
        last = at;
    }
    if pages.is_empty() {
        return Err(format!("ocr: `tesseract` read no page in {}", image.display()));
    }
    Ok(pages)
}

/// Read images side by side, at most one Tesseract per core, answering in their order.
fn batch(images: &[PathBuf], deadline: Instant) -> Result<Vec<String>, String> {
    let read: Vec<Result<Vec<String>, String>> = std::thread::scope(|scope| {
        let running: Vec<_> = images.iter().map(|image| scope.spawn(move || read(image, deadline))).collect();
        running
            .into_iter()
            .map(|thread| thread.join().unwrap_or_else(|_| Err("ocr: a page reader panicked".to_string())))
            .collect()
    });
    Ok(read.into_iter().collect::<Result<Vec<_>, _>>()?.into_iter().flatten().collect())
}

/// Which engine reads: `ELEPHANT_OCR_ENGINE` (`apple` or `tesseract`), else Apple on macOS.
fn engine() -> Result<&'static str, String> {
    let apple = cfg!(target_os = "macos");
    match std::env::var("ELEPHANT_OCR_ENGINE").ok().as_deref() {
        None | Some("") => Ok(if apple { "apple" } else { "tesseract" }),
        Some("tesseract") => Ok("tesseract"),
        Some("apple") if apple => Ok("apple"),
        Some("apple") => Err("ocr: ELEPHANT_OCR_ENGINE=apple needs macOS; use tesseract".to_string()),
        Some(other) => Err(format!("ocr: ELEPHANT_OCR_ENGINE is {other:?}; it may be apple or tesseract")),
    }
}

/// How many pages to read: all of them, or the `first` ones asked for. Refused when there is none,
/// or when all are asked for and there are more than `PAGES`.
fn counted(count: usize, first: Option<usize>, what: &str) -> Result<usize, String> {
    if count == 0 {
        return Err(format!("ocr: the {what} has no pages"));
    }
    if let Some(first) = first {
        return Ok(count.min(first.clamp(1, PAGES)));
    }
    if count > PAGES {
        return Err(format!("ocr: the {what} has {count} pages; ocr reads at most {PAGES}"));
    }
    Ok(count)
}

/// The text of a PDF or an image, page by page: each page maps an engine to its text. With
/// `first`, only the first pages are read: a long document costs what its first pages cost.
///
/// Stops at `deadline`, killing what runs. Logs the page count, the seconds taken and the engines
/// to stderr. Bytes that are neither a PDF nor an image are refused with an error that says so,
/// never answered with empty text.
pub fn pages(bytes: &[u8], first: Option<usize>, deadline: Instant) -> Result<Vec<Map<String, Value>>, String> {
    let began = Instant::now();
    let Some(kind) = kind(bytes) else {
        let head: String = bytes.iter().take(8).map(|byte| format!("{byte:02x}")).collect();
        return Err(format!(
            "ocr needs the bytes of a PDF or an image (PNG, JPEG, TIFF, GIF, BMP or WebP); {}",
            if bytes.is_empty() { "it was given no bytes".to_string() } else { format!("these start with {head}") }
        ));
    };
    let engine = engine()?;
    // removed when it goes out of scope, whatever happened in it
    let scratch = crate::property::Work::new("ocr").map_err(|error| format!("ocr: {error}"))?;
    let source = scratch.0.join(if kind == "pdf" { "document.pdf" } else { "image" });
    std::fs::write(&source, bytes).map_err(|error| format!("ocr: cannot write {}: {error}", source.display()))?;
    let pages = match engine {
        "apple" => apple(&source, kind, first, &scratch.0, deadline)?,
        _ => tesseract(&source, kind, first, &scratch.0, deadline)?
            .into_iter()
            .map(|text| Map::from_iter([("tesseract".to_string(), Value::String(text))]))
            .collect(),
    };
    let used: Vec<&str> = pages.first().map(|page| page.keys().map(String::as_str).collect()).unwrap_or_default();
    eprintln!(
        "ocr: {} {} in {:.2}s ({})",
        pages.len(),
        if pages.len() == 1 { "page" } else { "pages" },
        began.elapsed().as_secs_f64(),
        used.join(", ")
    );
    Ok(pages)
}

/// Tesseract's text, one string per page.
fn tesseract(source: &Path, kind: &str, first: Option<usize>, scratch: &Path, deadline: Instant) -> Result<Vec<String>, String> {
    if kind != "pdf" {
        let frames = batch(&[source.to_path_buf()], deadline)?;
        let count = counted(frames.len(), first, "image")?;
        return Ok(frames.into_iter().take(count).collect());
    }
    let info = program("pdfinfo", Command::new("pdfinfo").arg(source), &scratch.join("info.txt"), deadline)?;
    let count = info
        .lines()
        .find_map(|line| line.strip_prefix("Pages:"))
        .and_then(|count| count.trim().parse::<usize>().ok())
        .ok_or("ocr: `pdfinfo` gave no page count for the PDF")?;
    let count = counted(count, first, "PDF")?;
    let step = std::thread::available_parallelism().map_or(1, usize::from);
    let mut pages = Vec::with_capacity(count);
    for first in (1..=count).step_by(step) {
        let end = (first + step - 1).min(count);
        let dir = scratch.join(format!("pages-{first}"));
        std::fs::create_dir_all(&dir).map_err(|error| format!("ocr: {error}"))?;
        let mut command = Command::new("pdftoppm");
        command.args(["-f", &first.to_string(), "-l", &end.to_string(), "-scale-to", SIDE, "-gray", "-png"]);
        command.arg(source).arg(dir.join("page"));
        program("pdftoppm", &mut command, &scratch.join(format!("render-{first}.txt")), deadline)?;
        // `page-1.png` or `page-01.png`, as wide as the page count: ordered by number, not by name
        let mut images: Vec<(u64, PathBuf)> = std::fs::read_dir(&dir)
            .map_err(|error| format!("ocr: {error}"))?
            .flatten()
            .map(|entry| entry.path())
            .filter_map(|path| {
                let name = path.file_name()?.to_str()?;
                let number = name.strip_prefix("page-")?.strip_suffix(".png")?.parse().ok()?;
                Some((number, path))
            })
            .collect();
        images.sort();
        if images.len() != end + 1 - first {
            return Err(format!("ocr: `pdftoppm` rendered {} of pages {first} to {end}", images.len()));
        }
        let images: Vec<PathBuf> = images.into_iter().map(|(_, path)| path).collect();
        pages.extend(batch(&images, deadline)?);
        let _ = std::fs::remove_dir_all(&dir);
    }
    Ok(pages)
}

/// The macOS reader, built by build.rs from src/mac-ocr.swift.
#[cfg(target_os = "macos")]
const READER: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/mac-ocr"));

/// Apple Vision's text and, when it works for every page, LiveText's.
#[cfg(target_os = "macos")]
fn apple(
    source: &Path,
    kind: &str,
    first: Option<usize>,
    scratch: &Path,
    deadline: Instant,
) -> Result<Vec<Map<String, Value>>, String> {
    use std::os::unix::fs::PermissionsExt;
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
    let counted_text =
        program("mac-ocr", Command::new(&reader).arg("--count").arg(source), &scratch.join("count.txt"), deadline)?;
    let what = if kind == "pdf" { "PDF" } else { "image" };
    let count = counted_text.trim().parse::<usize>().map_err(|_| format!("ocr: could not count the {what}'s pages"))?;
    let count = counted(count, first, what)?;
    // the reader renders a batch in memory: a few pages at a time
    let step = std::thread::available_parallelism().map_or(1, usize::from).min(8);
    let mut pages: Vec<Map<String, Value>> = Vec::with_capacity(count);
    let mut live = true;
    for first in (1..=count).step_by(step) {
        let wanted: Vec<String> = (first..=(first + step - 1).min(count)).map(|page| page.to_string()).collect();
        let mut command = Command::new(&reader);
        command.args(["--pages", &wanted.join(","), "--engines", "vision,livetext"]).arg(source);
        let answer = program("mac-ocr", &mut command, &scratch.join(format!("read-{first}.json")), deadline)?;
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
    Ok(pages)
}

#[cfg(not(target_os = "macos"))]
fn apple(_: &Path, _: &str, _: Option<usize>, _: &Path, _: Instant) -> Result<Vec<Map<String, Value>>, String> {
    Err("ocr: the Apple engine needs macOS".to_string())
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
