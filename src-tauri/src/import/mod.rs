//! Importers: turn files, links and pasted text into clean, speakable chapters.
//!
//! This is the Rust port of `ref-python/extract.py` (plus the Gutenberg Discover
//! half of `server.py`). Every importer returns a [`Doc`]: title, author, optional
//! cover bytes and a list of chapters, each a list of [`Block`]s where the kind is
//! `h` (heading), `p` (paragraph) or `q` (quote). Clutter that should be shown but
//! not read (page numbers, running headers, reference lists) is removed or flagged
//! here so the player never has to guess.
//!
//! ```no_run
//! use lorelei_lib::import::{from_file, from_text};
//!
//! let doc = from_text("Chapter I\n\nIt was a dark and stormy night.", "", "paste").unwrap();
//! assert_eq!(doc.chapters.len(), 1);
//!
//! let bytes = std::fs::read("book.epub").unwrap();
//! let doc = from_file(&bytes, "book.epub").unwrap();
//! println!("{} ({} chapters)", doc.title, doc.chapters.len());
//! ```
//!
//! Not ported in v1: OCR (scanned PDFs, photos), the PDF page-1 raster cover, and
//! trafilatura's exact article model (a readability-style main-content pick stands
//! in). Each one returns a clear error or a documented omission instead of guessing.

pub mod docx;
pub mod epub;
pub mod gutenberg;
pub mod html;
pub mod model;
pub mod net;
pub mod pdf;
pub mod text;
pub mod web;

pub use docx::from_docx;
pub use epub::from_epub;
pub use gutenberg::{add as gutenberg_add, discover as gutenberg_discover, parse_opds, DiscoverItem, DiscoverPage};
pub use html::from_html;
pub use model::{Block, BlockKind, Chapter, Doc, DocKind, ImportError, ImportResult};
pub use pdf::from_pdf;
pub use text::{clean, from_markdown, from_text, guess_gutenberg_meta};
pub use web::{from_url, from_x, tidy_web};

use std::path::Path;

/// Images need OCR; v1 does not ship it.
pub fn from_image(_data: &[u8], _filename: &str) -> ImportResult<Doc> {
    Err(ImportError::new("Images need OCR, which this app does not do yet."))
}

/// Dispatch on the file extension and the magic bytes, in the same order as Python.
pub fn from_file(data: &[u8], filename: &str) -> ImportResult<Doc> {
    let path = Path::new(filename);
    let ext = path.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
    let head = &data[..data.len().min(8)];
    let head100 = &data[..data.len().min(100)];

    if ext == "pdf" || head.starts_with(b"%PDF") {
        return from_pdf(data, filename);
    }
    if ext == "epub" || (head.starts_with(b"PK") && contains(head100, b"mimetypeapplication/epub")) {
        return from_epub(data, filename);
    }
    if ext == "docx" {
        return from_docx(data, filename);
    }
    if matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "webp" | "tif" | "tiff" | "bmp" | "gif") {
        return from_image(data, filename);
    }
    if matches!(ext.as_str(), "html" | "htm" | "xhtml") {
        let stem = path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
        return from_html(data, &stem);
    }
    let text = match std::str::from_utf8(data) {
        Ok(t) => t.to_string(),
        Err(_) => encoding_rs::WINDOWS_1252.decode(data).0.into_owned(),
    };
    let kind = if matches!(ext.as_str(), "md" | "markdown") { "md" } else { "txt" };
    let stem = path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    let title = if kind == "txt" { stem.replace('_', " ") } else { String::new() };
    let mut doc = from_text(&text, &title, kind)?;
    if kind == "txt" && (doc.title.is_empty() || doc.title == stem) {
        let cleaned = stem.replace('_', " ").replace('-', " ");
        if !cleaned.trim().is_empty() {
            doc.title = cleaned.trim().to_string();
        }
    }
    Ok(doc)
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}
