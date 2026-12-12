//! Plain text and Markdown: the port of `extract.clean`, `from_text`,
//! `_from_markdown`, `_chapters_from_paragraphs` and `guess_gutenberg_meta`.

use std::sync::LazyLock;

use regex::Regex;
use unicode_normalization::UnicodeNormalization;

use super::model::{Block, BlockKind, Chapter, Doc, DocKind, ImportError, ImportResult};

// ---------------------------------------------------------------- text helpers

static WS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[ \t\u{00a0}\u{2000}-\u{200b}]+").unwrap());
static HYPHEN_BREAK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(\w)-\n(\w)").unwrap());
static NEWLINES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s*\n\s*").unwrap());

/// Collapse a scraped or extracted string into one clean line.
///
/// Normalises NFC, drops soft hyphens and byte-order marks, rejoins words that
/// were hyphenated across a line break, turns any run of newlines into a space
/// and collapses horizontal whitespace.
pub fn clean(text: &str) -> String {
    let text: String = text.nfc().collect();
    let text = text.replace('\u{00ad}', "").replace('\u{feff}', "");
    let text = HYPHEN_BREAK.replace_all(&text, "$1$2");
    let text = NEWLINES.replace_all(&text, " ");
    WS.replace_all(&text, " ").trim().to_string()
}

static HEADING_WORDS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^(chapter|book|part|section|act|prologue|epilogue|preface|introduction)\b[\s.:\-]*([ivxlcdm\d]+|[a-z]+)?\b",
    )
    .unwrap()
});

static CHAPTER_WORD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^(chapter|book|part|section|act|prologue|epilogue|preface|introduction|letter)\b[\s.:\-]*([ivxlcdm]+|\d+|[a-z]+)?\b",
    )
    .unwrap()
});

/// Python's `str.isupper`: at least one cased character and none of them lower case.
fn is_upper(s: &str) -> bool {
    let mut cased = false;
    for c in s.chars() {
        if c.is_lowercase() {
            return false;
        }
        if c.is_uppercase() {
            cased = true;
        }
    }
    cased
}

fn char_len(s: &str) -> usize {
    s.chars().count()
}

pub(crate) fn is_heading_line(line: &str) -> bool {
    let s = line.trim();
    if s.is_empty() || char_len(s) > 80 {
        return false;
    }
    HEADING_WORDS.is_match(s) || (is_upper(s) && (3..=60).contains(&char_len(s)) && s.split_whitespace().count() <= 8)
}

fn trim_title_end(s: &str) -> String {
    s.trim_end_matches(['.', ':', ']']).trim().to_string()
}

fn trim_bracket(s: &str) -> String {
    s.trim_end_matches(']').trim().to_string()
}

/// Split plain text into chapters at chapter-word headings ("Chapter IV").
///
/// Upper-case lines ("GEORGE ALLEN PUBLISHER") only split chapters when the text
/// has no chapter words at all; otherwise they stay inline as headings.
pub(crate) fn chapters_from_paragraphs(paras: &[String], title: &str) -> Vec<Chapter> {
    let by_word = paras
        .iter()
        .filter(|p| char_len(p) < 80 && CHAPTER_WORD.is_match(p.trim()))
        .count()
        >= 2;
    let mut chapters: Vec<Chapter> = Vec::new();
    let mut cur = Chapter::new(title, Vec::new());
    for p in paras {
        let s = p.trim();
        let word_head = char_len(s) < 80 && CHAPTER_WORD.is_match(s);
        if if by_word { word_head } else { is_heading_line(s) } {
            if !cur.blocks.is_empty() {
                chapters.push(cur);
            }
            cur = Chapter::new(trim_title_end(s), vec![Block::h(trim_bracket(s))]);
            continue;
        }
        let kind = if is_heading_line(s) { BlockKind::H } else { BlockKind::P };
        cur.blocks.push(Block::new(kind, s));
    }
    if !cur.blocks.is_empty() {
        chapters.push(cur);
    }
    if chapters.is_empty() {
        chapters.push(Chapter::new(title, Vec::new()));
    }
    chapters
}

// ---------------------------------------------------------------- plain text / markdown

static GUTENBERG_START: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\*\*\* ?START OF (THE|THIS) PROJECT GUTENBERG[^\n]*\n").unwrap()
});
static GUTENBERG_END: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\*\*\* ?END OF (THE|THIS) PROJECT GUTENBERG").unwrap()
});
static ILLUSTRATION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?is)\[(Illustration|Picture|Image)[^\]]*\]").unwrap());
static PARA_SPLIT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\n\s*\n").unwrap());
static ONLY_NONWORD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[\W\d_]+$").unwrap());

/// Keep only the work itself from a Project Gutenberg plain-text file.
pub(crate) fn gutenberg_trim(text: &str) -> String {
    let mut out = text;
    let start = GUTENBERG_START.find(out);
    if let Some(m) = start {
        out = &out[m.end()..];
    }
    if let Some(m) = GUTENBERG_END.find(out) {
        out = &out[..m.start()];
    }
    out.to_string()
}

pub fn from_text(raw: &str, title: &str, kind: &str) -> ImportResult<Doc> {
    let text = raw.replace("\r\n", "\n").replace('\r', "\n");
    let text = gutenberg_trim(&text);
    let text = ILLUSTRATION.replace_all(&text, "").to_string();
    if kind == "md" {
        return from_markdown(&text, title);
    }
    let paras: Vec<String> = PARA_SPLIT
        .split(&text)
        .map(clean)
        .filter(|p| !p.is_empty() && !ONLY_NONWORD.is_match(p))
        .collect();
    if paras.is_empty() {
        return Err(ImportError::new("That text is empty."));
    }
    let guess = if title.is_empty() { paras[0].chars().take(80).collect::<String>() } else { title.to_string() };
    let doc_kind = DocKind::from(kind);
    Ok(Doc {
        title: guess.clone(),
        kind: doc_kind,
        chapters: chapters_from_paragraphs(&paras, &guess),
        ..Doc::default()
    })
}

static MD_IMAGE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"!\[[^\]]*\]\([^)]*\)").unwrap());
static MD_LINK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\[([^\]]+)\]\([^)]*\)").unwrap());
static MD_STAR_TICK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[*`]{1,3}([^*`]+)[*`]{1,3}").unwrap());
static MD_UNDER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(^|[^\w])_{1,3}([^_]+)_{1,3}([^\w]|$)").unwrap());
static MD_HEADING: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(#{1,3})\s+(.*)").unwrap());
static MD_LIST: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*([-*+]|\d+\.)\s+").unwrap());

fn flush_markdown(buf: &mut Vec<String>, cur: &mut Option<Chapter>, doc_title: &str) {
    if buf.is_empty() {
        return;
    }
    let joined = clean(&buf.join("\n"));
    let para = MD_IMAGE.replace_all(&joined, "").to_string();
    let para = MD_LINK.replace_all(&para, "$1").to_string();
    let para = MD_STAR_TICK.replace_all(&para, "$1").to_string();
    let para = MD_UNDER.replace_all(&para, "$1$2$3").to_string();
    let kind = if para.starts_with('>') { BlockKind::Q } else { BlockKind::P };
    let para = para.trim_start_matches(['>', ' ']).trim().to_string();
    if !para.is_empty() {
        if cur.is_none() {
            *cur = Some(Chapter::new(if doc_title.is_empty() { "Start" } else { doc_title }, Vec::new()));
        }
        if let Some(c) = cur.as_mut() {
            c.blocks.push(Block::new(kind, para));
        }
    }
    buf.clear();
}

/// Markdown: headings become chapters (levels 1-2) or inline headings (level 3).
pub fn from_markdown(text: &str, title: &str) -> ImportResult<Doc> {
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut chapters: Vec<Chapter> = Vec::new();
    let mut cur: Option<Chapter> = None;
    let mut buf: Vec<String> = Vec::new();
    let mut doc_title = title.to_string();

    for line in text.split('\n') {
        if let Some(m) = MD_HEADING.captures(line) {
            flush_markdown(&mut buf, &mut cur, &doc_title);
            let level = m.get(1).map(|x| x.as_str().len()).unwrap_or(0);
            let head = clean(&m[2]);
            if doc_title.is_empty() {
                doc_title = head.clone();
            }
            if level <= 2 || cur.is_none() {
                if let Some(c) = cur.take() {
                    if !c.blocks.is_empty() {
                        chapters.push(c);
                    }
                }
                cur = Some(Chapter::new(head.clone(), vec![Block::h(head)]));
            } else if let Some(c) = cur.as_mut() {
                c.blocks.push(Block::h(head));
            }
        } else if line.trim().is_empty() {
            flush_markdown(&mut buf, &mut cur, &doc_title);
        } else if MD_LIST.is_match(line) {
            flush_markdown(&mut buf, &mut cur, &doc_title);
            buf.push(MD_LIST.replace(line, "").to_string());
            flush_markdown(&mut buf, &mut cur, &doc_title);
        } else {
            buf.push(line.to_string());
        }
    }
    flush_markdown(&mut buf, &mut cur, &doc_title);
    if let Some(c) = cur.take() {
        if !c.blocks.is_empty() {
            chapters.push(c);
        }
    }
    if chapters.is_empty() {
        return Err(ImportError::new("That document is empty."));
    }
    let title = if doc_title.is_empty() { chapters[0].title.clone() } else { doc_title };
    Ok(Doc { title, kind: DocKind::Md, chapters, ..Doc::default() })
}

// ---------------------------------------------------------------- Gutenberg metadata

static GUTENBERG_TITLE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^Title:\s*(.+)$").unwrap());
static GUTENBERG_AUTHOR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^Author:\s*(.+)$").unwrap());

/// Take the real title and author from a Gutenberg text header when present.
pub fn guess_gutenberg_meta(doc: &mut Doc, raw_text: &str) {
    if let Some(c) = GUTENBERG_TITLE.captures(raw_text) {
        let old = doc.title.clone();
        doc.title = clean(&c[1]);
        if let Some(first) = doc.chapters.first_mut() {
            if first.title == old {
                first.title = doc.title.clone();
            }
        }
    }
    if let Some(c) = GUTENBERG_AUTHOR.captures(raw_text) {
        doc.author = clean(&c[1]);
    }
}
