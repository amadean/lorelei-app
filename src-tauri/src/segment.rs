//! Split chapters into speakable segments.
//!
//! A segment is the unit of synthesis and of caching: one Fish request, one mp3,
//! one word-timing list. Segments never cross a paragraph, never split a sentence
//! unless the sentence alone is too long, and stay under `limit` characters so
//! the first audio of any paragraph arrives in a few seconds.
//!
//! Port of `ref-python/segment.py`.

use serde::{Deserialize, Serialize};

const ABBREV: &[&str] = &[
    "mr", "mrs", "ms", "dr", "st", "sr", "jr", "prof", "rev", "gen", "col", "capt", "lt", "sgt", "mt", "ft",
    "vs", "etc", "e.g", "i.e", "cf", "al", "fig", "no", "vol", "pp", "ch", "inc", "ltd", "co", "corp", "jan",
    "feb", "mar", "apr", "jun", "jul", "aug", "sep", "sept", "oct", "nov", "dec", "a.m", "p.m", "u.s", "u.k",
];

// Latin sentence enders: they need a following space (so "3.14" and "H. G." stay whole).
const LATIN_TERM: &[char] = &['.', '!', '?', '…'];
const LATIN_TRAIL: &[char] = &['"', '\'', '”', '’', ')', ']'];
// CJK, Devanagari and Arabic marks end a sentence on their own, with no space needed.
const CJK_TERM: &[char] = &['。', '！', '？', '｡', '…', '‼', '⁇', '⁈', '⁉', '।', '॥', '؟', '۔'];
const CJK_TRAIL: &[char] = &['」', '』', '）', '】', '"', '\'', '”', '’'];

/// punctuation a long sentence may be broken at when there is no space to break at (CJK, Indic)
const SOFT_BREAK: &[&[char]] = &[
    &[';', ' '],
    &[',', ' '],
    &[':', ' '],
    &[' ', '—', ' '],
    &['，'],
    &['、'],
    &['；'],
    &['：'],
    &['。'],
];

fn rfind_pat(window: &[char], pat: &[char]) -> Option<usize> {
    if pat.is_empty() || window.len() < pat.len() {
        return None;
    }
    (0..=window.len() - pat.len()).rev().find(|&p| window[p..p + pat.len()] == *pat)
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// The last `[A-Za-z][A-Za-z.]{0,5}\.?$` token of `before`, without the optional trailing dot.
fn abbrev_word(before: &[char]) -> Option<String> {
    let end = before.len();
    let mut start = end;
    while start > 0 && (before[start - 1].is_ascii_alphabetic() || before[start - 1] == '.') {
        start -= 1;
    }
    if start == end {
        return None;
    }
    let mut s = start;
    while end - s > 7 {
        s += 1;
    }
    while s < end && !before[s].is_ascii_alphabetic() {
        s += 1;
    }
    if s >= end {
        return None;
    }
    let mut word: String = before[s..end].iter().collect();
    if word.ends_with('.') {
        word.pop();
    }
    Some(word)
}

/// Character spans of sentences in `text`.
///
/// Handles the scripts Lorelei actually reads: Latin punctuation needs a following space
/// (so "3.14" and "H. G." stay whole), while CJK, Devanagari and Arabic marks end a
/// sentence on their own, with no space needed.
pub fn sentences(text: &str) -> Vec<(usize, usize)> {
    let chars: Vec<char> = text.chars().collect();
    let n = chars.len();
    let mut spans: Vec<(usize, usize)> = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < n {
        let c = chars[i];
        let mut hit: Option<(usize, Option<String>)> = None;
        if LATIN_TERM.contains(&c) {
            let mut j = i;
            while j < n && LATIN_TERM.contains(&chars[j]) {
                j += 1;
            }
            let mut k = j;
            while k < n && LATIN_TRAIL.contains(&chars[k]) {
                k += 1;
            }
            if k == n || chars[k].is_whitespace() {
                hit = Some((k, Some(chars[i..k].iter().collect::<String>())));
            }
        }
        if hit.is_none() && CJK_TERM.contains(&c) {
            let mut j = i;
            while j < n && CJK_TERM.contains(&chars[j]) {
                j += 1;
            }
            let mut k = j;
            while k < n && CJK_TRAIL.contains(&chars[k]) {
                k += 1;
            }
            hit = Some((k, None));
        }
        match hit {
            Some((end, term)) => {
                let mut skip = false;
                if term.as_deref() == Some(".") {
                    if let Some(word) = abbrev_word(&chars[start..=i]) {
                        let key = word.to_lowercase();
                        if ABBREV.contains(&key.trim_end_matches('.')) {
                            skip = true;
                        }
                    }
                    if !skip && i > start {
                        // initials: "H. G. Wells"
                        let prev = chars[i - 1];
                        if prev.is_ascii_uppercase() && (i - 1 == start || !is_word_char(chars[i - 2])) {
                            skip = true;
                        }
                    }
                }
                if !skip {
                    if end > start {
                        spans.push((start, end));
                    }
                    start = end;
                    while start < n && chars[start].is_whitespace() {
                        start += 1;
                    }
                }
                i = if end > i { end } else { i + 1 };
            }
            None => i += 1,
        }
    }
    if start < n {
        let rest: String = chars[start..].iter().collect();
        if !rest.trim().is_empty() {
            spans.push((start, n));
        }
    }
    spans
}

fn split_long(chars: &[char], mut s: usize, e: usize, limit: usize) -> Vec<(usize, usize)> {
    let mut out: Vec<(usize, usize)> = Vec::new();
    while e - s > limit {
        let window = &chars[s..s + limit];
        let mut cut: i64 = -1;
        for p in SOFT_BREAK {
            if let Some(pos) = rfind_pat(window, p) {
                if (pos as i64) > cut {
                    cut = pos as i64;
                }
            }
        }
        if (cut as f64) < limit as f64 * 0.4 {
            cut = rfind_pat(window, &[' ']).map(|x| x as i64).unwrap_or(-1);
        }
        if cut <= 0 {
            cut = limit as i64;
        }
        let cut = cut as usize;
        out.push((s, s + cut + 1));
        s = s + cut + 1;
        while s < e && chars[s] == ' ' {
            s += 1;
        }
    }
    if e > s {
        out.push((s, e));
    }
    out
}

/// Greedy grouping of sentence spans into segments of at most `limit` characters.
pub fn split_paragraph(text: &str, limit: usize) -> Vec<(usize, usize)> {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= limit {
        return vec![(0, chars.len())];
    }
    let mut pieces: Vec<(usize, usize)> = Vec::new();
    for (s, e) in sentences(text) {
        if e - s > limit {
            pieces.extend(split_long(&chars, s, e, limit));
        } else {
            pieces.push((s, e));
        }
    }
    let mut groups: Vec<(usize, usize)> = Vec::new();
    for (s, e) in pieces {
        if let Some(last) = groups.last_mut() {
            if e - last.0 <= limit {
                last.1 = e;
                continue;
            }
        }
        groups.push((s, e));
    }
    // Trim whitespace at edges; keep offsets valid.
    let mut out: Vec<(usize, usize)> = Vec::new();
    for (mut s, mut e) in groups {
        while s < e && chars[s].is_whitespace() {
            s += 1;
        }
        while e > s && chars[e - 1].is_whitespace() {
            e -= 1;
        }
        if e > s {
            out.push((s, e));
        }
    }
    out
}

// ---------------------------------------------------------------- document shape

/// A block of a chapter. `kind` is `h | p | q`; `skip` blocks are shown dimmed, never read.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Block {
    pub kind: String,
    pub text: String,
    #[serde(default)]
    pub skip: bool,
    /// podcast speaker index; `None` for a normal narrator
    #[serde(default)]
    pub role: Option<i64>,
    /// Fish performance direction spoken before the text, never shown ("[curious]")
    #[serde(default)]
    pub cue: String,
}

impl Block {
    pub fn new(kind: &str, text: &str) -> Self {
        Block { kind: kind.to_string(), text: text.to_string(), skip: false, role: None, cue: String::new() }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Chapter {
    pub title: String,
    #[serde(default)]
    pub blocks: Vec<Block>,
}

impl Chapter {
    pub fn new(title: &str, blocks: Vec<Block>) -> Self {
        Chapter { title: title.to_string(), blocks }
    }
}

/// The importer's output: a document as chapters of blocks.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Doc {
    pub title: String,
    #[serde(default)]
    pub author: String,
    #[serde(default = "default_kind")]
    pub kind: String,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub chapters: Vec<Chapter>,
}

fn default_kind() -> String {
    "text".to_string()
}

impl Doc {
    pub fn new(title: &str) -> Self {
        Doc { title: title.to_string(), author: String::new(), kind: "text".to_string(), source: String::new(), chapters: Vec::new() }
    }
}

/// A chapter's place in the flat paragraph/segment lists.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ChapterSpan {
    pub title: String,
    pub para: usize,
    pub seg: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Para {
    pub kind: String,
    pub text: String,
    pub skip: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<i64>,
}

/// One speakable segment: `o`/`n` are the offset and length inside its paragraph.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Segment {
    pub i: usize,
    pub para: usize,
    pub o: usize,
    pub n: usize,
    pub text: String,
    pub kind: String,
    #[serde(default)]
    pub role: Option<i64>,
    #[serde(default)]
    pub cue: String,
}

/// The document body the API serves: chapters, paragraphs and segments.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Body {
    pub chapters: Vec<ChapterSpan>,
    pub paras: Vec<Para>,
    pub segments: Vec<Segment>,
    pub chars: usize,
    pub minutes: f64,
    /// runtime-only tag added by `Store::load_body` so the engine applies this book's own
    /// pronunciations; never written to disk
    #[serde(rename = "_doc", default, skip_serializing_if = "Option::is_none")]
    pub doc: Option<String>,
}

fn round1(x: f64) -> f64 {
    (x * 10.0).round() / 10.0
}

/// The document body the API serves: chapters, paragraphs and segments.
///
/// `paras[p] = {kind, text, skip}`; `segments[i] = {i, para, o, n, text, kind, role}`
/// where `o`/`n` are the offset and length of the segment inside its paragraph.
pub fn build(doc: &Doc, limit: usize) -> Body {
    let mut paras: Vec<Para> = Vec::new();
    let mut segments: Vec<Segment> = Vec::new();
    let mut chapters: Vec<ChapterSpan> = Vec::new();
    for ch in &doc.chapters {
        if ch.blocks.is_empty() {
            continue;
        }
        chapters.push(ChapterSpan { title: ch.title.clone(), para: paras.len(), seg: segments.len() });
        for b in &ch.blocks {
            let p = paras.len();
            paras.push(Para { kind: b.kind.clone(), text: b.text.clone(), skip: b.skip, role: b.role });
            if b.skip {
                continue;
            }
            let chars: Vec<char> = b.text.chars().collect();
            for (k, (s, e)) in split_paragraph(&b.text, limit).into_iter().enumerate() {
                let text: String = chars[s..e].iter().collect();
                segments.push(Segment {
                    i: segments.len(),
                    para: p,
                    o: s,
                    n: e - s,
                    text,
                    kind: b.kind.clone(),
                    role: b.role,
                    cue: if k == 0 { b.cue.clone() } else { String::new() },
                });
            }
        }
    }
    let chars: usize = segments.iter().map(|s| s.text.chars().count()).sum();
    Body {
        chapters,
        paras,
        segments,
        chars,
        // ~15 characters per second of narration
        minutes: round1(chars as f64 / 15.0 / 60.0),
        doc: None,
    }
}

/// Slice a string by character offsets (Python-style indexing).
pub fn char_slice(text: &str, s: usize, e: usize) -> String {
    text.chars().skip(s).take(e.saturating_sub(s)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(text: &str) -> Vec<String> {
        sentences(text).into_iter().map(|(s, e)| char_slice(text, s, e)).collect()
    }

    #[test]
    fn abbreviations_and_initials_do_not_end_sentences() {
        let text = "Mr. Bennet met Dr. Watson and H. G. Wells at 5 p.m. on Main St. Then they left. Done!";
        let got = texts(text);
        assert!(
            (got[0].starts_with("Mr. Bennet") && got[0].ends_with("they left.")) || got[got.len() - 1] == "Done!"
        );
        assert!(got.iter().all(|g| !["Mr.", "Dr.", "H.", "G."].iter().any(|x| g.ends_with(x))), "{got:?}");
    }

    #[test]
    fn build_skips_flagged_blocks_and_tracks_chapters() {
        let mut skip_block = Block::new("p", "[1] Someone 2020.");
        skip_block.skip = true;
        let doc = Doc {
            title: "T".into(),
            author: String::new(),
            kind: "txt".into(),
            source: String::new(),
            chapters: vec![
                Chapter::new("One", vec![Block::new("h", "One"), Block::new("p", "Hello there. General Kenobi.")]),
                Chapter::new("Refs", vec![Block::new("h", "References"), skip_block]),
            ],
        };
        let body = build(&doc, 420);
        assert_eq!(body.chapters.iter().map(|c| c.title.as_str()).collect::<Vec<_>>(), vec!["One", "Refs"]);
        assert!(body.segments.iter().all(|s| !body.paras[s.para].skip));
        assert_eq!(body.segments.last().unwrap().text, "References");
    }

    #[test]
    fn chinese_and_japanese_sentences_end_without_a_space() {
        assert_eq!(texts("你好。世界！这是第三句？"), vec!["你好。", "世界！", "这是第三句？"]);
        assert_eq!(texts("「こんにちは。」と言った。"), vec!["「こんにちは。」", "と言った。"]);
        assert_eq!(texts("これは日本語です。テストします！"), vec!["これは日本語です。", "テストします！"]);
    }

    #[test]
    fn hindi_danda_and_arabic_marks_end_sentences() {
        let hi = "यह पहला वाक्य है। यह दूसरा है॥ और यह तीसरा।";
        let got = texts(hi);
        assert_eq!(got.len(), 3, "{got:?}");
        assert!(got[0].ends_with('।') && got[1].ends_with('॥'));
        let ar = "ما هذا؟ هذا كتاب۔ ثم انتهى۔";
        assert_eq!(texts(ar).len(), 3);
    }

    #[test]
    fn latin_rules_are_unchanged_by_the_new_marks() {
        let text = "Mr. Bennet met Dr. Watson at five. Then he left.";
        let got = texts(text);
        assert!(got[0].starts_with("Mr. Bennet") && got[got.len() - 1] == "Then he left.");
        assert_eq!(texts("It cost 3.50 today."), vec!["It cost 3.50 today."]);
    }
}
