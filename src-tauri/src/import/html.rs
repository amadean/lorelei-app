//! HTML: the port of `_strip_html_clutter`, `_html_blocks`, `_br_paragraphs`,
//! `_blocks_to_chapters` and `from_html`.
//!
//! `scraper` (html5ever) parses, then one ordered walk plays the role of
//! BeautifulSoup's "decompose the clutter, then find_all in document order".
//! Dropping a subtree is the same as `decompose()`; emitting a block for an
//! element is the same as `get_text(" ")` followed by `clean()`.

use ego_tree::NodeRef;
use scraper::{ElementRef, Html, Node};

use std::sync::LazyLock;

use regex::Regex;
use super::model::{Block, BlockKind, Chapter, Doc, DocKind, ImportError, ImportResult};
use super::text::clean;

/// Sub-trees a narrator should never read.
const CLUTTER_TAGS: &[&str] = &[
    "script", "style", "nav", "footer", "header", "aside", "form", "noscript", "svg", "figure", "img",
    "sup",
];

/// Classes that mark page numbers, captions, note markers and footnotes.
const CLUTTER_CLASSES: &[&str] = &[
    "x-ebookmaker-pageno",
    "pagenum",
    "pageno",
    "page-number",
    "caption",
    "figcaption",
    "footnote",
    "footnotes",
    "noteref",
    "fnanchor",
    "pginternal-noteref",
];

/// Extra per-format drops (EPUB boilerplate, tables of contents).
#[derive(Debug, Default, Clone)]
pub struct DropRules {
    /// Also drop `<table>` (the default) or keep it (old layout pages).
    pub drop_tables: bool,
    /// Element ids to drop (EPUB `#pg-header`, `#pg-footer`).
    pub ids: Vec<String>,
    /// Element classes to drop (EPUB `.pg-boilerplate`, `.toc`).
    pub classes: Vec<String>,
}

const MAX_DOM_DEPTH: usize = 256;

impl DropRules {
    /// EPUB boilerplate: Gutenberg wrappers, navigation and TOC pages.
    pub fn epub() -> Self {
        DropRules {
            drop_tables: true,
            ids: vec!["pg-header".into(), "pg-footer".into()],
            classes: vec!["pg-boilerplate".into(), "toc".into()],
        }
    }

    pub(crate) fn drops_element(&self, el: &ElementRef<'_>) -> bool {
        let name = el.value().name();
        if CLUTTER_TAGS.contains(&name) {
            return true;
        }
        if name == "table" && self.drop_tables {
            return true;
        }
        if name == "a" {
            let typ = el
                .value()
                .attr("epub:type")
                .or_else(|| el.value().attr("type"))
                .or_else(|| el.value().attr("role"))
                .unwrap_or("");
            if typ.contains("noteref") || typ.contains("doc-noteref") {
                return true;
            }
        }
        if let Some(id) = el.value().id() {
            if self.ids.iter().any(|x| x == id) {
                return true;
            }
        }
        for class in el.value().classes() {
            if CLUTTER_CLASSES.contains(&class) || self.classes.iter().any(|x| x == class) {
                return true;
            }
        }
        false
    }
}

/// Collect the text of a subtree the way `get_text(sep)` does: every text node in
/// document order, joined by `sep`. `<br>` becomes a newline when `br_breaks`.
fn collect_text(node: &NodeRef<'_, Node>, rules: &DropRules, br_breaks: bool, out: &mut Vec<String>, depth: usize) {
    if depth >= MAX_DOM_DEPTH {
        return;
    }
    for child in node.children() {
        match child.value() {
            Node::Text(t) => out.push(t.text.to_string()),
            Node::Element(el) => {
                let elref = ElementRef::wrap(child).expect("element");
                if rules.drops_element(&elref) {
                    continue;
                }
                let name = el.name();
                if name == "br" {
                    if br_breaks {
                        out.push("\n".to_string());
                    }
                    continue;
                }
                collect_text(&child, rules, br_breaks, out, depth + 1);
            }
            _ => {}
        }
    }
}

fn element_text(el: &ElementRef<'_>, rules: &DropRules) -> String {
    let mut parts = Vec::new();
    collect_text(el, rules, false, &mut parts, 0);
    clean(&parts.join(" "))
}

/// True when the document has any of the tags the modern walk understands outside clutter.
fn has_block_tags(root: &NodeRef<'_, Node>, rules: &DropRules, depth: usize) -> bool {
    if depth >= MAX_DOM_DEPTH {
        return false;
    }
    for child in root.children() {
        let Node::Element(el) = child.value() else { continue };
        let elref = ElementRef::wrap(child).expect("element");
        if rules.drops_element(&elref) {
            continue;
        }
        if matches!(el.name(), "p" | "h1" | "h2" | "h3" | "li" | "blockquote") {
            return true;
        }
        if has_block_tags(&child, rules, depth + 1) {
            return true;
        }
    }
    false
}

static BR_SPLIT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\n[ \t]*\n").unwrap());

/// Old-school pages (tables, `<font>`, paragraphs split by `<br><br>`): find the
/// densest text container and split it on blank lines.
fn br_paragraphs(html: &Html, rules: &DropRules) -> Vec<Block> {
    let mut best: Option<(NodeRef<'_, Node>, usize)> = None;
    for child in html.tree.root().descendants() {
        let Some(el) = ElementRef::wrap(child) else { continue };
        if !matches!(el.value().name(), "td" | "div" | "article" | "main" | "body" | "font") {
            continue;
        }
        if rules.drops_element(&el) {
            continue;
        }
        let inner = el
            .descendent_elements()
            .filter(|e| matches!(e.value().name(), "td" | "div"))
            .count();
        if inner >= 6 {
            continue;
        }
        let text = element_text(&el, rules);
        let n = text.chars().count();
        if best.as_ref().map(|(_, len)| n > *len).unwrap_or(true) {
            best = Some((child, n));
        }
    }
    let Some((node, _)) = best else { return Vec::new() };
    let mut parts = Vec::new();
    collect_text(&node, rules, true, &mut parts, 0);
    let raw = parts.join("");
    let mut out: Vec<Block> = Vec::new();
    for para in BR_SPLIT.split(&raw) {
        let p = clean(para);
        if p.chars().count() <= 1 {
            continue;
        }
        if is_notes_heading(&p) {
            out.push(Block::h(p));
            continue;
        }
        if let Some(last) = out.last_mut() {
            if last.kind == BlockKind::H && is_notes_heading(&last.text) {
                last.skip = true;
            }
        }
        if is_endnote_body(&p) {
            out.push(Block::p(p).skipped()); // endnote bodies: shown dimmed, not read
            continue;
        }
        if is_thanks_line(&p) {
            out.push(Block::p(p).skipped());
            continue;
        }
        out.push(Block::p(p));
    }
    out
}

fn is_notes_heading(p: &str) -> bool {
    let low = p.trim().to_lowercase();
    low == "note" || low == "notes" || low == "footnote" || low == "footnotes"
}

static ENDNOTE_BODY: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\[\d+\]").unwrap());

fn is_endnote_body(p: &str) -> bool {
    ENDNOTE_BODY.is_match(p)
}

fn is_thanks_line(p: &str) -> bool {
    let low = p.trim().to_lowercase();
    (low.starts_with("thanks to ") || low == "related:" || low == "related") && p.chars().count() < 400
}

/// Walk the document in order and emit `h`/`p`/`q` blocks.
fn walk_blocks(
    node: &NodeRef<'_, Node>,
    rules: &DropRules,
    inside_quote_or_list: bool,
    out: &mut Vec<Block>,
    depth: usize,
) {
    if depth >= MAX_DOM_DEPTH {
        return;
    }
    for child in node.children() {
        let Node::Element(el) = child.value() else { continue };
        let elref = ElementRef::wrap(child).expect("element");
        if rules.drops_element(&elref) {
            continue;
        }
        let name = el.name();
        let block_kind = match name {
            "h1" | "h2" | "h3" | "h4" => Some(BlockKind::H),
            "blockquote" => Some(BlockKind::Q),
            "pre" => Some(BlockKind::P),
            "p" | "li" => Some(BlockKind::P),
            _ => None,
        };
        if let Some(kind) = block_kind {
            // A parent blockquote or list item already collects all text inside it, so do
            // not re-emit nested blocks inside it (avoids duplicating nested <li>/<p>/<blockquote>).
            if !inside_quote_or_list {
                let txt = element_text(&elref, rules);
                if txt.chars().count() >= 2 {
                    let block = match kind {
                        BlockKind::H => Block::h(txt),
                        BlockKind::Q => Block::q(txt),
                        _ if name == "pre" => Block::p(txt).skipped(),
                        _ => Block::p(txt),
                    };
                    out.push(block);
                }
            }
            if matches!(name, "blockquote" | "li" | "p" | "pre" | "h1" | "h2" | "h3" | "h4") {
                continue;
            }
        }
        walk_blocks(&child, rules, inside_quote_or_list, out, depth + 1);
    }
}

/// True when a parsed document has an `<h1>`/`<h2>`/`<h3>` outside dropped clutter.
pub(crate) fn has_heading_doc(soup: &Html, rules: &DropRules) -> bool {
    fn search(node: &NodeRef<'_, Node>, rules: &DropRules, depth: usize) -> bool {
        if depth >= MAX_DOM_DEPTH {
            return false;
        }
        for child in node.children() {
            let Node::Element(el) = child.value() else { continue };
            let elref = ElementRef::wrap(child).expect("element");
            if rules.drops_element(&elref) {
                continue;
            }
            if matches!(el.name(), "h1" | "h2" | "h3") {
                return true;
            }
            if search(&child, rules, depth + 1) {
                return true;
            }
        }
        false
    }
    search(&soup.tree.root(), rules, 0)
}

/// The `<br><br>` reader on a pre-parsed document, for pages with no usable `<p>` text.
pub(crate) fn br_paragraph_blocks_doc(soup: &Html, rules: &DropRules) -> Vec<Block> {
    let mut rules = rules.clone();
    rules.drop_tables = false; // layout tables hold the text on such pages
    br_paragraphs(soup, &rules)
}

/// Extract blocks from a pre-parsed `Html` document (avoids re-parsing when callers inspect the DOM).
pub(crate) fn html_blocks_doc(soup: &Html, rules: &DropRules) -> Vec<Block> {
    let root = soup.tree.root();
    if !has_block_tags(&root, rules, 0) {
        let mut rules = rules.clone();
        rules.drop_tables = false; // layout tables hold the text on such pages
        return br_paragraphs(soup, &rules);
    }
    let mut blocks = Vec::new();
    walk_blocks(&root, rules, false, &mut blocks, 0);
    blocks
}

/// Extract blocks directly from a single element subtree (for readability main-content picks).
pub(crate) fn element_blocks(node: &NodeRef<'_, Node>, rules: &DropRules) -> Vec<Block> {
    let mut blocks = Vec::new();
    walk_blocks(node, rules, false, &mut blocks, 0);
    blocks
}

/// Split blocks into chapters at headings; a heading opens a chapter only once the
/// current one has real text.
pub(crate) fn blocks_to_chapters(blocks: Vec<Block>, title: &str) -> Vec<Chapter> {
    let mut chapters: Vec<Chapter> = Vec::new();
    let mut cur = Chapter::new(title, Vec::new());
    for b in blocks {
        if b.kind == BlockKind::H && cur.blocks.iter().any(|x| x.kind != BlockKind::H) {
            chapters.push(cur);
            cur = Chapter::new(head_text(&b.text), vec![b]);
        } else if b.kind == BlockKind::H && cur.blocks.is_empty() {
            cur = Chapter::new(head_text(&b.text), vec![b]);
        } else {
            cur.blocks.push(b);
        }
    }
    if !cur.blocks.is_empty() {
        chapters.push(cur);
    }
    chapters
}

pub(crate) fn head_text(text: &str) -> String {
    text.chars().take(90).collect()
}

static TITLE_SEL: LazyLock<scraper::Selector> =
    LazyLock::new(|| scraper::Selector::parse("title").expect("selector"));

pub fn from_html(raw: &[u8], title: &str) -> ImportResult<Doc> {
    let html = decode_html(raw);
    let soup = Html::parse_document(&html);
    let t = if !title.is_empty() {
        title.to_string()
    } else {
        let doc_title = soup
            .root_element()
            .select(&TITLE_SEL)
            .next()
            .map(|e| clean(&e.text().collect::<String>()))
            .unwrap_or_default();
        if doc_title.is_empty() {
            "Untitled page".to_string()
        } else {
            doc_title
        }
    };
    let blocks = html_blocks_doc(&soup, &DropRules::default());
    if blocks.is_empty() {
        return Err(ImportError::new("No readable text found in that page."));
    }
    Ok(Doc { title: t.clone(), kind: DocKind::Html, chapters: blocks_to_chapters(blocks, &t), ..Doc::default() })
}

/// Decode HTML bytes: BOM, then the declared charset, then UTF-8, then windows-1252.
pub(crate) fn decode_html(raw: &[u8]) -> String {
    if let Some((encoding, bom_len)) = encoding_rs::Encoding::for_bom(raw) {
        let (text, _, _) = encoding.decode(&raw[bom_len..]);
        return text.into_owned();
    }
    if let Some(enc) = sniff_charset(raw) {
        if let Some(encoding) = encoding_rs::Encoding::for_label(enc.as_bytes()) {
            let (text, _, _) = encoding.decode(raw);
            return text.into_owned();
        }
    }
    match std::str::from_utf8(raw) {
        Ok(s) => s.to_string(),
        Err(_) => encoding_rs::WINDOWS_1252.decode(raw).0.into_owned(),
    }
}

fn sniff_charset(raw: &[u8]) -> Option<String> {
    let head = &raw[..raw.len().min(2048)];
    let text = String::from_utf8_lossy(head).to_lowercase();
    let idx = text.find("charset=")?;
    let rest = &text[idx + 8..];
    let rest = rest.trim_start_matches(['"', '\'']);
    let end = rest.find(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_')).unwrap_or(rest.len());
    let label = &rest[..end];
    if label.is_empty() {
        None
    } else {
        Some(label.to_string())
    }
}
