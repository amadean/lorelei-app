//! Per-format behaviour tests for the importers (the ported `ref-python` rules),
//! a property test for text fidelity, and the two live network checks (ignored).

use std::path::{Path, PathBuf};

use lorelei_lib::import::{
    from_docx, from_epub, from_file, from_html, from_pdf, from_text, guess_gutenberg_meta, parse_opds, BlockKind,
    Doc, DocKind,
};

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/import").join(name)
}

fn read(name: &str) -> Vec<u8> {
    std::fs::read(fixture(name)).unwrap_or_else(|e| panic!("fixture {name}: {e}"))
}

fn all_text(doc: &Doc) -> String {
    doc.chapters
        .iter()
        .flat_map(|c| c.blocks.iter())
        .map(|b| b.text.as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

// ---------------------------------------------------------------- txt / markdown

#[test]
fn txt_gutenberg_trim_and_chapters() {
    let raw = String::from_utf8(read("story.txt")).expect("utf-8");
    let doc = from_text(&raw, "", "txt").expect("from_text");
    assert_eq!(doc.kind, DocKind::Txt);
    assert_eq!(doc.title, "The Works of Edgar Allan Poe");
    assert_eq!(doc.chapters.len(), 27);
    assert!(!all_text(&doc).contains("START OF THE PROJECT GUTENBERG"), "licence head must be trimmed");
    assert!(!all_text(&doc).contains("END OF THE PROJECT GUTENBERG"), "licence tail must be trimmed");
    // first readable paragraph of the first chapter
    let first_p = doc.chapters[0].blocks.iter().find(|b| b.kind == BlockKind::P).expect("paragraph");
    assert!(first_p.text.starts_with("The Works of Edgar Allan Poe"), "{:?}", first_p.text);
    // chapter 3 is a story title, found by the all-caps heading rule
    assert_eq!(doc.chapters[2].title, "THE PURLOINED LETTER");
}

#[test]
fn txt_empty_is_a_plain_error() {
    let err = from_text("   \n\n  ", "", "txt").unwrap_err();
    assert_eq!(err.0, "That text is empty.");
}

#[test]
fn markdown_headings_make_chapters() {
    let md = "# Title\n\nIntro line.\n\n## One\n\nFirst para with **bold** and a [link](https://x.y).\n\n- bullet one\n- bullet two\n\n### Sub\n\n> quoted line\n";
    let doc = from_text(md, "", "md").expect("md");
    assert_eq!(doc.kind, DocKind::Md);
    assert_eq!(doc.title, "Title");
    assert_eq!(doc.chapters.len(), 2, "h1/h2 split, h3 stays inline");
    assert_eq!(doc.chapters[0].title, "Title");
    let texts: Vec<&str> = doc.chapters[1].blocks.iter().map(|b| b.text.as_str()).collect();
    assert!(texts.contains(&"First para with bold and a link."), "{texts:?}");
    assert!(texts.contains(&"bullet one"), "list items become paragraphs: {texts:?}");
    assert_eq!(doc.chapters[1].blocks.last().map(|b| b.kind), Some(BlockKind::Q), "{texts:?}");
}

#[test]
fn gutenberg_meta_from_header() {
    let raw = "Title: The Tell-Tale Heart\nAuthor: Edgar Allan Poe\n\nChapter I\n\nBody text here.\n";
    let mut doc = from_text(raw, "", "txt").expect("text");
    guess_gutenberg_meta(&mut doc, raw);
    assert_eq!(doc.title, "The Tell-Tale Heart");
    assert_eq!(doc.author, "Edgar Allan Poe");
    assert_eq!(doc.chapters[0].title, "The Tell-Tale Heart");
}

// ---------------------------------------------------------------- html

#[test]
fn html_strips_navigation_and_keeps_structure() {
    let doc = from_html(&read("article.html"), "").expect("html");
    let text = all_text(&doc);
    assert_eq!(doc.kind, DocKind::Html);
    assert_eq!(doc.title, "Why a Reader Should Not Read the Navigation — The Margin");
    assert!(!text.contains("Essays"), "nav links must be dropped");
    assert!(!text.contains("The Margin\nEssays"), "header block must be dropped");
    assert!(!text.contains("All rights reserved"), "footer must be dropped");
    assert!(!text.contains("window.dataLayer"), "script must be dropped");
    assert!(!text.contains("Other essays you may like"), "aside must be dropped");
    assert!(doc.chapters.iter().any(|c| c.blocks.iter().any(|b| b.kind == BlockKind::Q)), "blockquote kept");
    assert_eq!(doc.chapters.len(), 4);
}

#[test]
fn html_without_text_is_a_plain_error() {
    let err = from_html(b"<html><body><nav>menu</nav><script>x()</script></body></html>", "").unwrap_err();
    assert_eq!(err.0, "No readable text found in that page.");
}

#[test]
fn html_layout_tables_fall_back_to_br_paragraphs() {
    let page = br#"<html><head><title>Old page</title></head><body><table><tr><td>
        <font size=3>First paragraph of an old page.<br><br>
        Second paragraph, still in the same cell.<br><br>
        Notes<br><br>[1] An endnote body.<br><br>Thanks to everyone who read this.</font>
    </td></tr></table></body></html>"#;
    let doc = from_html(page, "").expect("old page");
    let blocks: Vec<_> = doc.chapters.iter().flat_map(|c| c.blocks.iter()).collect();
    assert_eq!(blocks.len(), 5, "{blocks:?}");
    assert_eq!(blocks[0].text, "First paragraph of an old page.");
    assert_eq!(blocks[2].kind, BlockKind::H);
    assert!(blocks[2].skip, "a notes heading and everything after it is dimmed");
    assert!(blocks[3].skip && blocks[4].skip);
}

// ---------------------------------------------------------------- epub

#[test]
fn epub_title_author_cover_and_chapters() {
    let doc = from_epub(&read("story.epub"), "story.epub").expect("epub");
    assert_eq!(doc.kind, DocKind::Epub);
    assert_eq!(doc.title, "Tales");
    assert_eq!(doc.author, "Edgar Allan Poe");
    assert_eq!(doc.cover_ext, "jpg");
    let cover = doc.cover.as_ref().expect("cover bytes");
    assert!(cover.starts_with(&[0xFF, 0xD8]), "jpeg magic");
    assert_eq!(doc.chapters.len(), 3);
    assert_eq!(doc.chapters[0].title, "The Tell-Tale Heart");
    let first_p = doc.chapters[0].blocks.iter().find(|b| b.kind == BlockKind::P).expect("paragraph");
    assert!(first_p.text.starts_with("True!—nervous"), "{:?}", first_p.text);
    // the copyright page and title page never reach the reader
    assert!(!all_text(&doc).contains("use of anyone anywhere at no cost"));
}

#[test]
fn epub_not_a_zip_is_a_plain_error() {
    let err = from_epub(b"not a zip at all", "broken.epub").unwrap_err();
    assert_eq!(err.0, "Could not open that EPUB (BadZipFile).");
}

// ---------------------------------------------------------------- docx

#[test]
fn docx_headings_quotes_and_metadata() {
    let doc = from_docx(&read("notes.docx"), "notes.docx").expect("docx");
    assert_eq!(doc.kind, DocKind::Docx);
    assert_eq!(doc.title, "Reading Notes");
    assert_eq!(doc.author, "Makise Kurisu");
    assert_eq!(doc.chapters.len(), 4);
    let quote = doc
        .chapters
        .iter()
        .flat_map(|c| c.blocks.iter())
        .find(|b| b.kind == BlockKind::Q)
        .expect("quote style");
    assert_eq!(quote.text, "The heart is not guilt. It is the sound of being watched.");
    assert_eq!(doc.chapters[1].title, "The Tell-Tale Heart");
}

// ---------------------------------------------------------------- pdf

#[test]
fn pdf_running_header_and_page_numbers_are_dropped() {
    let doc = from_pdf(&read("report.pdf"), "report.pdf").expect("pdf");
    let text = all_text(&doc);
    assert_eq!(doc.kind, DocKind::Pdf);
    assert_eq!(doc.title, "Quarterly Notes");
    assert_eq!(doc.author, "Makise Kurisu");
    assert!(!text.contains("QUARTERLY NOTES 2024"), "repeated running header must go: {text}");
    for block in doc.chapters.iter().flat_map(|c| c.blocks.iter()) {
        assert!(!block.text.trim().is_empty());
        assert!(!matches!(block.text.trim(), "1" | "2" | "3"), "page number leaked: {block:?}");
    }
}

#[test]
fn pdf_hyphen_join_and_page_break_join() {
    let doc = from_pdf(&read("report.pdf"), "report.pdf").expect("pdf");
    let text = all_text(&doc);
    assert!(text.contains("It was an extraordinary morning"), "hyphenated line break must be joined: {text}");
    assert!(
        text.contains("and it does not stop here but keeps going into the next page"),
        "a sentence split by the page break must be joined back: {text}"
    );
    assert_eq!(doc.chapters.len(), 2, "numbered section headings split chapters");
    assert_eq!(doc.chapters[1].title, "2. Closing");
}

#[test]
fn pdf_without_text_layer_says_so() {
    let err = from_pdf(&read("scanned.pdf"), "scanned.pdf").unwrap_err();
    assert_eq!(err.0, "That PDF has no text layer (it looks scanned). OCR is not supported yet.");
}

// ---------------------------------------------------------------- dispatcher

#[test]
fn from_file_dispatches_on_magic_bytes_not_just_the_name() {
    let pdf = from_file(&read("report.pdf"), "mystery.bin").expect("magic bytes say PDF");
    assert_eq!(pdf.kind, DocKind::Pdf);
    let epub = from_file(&read("story.epub"), "noext").expect("zip with epub mimetype");
    assert_eq!(epub.kind, DocKind::Epub);
    let docx = from_file(&read("notes.docx"), "notes.docx").expect("docx");
    assert_eq!(docx.kind, DocKind::Docx);
    let html = from_file(&read("article.html"), "page.xhtml").expect("html");
    assert_eq!(html.kind, DocKind::Html);
}

#[test]
fn from_file_txt_uses_the_file_name_as_a_title() {
    let doc = from_file(b"Just one line of text.\n", "my_short-story.txt").expect("txt");
    assert_eq!(doc.title, "my short-story");
    assert_eq!(doc.chapters.len(), 1);
}

#[test]
fn from_file_image_asks_for_ocr() {
    let err = from_file(&[0x89, b'P', b'N', b'G', 0, 0, 0, 0], "page.png").unwrap_err();
    assert!(err.0.contains("OCR"), "{err:?}");
}

#[test]
fn tidy_web_dims_reference_lists() {
    let mut doc = from_html(&read("article.html"), "").expect("html");
    // from_html keeps everything; the web path is what dims the tail.
    assert!(doc.chapters.iter().any(|c| c.title == "References"));
    lorelei_lib::import::tidy_web(&mut doc);
    let refs = doc.chapters.iter().find(|c| c.title == "References").expect("references chapter");
    assert!(refs.blocks.iter().all(|b| b.skip), "everything from a junk section heading on is dimmed");
    let body = doc.chapters.first().expect("first chapter");
    assert!(body.blocks.iter().any(|b| !b.skip), "real body text stays readable");
}

// ---------------------------------------------------------------- gutenberg opds

#[test]
fn gutenberg_opds_sample_parses() {
    let xml = String::from_utf8(read("gutenberg_search.opds")).expect("utf-8");
    let page = parse_opds(&xml);
    assert!(page.items.len() >= 20, "got {}", page.items.len());
    assert!(page.next, "the fixture is page 1 of several");
    let first = &page.items[0];
    assert!(first.gid > 0);
    assert!(!first.title.is_empty());
    assert!(first.cover.ends_with(&format!("pg{}.cover.medium.jpg", first.gid)));
    assert!(
        page.items.iter().any(|i| i.author.to_lowercase().contains("austen")),
        "searching austen should return Austen"
    );
}

// ---------------------------------------------------------------- property: no lost text

proptest::proptest! {
    #![proptest_config(proptest::prelude::ProptestConfig::with_cases(64))]

    /// `from_text` may add whitespace and headings, but it must never lose a
    /// non-whitespace character of ordinary prose.
    #[test]
    fn from_text_never_loses_characters(paragraphs in proptest::collection::vec("[A-Za-z][A-Za-z ,.';]{3,60}", 1..8)) {
        let raw = paragraphs.join("\n\n");
        let doc = from_text(&raw, "T", "txt").expect("text");
        let out: String = doc
            .chapters
            .iter()
            .flat_map(|c| c.blocks.iter())
            .map(|b| b.text.as_str())
            .collect::<Vec<_>>()
            .join("");
        let want: Vec<char> = raw.chars().filter(|c| !c.is_whitespace()).collect();
        let got: Vec<char> = out.chars().filter(|c| !c.is_whitespace()).collect();
        proptest::prop_assert_eq!(got, want);
    }
}

// ---------------------------------------------------------------- live (network)

#[tokio::test]
#[ignore = "live network: paulgraham.com"]
async fn live_import_paulgraham_greatwork() {
    let doc = lorelei_lib::import::from_url("https://www.paulgraham.com/greatwork.html")
        .await
        .expect("import greatwork.html");
    let blocks = doc.block_count();
    let chars: usize = doc.chapters.iter().flat_map(|c| c.blocks.iter()).map(|b| b.text.chars().count()).sum();
    println!(
        "live greatwork: title={:?} author={:?} chapters={} blocks={} chars={}",
        doc.title,
        doc.author,
        doc.chapters.len(),
        blocks,
        chars
    );
    assert!(!doc.title.is_empty());
    assert!(blocks >= 50, "expected a full essay, got {blocks} blocks");
    assert!(chars > 10_000, "expected >10k characters, got {chars}");
}

#[tokio::test]
#[ignore = "live network: gutenberg search + download"]
async fn live_gutenberg_search_and_add() {
    let page = lorelei_lib::import::gutenberg_discover("austen", 1).await.expect("search");
    println!("live gutenberg search 'austen': {} items, next={}", page.items.len(), page.next);
    for item in page.items.iter().take(3) {
        println!("  {} — {} (gid {})", item.title, item.author, item.gid);
    }
    assert!(page.items.len() >= 10, "got {}", page.items.len());

    let gid = page.items.iter().find(|i| i.title.to_lowercase().contains("pride")).map(|i| i.gid).unwrap_or(page.items[0].gid);
    let doc = lorelei_lib::import::gutenberg_add(gid).await.expect("download");
    println!(
        "live gutenberg add: gid={} title={:?} author={:?} chapters={} blocks={} cover={}",
        gid,
        doc.title,
        doc.author,
        doc.chapters.len(),
        doc.block_count(),
        doc.cover.is_some()
    );
    assert_eq!(doc.source, format!("https://www.gutenberg.org/ebooks/{gid}"));
    assert!(!doc.chapters.is_empty());
    assert!(doc.block_count() > 100, "got {} blocks", doc.block_count());
}
