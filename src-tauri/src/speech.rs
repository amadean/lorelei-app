//! Prepare displayed text for the voice, keeping a map back to the displayed characters.
//!
//! The voice should not read citation markers, raw URLs or editorial brackets, and
//! Fish's S2/S3 models treat any `[...]` as a performance direction, so square
//! brackets that are part of the text must never reach the model unescaped. Every
//! rewrite is recorded so word timings computed on the spoken text can be mapped
//! back onto the text the reader sees.
//!
//! Port of `ref-python/speech.py`.

use crate::align::{self, MappedWord, Word};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::OnceLock;

fn cite_rx() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    // [12], [3, 4], [5-7]
    R.get_or_init(|| Regex::new(r"\s?\[(\d+(?:[\u{2013}\-,]\s?\d+)*)\]").unwrap())
}

fn url_rx() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r#"\bhttps?://[^\s)\]>"']+|\bwww\.[^\s)\]>"']+"#).unwrap())
}

fn bracket_rx() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    // [sic], [laughs] in source text
    R.get_or_init(|| Regex::new(r"\[([^\]]{1,80})\]").unwrap())
}

fn host_rx() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"^(https?://)?(www\.)?").unwrap())
}

/// Spoken text plus, for every rewritten span, `(spoken_start, spoken_end, shown_start, shown_end)`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Spoken {
    pub text: String,
    pub spans: Vec<(usize, usize, usize, usize)>,
}

/// Byte offset -> character offset table for `text` (length `text.len() + 1`).
fn byte_to_char(text: &str) -> Vec<usize> {
    let mut map = vec![0usize; text.len() + 1];
    let mut chars = 0usize;
    for (b, _) in text.char_indices() {
        map[b] = chars;
        chars += 1;
    }
    map[text.len()] = chars;
    map
}

fn char_len(s: &str) -> usize {
    s.chars().count()
}

/// Rewrite `shown` into the string sent to Fish.
///
/// `cue` is an optional Fish performance direction such as `[curious]` that is
/// spoken-side only: it is prefixed to the request and maps to nothing on screen.
pub fn prepare(shown: &str, lexicon: Option<&BTreeMap<String, String>>, cue: &str) -> Spoken {
    let sp = prepare_plain(shown, lexicon);
    let cue: String = cue
        .chars()
        .filter(|c| c.is_alphanumeric() || *c == '_' || c.is_whitespace() || matches!(c, '-' | ',' | '\''))
        .collect();
    let cue: String = cue.trim().chars().take(40).collect();
    if cue.is_empty() {
        return sp;
    }
    let prefix = format!("[{cue}] ");
    let n = char_len(&prefix);
    let shifted: Vec<(usize, usize, usize, usize)> =
        sp.spans.iter().map(|(ss, se, hs, he)| (ss + n, se + n, *hs, *he)).collect();
    let mut spans = vec![(0usize, n, 0usize, 0usize)];
    spans.extend(shifted);
    Spoken { text: format!("{prefix}{}", sp.text), spans }
}

fn prepare_plain(shown: &str, lexicon: Option<&BTreeMap<String, String>>) -> Spoken {
    let map = byte_to_char(shown);
    let mut edits: Vec<(usize, usize, String)> = Vec::new(); // (shown_start, shown_end, replacement)

    for m in cite_rx().find_iter(shown) {
        edits.push((map[m.start()], map[m.end()], String::new()));
    }
    for m in url_rx().find_iter(shown) {
        let raw = m.as_str();
        let stripped = host_rx().replace(raw, "");
        let host = stripped.split('/').next().unwrap_or("");
        let rep = if host.is_empty() { "a link".to_string() } else { format!("a link to {host}") };
        edits.push((map[m.start()], map[m.end()], rep));
    }
    for caps in bracket_rx().captures_iter(shown) {
        let m = caps.get(0).expect("whole match");
        let inner = caps.get(1).map(|g| g.as_str()).unwrap_or("");
        edits.push((map[m.start()], map[m.end()], format!("({inner})")));
    }
    if let Some(lex) = lexicon {
        if !lex.is_empty() {
            let is_w = |c: Option<char>| c.map(|c| c.is_alphanumeric() || c == '_').unwrap_or(false);
            let shown_bytes = shown.as_bytes();
            for (word, say) in lex {
                if word.trim().is_empty() {
                    continue;
                }
                if word.is_ascii() {
                    let wb = word.as_bytes();
                    let wlen = wb.len();
                    let first_lo = wb[0].to_ascii_lowercase();
                    let first_hi = wb[0].to_ascii_uppercase();
                    let mut i = 0usize;
                    while i + wlen <= shown_bytes.len() {
                        let b = shown_bytes[i];
                        if (b == first_lo || b == first_hi)
                            && shown_bytes[i..i + wlen].eq_ignore_ascii_case(wb)
                            && shown.is_char_boundary(i)
                            && shown.is_char_boundary(i + wlen)
                        {
                            let before = shown[..i].chars().next_back();
                            let after = shown[i + wlen..].chars().next();
                            if !is_w(before) && !is_w(after) {
                                edits.push((map[i], map[i + wlen], say.clone()));
                                i += wlen;
                                continue;
                            }
                        }
                        i += 1;
                    }
                } else {
                    let mut start = 0usize;
                    while let Some(rel) = shown[start..].find(word.as_str()) {
                        let m_start = start + rel;
                        let m_end = m_start + word.len();
                        let before = shown[..m_start].chars().next_back();
                        let after = shown[m_end..].chars().next();
                        if !is_w(before) && !is_w(after) {
                            edits.push((map[m_start], map[m_end], say.clone()));
                        }
                        start = m_end;
                    }
                }
            }
        }
    }

    // Keep the earliest, longest non-overlapping edits.
    edits.sort_by(|a, b| a.0.cmp(&b.0).then((b.1 - b.0).cmp(&(a.1 - a.0))));
    let mut chosen: Vec<(usize, usize, String)> = Vec::new();
    let mut last_end: i64 = -1;
    for e in edits {
        if e.0 as i64 >= last_end {
            last_end = e.1 as i64;
            chosen.push(e);
        }
    }

    let shown_chars: Vec<char> = shown.chars().collect();
    let mut out: Vec<char> = Vec::new();
    let mut spans: Vec<(usize, usize, usize, usize)> = Vec::new();
    let mut pos = 0usize;
    for (s, e, rep) in chosen {
        out.extend_from_slice(&shown_chars[pos..s]);
        let spoken_len = out.len();
        out.extend(rep.chars());
        spans.push((spoken_len, spoken_len + char_len(&rep), s, e));
        pos = e;
    }
    out.extend_from_slice(&shown_chars[pos..]);
    let text: String = out.into_iter().collect();
    // never let text look like a speaker marker
    let text = text.replace("<|", "<").replace("|>", ">");
    Spoken { text, spans }
}

/// Map a spoken-text offset to a shown-text offset.
pub fn to_shown(sp: &Spoken, i: usize, end: bool) -> usize {
    let mut delta: i64 = 0;
    for (ss, se, hs, he) in &sp.spans {
        let (ss, se, hs, he) = (*ss as i64, *se as i64, *hs as i64, *he as i64);
        let i64i = i as i64;
        if i64i < ss {
            break;
        }
        if (ss <= i64i && i64i < se) || (end && i64i == se && se > ss) {
            return (if end { he } else { hs }) as usize;
        }
        delta = he - se;
    }
    ((i as i64) + delta).max(0) as usize
}

/// Word timings from Fish (on spoken text) with offsets into the shown text.
pub fn map_words(shown: &str, sp: &Spoken, words: &[Word]) -> Vec<MappedWord> {
    let mut mapped = align::map_words(&sp.text, words);
    let deleted: Vec<(usize, usize)> = sp.spans.iter().filter(|(_, _, hs, he)| he == hs).map(|(ss, se, _, _)| (*ss, *se)).collect();
    let shown_len = char_len(shown);
    for m in mapped.iter_mut() {
        let Some(s) = m.s else { continue };
        if deleted.iter().any(|(ss, se)| *ss <= s && s < *se) {
            // a cue word or similar: nothing on screen to light up
            m.s = None;
            m.e = None;
            continue;
        }
        let ns = to_shown(sp, s, false);
        let ne = (ns + 1).max(to_shown(sp, m.e.unwrap_or(s), true));
        m.s = Some(ns);
        m.e = Some(ne.min(shown_len));
    }
    mapped
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(triples: &[(&str, f64, f64)]) -> Vec<Word> {
        triples.iter().map(|(t, a, b)| Word::new(t, *a, *b)).collect()
    }

    fn shown_of(text: &str, m: &MappedWord) -> String {
        match (m.s, m.e) {
            (Some(s), Some(e)) => crate::segment::char_slice(text, s, e),
            _ => String::new(),
        }
    }

    #[test]
    fn citations_urls_and_brackets_are_rewritten_and_map_back() {
        let shown = "Attention works well [12] as shown at https://arxiv.org/abs/1706.03762 [sic] today.";
        let sp = prepare(shown, None, "");
        assert!(!sp.text.contains('[') && !sp.text.contains(']'), "{}", sp.text);
        assert!(sp.text.contains("a link to arxiv.org") && sp.text.contains("(sic)") && !sp.text.contains("12"));
        let tokens = [
            "Attention", "works", "well", "as", "shown", "at", "a", "link", "to", "arxiv", "org", "sic", "today",
        ];
        let w: Vec<Word> = tokens.iter().enumerate().map(|(i, t)| Word::new(t, i as f64 * 0.2, i as f64 * 0.2 + 0.15)).collect();
        let m = map_words(shown, &sp, &w);
        let by: BTreeMap<String, String> =
            m.iter().filter(|x| x.s.is_some()).map(|x| (x.t.clone(), shown_of(shown, x))).collect();
        assert_eq!(by["Attention"], "Attention");
        assert_eq!(by["today"], "today.");
        // spoken replacement highlights the URL it replaced
        assert!(by["link"].starts_with("https://arxiv.org"), "{}", by["link"]);
    }

    #[test]
    fn lexicon_respelling_maps_to_original_word() {
        let shown = "Ask Kurisu about it.";
        let mut lex = BTreeMap::new();
        lex.insert("Kurisu".to_string(), "Koo-ree-soo".to_string());
        let sp = prepare(shown, Some(&lex), "");
        assert!(sp.text.contains("Koo-ree-soo"));
        let m = map_words(
            shown,
            &sp,
            &words(&[("Ask", 0.0, 0.2), ("Koo", 0.2, 0.3), ("ree", 0.3, 0.4), ("soo", 0.4, 0.5), ("about", 0.5, 0.7)]),
        );
        assert!(shown_of(shown, &m[1]).starts_with("Kurisu"));
        assert_eq!(shown_of(shown, &m[4]), "about");
    }

    #[test]
    fn cue_is_spoken_only() {
        let shown = "That surprised me.";
        let sp = prepare(shown, None, "surprised");
        assert!(sp.text.starts_with("[surprised] "), "{}", sp.text);
        let m = map_words(
            shown,
            &sp,
            &words(&[("surprised", 0.0, 0.3), ("That", 0.3, 0.5), ("surprised", 0.5, 0.9), ("me", 0.9, 1.0)]),
        );
        assert!(m[0].s.is_none());
        assert_eq!(shown_of(shown, &m[1]), "That");
        assert_eq!(shown_of(shown, &m[2]), "surprised");
    }

    #[test]
    fn speaker_markers_in_source_text_are_neutralised() {
        assert!(!prepare("weird <|speaker:1|> text", None, "").text.contains("<|"));
    }
}
