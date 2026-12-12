//! DOCX: the port of `from_docx` — zip + `word/document.xml` paragraphs,
//! headings by style, plus `docProps/core.xml` for title and author.
//!
//! `python-docx` is replaced by a small reader: `d.paragraphs` is every `w:p`
//! outside a table, `p.text` is its runs' text, and `p.style.name` comes from
//! `word/styles.xml`.

use std::collections::HashMap;
use std::io::Cursor;

use quick_xml::events::Event;
use quick_xml::Reader;
use zip::ZipArchive;

use super::html::blocks_to_chapters;
use super::model::{Block, Doc, DocKind, ImportError, ImportResult};
use super::net::{read_zip_limited, MAX_ZIP_ENTRY_BYTES, MAX_ZIP_TOTAL_BYTES};
use super::text::clean;

fn read_entry(archive: &mut ZipArchive<Cursor<&[u8]>>, name: &str, budget: &mut u64) -> Option<Vec<u8>> {
    let f = archive.by_name(name).ok()?;
    read_zip_limited(f, MAX_ZIP_ENTRY_BYTES, budget).ok()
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

#[derive(Debug, Default)]
struct Paragraph {
    style_id: String,
    text: String,
    in_table: bool,
}

fn parse_document(xml: &str) -> Vec<Paragraph> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(false);
    let mut stack: Vec<String> = Vec::new();
    let mut paras: Vec<Paragraph> = Vec::new();
    // Stack of open `<w:p>` elements so nested textbox paragraphs never clobber an outer `<w:p>`.
    let mut open_paras: Vec<(usize, Paragraph)> = Vec::new();
    let mut in_text = 0usize;
    let mut in_fallback = 0usize;

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                let name = String::from_utf8_lossy(e.name().local_name().as_ref()).to_string();
                if name == "Fallback" {
                    in_fallback += 1;
                } else if in_fallback == 0 {
                    match name.as_str() {
                        "p" => {
                            let in_table = stack.iter().any(|s| s == "tbl");
                            open_paras.push((stack.len(), Paragraph { in_table, ..Paragraph::default() }));
                        }
                        "pStyle" => {
                            if let (Some((_, p)), Some(val)) = (open_paras.last_mut(), attr_value(&e, "val")) {
                                p.style_id = val;
                            }
                        }
                        "t" => in_text += 1,
                        "tab" => {
                            if let Some((_, p)) = open_paras.last_mut() {
                                p.text.push('\t');
                            }
                        }
                        "br" | "cr" => {
                            if let Some((_, p)) = open_paras.last_mut() {
                                p.text.push('\n');
                            }
                        }
                        _ => {}
                    }
                }
                stack.push(name);
            }
            Ok(Event::Empty(e)) => {
                if in_fallback == 0 {
                    let name = String::from_utf8_lossy(e.name().local_name().as_ref()).to_string();
                    match name.as_str() {
                        "pStyle" => {
                            if let (Some((_, p)), Some(val)) = (open_paras.last_mut(), attr_value(&e, "val")) {
                                p.style_id = val;
                            }
                        }
                        "tab" => {
                            if let Some((_, p)) = open_paras.last_mut() {
                                p.text.push('\t');
                            }
                        }
                        "br" | "cr" => {
                            if let Some((_, p)) = open_paras.last_mut() {
                                p.text.push('\n');
                            }
                        }
                        _ => {}
                    }
                }
            }
            Ok(Event::Text(t)) => {
                if in_fallback == 0 && in_text > 0 {
                    if let Some((_, p)) = open_paras.last_mut() {
                        p.text.push_str(&text_of(&t));
                    }
                }
            }
            Ok(Event::End(e)) => {
                let name = String::from_utf8_lossy(e.name().local_name().as_ref()).to_string();
                if name == "Fallback" && in_fallback > 0 {
                    in_fallback -= 1;
                } else if in_fallback == 0 {
                    if name == "t" && in_text > 0 {
                        in_text -= 1;
                    }
                    if name == "p" {
                        if let Some((depth, _)) = open_paras.last() {
                            if stack.len() == *depth + 1 {
                                let (_, p) = open_paras.pop().unwrap();
                                paras.push(p);
                            }
                        }
                    }
                }
                stack.pop();
            }
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
    }
    paras
}

fn parse_styles(xml: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    let mut current: Option<String> = None;
    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                let name = e.name().local_name();
                if name.as_ref() == b"style" {
                    current = attr_value(&e, "styleId");
                } else if name.as_ref() == b"name" {
                    if let (Some(id), Some(val)) = (current.clone(), attr_value(&e, "val")) {
                        map.entry(id).or_insert(val);
                    }
                }
            }
            Ok(Event::Empty(e)) => {
                if e.name().local_name().as_ref() == b"name" {
                    if let (Some(id), Some(val)) = (current.clone(), attr_value(&e, "val")) {
                        map.entry(id).or_insert(val);
                    }
                }
            }
            Ok(Event::End(e)) if e.name().local_name().as_ref() == b"style" => current = None,
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
    }
    map
}

fn parse_core(xml: &str) -> (String, String) {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(false);
    let mut title = String::new();
    let mut author = String::new();
    let mut capture: Option<&'static str> = None;
    let mut buf = String::new();
    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                let name = e.name().local_name();
                if name.as_ref() == b"title" && title.is_empty() {
                    capture = Some("title");
                    buf.clear();
                } else if name.as_ref() == b"creator" && author.is_empty() {
                    capture = Some("author");
                    buf.clear();
                }
            }
            Ok(Event::Text(t)) if capture.is_some() => buf.push_str(&text_of(&t)),
            Ok(Event::End(e)) => {
                let name = e.name().local_name();
                if let Some(what) = capture {
                    if (what == "title" && name.as_ref() == b"title") || (what == "author" && name.as_ref() == b"creator") {
                        let value = clean(&buf);
                        if what == "title" {
                            title = value;
                        } else {
                            author = value;
                        }
                        capture = None;
                    }
                }
            }
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
    }
    (title, author)
}

/// `Heading1` -> `Heading 1`, so a missing styles.xml still finds headings.
fn style_name(styles: &HashMap<String, String>, id: &str) -> String {
    if let Some(name) = styles.get(id) {
        return name.to_lowercase();
    }
    let lower = id.to_lowercase();
    if let Some(rest) = lower.strip_prefix("heading") {
        return format!("heading {}", rest);
    }
    lower
}

pub fn from_docx(data: &[u8], filename: &str) -> ImportResult<Doc> {
    let mut archive =
        ZipArchive::new(Cursor::new(data)).map_err(|_| ImportError::new("Could not open that Word file (PackageNotFoundError)."))?;
    let mut budget = MAX_ZIP_TOTAL_BYTES;
    let document = read_entry(&mut archive, "word/document.xml", &mut budget)
        .ok_or_else(|| ImportError::new("Could not open that Word file (PackageNotFoundError)."))?;
    let styles = read_entry(&mut archive, "word/styles.xml", &mut budget)
        .map(|b| parse_styles(&String::from_utf8_lossy(&b)))
        .unwrap_or_default();
    let (mut title, author) = read_entry(&mut archive, "docProps/core.xml", &mut budget)
        .map(|b| parse_core(&String::from_utf8_lossy(&b)))
        .unwrap_or_default();

    let stem = std::path::Path::new(filename)
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    if title.is_empty() {
        title = if stem.is_empty() { "Untitled document".to_string() } else { stem };
    }

    let mut blocks: Vec<Block> = Vec::new();
    for p in parse_document(&String::from_utf8_lossy(&document)) {
        if p.in_table {
            continue; // python-docx's `document.paragraphs` skips table cells
        }
        let text = clean(&p.text);
        if text.is_empty() {
            continue;
        }
        let style = style_name(&styles, &p.style_id);
        if style.starts_with("heading") || style == "title" {
            blocks.push(Block::h(text));
        } else if style.contains("quote") {
            blocks.push(Block::q(text));
        } else {
            blocks.push(Block::p(text));
        }
    }
    if blocks.is_empty() {
        return Err(ImportError::new("That Word file is empty."));
    }
    let chapters = blocks_to_chapters(blocks, &title);
    Ok(Doc { title, author, kind: DocKind::Docx, chapters, ..Doc::default() })
}
