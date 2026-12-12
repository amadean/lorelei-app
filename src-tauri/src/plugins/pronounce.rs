//! Pronunciations: fix a word while listening, keep it per book or everywhere.
//!
//! The reader's word menu opens a sheet that asks for a respelling ("Filby" -> "Fill-bee").
//! Preview renders the containing sentence with the replacement through Fish, saves the mp3 in
//! this plugin's folder and hands back a `/files/pronounce/<name>` URL (cached by content hash).
//! "Everywhere" merges the pair into the core lexicon (the same rows `speech::prepare` reads).
//! "Every book" is stored in `pronounce_book`, which the core engine already reads through
//! `Store::doc_lexicon`, so a book-only entry really does change how that book is spoken.
//!
//! The "Names" tab lists the words in this book most likely to be mispronounced.
//!
//! Port of `ref-python/features/pronounce.py`.

use super::kit::{BoxFuture, Kit, Plugin, Reply, Request};
use crate::fish::SynthOptions;
use crate::speech;
use regex::Regex;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Mutex, OnceLock};

pub const MAX_TEXT: usize = 600;
pub const MAX_CANDIDATES: usize = 120;

/// Exactly the Python schema: `src-tauri/src/store.rs` `doc_lexicon()` reads `pronounce_book`.
pub const SCHEMA: &str = "
create table if not exists pronounce_book (
    doc text not null,
    word text not null,
    say text not null,
    created real not null,
    primary key (doc, word)
);
create table if not exists pronounce_clips (
    key text primary key,
    file text not null,
    duration real not null default 0,
    voice text not null default '',
    created real not null
);
";

const ABBREV: &[&str] = &[
    "mr", "mrs", "ms", "dr", "st", "prof", "sr", "jr", "vs", "etc", "eg", "ie", "no", "fig", "ch", "vol", "p", "pp", "mt",
    "capt", "col", "gen", "lt", "rev", "hon", "messrs", "mme", "mlle",
];

/// Capitalized words that are almost never a name worth teaching the voice.
const COMMON: &[&str] = &[
    "i", "i'm", "i've", "i'll", "i'd", "a", "an", "the", "and", "but", "or", "if", "it", "he", "she", "they", "we", "you",
    "my", "his", "her", "their", "our", "this", "that", "these", "those", "there", "then", "than", "when", "what", "who",
    "whom", "why", "how", "so", "as", "at", "in", "on", "of", "to", "for", "with", "from", "by", "not", "no", "yes", "oh",
    "well", "now", "just", "one", "two", "three", "never", "nothing", "every", "some", "all", "any", "do", "did", "does",
    "is", "are", "was", "were", "be", "been", "has", "have", "had", "will", "would", "can", "could", "should", "may",
    "might", "must", "shall", "yet", "still", "only", "even", "also", "again", "once", "here", "where", "while", "after",
    "before", "because", "though", "although", "however", "perhaps", "maybe", "indeed", "course", "anyway", "somehow",
    "suddenly", "presently", "meanwhile", "besides", "toward",
];

const UNITS: &[&str] = &[
    "kg", "km", "cm", "mm", "mi", "mph", "kph", "ft", "lb", "lbs", "oz", "mg", "ml", "years", "year", "days", "hours",
    "minutes", "seconds", "ad", "bc", "am", "pm", "%", "\u{00b0}c", "\u{00b0}f",
];

fn weight(kind: &str) -> f64 {
    match kind {
        "diacritic" => 1.7,
        "acronym" => 1.4,
        "number" => 1.2,
        "title" => 0.7,
        _ => 1.0,
    }
}

fn kind_label(kind: &str) -> &str {
    match kind {
        "diacritic" => "accented",
        "acronym" => "acronym",
        "number" => "number",
        "title" => "title",
        _ => "name",
    }
}

fn rx(slot: &'static OnceLock<Regex>, pattern: &str) -> &'static Regex {
    slot.get_or_init(|| Regex::new(pattern).expect("valid pattern"))
}

fn edge_rx() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    rx(&R, r"^[^\w]+|[^\w]+$")
}
fn token_rx() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    rx(&R, r"\S+")
}
fn digits_rx() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    rx(&R, r"\d")
}
fn number_rx() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    rx(&R, "^(?:\\d[\\d.,:/\\u{2013}\\-]*[%\\u{00b0}]?)$")
}
fn acronym_rx() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    rx(&R, r"^[A-Z][A-Z0-9&.\-]{1,7}s?$")
}
fn number_sep_rx() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    rx(&R, r"\d[.,:/]")
}

// ---------------------------------------------------------------- words and sentences

/// The word without surrounding punctuation, as the reader should show it.
pub fn clean_word(raw: &str) -> String {
    edge_rx().replace_all(raw, "").trim().to_string()
}

fn prev_word(t: &[char], i: usize) -> String {
    let mut j = i as i64 - 1;
    while j >= 0 && t[j as usize].is_whitespace() {
        j -= 1;
    }
    while j >= 0 && !t[j as usize].is_whitespace() {
        j -= 1;
    }
    let slice: String = t[(j + 1) as usize..i].iter().collect();
    clean_word(&slice).to_lowercase()
}

fn is_abbrev(word: &str) -> bool {
    ABBREV.contains(&word)
}

/// Does `t[i]` end a sentence? A period after a title does not.
fn is_stop(t: &[char], i: usize) -> bool {
    let ch = t[i];
    if ch == '!' || ch == '?' || ch == '\u{2026}' || ch == '\n' {
        return true;
    }
    if ch == '.' {
        return !is_abbrev(&prev_word(t, i + 1));
    }
    false
}

fn collapse(text: &[char]) -> String {
    let mut out = String::new();
    let mut space = false;
    for &c in text {
        if c.is_whitespace() {
            space = !out.is_empty();
        } else {
            if space {
                out.push(' ');
                space = false;
            }
            out.push(c);
        }
    }
    out
}

/// The sentence around `t[start..end]`, whitespace collapsed. Offsets are characters.
pub fn sentence_at(text: &str, start: usize, end: usize, limit: usize) -> String {
    let t: Vec<char> = text.chars().collect();
    if t.is_empty() {
        return String::new();
    }
    let start = start.min(t.len() - 1);
    let mut s = start;
    while s > 0 && !is_stop(&t, s - 1) && start - s < limit {
        s -= 1;
    }
    let mut e = end.max(start);
    while e < t.len() && !is_stop(&t, e) && e - start < limit {
        e += 1;
    }
    if e < t.len() && matches!(t[e], '.' | '!' | '?') {
        e += 1;
    }
    collapse(&t[s..e])
}

fn at_sentence_start(t: &[char], i: usize) -> bool {
    let mut j = i as i64 - 1;
    while j >= 0 && t[j as usize].is_whitespace() {
        j -= 1;
    }
    if j < 0 {
        return true;
    }
    let ch = t[j as usize];
    if matches!(ch, '!' | '?' | '\u{2026}' | ':' | ';' | '\u{2014}' | '\u{2013}') {
        return true;
    }
    if ch == '.' {
        return !is_abbrev(&prev_word(t, i));
    }
    if matches!(ch, '"' | '\'' | '\u{201d}' | '\u{2019}' | ')') {
        let mut k = j;
        while k >= 0 && matches!(t[k as usize], '"' | '\'' | '\u{201d}' | '\u{2019}' | ')') {
            k -= 1;
        }
        if k >= 0 && matches!(t[k as usize], '.' | '!' | '?') {
            let kk = k as usize;
            return t[kk] != '.' || !is_abbrev(&prev_word(t, kk));
        }
    }
    false
}

fn kind_of(core: &str, raw: &str, at_start: bool, next_token: &str) -> Option<&'static str> {
    let chars: Vec<char> = core.chars().collect();
    if digits_rx().is_match(core) && number_rx().is_match(core) {
        let inner = core.trim_matches(|c| c == '%' || c == '\u{00b0}');
        if number_sep_rx().is_match(inner) || UNITS.contains(&next_token.to_lowercase().as_str()) {
            return Some("number");
        }
        return None;
    }
    let letters = chars.iter().filter(|c| c.is_alphabetic()).count();
    if letters < 2 {
        return None;
    }
    if chars
        .iter()
        .any(|c| ('\u{00C0}'..='\u{024F}').contains(c) || ('\u{1E00}'..='\u{1EFF}').contains(c))
    {
        return Some("diacritic");
    }
    if acronym_rx().is_match(core) && chars.iter().filter(|c| c.is_uppercase()).count() >= 2 {
        return Some("acronym");
    }
    let lower = core.to_lowercase();
    if raw.ends_with('.') && is_abbrev(&lower) && chars.first().map(|c| c.is_uppercase()).unwrap_or(false) {
        return Some("title");
    }
    if chars.first().map(|c| c.is_uppercase()).unwrap_or(false) && !at_start && !COMMON.contains(&lower.as_str()) {
        return Some("name");
    }
    None
}

/// Words in `text` worth a pronunciation, most likely first.
pub fn find_candidates(text: &str, limit: usize) -> Vec<Value> {
    let chars: Vec<char> = text.chars().collect();
    let mut byte_to_char = vec![0usize; text.len() + 1];
    let mut n = 0usize;
    for (b, _) in text.char_indices() {
        byte_to_char[b] = n;
        n += 1;
    }
    byte_to_char[text.len()] = n;

    let tokens: Vec<(usize, usize, &str)> =
        token_rx().find_iter(text).map(|m| (m.start(), m.end(), m.as_str())).collect();
    let mut found: HashMap<String, Value> = HashMap::new();
    let mut order: Vec<String> = Vec::new();
    for (idx, (start, end, raw)) in tokens.iter().copied().enumerate() {
        let core = clean_word(raw);
        if core.is_empty() {
            continue;
        }
        let nxt = tokens.get(idx + 1).map(|t| t.2).unwrap_or("");
        let cs = byte_to_char[start];
        let ce = byte_to_char[end];
        let Some(kind) = kind_of(&core, raw, at_sentence_start(&chars, cs), &clean_word(nxt)) else { continue };
        let key = core.to_lowercase();
        if let Some(hit) = found.get_mut(&key) {
            let count = hit["count"].as_i64().unwrap_or(0) + 1;
            hit["count"] = json!(count);
            continue;
        }
        order.push(key.clone());
        found.insert(
            key,
            json!({
                "word": core,
                "count": 1,
                "kind": kind,
                "sample": sentence_at(text, cs, ce, 300),
            }),
        );
    }
    let mut items: Vec<Value> = order.iter().filter_map(|k| found.remove(k)).collect();
    for it in items.iter_mut() {
        let count = it["count"].as_f64().unwrap_or(0.0);
        let kind = it["kind"].as_str().unwrap_or("name").to_string();
        it["score"] = json!(((count * weight(&kind)) * 100.0).round() / 100.0);
        it["reason"] = json!(kind_label(&kind));
    }
    items.sort_by(|a, b| {
        let sa = a["score"].as_f64().unwrap_or(0.0);
        let sb = b["score"].as_f64().unwrap_or(0.0);
        sb.partial_cmp(&sa)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| b["count"].as_i64().unwrap_or(0).cmp(&a["count"].as_i64().unwrap_or(0)))
            .then_with(|| {
                a["word"].as_str().unwrap_or("").to_lowercase().cmp(&b["word"].as_str().unwrap_or("").to_lowercase())
            })
    });
    items.truncate(limit.max(1));
    items
}

/// `base` with `updates` written over it; nothing already there is lost.
pub fn merge_lexicon(base: &BTreeMap<String, String>, updates: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    let mut out: BTreeMap<String, String> = BTreeMap::new();
    for (k, v) in base.iter().chain(updates.iter()) {
        let (k, v) = (k.trim(), v.trim());
        if !k.is_empty() && !v.is_empty() {
            out.insert(k.to_string(), v.to_string());
        }
    }
    out
}

// ---------------------------------------------------------------- storage

fn now() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

fn book(kit: &Kit, doc_id: &str) -> Result<BTreeMap<String, String>, String> {
    kit.with_db(|c| {
        let mut stmt = c.prepare("select word, say from pronounce_book where doc = ?1 order by word")?;
        let rows = stmt.query_map([doc_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        let mut out = BTreeMap::new();
        for row in rows {
            let (w, s) = row?;
            out.insert(w, s);
        }
        Ok(out)
    })
}

fn book_json(map: &BTreeMap<String, String>) -> Value {
    let mut out = Map::new();
    for (k, v) in map {
        out.insert(k.clone(), json!(v));
    }
    Value::Object(out)
}

fn voice_for(kit: &Kit, meta: &Value) -> String {
    meta.get("voice")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| kit.default_voice())
}

fn signature(body: &crate::segment::Body) -> String {
    let head: String = body.paras.iter().take(8).map(|p| p.text.chars().take(60).collect::<String>()).collect();
    let mut h = Sha256::new();
    h.update(head.as_bytes());
    let digest = hex::encode(h.finalize());
    format!("{}|{}|{}", body.chars, body.segments.len(), &digest[..12])
}

fn prose(body: &crate::segment::Body, limit: usize) -> String {
    let mut parts: Vec<&str> = Vec::new();
    let mut total = 0usize;
    for p in &body.paras {
        if p.skip || p.kind == "h" {
            continue;
        }
        parts.push(&p.text);
        total += p.text.chars().count();
        if total > limit {
            break;
        }
    }
    parts.join("\n")
}

static CAND_CACHE: OnceLock<Mutex<HashMap<String, (String, Value)>>> = OnceLock::new();
static LEX_LOCK: Mutex<()> = Mutex::new(());

fn candidate_cache() -> &'static Mutex<HashMap<String, (String, Value)>> {
    CAND_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn pct_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            let hexval = |c: u8| (c as char).to_digit(16);
            if let (Some(h), Some(l)) = (hexval(b[i + 1]), hexval(b[i + 2])) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn clip_name(key: &str) -> String {
    format!("{key}.mp3")
}

// ---------------------------------------------------------------- routes

pub fn plugin() -> Plugin {
    Plugin { name: "pronounce", title: "Pronunciations", web: true, css: true, schema: SCHEMA, handle }
}

fn handle<'a>(kit: &'a Kit, req: Request<'a>) -> BoxFuture<'a, Reply> {
    Box::pin(async move {
        match (req.method, req.parts.as_slice()) {
            ("GET", [doc, "candidates"]) => candidates(kit, doc),
            ("PUT", ["global"]) => put_global(kit, &req),
            ("POST", ["preview"]) => preview(kit, &req).await,
            ("GET", [doc, "lexicon"]) => lexicon(kit, doc),
            ("PUT", [doc, "book"]) => put_book(kit, doc, &req),
            ("DELETE", [doc, "book", word]) => del_book(kit, doc, word),
            _ => Reply::not_found(),
        }
    })
}

fn candidates(kit: &Kit, doc_id: &str) -> Reply {
    let Some((_, body)) = kit.doc(doc_id) else { return Reply::err(404, "No such document.") };
    let sig = signature(&body);
    let cache = candidate_cache();
    {
        let mut c = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((hit_sig, items)) = c.get(doc_id) {
            if *hit_sig == sig {
                return Reply::ok(json!({ "doc": doc_id, "items": items, "cached": true }));
            }
        }
        if c.len() > 64 {
            c.clear();
        }
    }
    let items = Value::Array(find_candidates(&prose(&body, 400_000), MAX_CANDIDATES));
    cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(doc_id.to_string(), (sig, items.clone()));
    Reply::ok(json!({ "doc": doc_id, "items": items, "cached": false }))
}

fn put_global(kit: &Kit, req: &Request<'_>) -> Reply {
    let word = clean_word(&req.str("word"));
    let say: String = req.str("say").trim().chars().take(200).collect();
    if word.is_empty() || say.is_empty() {
        return Reply::err(400, "Send the word and how it should sound.");
    }
    let _guard = LEX_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let base = match kit.store().lexicon() {
        Ok(b) => b,
        Err(e) => return Reply::err(500, e.to_string()),
    };
    let mut updates = BTreeMap::new();
    updates.insert(word.clone(), say.clone());
    let merged = merge_lexicon(&base, &updates);
    if let Err(e) = kit.store().put_lexicon(&merged) {
        return Reply::err(500, e.to_string());
    }
    match kit.store().lexicon() {
        Ok(lex) => Reply::ok(json!({ "lexicon": book_json(&lex), "word": word, "say": say })),
        Err(e) => Reply::err(500, e.to_string()),
    }
}

async fn preview(kit: &Kit, req: &Request<'_>) -> Reply {
    let doc_id = req.str("doc");
    let Some((meta, _)) = kit.doc(&doc_id) else { return Reply::err(404, "No such document.") };
    let word = clean_word(&req.str("word"));
    let say: String = req.str("say").trim().chars().take(200).collect();
    if word.is_empty() {
        return Reply::err(400, "Send the word to fix.");
    }
    let raw_text = collapse(&req.str("text").trim().chars().collect::<Vec<_>>());
    let shown: String = raw_text.chars().take(MAX_TEXT).collect();
    let shown = if shown.is_empty() { word.clone() } else { shown };

    let mut lex = BTreeMap::new();
    if !say.is_empty() {
        lex.insert(word.clone(), say.clone());
    }
    let base_sp = speech::prepare(&shown, None, "");
    let sp = speech::prepare(&shown, Some(&lex), "");
    let voice = voice_for(kit, &meta);
    let mut h = Sha256::new();
    h.update(format!("pron|{voice}|{}", sp.text).as_bytes());
    let key = hex::encode(h.finalize())[..32].to_string();
    let name = clip_name(&key);
    let path = kit.feature_dir("pronounce").join(&name);

    let existing: Option<f64> = match kit.with_db(|c| {
        use rusqlite::OptionalExtension;
        c.query_row("select duration from pronounce_clips where key = ?1", [&key], |r| r.get::<_, f64>(0)).optional()
    }) {
        Ok(v) => v,
        Err(e) => return Reply::err(500, e),
    };

    let duration = if existing.is_none() || !path.is_file() {
        let opts = SynthOptions::default();
        let (audio, duration) = match kit.synthesize(&sp.text, &voice, &opts).await {
            Ok(v) => v,
            Err(e) => return Reply::err(502, e.message.chars().take(240).collect::<String>()),
        };
        let tmp = kit.feature_dir("pronounce").join(format!("{key}.{}.part", std::process::id()));
        if let Err(e) = std::fs::write(&tmp, &audio).and_then(|_| std::fs::rename(&tmp, &path)) {
            let _ = std::fs::remove_file(&tmp);
            return Reply::err(500, format!("Could not save the preview ({e})."));
        }
        if let Err(e) = kit.with_db(|c| {
            c.execute(
                "insert or replace into pronounce_clips (key, file, duration, voice, created) values (?1,?2,?3,?4,?5)",
                rusqlite::params![key, name, duration, voice, now()],
            )
            .map(|_| ())
        }) {
            return Reply::err(500, e);
        }
        duration
    } else {
        existing.unwrap_or(0.0)
    };

    Reply::ok(json!({
        "url": kit.file_url("pronounce", &name),
        "duration": (duration * 1000.0).round() / 1000.0,
        "changed": sp.text != base_sp.text,
        "spoken": sp.text,
        "word": word,
        "say": say,
    }))
}

fn lexicon(kit: &Kit, doc_id: &str) -> Reply {
    if kit.doc(doc_id).is_none() {
        return Reply::err(404, "No such document.");
    }
    let global = match kit.store().lexicon() {
        Ok(g) => g,
        Err(e) => return Reply::err(500, e.to_string()),
    };
    match book(kit, doc_id) {
        Ok(b) => Reply::ok(json!({ "book": book_json(&b), "global": book_json(&global) })),
        Err(e) => Reply::err(500, e),
    }
}

fn put_book(kit: &Kit, doc_id: &str, req: &Request<'_>) -> Reply {
    if kit.doc(doc_id).is_none() {
        return Reply::err(404, "No such document.");
    }
    let word = clean_word(&req.str("word"));
    let say: String = req.str("say").trim().chars().take(200).collect();
    if word.is_empty() || say.is_empty() {
        return Reply::err(400, "Send the word and how it should sound.");
    }
    if let Err(e) = kit.with_db(|c| {
        c.execute(
            "insert or replace into pronounce_book (doc, word, say, created) values (?1,?2,?3,?4)",
            rusqlite::params![doc_id, word, say, now()],
        )
        .map(|_| ())
    }) {
        return Reply::err(500, e);
    }
    match book(kit, doc_id) {
        Ok(b) => Reply::ok(json!({ "book": book_json(&b), "word": word, "say": say })),
        Err(e) => Reply::err(500, e),
    }
}

fn del_book(kit: &Kit, doc_id: &str, word: &str) -> Reply {
    if kit.doc(doc_id).is_none() {
        return Reply::err(404, "No such document.");
    }
    let word = clean_word(&pct_decode(word));
    if let Err(e) = kit.with_db(|c| {
        c.execute("delete from pronounce_book where doc = ?1 and word = ?2", rusqlite::params![doc_id, word]).map(|_| ())
    }) {
        return Reply::err(500, e);
    }
    match book(kit, doc_id) {
        Ok(b) => Reply::ok(json!({ "book": book_json(&b) })),
        Err(e) => Reply::err(500, e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::{AppState, Core};
    use crate::engine::Engine;
    use crate::fish::{FishClient, RetryPolicy};
    use crate::jobs::Jobs;
    use crate::plugins::{self, kit::{Kit, Request}};
    use proptest::prelude::*;
    use serde_json::{json, Value};
    use std::collections::HashMap;
    use std::sync::Arc;
    use tempfile::TempDir;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const SAMPLE: &str = "Mr. Bennet replied that Netherfield was taken. NASA sent a probe to the café. \
                          The instrument weighed 3.5 kg. Filby laughed, and Filby left. They met Anna at 10:30.";

    async fn call(kit: &Kit, method: &str, path: &str, body: Value) -> (u16, Value) {
        let parts: Vec<&str> = path.trim_matches('/').split('/').collect();
        let q = HashMap::new();
        let req = Request { method, parts: parts[1..].to_vec(), query: &q, body: &body, files: vec![] };
        let reply = plugins::route(kit, parts[0], req).await.expect("plugin exists");
        (reply.status, reply.json)
    }

    fn shared(dir: &TempDir) -> Arc<AppState> {
        AppState::new(dir.path().to_path_buf()).unwrap().into_shared()
    }

    fn kit_on(dir: &TempDir) -> Kit {
        Kit::new(shared(dir))
    }

    /// A state whose Fish client talks to `uri` instead of api.fish.audio.
    fn shared_with_fish(dir: &TempDir, uri: &str) -> Arc<AppState> {
        std::fs::write(dir.path().join("secrets.json"), json!({ "fish_api_key": "test-key" }).to_string()).unwrap();
        let state = AppState::new(dir.path().to_path_buf()).unwrap();
        let store = state.store.clone();
        let fish = Arc::new(FishClient::with_options(
            "test-key",
            uri,
            vec!["s3-pro-free".to_string()],
            1,
            RetryPolicy { attempts: 1, ..Default::default() },
        ));
        let engine = Arc::new(Engine::new(store.clone(), fish.clone()));
        let jobs = Jobs::new(store, engine.clone());
        *state.core.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(Core { fish, engine, jobs });
        state.into_shared()
    }

    fn sse_with_audio() -> String {
        use base64::Engine as _;
        let audio = base64::engine::general_purpose::STANDARD.encode(b"ID3fake-mp3-bytes");
        json!({
            "audio_base64": audio,
            "chunk_seq": 0,
            "chunk_audio_offset_sec": 0.0,
            "alignment": { "audio_duration": 1.0, "segments": [
                { "text": "Said", "start": 0.0, "end": 0.5 },
                { "text": "Filby", "start": 0.5, "end": 1.0 }
            ]}
        })
        .to_string()
    }

    async fn mock_fish() -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/tts/stream/with-timestamp"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(format!("data: {}\n\ndata: [DONE]\n\n", sse_with_audio())),
            )
            .mount(&server)
            .await;
        server
    }

    fn save(kit: &Kit, text: &str, title: &str) -> String {
        let doc = crate::import::from_text(text, title, "paste").unwrap();
        kit.save_new_doc(&doc, None).unwrap()["id"].as_str().unwrap().to_string()
    }

    // ------------------------------------------------------------ what counts as tricky

    #[test]
    fn candidates_find_the_words_a_voice_gets_wrong() {
        let items = find_candidates(SAMPLE, MAX_CANDIDATES);
        let words: std::collections::BTreeSet<String> =
            items.iter().map(|i| i["word"].as_str().unwrap().to_string()).collect();
        for want in ["Bennet", "Netherfield", "NASA", "café", "Filby", "Anna", "Mr"] {
            assert!(words.contains(want), "missing {want} in {words:?}");
        }
        for unwanted in ["replied", "probe", "The", "They"] {
            assert!(!words.contains(unwanted), "{unwanted} should not be a candidate");
        }
        let kind = |w: &str| items.iter().find(|i| i["word"] == w).unwrap()["kind"].as_str().unwrap().to_string();
        assert_eq!(kind("NASA"), "acronym");
        assert_eq!(kind("café"), "diacritic");
        assert_eq!(kind("Bennet"), "name");
        assert_eq!(kind("3.5"), "number");
        let bennet = items.iter().find(|i| i["word"] == "Bennet").unwrap();
        assert!(bennet["sample"].as_str().unwrap().starts_with("Mr. Bennet replied"), "{bennet}");
    }

    #[test]
    fn candidates_rank_by_how_often_the_word_appears() {
        let text = "Weena ran. Then Weena stopped, and Weena looked back at the Morlocks.";
        let items = find_candidates(text, MAX_CANDIDATES);
        let words: Vec<&str> = items.iter().map(|i| i["word"].as_str().unwrap()).collect();
        assert!(words.iter().position(|w| *w == "Weena") < words.iter().position(|w| *w == "Morlocks"));
        let weena = items.iter().find(|i| i["word"] == "Weena").unwrap();
        assert_eq!(weena["count"], 2);
        assert!(weena["sample"].as_str().unwrap().contains("Weena"));
    }

    #[test]
    fn clean_word_strips_only_the_edges() {
        assert_eq!(clean_word("\u{201c}Filby,\u{201d}"), "Filby");
        assert_eq!(clean_word("café."), "café");
        assert_eq!(clean_word("10:30"), "10:30");
        assert_eq!(clean_word("--"), "");
    }

    #[test]
    fn sentence_at_keeps_a_title_inside_the_sentence() {
        let text = "Mr. Bennet replied. Then he left.";
        let off = text.chars().take_while(|c| *c != 'B').count();
        assert!(sentence_at(text, off, 0, 300).starts_with("Mr. Bennet replied."));
    }

    #[test]
    fn a_candidate_table_matches_the_python_rules() {
        let table: [(&str, Option<&str>); 9] = [
            ("NASA", Some("acronym")),
            ("3.5", Some("number")),
            ("3", None),
            ("3 kg", Some("number")),
            ("café", Some("diacritic")),
            ("the", None),
            ("Filby", Some("name")),
            ("Mr.", Some("title")),
            ("A", None),
        ];
        for (text, want) in table {
            let items = find_candidates(&format!("x {text} y"), MAX_CANDIDATES);
            let got = items.first().and_then(|i| i["kind"].as_str());
            assert_eq!(got, want, "text {text:?} -> {items:?}");
        }
    }

    // ------------------------------------------------------------ the endpoints

    #[tokio::test]
    async fn candidates_endpoint_caches_until_the_text_changes() {
        let dir = TempDir::new().unwrap();
        let kit = kit_on(&dir);
        let doc = save(&kit, SAMPLE, "Names");
        let (status, a) = call(&kit, "GET", &format!("pronounce/{doc}/candidates"), Value::Null).await;
        assert_eq!(status, 200, "{a}");
        let (_, b) = call(&kit, "GET", &format!("pronounce/{doc}/candidates"), Value::Null).await;
        assert_eq!(a["cached"], false);
        assert_eq!(b["cached"], true);
        let wa: Vec<&str> = a["items"].as_array().unwrap().iter().map(|i| i["word"].as_str().unwrap()).collect();
        let wb: Vec<&str> = b["items"].as_array().unwrap().iter().map(|i| i["word"].as_str().unwrap()).collect();
        assert_eq!(wa, wb);
        assert!(wa.contains(&"Netherfield"));
    }

    #[tokio::test]
    async fn preview_speaks_the_sentence_with_the_replacement_and_caches_it() {
        let server = mock_fish().await;
        let dir = TempDir::new().unwrap();
        let state = shared_with_fish(&dir, &server.uri());
        let kit = Kit::new(state);
        let doc = save(&kit, "Said Filby, an argumentative person.", "P");
        let body = json!({ "doc": doc, "text": "Said Filby, an argumentative person.", "word": "Filby", "say": "Fill-bee" });
        let (status, d) = call(&kit, "POST", "pronounce/preview", body.clone()).await;
        assert_eq!(status, 200, "{d}");
        assert_eq!(d["changed"], true);
        let spoken = d["spoken"].as_str().unwrap();
        assert!(spoken.contains("Fill-bee") && !spoken.contains("Filby"), "{spoken}");
        let url = d["url"].as_str().unwrap();
        assert!(url.starts_with("/files/pronounce/"), "{url}");
        let name = url.trim_start_matches("/files/pronounce/");
        let file = dir.path().join("features").join("pronounce").join(name);
        assert!(file.is_file(), "{}", file.display());
        assert!(std::fs::read(&file).unwrap().starts_with(b"ID3"));
        assert_eq!(d["duration"], 1.0);
        assert_eq!(server.received_requests().await.unwrap().len(), 1);

        let (_, again) = call(&kit, "POST", "pronounce/preview", body).await;
        assert_eq!(again["url"], url);
        assert_eq!(server.received_requests().await.unwrap().len(), 1, "second preview came from the cache");
    }

    #[tokio::test]
    async fn preview_without_a_match_says_the_sentence_unchanged() {
        let server = mock_fish().await;
        let dir = TempDir::new().unwrap();
        let kit = Kit::new(shared_with_fish(&dir, &server.uri()));
        let doc = save(&kit, "Filby came back.", "P");
        let (status, d) = call(
            &kit,
            "POST",
            "pronounce/preview",
            json!({ "doc": doc, "text": "Nothing here.", "word": "Filby", "say": "Fill-bee" }),
        )
        .await;
        assert_eq!(status, 200, "{d}");
        assert_eq!(d["changed"], false);
        assert_eq!(d["spoken"], "Nothing here.");
    }

    #[tokio::test]
    async fn a_fish_failure_answers_502() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/tts/stream/with-timestamp"))
            .respond_with(ResponseTemplate::new(401).set_body_string("bad key"))
            .mount(&server)
            .await;
        let dir = TempDir::new().unwrap();
        let kit = Kit::new(shared_with_fish(&dir, &server.uri()));
        let doc = save(&kit, "Filby came back.", "P");
        let (status, d) = call(&kit, "POST", "pronounce/preview", json!({ "doc": doc, "text": "Filby.", "word": "Filby", "say": "Fill-bee" })).await;
        assert_eq!(status, 502, "{d}");
        assert_eq!(d["detail"], "bad key");
    }

    #[tokio::test]
    async fn book_only_entry_is_stored_with_the_document() {
        let dir = TempDir::new().unwrap();
        let kit = kit_on(&dir);
        let doc = save(&kit, "Filby came back.", "P");
        let (status, r) = call(&kit, "PUT", &format!("pronounce/{doc}/book"), json!({ "word": "Filby", "say": "Fill-bee" })).await;
        assert_eq!(status, 200, "{r}");
        assert_eq!(r["book"], json!({ "Filby": "Fill-bee" }));
        let (_, lex) = call(&kit, "GET", &format!("pronounce/{doc}/lexicon"), Value::Null).await;
        assert_eq!(lex["book"], json!({ "Filby": "Fill-bee" }));
        assert_eq!(lex["global"], json!({}), "book-only never touches the shared lexicon");
        let (status, gone) = call(&kit, "DELETE", &format!("pronounce/{doc}/book/Filby"), Value::Null).await;
        assert_eq!(status, 200);
        assert_eq!(gone["book"], json!({}));
    }

    #[tokio::test]
    async fn a_book_only_entry_changes_what_the_engine_speaks_for_that_book() {
        let dir = TempDir::new().unwrap();
        let state = shared(&dir);
        let kit = Kit::new(state.clone());
        let a = save(&kit, "Filby smiled and left.", "Book A");
        let b = save(&kit, "Filby smiled and left.", "Book B");
        let (status, _) = call(&kit, "PUT", &format!("pronounce/{a}/book"), json!({ "word": "Filby", "say": "Fill-bee" })).await;
        assert_eq!(status, 200);

        let fish = Arc::new(FishClient::with_options("k", "http://127.0.0.1:9", vec!["s3-pro-free".into()], 1, Default::default()));
        let engine = Engine::new(state.store.clone(), fish);
        let body_a = state.store.load_body(&a).unwrap().unwrap();
        let body_b = state.store.load_body(&b).unwrap().unwrap();
        let v = "v".repeat(32);
        let spoken_a = engine.resolve(&body_a, 0, &v, None).unwrap().sp.text;
        let spoken_b = engine.resolve(&body_b, 0, &v, None).unwrap().sp.text;
        assert!(spoken_a.contains("Fill-bee") && !spoken_a.contains("Filby"), "{spoken_a}");
        assert!(spoken_b.contains("Filby") && !spoken_b.contains("Fill-bee"), "{spoken_b}");
        // the table keeps exactly the Python columns the core reads
        let conn = state.store.lock();
        let mut stmt = conn.prepare("select name from pragma_table_info('pronounce_book') order by cid").unwrap();
        let cols: Vec<String> = stmt.query_map([], |r| r.get::<_, String>(0)).unwrap().map(|r| r.unwrap()).collect();
        drop(stmt);
        drop(conn);
        assert_eq!(cols, ["doc", "word", "say", "created"]);
    }

    #[tokio::test]
    async fn everywhere_merges_into_the_shared_lexicon_without_losing_entries() {
        let dir = TempDir::new().unwrap();
        let kit = kit_on(&dir);
        let mut seed = BTreeMap::new();
        seed.insert("Filby".to_string(), "Fill-bee".to_string());
        seed.insert("NASA".to_string(), "Nasa".to_string());
        kit.store().put_lexicon(&seed).unwrap();

        let (status, d) = call(&kit, "PUT", "pronounce/global", json!({ "word": "Filby", "say": "Fil-bee" })).await;
        assert_eq!(status, 200, "{d}");
        assert_eq!(d["lexicon"], json!({ "Filby": "Fil-bee", "NASA": "Nasa" }));
        let (_, d) = call(&kit, "PUT", "pronounce/global", json!({ "word": "Weena", "say": "Wee-na" })).await;
        assert_eq!(d["lexicon"], json!({ "Filby": "Fil-bee", "NASA": "Nasa", "Weena": "Wee-na" }));
        assert_eq!(kit.store().lexicon().unwrap()["NASA"], "Nasa");
    }

    #[tokio::test]
    async fn everywhere_rejects_an_empty_respelling() {
        let dir = TempDir::new().unwrap();
        let kit = kit_on(&dir);
        assert_eq!(call(&kit, "PUT", "pronounce/global", json!({ "word": "Filby", "say": "  " })).await.0, 400);
        assert_eq!(call(&kit, "PUT", "pronounce/global", json!({ "word": "", "say": "x" })).await.0, 400);
    }

    #[tokio::test]
    async fn unknown_document_is_a_404() {
        let dir = TempDir::new().unwrap();
        let kit = kit_on(&dir);
        assert_eq!(call(&kit, "GET", "pronounce/nope/candidates", Value::Null).await.0, 404);
        assert_eq!(call(&kit, "GET", "pronounce/nope/lexicon", Value::Null).await.0, 404);
        assert_eq!(call(&kit, "PUT", "pronounce/nope/book", json!({ "word": "x", "say": "y" })).await.0, 404);
        assert_eq!(call(&kit, "POST", "pronounce/preview", json!({ "doc": "nope", "word": "x", "say": "y" })).await.0, 404);
    }

    #[test]
    fn plugin_is_registered_with_its_web_assets() {
        let feats = plugins::features();
        let me = feats["features"].as_array().unwrap().iter().find(|f| f["name"] == "pronounce").unwrap().clone();
        assert_eq!(me["ok"], true);
        assert_eq!(me["css"], true);
        assert!(feats["web"].as_array().unwrap().iter().any(|w| w["name"] == "pronounce"));
    }

    // ------------------------------------------------------------ merge property

    fn text() -> impl Strategy<Value = String> {
        proptest::collection::vec(any::<char>(), 1..12)
            .prop_map(|v| v.into_iter().collect::<String>())
            .prop_filter("not blank", |s| !s.trim().is_empty())
    }

    #[test]
    fn diacritic_reason_only_flags_latin_extended_not_non_latin_scripts() {
        assert_eq!(kind_of("café", "café", false, ""), Some("diacritic"));
        assert_eq!(kind_of("привет", "привет", false, ""), None);
        assert_eq!(kind_of("東京", "東京", false, ""), None);
        assert_eq!(kind_of("مرحبا", "مرحبا", false, ""), None);
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(150))]

        /// `base` is kept entry for entry, `updates` wins where it overlaps, and nothing that
        /// was valid in either input disappears.
        #[test]
        fn property_merge_never_drops_an_existing_entry(
            base in proptest::collection::vec((text(), text()), 0..8),
            updates in proptest::collection::vec((text(), text()), 0..8),
        ) {
            let to_map = |pairs: &[(String, String)]| -> BTreeMap<String, String> {
                pairs.iter().map(|(k, v)| (k.trim().to_string(), v.trim().to_string())).collect()
            };
            let b = to_map(&base);
            let u = to_map(&updates);
            let out = merge_lexicon(&b, &u);
            for (k, v) in &b {
                prop_assert_eq!(out.get(k).map(String::as_str), Some(u.get(k).unwrap_or(v).as_str()), "key {:?}", k);
            }
            for (k, v) in &u {
                prop_assert_eq!(out.get(k).map(String::as_str), Some(v.as_str()), "key {:?}", k);
            }
            let keys: std::collections::BTreeSet<&String> = out.keys().collect();
            let want: std::collections::BTreeSet<&String> = b.keys().chain(u.keys()).collect();
            prop_assert_eq!(keys, want);
            prop_assert!(out.iter().all(|(k, v)| !k.is_empty() && !v.is_empty()));
        }
    }
}
