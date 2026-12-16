//! `ocr(bytes)` for transform scripts: the text of a scanned PDF or an image, one string per page.
//!
//! The engine is Tesseract, run as the `tesseract` program, with poppler's `pdfinfo` counting a
//! PDF's pages and `pdftoppm` turning them into images first. They install from Homebrew on the
//! macOS mining node (`brew install tesseract poppler`) and from apt on Linux and CI
//! (`apt-get install tesseract-ocr poppler-utils`). Running them as programs keeps the static
//! elephant-cli binaries free of C libraries; a machine that never calls `ocr` needs neither.
//!
//! What a document may cost is bounded: at most `PAGES` pages, each rendered with its long side at
//! `SIDE` pixels, a batch of pages at a time, each batch deleted once read. Every program is
//! stopped at the caller's deadline, and the scratch directory goes with it.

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

/// The text of a PDF or an image, one string per page, in page order.
///
/// Stops at `deadline`, killing what runs. Logs the page count and the seconds taken to stderr.
/// Bytes that are neither a PDF nor an image are refused with an error that says so, never
/// answered with empty text.
pub fn pages(bytes: &[u8], deadline: Instant) -> Result<Vec<String>, String> {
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
    if kind != "pdf" {
        let pages = batch(&[source], deadline)?;
        log(pages.len(), began);
        return Ok(pages);
    }
    let info = program("pdfinfo", Command::new("pdfinfo").arg(&source), &scratch.0.join("info.txt"), deadline)?;
    let count = info
        .lines()
        .find_map(|line| line.strip_prefix("Pages:"))
        .and_then(|count| count.trim().parse::<usize>().ok())
        .ok_or("ocr: `pdfinfo` gave no page count for the PDF")?;
    if count == 0 {
        return Err("ocr: the PDF has no pages".to_string());
    }
    if count > PAGES {
        return Err(format!("ocr: the PDF has {count} pages; ocr reads at most {PAGES}"));
    }
    let step = std::thread::available_parallelism().map_or(1, usize::from);
    let mut pages = Vec::with_capacity(count);
    for first in (1..=count).step_by(step) {
        let end = (first + step - 1).min(count);
        let dir = scratch.0.join(format!("pages-{first}"));
        std::fs::create_dir_all(&dir).map_err(|error| format!("ocr: {error}"))?;
        let mut command = Command::new("pdftoppm");
        command.args(["-f", &first.to_string(), "-l", &end.to_string(), "-scale-to", SIDE, "-gray", "-png"]);
        command.arg(&source).arg(dir.join("page"));
        program("pdftoppm", &mut command, &scratch.0.join(format!("render-{first}.txt")), deadline)?;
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
    log(pages.len(), began);
    Ok(pages)
}

fn log(count: usize, began: Instant) {
    eprintln!("ocr: {count} {} in {:.2}s", if count == 1 { "page" } else { "pages" }, began.elapsed().as_secs_f64());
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
        let refused = pages(b"<html><body>not a scan</body></html>", later).unwrap_err();
        assert!(refused.contains("needs the bytes of a PDF or an image"), "{refused}");
        assert!(refused.contains("3c68746d"), "{refused}");
        assert!(pages(b"", later).unwrap_err().contains("given no bytes"));
    }
}
