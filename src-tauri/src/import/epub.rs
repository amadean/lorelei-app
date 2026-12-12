//! EPUB: the port of `from_epub` — zip + OPF spine order + NCX/nav titles + cover.
//!
//! `ebooklib` is replaced by `zip` plus a small OPF reader. The reading rules are
//! the Python ones: only spine documents, never the TOC/nav/copyright/title page,
//! Gutenberg boilerplate dropped, chapters split at headings.

use std::io::Cursor;
use std::sync::LazyLock;

use quick_xml::events::Event;
use quick_xml::Reader;
use regex::Regex;
use zip::ZipArchive;

use super::html::{blocks_to_chapters, decode_html, has_heading_doc, html_blocks_doc, DropRules};
use super::model::{Block, BlockKind, Chapter, Doc, DocKind, ImportError, ImportResult};
use super::net::{read_zip_limited, MAX_ZIP_ENTRY_BYTES, MAX_ZIP_TOTAL_BYTES};
use super::text::clean;

#[derive(Debug, Clone, Default)]
struct ManifestItem {
    id: String,
    href: String,
    media_type: String,
    properties: String,
}

#[derive(Debug, Default)]
struct Opf {
    title: String,
    author: String,
    items: Vec<ManifestItem>,
    spine: Vec<String>,
    toc_id: Option<String>,
    cover_meta_id: Option<String>,
    dir: String,
}

fn attr_value(e: &quick_xml::events::BytesStart<'_>, name: &str) -> Option<String> {
    for attr in e.attributes().flatten() {
        if attr.key.local_name().as_ref() == name.as_bytes() {
            return attr.unescape_value().ok().map(|v| v.into_owned());
        }
    }
    None
}

fn text_of(t: &quick_xml::events::BytesText<'_>) -> String {
    match t.decode() {
        Ok(cow) => quick_xml::escape::unescape(&cow).map(|c| c.into_owned()).unwrap_or_else(|_| cow.into_owned()),
        Err(_) => String::new(),
    }
}

fn parse_opf(xml: &str, dir: &str) -> Opf {
    let mut opf = Opf { dir: dir.to_string(), ..Opf::default() };
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(false);
    let mut stack: Vec<String> = Vec::new();
    let mut capture: Option<String> = None;
    let mut text_buf = String::new();

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                let name = String::from_utf8_lossy(e.name().local_name().as_ref()).to_string();
                if name == "title" && opf.title.is_empty() && stack.iter().any(|s| s == "metadata") {
                    capture = Some("title".to_string());
                    text_buf.clear();
                } else if name == "creator" && opf.author.is_empty() && stack.iter().any(|s| s == "metadata") {
                    capture = Some("creator".to_string());
                    text_buf.clear();
                } else if name == "item" {
                    opf.items.push(ManifestItem {
                        id: attr_value(&e, "id").unwrap_or_default(),
                        href: attr_value(&e, "href").unwrap_or_default(),
                        media_type: attr_value(&e, "media-type").unwrap_or_default(),
                        properties: attr_value(&e, "properties").unwrap_or_default(),
                    });
                } else if name == "itemref" {
                    if let Some(idref) = attr_value(&e, "idref") {
                        opf.spine.push(idref);
                    }
                } else if name == "spine" {
                    opf.toc_id = attr_value(&e, "toc");
                } else if name == "meta"
                    && opf.cover_meta_id.is_none()
                    && attr_value(&e, "name").as_deref() == Some("cover")
                {
                    opf.cover_meta_id = attr_value(&e, "content");
                }
                stack.push(name);
            }
            Ok(Event::Empty(e)) => {
                let name = String::from_utf8_lossy(e.name().local_name().as_ref()).to_string();
                if name == "item" {
                    opf.items.push(ManifestItem {
                        id: attr_value(&e, "id").unwrap_or_default(),
                        href: attr_value(&e, "href").unwrap_or_default(),
                        media_type: attr_value(&e, "media-type").unwrap_or_default(),
                        properties: attr_value(&e, "properties").unwrap_or_default(),
                    });
                } else if name == "itemref" {
                    if let Some(idref) = attr_value(&e, "idref") {
                        opf.spine.push(idref);
                    }
                } else if name == "meta"
                    && opf.cover_meta_id.is_none()
                    && attr_value(&e, "name").as_deref() == Some("cover")
                {
                    opf.cover_meta_id = attr_value(&e, "content");
                }
            }
            Ok(Event::Text(t)) => {
                if capture.is_some() {
                    text_buf.push_str(&text_of(&t));
                }
            }
            Ok(Event::End(_)) => {
                if let Some(what) = capture.clone() {
                    if stack.last() == Some(&what) {
                        let value = clean(&text_buf);
                        match what.as_str() {
                            "title" if opf.title.is_empty() => opf.title = value,
                            "creator" if opf.author.is_empty() => opf.author = value,
                            _ => {}
                        }
                        capture = None;
                        text_buf.clear();
                    }
                }
                stack.pop();
            }
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
    }
    opf
}

/// Decode `%XX` sequences in EPUB hrefs (preserving literal `+`).
fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok();
            if let Some(v) = hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Join an OPF href onto the OPF's own directory, resolving `..` and `./`.
fn resolve(dir: &str, href: &str) -> String {
    let href = percent_decode(href.split('#').next().unwrap_or(""));
    let mut parts: Vec<&str> = if dir.is_empty() {
        Vec::new()
    } else {
        dir.split('/').filter(|s| !s.is_empty()).collect()
    };
    for seg in href.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    parts.join("/")
}

fn read_zip_entry(archive: &mut ZipArchive<Cursor<&[u8]>>, name: &str, budget: &mut u64) -> Option<Vec<u8>> {
    if let Ok(f) = archive.by_name(name) {
        if let Ok(buf) = read_zip_limited(f, MAX_ZIP_ENTRY_BYTES, budget) {
            return Some(buf);
        }
        return None;
    }
    // case-insensitive fallback (some EPUBs ship a differently-cased href)
    let lower = name.to_lowercase();
    let found = archive.file_names().find(|n| n.to_lowercase() == lower).map(|s| s.to_string())?;
    let f = archive.by_name(&found).ok()?;
    read_zip_limited(f, MAX_ZIP_ENTRY_BYTES, budget).ok()
}

/// Titles from the NCX or the nav document, keyed by resolved zip path.
fn toc_titles(archive: &mut ZipArchive<Cursor<&[u8]>>, opf: &Opf, budget: &mut u64) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    // NCX first: id from the spine's toc attribute, else any .ncx manifest item.
    let ncx_item = opf
        .items
        .iter()
        .find(|i| Some(&i.id) == opf.toc_id.as_ref())
        .or_else(|| opf.items.iter().find(|i| i.media_type.contains("dtbncx") || i.href.to_lowercase().ends_with(".ncx")));
    if let Some(item) = ncx_item {
        let path = resolve(&opf.dir, &item.href);
        if let Some(bytes) = read_zip_entry(archive, &path, budget) {
            let xml = decode_html(&bytes);
            let dir = parent_dir(&path);
            let mut reader = Reader::from_str(&xml);
            reader.config_mut().trim_text(true);
            let mut label = String::new();
            let mut in_text = false;
            loop {
                match reader.read_event() {
                    Ok(Event::Start(e)) => {
                        let name = e.name().local_name();
                        if name.as_ref() == b"text" {
                            in_text = true;
                            label.clear();
                        } else if name.as_ref() == b"content" {
                            if let Some(src) = attr_value(&e, "src") {
                                out.push((resolve(&dir, &src), clean(&label)));
                            }
                        }
                    }
                    Ok(Event::Empty(e)) => {
                        if e.name().local_name().as_ref() == b"content" {
                            if let Some(src) = attr_value(&e, "src") {
                                out.push((resolve(&dir, &src), clean(&label)));
                            }
                        }
                    }
                    Ok(Event::Text(t)) if in_text => label.push_str(&text_of(&t)),
                    Ok(Event::End(e)) if e.name().local_name().as_ref() == b"text" => in_text = false,
                    Ok(Event::Eof) => break,
                    Err(_) => break,
                    _ => {}
                }
            }
        }
    }
    if out.is_empty() {
        if let Some(item) = opf
            .items
            .iter()
            .find(|i| i.properties.split_whitespace().any(|p| p == "nav") || i.href.to_lowercase().ends_with("nav.xhtml"))
        {
            let path = resolve(&opf.dir, &item.href);
            if let Some(bytes) = read_zip_entry(archive, &path, budget) {
                let html = decode_html(&bytes);
                let soup = scraper::Html::parse_document(&html);
                let sel = scraper::Selector::parse("nav a").expect("selector");
                let dir = parent_dir(&path);
                for a in soup.select(&sel) {
                    if let Some(href) = a.value().attr("href") {
                        let title = clean(&a.text().collect::<String>());
                        out.push((resolve(&dir, href), title));
                    }
                }
            }
        }
    }
    out
}

/// True when a spine href's filename segments indicate front/back matter boilerplate.
fn is_boilerplate_href(href: &str) -> bool {
    let fname = href.rsplit('/').next().unwrap_or(href).to_lowercase();
    let stem = fname.split('.').next().unwrap_or(&fname);
    stem.split(['-', '_'])
        .any(|tok| matches!(tok, "toc" | "nav" | "copyright" | "titlepage" | "wrap0000"))
        || stem == "title_page"
}

fn parent_dir(path: &str) -> String {
    match path.rfind('/') {
        Some(i) => path[..i].to_string(),
        None => String::new(),
    }
}

static SECTION_WORDS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(contents|table of contents)$").unwrap());
static GUTENBERG_TAIL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)project gutenberg (license|ebook)").unwrap());

pub fn from_epub(data: &[u8], filename: &str) -> ImportResult<Doc> {
    let cursor = Cursor::new(data);
    let mut archive = ZipArchive::new(cursor).map_err(|_| ImportError::new("Could not open that EPUB (BadZipFile)."))?;
    let mut budget = MAX_ZIP_TOTAL_BYTES;

    let container = read_zip_entry(&mut archive, "META-INF/container.xml", &mut budget)
        .ok_or_else(|| ImportError::new("Could not open that EPUB (BadZipFile)."))?;
    let container_xml = decode_html(&container);
    let opf_path = opf_path_from_container(&container_xml)
        .ok_or_else(|| ImportError::new("Could not open that EPUB (BadZipFile)."))?;
    let opf_bytes = read_zip_entry(&mut archive, &opf_path, &mut budget)
        .ok_or_else(|| ImportError::new("Could not open that EPUB (BadZipFile)."))?;
    let opf_xml = decode_html(&opf_bytes);
    let dir = parent_dir(&opf_path);
    let opf = parse_opf(&opf_xml, &dir);

    let stem = std::path::Path::new(filename)
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    let title = if opf.title.is_empty() {
        if stem.is_empty() { "Untitled book".to_string() } else { stem }
    } else {
        opf.title.clone()
    };
    let author = opf.author.clone();

    // cover: properties="cover-image" wins, else EPUB 2 <meta name="cover">, else image named cover
    let cover_item = opf
        .items
        .iter()
        .find(|i| i.properties.split_whitespace().any(|p| p == "cover-image"))
        .or_else(|| {
            opf.cover_meta_id
                .as_ref()
                .and_then(|cid| opf.items.iter().find(|i| &i.id == cid && i.media_type.starts_with("image/")))
        })
        .or_else(|| {
            opf.items.iter().find(|i| {
                i.media_type.starts_with("image/")
                    && (i.href.to_lowercase().contains("cover") || i.id.to_lowercase().contains("cover"))
            })
        });
    let mut cover = None;
    let mut cover_ext = "jpg".to_string();
    if let Some(item) = cover_item {
        let path = resolve(&opf.dir, &item.href);
        if let Some(bytes) = read_zip_entry(&mut archive, &path, &mut budget) {
            cover_ext = path
                .rsplit_once('.')
                .map(|(_, ext)| ext.to_lowercase())
                .filter(|e| matches!(e.as_str(), "jpg" | "jpeg" | "png" | "webp" | "gif"))
                .unwrap_or_else(|| "jpg".to_string());
            cover = Some(bytes);
        }
    }

    let nav = toc_titles(&mut archive, &opf, &mut budget);
    let epub_rules = DropRules::epub();
    let mut blocks: Vec<Block> = Vec::new();

    for idref in &opf.spine {
        let Some(item) = opf.items.iter().find(|i| &i.id == idref) else { continue };
        let mt = item.media_type.to_lowercase();
        if !(mt.contains("xhtml") || mt.contains("html") || mt.is_empty()) {
            continue;
        }
        if is_boilerplate_href(&item.href) {
            continue;
        }
        let path = resolve(&opf.dir, &item.href);
        let Some(bytes) = read_zip_entry(&mut archive, &path, &mut budget) else { continue };
        let html = decode_html(&bytes);
        let soup = scraper::Html::parse_document(&html);
        let doc_blocks = html_blocks_doc(&soup, &epub_rules);
        if doc_blocks.is_empty() {
            continue;
        }
        if doc_blocks[0].kind != BlockKind::H && !has_heading_doc(&soup, &epub_rules) && !blocks.is_empty() {
            let heading_count = blocks.iter().filter(|b| b.kind == BlockKind::H).count();
            let nav_title = nav
                .iter()
                .find(|(p, _)| p == &path || p.eq_ignore_ascii_case(&path))
                .map(|(_, t)| t.clone())
                .filter(|t| !t.is_empty());
            blocks.push(Block::h(nav_title.unwrap_or_else(|| format!("Section {}", heading_count + 1))));
        }
        blocks.extend(doc_blocks);
    }

    blocks.retain(|b| !SECTION_WORDS.is_match(&b.text));
    if !blocks.iter().any(|b| b.kind != BlockKind::H) {
        return Err(ImportError::new("That EPUB has no readable text (it may be DRM-protected)."));
    }
    let mut chapters: Vec<Chapter> = blocks_to_chapters(blocks, &title);
    // Drop front-matter chapters that are only a heading, and Gutenberg's license tail.
    chapters.retain(|c| c.blocks.iter().any(|b| b.kind != BlockKind::H));
    chapters.retain(|c| !GUTENBERG_TAIL.is_match(&c.title));
    Ok(Doc { title, author, kind: DocKind::Epub, cover, cover_ext, chapters, ..Doc::default() })
}

fn opf_path_from_container(xml: &str) -> Option<String> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) | Ok(Event::Empty(e)) => {
                if e.name().local_name().as_ref() == b"rootfile" {
                    if let Some(path) = attr_value(&e, "full-path") {
                        return Some(path);
                    }
                }
            }
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    /// A minimal EPUB: one spine document with no heading of its own.
    fn build_epub(with_nav: bool) -> Vec<u8> {
        let mut buf = Vec::new();
        {
            let mut zip = zip::ZipWriter::new(std::io::Cursor::new(&mut buf));
            let stored = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
            let deflated = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
            zip.start_file("mimetype", stored).unwrap();
            zip.write_all(b"application/epub+zip").unwrap();
            zip.start_file("META-INF/container.xml", deflated).unwrap();
            zip.write_all(
                br#"<?xml version="1.0"?><container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container"><rootfiles><rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/></rootfiles></container>"#,
            )
            .unwrap();
            let nav_item = if with_nav {
                r#"<item id="nav" href="nav.xhtml" media-type="application/xhtml+xml" properties="nav"/>"#
            } else {
                ""
            };
            let _ = nav_item;
            zip.start_file("OEBPS/content.opf", deflated).unwrap();
            zip.write_all(
                format!(
                    r#"<?xml version="1.0"?><package xmlns="http://www.idpf.org/2007/opf" version="3.0" unique-identifier="uid"><metadata xmlns:dc="http://purl.org/dc/elements/1.1/"><dc:identifier id="uid">x</dc:identifier><dc:title>Preface Book</dc:title><dc:creator>A. Writer</dc:creator></metadata><manifest><item id="c1" href="c1.xhtml" media-type="application/xhtml+xml"/><item id="c2" href="c2.xhtml" media-type="application/xhtml+xml"/>{nav_item}</manifest><spine><itemref idref="c1"/><itemref idref="c2"/></spine></package>"#
                )
                .as_bytes(),
            )
            .unwrap();
            zip.start_file("OEBPS/c1.xhtml", deflated).unwrap();
            zip.write_all(
                br#"<?xml version="1.0"?><html xmlns="http://www.w3.org/1999/xhtml"><head><title>c1</title></head><body><h1>Opening</h1><p>First line of the book.</p></body></html>"#,
            )
            .unwrap();
            zip.start_file("OEBPS/c2.xhtml", deflated).unwrap();
            zip.write_all(
                br#"<?xml version="1.0"?><html xmlns="http://www.w3.org/1999/xhtml"><head><title>c2</title></head><body><p>A later section that carries no heading of its own.</p></body></html>"#,
            )
            .unwrap();
            if with_nav {
                zip.start_file("OEBPS/nav.xhtml", deflated).unwrap();
                zip.write_all(
                    br#"<?xml version="1.0"?><html xmlns="http://www.w3.org/1999/xhtml" xmlns:epub="http://www.idpf.org/2007/ops"><head><title>nav</title></head><body><nav epub:type="toc"><ol><li><a href="c1.xhtml">Opening</a></li><li><a href="c2.xhtml">Second Part</a></li></ol></nav></body></html>"#,
                )
                .unwrap();
            }
            zip.finish().unwrap();
        }
        buf
    }

    #[test]
    fn nav_title_names_a_chapter_that_has_no_heading() {
        let doc = from_epub(&build_epub(true), "preface.epub").expect("epub with nav");
        assert_eq!(doc.title, "Preface Book");
        assert_eq!(doc.author, "A. Writer");
        assert_eq!(doc.chapters.len(), 2);
        assert_eq!(doc.chapters[0].title, "Opening");
        assert_eq!(doc.chapters[1].title, "Second Part");
        assert_eq!(doc.chapters[1].blocks[0].kind, BlockKind::H);
        assert_eq!(doc.chapters[1].blocks[0].text, "Second Part");
    }

    #[test]
    fn without_a_nav_the_first_document_still_reads() {
        let doc = from_epub(&build_epub(false), "plain.epub").expect("epub without nav");
        // no nav title to borrow: the second document gets the Python "Section N" heading
        assert_eq!(doc.chapters.len(), 2);
        assert_eq!(doc.chapters[0].title, "Opening");
        assert_eq!(doc.chapters[1].title, "Section 2");
        assert_eq!(doc.chapters[1].blocks[0].text, "Section 2");
    }
}
