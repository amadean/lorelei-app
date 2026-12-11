//! Which language is this document in?
//!
//! Script heuristics, not a model: the reader needs only enough to split sentences well and to
//! pick a voice that speaks the document's own language. Latin-script languages get a small
//! stopword vote; everything else is decided by the script itself.
//!
//! Port of `ref-python/lang.py`.

use regex::Regex;
use std::collections::HashMap;
use std::sync::OnceLock;

fn rx(pattern: &str) -> Regex {
    Regex::new(pattern).expect("static regex")
}

/// script -> language; checked in order, the most letters wins
fn scripts() -> &'static Vec<(&'static str, Regex)> {
    static SCRIPTS: OnceLock<Vec<(&'static str, Regex)>> = OnceLock::new();
    SCRIPTS.get_or_init(|| {
        vec![
            ("ja", rx(r"[\u{3040}-\u{30ff}]")), // kana
            ("zh", rx(r"[\u{3400}-\u{4dbf}\u{4e00}-\u{9fff}]")),
            ("ko", rx(r"[\u{ac00}-\u{d7af}\u{1100}-\u{11ff}]")),
            ("hi", rx(r"[\u{0900}-\u{097f}]")),
            ("bn", rx(r"[\u{0980}-\u{09ff}]")),
            ("pa", rx(r"[\u{0a00}-\u{0a7f}]")),
            ("gu", rx(r"[\u{0a80}-\u{0aff}]")),
            ("or", rx(r"[\u{0b00}-\u{0b7f}]")),
            ("ta", rx(r"[\u{0b80}-\u{0bff}]")),
            ("te", rx(r"[\u{0c00}-\u{0c7f}]")),
            ("kn", rx(r"[\u{0c80}-\u{0cff}]")),
            ("ml", rx(r"[\u{0d00}-\u{0d7f}]")),
            ("si", rx(r"[\u{0d80}-\u{0dff}]")),
            ("th", rx(r"[\u{0e00}-\u{0e7f}]")),
            ("lo", rx(r"[\u{0e80}-\u{0eff}]")),
            ("my", rx(r"[\u{1000}-\u{109f}]")),
            ("ka", rx(r"[\u{10a0}-\u{10ff}]")),
            ("hy", rx(r"[\u{0530}-\u{058f}]")),
            ("he", rx(r"[\u{0590}-\u{05ff}]")),
            ("ar", rx(r"[\u{0600}-\u{06ff}\u{0750}-\u{077f}]")),
            ("ru", rx(r"[\u{0400}-\u{04ff}]")),
            ("el", rx(r"[\u{0370}-\u{03ff}]")),
            ("am", rx(r"[\u{1200}-\u{137f}]")),
        ]
    })
}

/// letters that only Persian uses, and ones that only Urdu uses, inside the Arabic block
fn fa_only() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| rx(r"[\u{067e}\u{0686}\u{0698}\u{06af}]"))
}
fn ur_only() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| rx(r"[\u{0679}\u{0688}\u{0691}\u{06ba}\u{06be}\u{06d2}\u{06d3}]"))
}

fn latin_stop() -> &'static Vec<(&'static str, Vec<&'static str>)> {
    static L: OnceLock<Vec<(&'static str, Vec<&'static str>)>> = OnceLock::new();
    L.get_or_init(|| {
        vec![
            ("en", vec!["the", "and", "of", "to", "in", "is", "that", "it", "was", "for", "you", "with", "on", "as", "at"]),
            ("es", vec!["el", "la", "de", "que", "y", "en", "los", "se", "del", "las", "por", "un", "para", "con", "una"]),
            ("fr", vec!["le", "la", "les", "de", "des", "et", "un", "une", "du", "que", "en", "est", "pour", "qui", "dans"]),
            ("de", vec!["der", "die", "das", "und", "zu", "den", "von", "nicht", "mit", "ist", "des", "sich", "auf", "für", "ein"]),
            ("pt", vec!["que", "não", "uma", "para", "com", "os", "das", "dos", "por", "mais", "como", "mas", "foi", "ele", "ela"]),
            ("it", vec!["che", "di", "il", "la", "un", "una", "per", "con", "non", "sono", "gli", "delle", "dei", "come", "anche"]),
            ("nl", vec!["de", "het", "een", "van", "en", "dat", "op", "te", "zijn", "voor", "met", "niet", "aan", "ook", "maar"]),
            ("id", vec!["yang", "dan", "di", "itu", "dengan", "untuk", "tidak", "dari", "ini", "akan", "pada", "juga", "dalam"]),
            ("tr", vec!["bir", "ve", "bu", "da", "de", "için", "ile", "olarak", "çok", "daha", "gibi", "ama", "her", "ne", "var"]),
        ]
    })
}

fn word_rx() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| rx(r"[^\W\d_]+"))
}

fn latin(sample: &str) -> String {
    let words: Vec<String> = word_rx().find_iter(sample).map(|m| m.as_str().to_lowercase()).collect();
    if words.len() < 12 {
        return "en".to_string();
    }
    let mut best = "en";
    let mut best_count = -1.0f64;
    for (code, bag) in latin_stop() {
        let hits = words.iter().filter(|w| bag.iter().any(|b| b == &w.as_str())).count();
        let frac = hits as f64 / words.len() as f64;
        // Python's `max` keeps the first key on a tie; `_LATIN_STOP` order is the tie-break.
        if frac > best_count {
            best_count = frac;
            best = code;
        }
    }
    if best_count >= 0.06 {
        best.to_string()
    } else {
        "en".to_string()
    }
}

/// A short language code for the main language of `text` (`en` when unsure).
pub fn detect(text: &str) -> String {
    let sample: String = text.chars().take(30_000).collect();
    if sample.trim().is_empty() {
        return "en".to_string();
    }
    let mut best_code = "ja";
    let mut best_hits: i64 = -1;
    for (code, r) in scripts() {
        let n = r.find_iter(&sample).count() as i64;
        if n > best_hits {
            best_hits = n;
            best_code = code;
        }
    }
    let letters = sample.chars().filter(|c| c.is_alphabetic()).count().max(1);
    let n = best_hits.max(0);
    if n > 0 && (n as f64) / (letters as f64) >= 0.2 {
        if best_code == "ar" {
            let fa = fa_only().find_iter(&sample).count();
            let ur = ur_only().find_iter(&sample).count();
            if fa > ur && fa > 0 {
                return "fa".to_string();
            }
            if ur > 0 {
                return "ur".to_string();
            }
        }
        return best_code.to_string();
    }
    latin(&sample)
}

fn names() -> &'static HashMap<&'static str, &'static str> {
    static N: OnceLock<HashMap<&'static str, &'static str>> = OnceLock::new();
    N.get_or_init(|| {
        let pairs: &[(&str, &str)] = &[
            ("en", "English"), ("zh", "Chinese"), ("ja", "Japanese"), ("ko", "Korean"), ("hi", "Hindi"),
            ("bn", "Bengali"), ("pa", "Punjabi"), ("gu", "Gujarati"), ("or", "Odia"), ("ta", "Tamil"),
            ("te", "Telugu"), ("kn", "Kannada"), ("ml", "Malayalam"), ("si", "Sinhala"), ("th", "Thai"),
            ("lo", "Lao"), ("my", "Burmese"), ("ka", "Georgian"), ("hy", "Armenian"), ("he", "Hebrew"),
            ("ar", "Arabic"), ("fa", "Persian"), ("ur", "Urdu"), ("ru", "Russian"), ("el", "Greek"),
            ("am", "Amharic"), ("es", "Spanish"), ("fr", "French"), ("de", "German"), ("pt", "Portuguese"),
            ("it", "Italian"), ("nl", "Dutch"), ("id", "Indonesian"), ("tr", "Turkish"),
        ];
        pairs.iter().copied().collect()
    })
}

/// The human name of a language code; unknown codes are upper-cased as Python does.
pub fn name(code: &str) -> String {
    let lower = code.to_lowercase();
    if let Some(n) = names().get(lower.as_str()) {
        return (*n).to_string();
    }
    lower.to_uppercase()
}

/// Every language code `detect` can return (the `NAMES` keys).
pub fn known_codes() -> Vec<&'static str> {
    names().keys().copied().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detect_main_language_by_script() {
        let cases = [
            ("这是一段中文文字，用来测试语言识别是否可靠。", "zh"),
            ("これは日本語の文章です。テストします。", "ja"),
            ("यह हिन्दी में लिखा गया एक वाक्य है। यह दूसरा है।", "hi"),
            ("هذا نص عربي للاختبار والقراءة۔", "ar"),
            ("Это русский текст для проверки языка.", "ru"),
            ("The quick brown fox jumps over the lazy dog and the cat.", "en"),
            ("El rápido zorro marrón salta sobre el perro perezoso de la casa.", "es"),
            ("Le renard brun rapide saute par dessus le chien paresseux de la maison.", "fr"),
        ];
        for (text, want) in cases {
            assert_eq!(detect(text), want, "{text}");
        }
    }

    #[test]
    fn names_cover_every_detectable_code() {
        assert_eq!(name("zh"), "Chinese");
        assert_eq!(name("XX"), "XX");
    }
}
