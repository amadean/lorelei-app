//! Map Fish word timings back onto the exact characters of the displayed text.
//!
//! Fish's alignment tokens drop punctuation and split some tokens ("Mr." -> "Mr",
//! "$3.50" -> "3", "50", "10:30 a.m." -> "10", "30", "a", "m"). We fold the source
//! text to lower-case letters/digits, keep an index back to the original
//! characters, and walk forward greedily inside a bounded window so one unmatched
//! token (a speech filter removed it, a pronunciation rule replaced it) never
//! drags every later highlight out of place.
//!
//! Port of `ref-python/align.py`.

use serde::{Deserialize, Serialize};
use unicode_normalization::char::is_combining_mark;

const TRAILING: &[char] = &['.', ',', '!', '?', ';', ':', '。', '！', '？', '，', '、', '；', '：', '…', '"', '\'', '”', '’', ')', ']', '」', '』', '»'];
const POSSESSIVE: [&str; 4] = ["'s", "’s", "'S", "’S"];
const LEADING: &[char] = &['"', '\'', '“', '‘', '(', '[', '«', '「', '『', '¿', '¡', '$', '£', '€', '#'];
const INWORD: &[char] = &['\'', '’'];
/// folded characters to look ahead for a token before giving up on it
pub const WINDOW: usize = 120;

/// One token as Fish reported it: text and start/end seconds relative to the audio.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Word {
    #[serde(default)]
    pub text: String,
    pub start: f64,
    pub end: f64,
}

impl Word {
    pub fn new(text: &str, start: f64, end: f64) -> Self {
        Word { text: text.to_string(), start, end }
    }
}

/// A token with character offsets into the displayed text (`None` when unmatched).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MappedWord {
    /// token
    pub t: String,
    /// start seconds
    pub a: f64,
    /// end seconds
    pub b: f64,
    /// shown start char offset
    pub s: Option<usize>,
    /// shown end char offset
    pub e: Option<usize>,
}

pub(crate) fn round3(x: f64) -> f64 {
    (x * 1000.0).round() / 1000.0
}

/// Lower-case letters/digits of `text` plus, for every folded character, the index of the
/// original character it came from.
pub(crate) fn fold(text: &[char]) -> (Vec<char>, Vec<usize>) {
    let mut chars: Vec<char> = Vec::new();
    let mut index: Vec<usize> = Vec::new();
    for (i, ch) in text.iter().enumerate() {
        if ch.is_alphanumeric() {
            for folded in ch.to_lowercase() {
                chars.push(folded);
                index.push(i);
            }
        }
    }
    (chars, index)
}

/// True when `text[i]` begins a word (not the "s" of "A’s", not mid-word).
fn word_start(text: &[char], i: usize) -> bool {
    if i == 0 {
        return true;
    }
    let prev = text[i - 1];
    !prev.is_alphanumeric() && !INWORD.contains(&prev)
}

/// The next place `needle` appears in `text`, as (folded position, start, end).
///
/// Two rules, because folding drops spaces and punctuation:
/// 1. a match must be contiguous in the original text: "’s SS" folds to "sss", and a match that
///    spans the gap would paint over words the token never said;
/// 2. among valid matches, one that starts a word wins, so the possessive "s" of "A’s" is never
///    glued to the next word, while tokens that legitimately start mid-word ("50" in "$3.50")
///    still match when nothing better exists.
fn locate(
    text: &[char],
    hay: &[char],
    index: &[usize],
    needle: &[char],
    cursor: usize,
) -> Option<(usize, usize, usize)> {
    let limit = cursor + WINDOW + needle.len();
    let mut first: Option<(usize, usize, usize)> = None;
    let mut pos = cursor;
    while pos < limit && pos + needle.len() <= hay.len() {
        if hay[pos..pos + needle.len()] == *needle {
            let s = index[pos];
            let e = index[pos + needle.len() - 1] + 1;
            if !text[s..e].iter().any(|c| c.is_whitespace()) {
                if word_start(text, s) {
                    return Some((pos, s, e));
                }
                if first.is_none() {
                    first = Some((pos, s, e));
                }
            }
        }
        pos += 1;
    }
    first
}

/// Return words with `s`/`e` character offsets into `text` (`None` when unmatched).
pub fn map_words(text: &str, words: &[Word]) -> Vec<MappedWord> {
    let text_chars: Vec<char> = text.chars().collect();
    let (hay, index) = fold(&text_chars);
    let mut cursor = 0usize;
    let mut out: Vec<MappedWord> = Vec::with_capacity(words.len());
    for w in words {
        let token = w.text.clone();
        let token_chars: Vec<char> = token.chars().collect();
        let (needle, _) = fold(&token_chars);
        let mut item = MappedWord { t: token, a: round3(w.start), b: round3(w.end), s: None, e: None };
        if !needle.is_empty() {
            if let Some((found, mut s, mut e)) = locate(&text_chars, &hay, &index, &needle, cursor) {
                while s > 0 && LEADING.contains(&text_chars[s - 1]) {
                    s -= 1;
                }
                while e < text_chars.len() && is_combining_mark(text_chars[e]) {
                    e += 1;
                }
                // "A’s": when the token stopped before a possessive, keep the "’s" with this word
                // (Fish usually voices "A’s" as one token; a token "As" already covers it).
                let pair: String = text_chars[e..(e + 2).min(text_chars.len())].iter().collect();
                if POSSESSIVE.contains(&pair.as_str())
                    && (e + 2 == text_chars.len() || !text_chars[e + 2].is_alphanumeric())
                {
                    e += 2;
                }
                while e < text_chars.len() && TRAILING.contains(&text_chars[e]) {
                    e += 1;
                }
                item.s = Some(s);
                item.e = Some(e);
                cursor = found + needle.len();
            }
        }
        out.push(item);
    }
    // Monotonic end times: Fish sometimes reports zero-length words ("a" 1.6-1.6).
    let n = out.len();
    for i in 0..n {
        if out[i].b <= out[i].a {
            let a = out[i].a;
            let next = if i + 1 < n { out[i + 1].a } else { a + 0.12 };
            out[i].b = round3((a + 0.04).max(next.min(a + 0.25)));
        }
    }
    out
}

/// The share of tokens that landed on some character of the displayed text.
pub fn coverage(mapped: &[MappedWord]) -> f64 {
    if mapped.is_empty() {
        return 0.0;
    }
    mapped.iter().filter(|m| m.s.is_some()).count() as f64 / mapped.len() as f64
}

#[cfg(test)]
mod tests {
    use super::*;

    // Fish s3-pro-free output captured on 2026-12-10 for this exact sentence
    const REAL: &[(&str, f64, f64)] = &[
        ("In", 0.0, 0.16),
        ("1984", 0.16, 1.6),
        ("Dr", 1.6, 1.84),
        ("Smith", 1.84, 2.32),
        ("paid", 2.32, 2.64),
        ("3", 2.72, 2.88),
        ("50", 2.88, 3.36),
        ("for", 3.52, 4.64),
        ("2", 4.64, 4.96),
        ("books", 4.96, 5.36),
        ("at", 5.44, 5.6),
        ("10", 5.6, 5.92),
        ("30", 5.92, 6.4),
        ("a", 6.4, 6.4),
        ("m", 6.4, 6.64),
        ("It's", 7.12, 7.28),
        ("fine", 7.28, 7.6),
    ];
    const REAL_TEXT: &str = "In 1984, Dr. Smith paid $3.50 for 2 books at 10:30 a.m. It's fine.";

    fn words(triples: &[(&str, f64, f64)]) -> Vec<Word> {
        triples.iter().map(|(t, a, b)| Word::new(t, *a, *b)).collect()
    }

    fn shown(text: &str, m: &[MappedWord]) -> Vec<String> {
        m.iter().map(|x| char_slice_opt(text, x.s, x.e)).collect()
    }

    fn char_slice_opt(text: &str, s: Option<usize>, e: Option<usize>) -> String {
        match (s, e) {
            (Some(s), Some(e)) => crate::segment::char_slice(text, s, e),
            _ => String::new(),
        }
    }

    #[test]
    fn real_fish_tokens_map_onto_display_text() {
        let m = map_words(REAL_TEXT, &words(REAL));
        assert_eq!(coverage(&m), 1.0);
        let s = shown(REAL_TEXT, &m);
        assert_eq!(&s[..5], &["In", "1984,", "Dr.", "Smith", "paid"]);
        // "$3.50" arrives as two tokens; the currency sign joins the number
        assert_eq!(&s[5..7], &["$3.", "50"]);
        assert_eq!(&s[s.len() - 2..], &["It's", "fine."]);
        // zero-length "a" got a visible duration
        assert!(m.iter().all(|x| x.b > x.a));
    }

    #[test]
    fn curly_quotes_and_trailing_punctuation_are_kept_with_the_word() {
        let text = "\u{201c}My dear Mr. Bennet,\u{201d} said his lady.";
        let m = map_words(
            text,
            &words(&[("My", 0.0, 0.2), ("dear", 0.2, 0.4), ("Mr", 0.4, 0.6), ("Bennet", 0.6, 1.0), ("said", 1.0, 1.2)]),
        );
        assert_eq!(char_slice_opt(text, m[3].s, m[3].e), "Bennet,\u{201d}");
    }

    #[test]
    fn possessive_s_is_not_glued_to_the_next_word() {
        // Found by hypothesis: folding "A’s SS" to "asss" let token "SS" start inside "A’s".
        let text = "A A A A’s SS";
        let m = map_words(
            text,
            &words(&[("A", 0.0, 0.1), ("A", 0.1, 0.2), ("A", 0.2, 0.3), ("A", 0.3, 0.4), ("SS", 0.4, 0.5)]),
        );
        assert_eq!(shown(text, &m), vec!["A", "A", "A", "A’s", "SS"]);
        let t2 = "Darcy’s pride. Darcys came.";
        let m2 = map_words(
            t2,
            &words(&[("Darcys", 0.0, 0.3), ("pride", 0.3, 0.6), ("Darcys", 0.6, 0.9), ("came", 0.9, 1.0)]),
        );
        assert_eq!(shown(t2, &m2), vec!["Darcy’s", "pride.", "Darcys", "came."]);
    }

    #[test]
    fn unmatched_token_does_not_derail_later_words() {
        let text = "The quick brown fox jumps over the lazy dog.";
        let m = map_words(
            text,
            &words(&[("The", 0.0, 0.1), ("zzzz", 0.1, 0.2), ("quick", 0.2, 0.3), ("brown", 0.3, 0.4), ("fox", 0.4, 0.5)]),
        );
        assert!(m[1].s.is_none());
        assert_eq!(char_slice_opt(text, m[2].s, m[2].e), "quick");
        assert_eq!(char_slice_opt(text, m[4].s, m[4].e), "fox");
    }
}
