//! `ocr(bytes)` for transform scripts: the text of a scanned PDF or an image, one string per page.
//!
//! The engine is Tesseract, run as the `tesseract` program, with poppler's `pdftoppm` turning
//! each PDF page into an image first. Both install from Homebrew on the macOS mining node
//! (`brew install tesseract poppler`) and from apt on Linux and CI
//! (`apt-get install tesseract-ocr poppler-utils`). Running them as programs keeps the
//! static elephant-cli binaries free of C libraries; a machine that never calls `ocr` needs neither.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

/// Pages are rendered at this many dots per inch: what Tesseract reads best for scanned text.
const DPI: &str = "300";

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

/// Run a program, answering with what it printed, or why it could not run or what it complained of.
fn program(name: &str, package: &str, command: &mut Command) -> Result<Vec<u8>, String> {
    let ran = command.output().map_err(|error| match error.kind() {
        std::io::ErrorKind::NotFound => format!(
            "ocr needs `{name}` on PATH: install it with `brew install {package}` (macOS) or `apt-get install {}` (Linux)",
            if package == "poppler" { "poppler-utils" } else { "tesseract-ocr" }
        ),
        _ => format!("ocr could not run `{name}`: {error}"),
    })?;
    if !ran.status.success() {
        let said = String::from_utf8_lossy(&ran.stderr);
        let said = said.trim();
        return Err(format!(
            "ocr: `{name}` failed ({}){}",
            ran.status,
            if said.is_empty() { String::new() } else { format!(": {said}") }
        ));
    }
    Ok(ran.stdout)
}

/// The text Tesseract reads in one image, one string per page of it (a TIFF may hold several).
fn read(image: &Path) -> Result<Vec<String>, String> {
    // one thread per Tesseract: pages already run side by side
    let text =
        program("tesseract", "tesseract", Command::new("tesseract").arg(image).arg("stdout").env("OMP_THREAD_LIMIT", "1"))?;
    let text = String::from_utf8_lossy(&text);
    // Tesseract ends every page with a form feed, which `trim_end` takes off the last one
    Ok(text.trim_end().split('\u{c}').map(|page| page.trim().to_string()).collect())
}

/// The text of a PDF or an image, one string per page, in page order.
///
/// Logs the page count and the seconds taken to stderr. Bytes that are neither a PDF nor an
/// image are refused with an error that says so, never answered with empty text.
pub fn pages(bytes: &[u8]) -> Result<Vec<String>, String> {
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
    let images = match kind {
        "pdf" => {
            let prefix = scratch.0.join("page");
            program(
                "pdftoppm",
                "poppler",
                Command::new("pdftoppm").args(["-r", DPI, "-gray", "-png"]).arg(&source).arg(&prefix),
            )?;
            // `page-1.png` or `page-01.png`, as wide as the page count: ordered by number, not by name
            let mut found: Vec<(u64, PathBuf)> = std::fs::read_dir(&scratch.0)
                .map_err(|error| format!("ocr: {error}"))?
                .flatten()
                .map(|entry| entry.path())
                .filter_map(|path| {
                    let name = path.file_name()?.to_str()?;
                    let number = name.strip_prefix("page-")?.strip_suffix(".png")?.parse().ok()?;
                    Some((number, path))
                })
                .collect();
            found.sort();
            if found.is_empty() {
                return Err("ocr: the PDF has no pages".to_string());
            }
            found.into_iter().map(|(_, path)| path).collect()
        }
        _ => vec![source],
    };
    let workers = std::thread::available_parallelism().map_or(1, usize::from).min(images.len()).max(1);
    let chunk = images.len().div_ceil(workers);
    let read: Vec<Result<Vec<String>, String>> = std::thread::scope(|scope| {
        let running: Vec<_> = images
            .chunks(chunk)
            .map(|part| scope.spawn(move || part.iter().map(|image| read(image)).collect::<Vec<_>>()))
            .collect();
        running
            .into_iter()
            .flat_map(|thread| thread.join().unwrap_or_else(|_| vec![Err("ocr: a page reader panicked".to_string())]))
            .collect()
    });
    let pages: Vec<String> = read.into_iter().collect::<Result<Vec<_>, _>>()?.into_iter().flatten().collect();
    eprintln!(
        "ocr: {} {} in {:.2}s",
        pages.len(),
        if pages.len() == 1 { "page" } else { "pages" },
        began.elapsed().as_secs_f64()
    );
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
        let refused = pages(b"<html><body>not a scan</body></html>").unwrap_err();
        assert!(refused.contains("needs the bytes of a PDF or an image"), "{refused}");
        assert!(refused.contains("3c68746d"), "{refused}");
        assert!(pages(b"").unwrap_err().contains("given no bytes"));
    }
}
