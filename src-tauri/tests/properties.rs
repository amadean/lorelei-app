//! Property tests ported from `ref-python/test_core.py` (the hypothesis suites).
//!
//! Each one is the Rust twin of a `@given` test: same generators, same invariants.

use lorelei_lib::core::{align, lang, segment};
use proptest::prelude::*;
use proptest::string::string_regex;

const SEPS: [&str; 6] = [" ", ", ", ". ", "; ", " — ", "’s "];

fn words_for(tokens: &[String]) -> Vec<align::Word> {
    let mut t = 0.0;
    tokens
        .iter()
        .map(|tok| {
            let w = align::Word::new(tok, t, t + 0.2);
            t += 0.25;
            w
        })
        .collect()
}

fn strip_ws(s: &str) -> String {
    s.chars().filter(|c| !c.is_whitespace()).collect()
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 200, ..ProptestConfig::default() })]

    /// Every token lands on a character range that is in bounds, monotonic and starts with the token.
    #[test]
    fn property_offsets_are_monotonic_in_bounds_and_match_tokens(
        tokens in prop::collection::vec(string_regex("[A-Za-z]{1,9}").unwrap(), 1..=40),
        seps in prop::collection::vec(prop::sample::select(SEPS.to_vec()), 40..=40),
    ) {
        let mut raw = String::new();
        for (i, t) in tokens.iter().enumerate() {
            raw.push_str(t);
            raw.push_str(seps[i]);
        }
        let text = raw.trim().to_string();
        let m = align::map_words(&text, &words_for(&tokens));
        prop_assert_eq!(m.len(), tokens.len());
        let mut last_end = 0usize;
        for (tok, x) in tokens.iter().zip(m.iter()) {
            let (s, e) = match (x.s, x.e) {
                (Some(s), Some(e)) => (s, e),
                _ => return Err(TestCaseError::fail(format!("unmapped token {tok:?} in {text:?}"))),
            };
            prop_assert!(s < e && e <= text.chars().count(), "{} {} {}", s, e, text);
            prop_assert!(s >= last_end, "{} < {} in {:?}", s, last_end, text);
            let shown = segment::char_slice(&text, s, e).to_lowercase();
            prop_assert!(shown.starts_with(&tok.to_lowercase()), "{:?} vs {:?} in {:?}", shown, tok, text);
            last_end = e;
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 150, ..ProptestConfig::default() })]

    /// Segments cover the paragraph in order, and stay within the limit unless a token cannot break.
    #[test]
    fn property_segments_cover_paragraph_in_order_within_limit(
        sents in prop::collection::vec(string_regex("[A-Z][a-z]{2,12}( [a-z]{2,10}){2,30}[.!?]").unwrap(), 1..=25),
        limit in 80usize..=600,
    ) {
        let para = sents.join(" ");
        let spans = segment::split_paragraph(&para, limit);
        prop_assert!(!spans.is_empty());
        let covered: String = spans.iter().map(|(s, e)| segment::char_slice(&para, *s, *e)).collect();
        prop_assert_eq!(strip_ws(&covered), strip_ws(&para));
        let mut prev = 0usize;
        for (s, e) in &spans {
            prop_assert!(prev <= *s && s < e && *e <= para.chars().count(), "{} {} {} {:?}", prev, s, e, para);
            let piece = segment::char_slice(&para, *s, *e);
            prop_assert!(e - s <= limit || !piece.contains(' '), "{} chars, limit {}", e - s, limit);
            prev = *e;
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 150, ..ProptestConfig::default() })]

    /// CJK spans are ordered, in bounds, and cover every character.
    #[test]
    fn property_cjk_spans_are_ordered_and_cover_every_character(
        parts in prop::collection::vec(prop::sample::select(vec!["你好", "世界", "这是一个句子", "今天"]), 1..=12),
        marks in prop::collection::vec(prop::sample::select(vec!["。", "！", "？", "」"]), 12..=12),
    ) {
        let mut text = String::new();
        for (i, p) in parts.iter().enumerate() {
            text.push_str(p);
            text.push_str(marks[i]);
        }
        let spans = segment::sentences(&text);
        prop_assert!(!spans.is_empty());
        let mut prev = 0usize;
        for (s, e) in &spans {
            prop_assert!(prev <= *s && s < e && *e <= text.chars().count(), "{} {} {} {:?}", prev, s, e, text);
            prev = *e;
        }
        let covered: String = spans.iter().map(|(s, e)| segment::char_slice(&text, *s, *e)).collect();
        prop_assert_eq!(strip_ws(&covered), strip_ws(&text));
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 80, ..ProptestConfig::default() })]

    /// Hindi danda pieces never leave an empty sentence and never drop characters.
    #[test]
    fn property_hindi_danda_never_leaves_a_sentence_empty(
        pieces in prop::collection::vec(prop::sample::select(vec!["है।", "नहीं॥", "ठीक।", "क्यों?"]), 2..=20),
    ) {
        let text = pieces.join(" ");
        let spans = segment::sentences(&text);
        prop_assert!(!spans.is_empty());
        for (s, e) in &spans {
            prop_assert!(!segment::char_slice(&text, *s, *e).trim().is_empty());
        }
        let total: usize = spans.iter().map(|(s, e)| e - s).sum();
        prop_assert!(total >= text.chars().filter(|c| *c != ' ').count());
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 60, ..ProptestConfig::default() })]

    /// `detect` always returns a known code, and the same code twice.
    #[test]
    fn detect_always_returns_a_known_code(text in string_regex("[a-z .,;!?]{0,200}").unwrap()) {
        let code = lang::detect(&text);
        prop_assert!(lang::known_codes().contains(&code.as_str()), "unknown code {}", code);
        prop_assert_eq!(&code, &lang::detect(&text));
    }
}
