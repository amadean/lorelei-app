//! Golden comparison against the Python reference.
//!
//! Every fixture was run through `lorelei.extract` (`dump_golden.py`) and the
//! result stored in `tests/fixtures/import/golden/<format>.json`. Here the Rust
//! importer must reproduce it paragraph by paragraph; whitespace is normalised,
//! everything else (block kind, skip flag, order, chapter titles) must match.
//!
//! Each test prints the match percentage. The suite fails below 95%.

use std::path::{Path, PathBuf};

use lorelei_lib::import::{from_docx, from_epub, from_html, from_pdf, from_text, Block, Doc};
use serde::Deserialize;

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/import").join(name)
}

fn read(name: &str) -> Vec<u8> {
    std::fs::read(fixture(name)).unwrap_or_else(|e| panic!("fixture {name}: {e}"))
}

#[derive(Debug, Deserialize)]
struct GoldenBlock {
    kind: String,
    text: String,
    #[serde(default)]
    skip: bool,
}

#[derive(Debug, Deserialize)]
struct GoldenChapter {
    title: String,
    blocks: Vec<GoldenBlock>,
}

#[derive(Debug, Deserialize)]
struct Golden {
    title: String,
    author: String,
    chapters: Vec<GoldenChapter>,
}

fn load_golden(name: &str) -> Golden {
    let raw = read(&format!("golden/{name}.json"));
    serde_json::from_slice(&raw).unwrap_or_else(|e| panic!("golden {name}: {e}"))
}

/// Whitespace normalisation, the only licence the comparison takes.
fn norm(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

struct Match {
    matched: usize,
    total: usize,
    first_miss: Option<String>,
}

impl Match {
    fn pct(&self) -> f64 {
        if self.total == 0 {
            100.0
        } else {
            self.matched as f64 * 100.0 / self.total as f64
        }
    }
}

fn flatten(doc: &Doc) -> Vec<(String, String, bool)> {
    doc.chapters
        .iter()
        .flat_map(|c| c.blocks.iter().map(|b: &Block| (b.kind.as_str().to_string(), norm(&b.text), b.skip)))
        .collect()
}

fn compare(doc: &Doc, golden: &Golden) -> Match {
    let ours = flatten(doc);
    let theirs: Vec<(String, String, bool)> = golden
        .chapters
        .iter()
        .flat_map(|c| c.blocks.iter().map(|b| (b.kind.clone(), norm(&b.text), b.skip)))
        .collect();
    let total = theirs.len().max(ours.len());
    let mut matched = 0;
    let mut first_miss = None;
    for i in 0..total {
        match (ours.get(i), theirs.get(i)) {
            (Some(a), Some(b)) if a == b => matched += 1,
            (a, b) => {
                if first_miss.is_none() {
                    first_miss = Some(format!("block {i}: rust={a:?} python={b:?}"));
                }
            }
        }
    }
    if norm(&doc.title) != norm(&golden.title) && first_miss.is_none() {
        first_miss = Some(format!("title: rust={:?} python={:?}", doc.title, golden.title));
    }
    if norm(&doc.author) != norm(&golden.author) && first_miss.is_none() {
        first_miss = Some(format!("author: rust={:?} python={:?}", doc.author, golden.author));
    }
    if doc.chapters.len() != golden.chapters.len() && first_miss.is_none() {
        first_miss = Some(format!("chapters: rust={} python={}", doc.chapters.len(), golden.chapters.len()));
    }
    Match { matched, total, first_miss }
}

fn assert_golden(name: &str, doc: &Doc) {
    let golden = load_golden(name);
    let m = compare(doc, &golden);
    println!(
        "golden {name}: {:.1}% identical ({}/{} blocks), rust chapters={} python chapters={}",
        m.pct(),
        m.matched,
        m.total,
        doc.chapters.len(),
        golden.chapters.len()
    );
    if let Some(miss) = &m.first_miss {
        println!("  first mismatch: {miss}");
    }
    assert!(
        m.pct() >= 95.0,
        "{name}: only {:.1}% of blocks match the Python reference (need 95%). first: {:?}",
        m.pct(),
        m.first_miss
    );
    assert_eq!(norm(&doc.title), norm(&golden.title), "{name}: title");
    assert_eq!(norm(&doc.author), norm(&golden.author), "{name}: author");
    assert_eq!(doc.chapters.len(), golden.chapters.len(), "{name}: chapter count");
    for (ours, theirs) in doc.chapters.iter().zip(golden.chapters.iter()) {
        assert_eq!(norm(&ours.title), norm(&theirs.title), "{name}: chapter title");
    }
}

#[test]
fn golden_txt() {
    let raw = String::from_utf8(read("story.txt")).expect("utf-8");
    let doc = from_text(&raw, "", "txt").expect("from_text");
    assert_golden("txt", &doc);
}

#[test]
fn golden_epub() {
    let doc = from_epub(&read("story.epub"), "story.epub").expect("from_epub");
    assert_golden("epub", &doc);
}

#[test]
fn golden_docx() {
    let doc = from_docx(&read("notes.docx"), "notes.docx").expect("from_docx");
    assert_golden("docx", &doc);
}

#[test]
fn golden_pdf() {
    let doc = from_pdf(&read("report.pdf"), "report.pdf").expect("from_pdf");
    assert_golden("pdf", &doc);
}

#[test]
fn golden_html() {
    let doc = from_html(&read("article.html"), "").expect("from_html");
    assert_golden("html", &doc);
}
