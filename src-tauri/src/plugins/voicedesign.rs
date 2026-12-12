//! Voicedesign: describe the narrator you want in words; get the free Fish voices that fit.
//!
//! The prompt is turned into search hints (by the user's AI model when one is set, otherwise by
//! plain keyword matching on the prompt itself), the public Fish library is searched several
//! ways at once (tag filters, language, title terms, Fish's own curated voices, the whole
//! popularity list), the candidates are merged and scored, and the best fifteen are re-ranked
//! against the prompt. Nothing paid is touched: Fish's voice-design endpoint costs money and
//! this account has none, so design here means matching the free library.
//!
//! Storage: `voicedesign_prompts` caches one answer per normalized prompt + language for a few
//! hours, because a design run costs two AI calls and about a dozen library reads.
//!
//! Difference from the web version: with no AI model configured (or when it fails) the hints
//! come from keyword matching and the response carries `"hints_from": "keywords"` so the UI can
//! say so; the route never refuses for lack of a model.

use super::kit::{BoxFuture, Kit, Plugin, Reply, Request};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::sync::LazyLock;
use std::time::Duration;

pub fn plugin() -> Plugin {
    Plugin { name: "voicedesign", title: "Design a narrator", web: true, css: true, schema: SCHEMA, handle }
}

const SCHEMA: &str = "
create table if not exists voicedesign_prompts (
    key text primary key,
    prompt text not null default '',
    data text not null default '{}',
    created real not null
);
";

/// Fish Official, the curated narrators.
const OFFICIAL: &str = "d8b0991f96b44e489422ca2ddf0bd31d";
const COVER_CDN: &str = "https://public-platform.r2.fish.audio/";
const CACHE_TTL: f64 = 6.0 * 3600.0;
const MAX_PROMPT: usize = 400;
const PAGE_SIZE: i64 = 12;
const SHORTLIST: usize = 15; // how many candidates the re-rank sees
const RESULTS: usize = 6; // what the sheet shows
const CONCURRENCY: usize = 5;

const GENDERS: &[&str] = &["male", "female"];
const AGES: &[&str] = &["young", "middle-aged", "old"];
const LANGUAGES: &[&str] = &[
    "en", "es", "fr", "de", "it", "pt", "ru", "ja", "ko", "zh", "ar", "hi", "nl", "pl", "tr", "sv", "da", "fi", "no", "cs",
    "el", "he", "id", "ms", "th", "vi", "uk", "ro", "hu", "bg", "hr", "sk", "ta", "te", "bn", "fa", "ur", "ca", "et", "lt",
    "lv", "sl", "sr", "mk", "sq", "az", "ka", "hy", "kk", "uz", "mn", "ne", "si", "km", "lo", "my", "tl", "sw", "af", "am",
    "eu", "gl", "cy", "is", "ga", "mt", "lb",
];

// scoring weights; the property test leans on every match term being non-negative
const TAG_W: f64 = 2.0;
const STYLE_W: f64 = 1.6;
const GENDER_W: f64 = 3.0;
const AGE_W: f64 = 2.2;
const LANG_W: f64 = 2.5;
const AVOID_W: f64 = 3.0;
const SAMPLE_W: f64 = 0.5;
const POP_W: f64 = 1.1;
const ACCENTS: &[&str] = &["british", "american", "australian", "irish", "scottish", "canadian", "indian", "welsh"];
const VERSION: &str = "8"; // bumps the cache whenever the scoring or prompts change

const PREVIEW_TEXT: &str = "Here is how this voice reads. A steady pace, soft edges, and a little room to breathe.";

const HINTS_PROMPT: &str = "You turn one listener's description of a narrator into search hints for a public voice library.

The library tags voices with plain words such as: male, female, young, middle-aged, old, narration, conversational, storytelling, calm, serious, warm, deep, soft, bright, authoritative, energetic, cheerful, dramatic, british, american.

Answer with JSON only, exactly this shape:
{\"gender\": \"male\" or \"female\" or \"\", \"age\": \"young\" or \"middle-aged\" or \"old\" or \"\", \"language\": an ISO code like \"en\" or \"ja\" or \"\", \"tags\": [up to 6 single lowercase words], \"styles\": [up to 3 delivery words], \"avoid\": [up to 3 words the description rules out], \"search_terms\": [up to 3 short phrases likely to appear in a voice title]}

Rules: lowercase words only, never a sentence; pick tags from the vocabulary above when it fits, otherwise one plain word; never invent a language the description does not imply; an empty list is fine.

Description: ";

const RERANK_PROMPT: &str = "A listener described the narrator they want. Below are voice library candidates. Keep only the ones that really fit the description, best first, and say in one short clause why each fits.

Answer with JSON only: {\"picks\": [{\"i\": 1, \"why\": \"low steady voice, reads like a documentary\", \"score\": 88}]}

Rules: at most 10 picks; \"i\" is the candidate number; \"why\" is under 12 words, no quotes, no sentences about the candidate's name; \"score\" is 0 to 100. The tags are the ground truth about a voice; the title and description only support them. Gender, age, language and accent are requirements, not preferences: skip a candidate whose tags show a different gender or age, or a language the listener did not ask for. Skip a candidate that does not fit rather than ranking it low.

Description: ";

fn now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn round1(x: f64) -> f64 {
    (x * 10.0).round() / 10.0
}
fn round2(x: f64) -> f64 {
    (x * 100.0).round() / 100.0
}
fn round4(x: f64) -> f64 {
    (x * 10_000.0).round() / 10_000.0
}

fn hash32(seed: &str) -> String {
    hex::encode(Sha256::digest(seed.as_bytes()))[..32].to_string()
}

fn py_str(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn normalize_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn to_int(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Value::String(s) => s.trim().parse::<f64>().ok().map(|f| f as i64),
        Value::Bool(b) => Some(*b as i64),
        _ => None,
    }
}

fn num(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        _ => None,
    }
}

fn valid_voice(id: &str) -> bool {
    id.len() == 32 && id.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
}

fn hint_str(h: &Value, key: &str) -> String {
    h.get(key).and_then(|v| v.as_str()).unwrap_or("").to_string()
}

fn hint_list(h: &Value, key: &str) -> Vec<String> {
    h.get(key)
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|v| v.as_str()).map(str::to_string).collect())
        .unwrap_or_default()
}

// ---------------------------------------------------------------- prompt and hints

/// The cache key form of a prompt: lowercased, single spaces, no wrapping punctuation.
fn normalize(prompt: &str) -> String {
    let text: String = normalize_ws(prompt).to_lowercase().chars().take(MAX_PROMPT).collect();
    text.trim_matches(|c: char| " .,;:!?\"'".contains(c)).to_string()
}

/// A library word: lowercase, plain, short. Empty string when it is anything else.
fn safe_word(value: &Value) -> String {
    let w = normalize_ws(&py_str(value)).to_lowercase();
    let w = w.trim_matches(|c: char| " .,;:!?\"'".contains(c)).to_string();
    if w.is_empty() || w.chars().count() > 24 {
        return String::new();
    }
    let mut chars = w.chars();
    match chars.next() {
        Some(c) if c.is_ascii_lowercase() || c.is_ascii_digit() => {}
        _ => return String::new(),
    }
    if !chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == ' ' || c == '-') {
        return String::new();
    }
    w
}

/// A hints object with only known, short, lowercase words; unknown or contradictory ones dropped.
///
/// A word in `avoid` is never also a wanted tag, so a matching tag can only ever help a candidate.
fn clean_hints(raw: &Value) -> Value {
    let d = raw.as_object();
    let words = |key: &str, limit: usize| -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        if let Some(vals) = d.and_then(|m| m.get(key)).and_then(|v| v.as_array()) {
            for v in vals {
                let w = safe_word(v);
                if w.is_empty() {
                    continue;
                }
                if !out.contains(&w) {
                    out.push(w);
                }
                if out.len() >= limit {
                    break;
                }
            }
        }
        out
    };
    let gender = d.and_then(|m| m.get("gender")).map(py_str).unwrap_or_default().trim().to_lowercase();
    let age = d
        .and_then(|m| m.get("age"))
        .map(py_str)
        .unwrap_or_default()
        .trim()
        .to_lowercase()
        .replace('_', "-");
    let lang = d.and_then(|m| m.get("language")).map(py_str).unwrap_or_default().trim().to_lowercase();
    let avoid = words("avoid", 3);
    let tags: Vec<String> = words("tags", 6).into_iter().filter(|t| !avoid.contains(t)).collect();
    let styles: Vec<String> = words("styles", 3).into_iter().filter(|t| !avoid.contains(t)).collect();
    let search_terms: Vec<String> = words("search_terms", 3).into_iter().filter(|t| !avoid.contains(t)).collect();
    json!({
        "gender": if GENDERS.contains(&gender.as_str()) { gender } else { String::new() },
        "age": if AGES.contains(&age.as_str()) { age } else { String::new() },
        "language": if LANGUAGES.contains(&lang.as_str()) { lang } else { String::new() },
        "tags": tags,
        "styles": styles,
        "avoid": avoid,
        "search_terms": search_terms,
    })
}

fn push_unique(list: &mut Vec<String>, value: &str, limit: usize) {
    if value.is_empty() || list.len() >= limit || list.iter().any(|v| v == value) {
        return;
    }
    list.push(value.to_string());
}

fn gender_word(w: &str) -> Option<&'static str> {
    match w {
        "male" | "man" | "men" | "masculine" | "boy" | "gentleman" | "father" | "dad" | "uncle" | "sir" | "he" | "him"
        | "his" | "guy" | "gents" => Some("male"),
        "female" | "woman" | "women" | "feminine" | "girl" | "lady" | "mother" | "mom" | "aunt" | "madam" | "she" | "her"
        | "hers" => Some("female"),
        _ => None,
    }
}

fn age_word(w: &str) -> Option<&'static str> {
    match w {
        "young" | "younger" | "youthful" | "teen" | "teenage" | "boy" | "girl" | "kid" | "child" | "children" => Some("young"),
        "middle-aged" | "mature" | "middle" => Some("middle-aged"),
        "old" | "older" | "elderly" | "aged" | "senior" | "grandfather" | "grandmother" | "grizzled" | "vintage" => Some("old"),
        _ => None,
    }
}

fn language_word(w: &str) -> Option<&'static str> {
    Some(match w {
        "english" => "en",
        "spanish" => "es",
        "french" => "fr",
        "german" => "de",
        "japanese" => "ja",
        "korean" => "ko",
        "chinese" | "mandarin" | "cantonese" => "zh",
        "arabic" => "ar",
        "italian" => "it",
        "portuguese" => "pt",
        "russian" => "ru",
        "hindi" => "hi",
        "dutch" => "nl",
        "polish" => "pl",
        "turkish" => "tr",
        "swedish" => "sv",
        "danish" => "da",
        "norwegian" => "no",
        "finnish" => "fi",
        "czech" => "cs",
        "greek" => "el",
        "hebrew" => "he",
        "indonesian" => "id",
        "malay" => "ms",
        "thai" => "th",
        "vietnamese" => "vi",
        "ukrainian" => "uk",
        "romanian" => "ro",
        "hungarian" => "hu",
        "bulgarian" => "bg",
        "croatian" => "hr",
        "slovak" => "sk",
        "tamil" => "ta",
        "telugu" => "te",
        "bengali" => "bn",
        "persian" | "farsi" => "fa",
        "urdu" => "ur",
        "catalan" => "ca",
        "estonian" => "et",
        "lithuanian" => "lt",
        "latvian" => "lv",
        "slovenian" => "sl",
        "serbian" => "sr",
        "albanian" => "sq",
        "azerbaijani" => "az",
        "georgian" => "ka",
        "armenian" => "hy",
        "kazakh" => "kk",
        "uzbek" => "uz",
        "tagalog" | "filipino" => "tl",
        "swahili" => "sw",
        "afrikaans" => "af",
        "gaelic" => "ga",
        _ => return None,
    })
}

/// A prompt word as (library tag, delivery style). Accents are tags; delivery words are styles.
fn word_kind(w: &str) -> (Option<&'static str>, Option<&'static str>) {
    match w {
        "narration" | "narrator" | "narrating" | "documentary" | "audiobook" | "reading" | "read" => (Some("narration"), None),
        "conversational" | "conversation" | "chatty" | "casual" => (Some("conversational"), None),
        "storytelling" | "storyteller" | "story" => (Some("storytelling"), None),
        "character" => (Some("character-voice"), None),
        "social-media" | "socialmedia" => (Some("social-media"), None),
        "british" | "britain" | "england" | "english-accent" => (Some("british"), None),
        "american" | "america" => (Some("american"), None),
        "australian" | "aussie" => (Some("australian"), None),
        "irish" | "ireland" => (Some("irish"), None),
        "scottish" | "scotland" => (Some("scottish"), None),
        "canadian" | "canada" => (Some("canadian"), None),
        "indian" | "india" => (Some("indian"), None),
        "welsh" | "wales" => (Some("welsh"), None),
        "calm" | "relaxed" | "soothing" | "gentle" => (None, Some("calm")),
        "serious" | "grave" | "solemn" => (None, Some("serious")),
        "warm" | "friendly" | "kind" => (None, Some("warm")),
        "deep" | "low" | "bass" | "deeper" => (None, Some("deep")),
        "soft" | "quiet" => (None, Some("soft")),
        "bright" | "clear" => (None, Some("bright")),
        "authoritative" | "authority" | "confident" | "commanding" => (None, Some("authoritative")),
        "energetic" | "upbeat" | "lively" => (None, Some("energetic")),
        "cheerful" | "happy" | "sunny" => (None, Some("cheerful")),
        "dramatic" | "theatrical" => (None, Some("dramatic")),
        _ => (None, None),
    }
}

fn topic_term(w: &str) -> Option<&'static str> {
    Some(match w {
        "documentary" => "documentary",
        "audiobook" => "audiobook",
        "news" => "news",
        "podcast" => "podcast",
        "meditation" => "meditation",
        "bedtime" => "bedtime",
        "horror" => "horror",
        "mystery" => "mystery",
        "romance" => "romance",
        "children" => "children",
        "tutorial" => "tutorial",
        "commercial" => "commercial",
        "trailer" => "trailer",
        "game" => "game",
        "anime" => "anime",
        "movie" => "movie",
        "radio" => "radio",
        "interview" => "interview",
        "lecture" => "lecture",
        _ => return None,
    })
}

/// Hints read straight off the prompt words, for when no AI model is set (or it fails).
fn keyword_hints(prompt: &str) -> Value {
    let words: Vec<String> = prompt
        .to_lowercase()
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '\''))
        .filter(|s| !s.is_empty())
        .map(|s| s.trim_matches('\'').to_string())
        .collect();
    let mut gender = "";
    let mut age = "";
    let mut language = "";
    let mut tags: Vec<String> = Vec::new();
    let mut styles: Vec<String> = Vec::new();
    let mut avoid: Vec<String> = Vec::new();
    let mut terms: Vec<String> = Vec::new();
    let mut negate = 0u8;
    for w in &words {
        let w = w.as_str();
        if matches!(w, "not" | "no" | "without" | "avoid" | "except" | "non") {
            negate = 4;
            continue;
        }
        let (tag, style) = word_kind(w);
        if negate > 0 {
            negate -= 1;
            if let Some(t) = tag.or(style) {
                push_unique(&mut avoid, t, 3);
                negate = 0;
            }
            continue;
        }
        if let Some(g) = gender_word(w) {
            gender = g;
        }
        if let Some(a) = age_word(w) {
            age = a;
        }
        if let Some(l) = language_word(w) {
            language = l;
        }
        if let Some(t) = tag {
            push_unique(&mut tags, t, 6);
        }
        if let Some(s) = style {
            push_unique(&mut styles, s, 3);
        }
        if let Some(t) = topic_term(w) {
            push_unique(&mut terms, t, 3);
        }
    }
    clean_hints(&json!({
        "gender": gender,
        "age": age,
        "language": language,
        "tags": tags,
        "styles": styles,
        "avoid": avoid,
        "search_terms": terms,
    }))
}

/// The AI's reading of the description (or the keyword fallback), and where it came from.
async fn hints_for(kit: &Kit, prompt: &str, language: &str) -> (Value, &'static str) {
    if !kit.has_llm() {
        return (keyword_hints(prompt), "keywords");
    }
    match kit.llm_json(Value::String(format!("{HINTS_PROMPT}{prompt}")), 300, 0.2).await {
        Ok(raw) => {
            let mut hints = clean_hints(&raw);
            if LANGUAGES.contains(&language) {
                hints["language"] = json!(language);
            }
            (hints, "ai")
        }
        Err(_) => (keyword_hints(prompt), "keywords"),
    }
}

// ---------------------------------------------------------------- library search

fn plan_base(lang: &str, tag: Option<&str>, page: i64, size: i64) -> Vec<(String, String)> {
    let mut p: Vec<(String, String)> = Vec::new();
    if let Some(t) = tag {
        p.push(("tag".into(), t.to_string()));
    }
    p.push(("page_size".into(), size.to_string()));
    p.push(("page_number".into(), page.to_string()));
    p.push(("sort_by".into(), "task_count".into()));
    if !lang.is_empty() {
        p.push(("language".into(), lang.to_string()));
    }
    p
}

/// Every way this design reads the library, as Fish query parameter lists.
fn query_plans(hints: &Value) -> Vec<Vec<(String, String)>> {
    let lang = hint_str(hints, "language");
    let mut plans: Vec<Vec<(String, String)>> = Vec::new();
    for tag in hint_list(hints, "tags").iter().take(3) {
        let t = safe_word(&json!(tag));
        if t.is_empty() {
            continue;
        }
        plans.push(plan_base(&lang, Some(&t), 1, PAGE_SIZE));
        plans.push(plan_base(&lang, Some(&t), 2, PAGE_SIZE));
    }
    for style in hint_list(hints, "styles").iter().take(2) {
        let s = safe_word(&json!(style));
        if s.is_empty() {
            continue;
        }
        plans.push(plan_base(&lang, Some(&s), 1, PAGE_SIZE));
    }
    if !lang.is_empty() {
        plans.push(vec![
            ("language".into(), lang.clone()),
            ("page_size".into(), PAGE_SIZE.to_string()),
            ("page_number".into(), "1".into()),
            ("sort_by".into(), "task_count".into()),
        ]);
    }
    for term in hint_list(hints, "search_terms").iter().take(2) {
        let t = safe_word(&json!(term));
        if t.is_empty() {
            continue;
        }
        plans.push(vec![
            ("title".into(), t.chars().take(40).collect()),
            ("page_size".into(), "8".into()),
            ("page_number".into(), "1".into()),
            ("sort_by".into(), "task_count".into()),
        ]);
    }
    for page in [1, 2] {
        plans.push(vec![
            ("author_id".into(), OFFICIAL.into()),
            ("page_size".into(), PAGE_SIZE.to_string()),
            ("page_number".into(), page.to_string()),
            ("sort_by".into(), "task_count".into()),
        ]);
    }
    plans.push(vec![
        ("page_size".into(), PAGE_SIZE.to_string()),
        ("page_number".into(), "1".into()),
        ("sort_by".into(), "task_count".into()),
    ]);
    plans
}

fn http() -> &'static reqwest::Client {
    static CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
        reqwest::Client::builder()
            .timeout(Duration::from_secs(25))
            .connect_timeout(Duration::from_secs(10))
            .user_agent("lorelei/0.1")
            .build()
            .unwrap_or_else(|_| reqwest::Client::new())
    });
    &CLIENT
}

fn fish_base(kit: &Kit) -> String {
    kit.state.core().fish.base().to_string()
}

/// One /model read; an empty list on any failure so one dead query never sinks a design.
async fn fish_search(kit: &Kit, params: &[(String, String)]) -> Vec<Value> {
    let Some(key) = kit.fish_key() else { return Vec::new() };
    let sent = http()
        .get(format!("{}/model", fish_base(kit)))
        .query(params)
        .bearer_auth(&key)
        .send()
        .await;
    let Ok(resp) = sent else { return Vec::new() };
    if resp.status().as_u16() != 200 {
        return Vec::new();
    }
    let Ok(data) = resp.json::<Value>().await else { return Vec::new() };
    data.get("items")
        .and_then(|i| i.as_array())
        .map(|a| {
            a.iter()
                .filter(|m| m.get("_id").and_then(|v| v.as_str()).map(|s| !s.is_empty()).unwrap_or(false))
                .cloned()
                .collect()
        })
        .unwrap_or_default()
}

/// Run every plan at once (a few at a time) and merge the answers by voice id.
async fn gather(kit: &Kit, plans: Vec<Vec<(String, String)>>) -> Vec<Value> {
    let sem = std::sync::Arc::new(tokio::sync::Semaphore::new(CONCURRENCY));
    let futs = plans.into_iter().map(|p| {
        let kit = kit.clone();
        let sem = sem.clone();
        async move {
            let _permit = sem.acquire().await.ok();
            fish_search(&kit, &p).await
        }
    });
    let batches = futures::future::join_all(futs).await;
    let mut seen: HashSet<String> = HashSet::new();
    let mut out: Vec<Value> = Vec::new();
    for batch in batches {
        for m in batch {
            let id = m.get("_id").and_then(|v| v.as_str()).unwrap_or("").to_string();
            if id.is_empty() || !seen.insert(id) {
                continue;
            }
            out.push(m);
        }
    }
    out
}

// ---------------------------------------------------------------- scoring

fn words_of(text: &str) -> HashSet<String> {
    text.to_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

fn item_text(item: &Value) -> HashSet<String> {
    words_of(&format!(
        "{} {}",
        py_str(item.get("title").unwrap_or(&Value::Null)),
        py_str(item.get("description").unwrap_or(&Value::Null))
    ))
}

fn uses_of(m: &Value) -> i64 {
    m.get("task_count").and_then(to_int).unwrap_or(0).max(0)
}

/// How well one library voice fits the hints. Every match term is a bonus, so a candidate that
/// carries one more wanted tag can never score lower than the same candidate without it.
fn score(item: &Value, hints: &Value) -> f64 {
    let tags = tag_set(item);
    let langs: HashSet<String> = item
        .get("languages")
        .and_then(|l| l.as_array())
        .map(|a| a.iter().map(|v| py_str(v).to_lowercase()).collect())
        .unwrap_or_default();
    let text = item_text(item);
    let mut s = 0.0f64;
    for t in hint_list(hints, "tags") {
        if tags.contains(&t) {
            s += TAG_W;
        } else if text.contains(&t) {
            s += TAG_W * 0.6;
        }
    }
    for t in hint_list(hints, "styles") {
        if tags.contains(&t) {
            s += STYLE_W;
        } else if text.contains(&t) {
            s += STYLE_W * 0.7;
        }
    }
    let gender = hint_str(hints, "gender");
    if !gender.is_empty() && tags.contains(&gender) {
        s += GENDER_W;
    }
    let age = hint_str(hints, "age");
    if !age.is_empty() && tags.contains(&age) {
        s += AGE_W;
    }
    let lang = hint_str(hints, "language");
    if !lang.is_empty() && langs.contains(&lang) {
        s += LANG_W;
    }
    if gender == "male" && tags.contains("female") {
        s -= 2.0;
    } else if gender == "female" && tags.contains("male") {
        s -= 2.0;
    } else if !gender.is_empty() && tags.contains("neutral") {
        s -= 1.0; // a voice that calls itself neutral is a weaker answer to a stated gender
    }
    let opposite = match age.as_str() {
        "young" => "old",
        "old" => "young",
        _ => "",
    };
    if !opposite.is_empty() && tags.contains(opposite) && !tags.contains(&age) {
        s -= 1.2;
    }
    for t in hint_list(hints, "avoid") {
        if tags.contains(&t) || text.contains(&t) {
            s -= AVOID_W;
        }
    }
    if item.get("samples").and_then(|v| v.as_array()).map(|a| !a.is_empty()).unwrap_or(false) {
        s += SAMPLE_W;
    }
    let uses = uses_of(item);
    s += POP_W * (1.0 + uses as f64).log10() / 4.0;
    round4(s)
}

fn tag_set(item: &Value) -> HashSet<String> {
    item.get("tags")
        .and_then(|t| t.as_array())
        .map(|a| a.iter().map(|v| py_str(v).to_lowercase()).collect())
        .unwrap_or_default()
}

fn lang_set(item: &Value) -> HashSet<String> {
    item.get("languages")
        .and_then(|t| t.as_array())
        .map(|a| a.iter().map(|v| py_str(v).to_lowercase()).collect())
        .unwrap_or_default()
}

/// The best `n` distinct voices for these hints, most fitting first.
fn shortlist(items: &[Value], hints: &Value, n: usize) -> Vec<Value> {
    let mut ranked: Vec<Value> = items.to_vec();
    ranked.sort_by(|a, b| {
        let sa = score(a, hints);
        let sb = score(b, hints);
        sb.partial_cmp(&sa)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| uses_of(b).cmp(&uses_of(a)))
    });
    ranked.truncate(n);
    ranked
}

/// Hard-requirement classes for one voice: (language, gender, accent). 0 is a match,
/// 1 is unknown, 2 contradicts. The re-rank may not lift a 2 above a 0.
fn tier(m: &Value, hints: &Value) -> (i32, i32, i32) {
    let tags = tag_set(m);
    let langs = lang_set(m);
    let text = item_text(m);
    let lang = hint_str(hints, "language");
    let lt = if lang.is_empty() || langs.contains(&lang) { 0 } else { 2 };
    let gender = hint_str(hints, "gender");
    let gt = if gender.is_empty() {
        0
    } else if tags.contains(&gender) {
        0
    } else if tags.contains(if gender == "male" { "female" } else { "male" }) || tags.contains("neutral") {
        2
    } else {
        1
    };
    let wanted: Vec<String> = hint_list(hints, "tags").into_iter().filter(|t| ACCENTS.contains(&t.as_str())).collect();
    let at = if wanted.is_empty() {
        0
    } else if wanted.iter().any(|a| tags.contains(a) || text.contains(a)) {
        0
    } else if ACCENTS.iter().any(|a| !wanted.iter().any(|w| w == a) && (tags.contains(*a) || text.contains(*a))) {
        2
    } else {
        1
    };
    (lt, gt, at)
}

/// Stable sort by the hard requirements, so the closest fit leads even if the model waffled.
fn settle(items: Vec<Value>, hints: &Value) -> Vec<Value> {
    let mut out = items;
    out.sort_by_key(|m| tier(m, hints));
    out
}

/// If the answer satisfies none of a stated requirement (language, gender, named accent), lift
/// the best voice that does, rather than answering a question nobody asked.
fn ensure_hard(mut final_items: Vec<Value>, short: &[Value], hints: &Value) -> Vec<Value> {
    let mut wanted: Vec<usize> = Vec::new();
    if !hint_str(hints, "language").is_empty() {
        wanted.push(0);
    }
    if !hint_str(hints, "gender").is_empty() {
        wanted.push(1);
    }
    if hint_list(hints, "tags").iter().any(|t| ACCENTS.contains(&t.as_str())) {
        wanted.push(2);
    }
    for slot in wanted {
        if final_items.iter().any(|m| tier_at(tier(m, hints), slot) == 0) {
            continue;
        }
        let have: HashSet<String> = final_items
            .iter()
            .map(|m| py_str(m.get("_id").unwrap_or(&Value::Null)))
            .collect();
        for m in settle(short.to_vec(), hints) {
            let t = tier(&m, hints);
            let id = py_str(m.get("_id").unwrap_or(&Value::Null));
            if tier_at(t, slot) == 0 && t.0 < 2 && t.1 < 2 && !have.contains(&id) {
                let mut lifted = m.clone();
                if let Some(o) = lifted.as_object_mut() {
                    o.insert("why".into(), json!(""));
                    o.insert("fit".into(), Value::Null);
                }
                final_items.insert(0, lifted);
                break;
            }
        }
    }
    final_items.truncate(RESULTS);
    final_items
}

fn tier_at(t: (i32, i32, i32), slot: usize) -> i32 {
    match slot {
        0 => t.0,
        1 => t.1,
        _ => t.2,
    }
}

fn shape(m: &Value, why: &str, fit: Option<f64>, match_score: f64) -> Value {
    let cover = m.get("cover_image").and_then(|c| c.as_str()).filter(|c| !c.is_empty());
    let sample = m
        .get("samples")
        .and_then(|s| s.as_array())
        .and_then(|a| a.first())
        .and_then(|s| s.get("audio"))
        .and_then(|a| a.as_str())
        .filter(|a| !a.is_empty());
    let title: String = normalize_ws(&py_str(m.get("title").unwrap_or(&Value::Null))).chars().take(80).collect();
    json!({
        "id": py_str(m.get("_id").unwrap_or(&Value::Null)),
        "title": if title.is_empty() { "Untitled voice".to_string() } else { title },
        "lang": m.get("languages").and_then(|l| l.as_array()).map(|a| a.iter().map(py_str).collect::<Vec<_>>()).unwrap_or_default(),
        "tags": m.get("tags").and_then(|t| t.as_array()).map(|a| a.iter().take(8).map(py_str).collect::<Vec<_>>()).unwrap_or_default(),
        "description": normalize_ws(&py_str(m.get("description").unwrap_or(&Value::Null))).chars().take(200).collect::<String>(),
        "cover": cover.map(|c| format!("{COVER_CDN}{c}")),
        "sample": sample,
        "uses": uses_of(m),
        "author": m.get("author").and_then(|a| a.get("nickname")).map(py_str).unwrap_or_default(),
        "why": why,
        "fit": fit,
        "match": round2(match_score),
    })
}

// ---------------------------------------------------------------- re-rank

/// The model's picks, keeping only real candidate numbers, one per candidate, best first.
fn clean_picks(raw: &Value, n: usize) -> Vec<(usize, String, f64)> {
    let picks: Vec<Value> = raw
        .get("picks")
        .and_then(|p| p.as_array())
        .cloned()
        .or_else(|| raw.as_array().cloned())
        .unwrap_or_default();
    let mut out: Vec<(usize, String, f64)> = Vec::new();
    let mut seen: HashSet<usize> = HashSet::new();
    for p in picks {
        let Some(i) = p.get("i").and_then(to_int) else { continue };
        if i < 1 || i as usize > n || seen.contains(&(i as usize)) {
            continue;
        }
        let fit = p.get("score").and_then(num).map(|f| f.clamp(0.0, 100.0)).unwrap_or(50.0);
        let why: String = normalize_ws(&py_str(p.get("why").unwrap_or(&Value::Null))).chars().take(110).collect();
        let why = why.trim_matches(|c: char| " .,;:".contains(c)).to_string();
        seen.insert(i as usize);
        out.push((i as usize, why, round1(fit)));
    }
    out.sort_by(|a, b| b.2.partial_cmp(&a.2).unwrap_or(std::cmp::Ordering::Equal));
    out
}

/// The model's order and one-line reason per candidate; heuristic order if it fails or is absent.
async fn rerank(kit: &Kit, prompt: &str, cands: &[Value], hints: &Value) -> Vec<Value> {
    let mut lines: Vec<String> = Vec::new();
    for (k, m) in cands.iter().enumerate() {
        let tags: Vec<String> = m
            .get("tags")
            .and_then(|t| t.as_array())
            .map(|a| a.iter().take(8).map(py_str).collect())
            .unwrap_or_default();
        let langs: Vec<String> = m
            .get("languages")
            .and_then(|t| t.as_array())
            .map(|a| a.iter().take(3).map(py_str).collect())
            .unwrap_or_default();
        let desc: String = normalize_ws(&py_str(m.get("description").unwrap_or(&Value::Null))).chars().take(140).collect();
        lines.push(format!(
            "{}. {} | tags: {} | languages: {} | {}",
            k + 1,
            py_str(m.get("title").unwrap_or(&Value::Null)),
            tags.join(", "),
            langs.join(", "),
            desc
        ));
    }
    if !kit.has_llm() {
        return cands
            .iter()
            .map(|m| {
                let mut c = m.clone();
                if let Some(o) = c.as_object_mut() {
                    o.insert("why".into(), json!(""));
                    o.insert("fit".into(), Value::Null);
                }
                c
            })
            .collect();
    }
    let mut wanted: Vec<String> = Vec::new();
    for key in ["gender", "age", "language"] {
        let v = hint_str(hints, key);
        if !v.is_empty() {
            wanted.push(v);
        }
    }
    wanted.extend(hint_list(hints, "tags").into_iter().take(5));
    let ask = format!(
        "{RERANK_PROMPT}{prompt}{}\n\nCandidates:\n{}",
        if wanted.is_empty() { String::new() } else { format!("\n\nWanted: {}", wanted.join(", ")) },
        lines.join("\n")
    );
    let picks = match kit.llm_json(Value::String(ask), 700, 0.2).await {
        Ok(raw) => clean_picks(&raw, cands.len()),
        Err(_) => Vec::new(), // a dead model must not lose the heuristic ranking
    };
    if picks.is_empty() {
        return cands
            .iter()
            .map(|m| {
                let mut c = m.clone();
                if let Some(o) = c.as_object_mut() {
                    o.insert("why".into(), json!(""));
                    o.insert("fit".into(), Value::Null);
                }
                c
            })
            .collect();
    }
    let mut out: Vec<Value> = Vec::new();
    for (i, why, fit) in picks.into_iter().take(10) {
        if let Some(src) = cands.get(i - 1) {
            let mut m = src.clone();
            if let Some(o) = m.as_object_mut() {
                o.insert("why".into(), json!(why));
                o.insert("fit".into(), json!(fit));
            }
            out.push(m);
        }
    }
    out
}

// ---------------------------------------------------------------- cache

fn cache_key(prompt: &str, language: &str) -> String {
    hash32(&format!("voicedesign|{VERSION}|{}|{}", normalize(prompt), language))
}

fn cached(kit: &Kit, key: &str) -> Option<Value> {
    let row: Option<(String, f64)> = kit
        .with_db(|c| {
            let r = c.query_row("select data, created from voicedesign_prompts where key = ?1", [key], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, f64>(1)?))
            });
            Ok(r.ok())
        })
        .unwrap_or(None);
    let (raw, created) = row?;
    if now() - created > CACHE_TTL {
        return None;
    }
    let data: Value = serde_json::from_str(&raw).ok()?;
    if data.get("items").and_then(|i| i.as_array()).map(|a| !a.is_empty()).unwrap_or(false) {
        Some(data)
    } else {
        None
    }
}

fn remember(kit: &Kit, key: &str, prompt: &str, data: &Value) {
    let raw = match serde_json::to_string(data) {
        Ok(r) => r,
        Err(_) => return,
    };
    let prompt: String = prompt.chars().take(MAX_PROMPT).collect();
    let _ = kit.with_db(|c| {
        c.execute(
            "insert or replace into voicedesign_prompts (key, prompt, data, created) values (?1,?2,?3,?4)",
            rusqlite::params![key, prompt, raw, now()],
        )
        .map(|_| ())
    });
}

// ---------------------------------------------------------------- one design run

async fn design(
    kit: &Kit,
    prompt: &str,
    language: &str,
    extra_tags: &[String],
    avoid: &[String],
    base: Option<(&Value, &str)>,
) -> Result<Value, (u16, String)> {
    let started = std::time::Instant::now();
    let (mut hints, source) = match base {
        Some((h, s)) => (h.clone(), s.to_string()),
        None => {
            let (h, s) = hints_for(kit, prompt, language).await;
            (h, s.to_string())
        }
    };
    if LANGUAGES.contains(&language) {
        hints["language"] = json!(language);
    }
    if !extra_tags.is_empty() {
        let mut merged: Vec<String> = Vec::new();
        for w in extra_tags.iter().chain(hint_list(&hints, "tags").iter()) {
            let safe = safe_word(&json!(w));
            if !safe.is_empty() && !merged.contains(&safe) {
                merged.push(safe);
            }
        }
        let blocked: HashSet<String> = avoid.iter().cloned().collect();
        hints["tags"] = json!(merged.into_iter().filter(|t| !blocked.contains(t)).take(6).collect::<Vec<_>>());
    }
    if !avoid.is_empty() {
        let bad: HashSet<String> = avoid.iter().map(|w| safe_word(&json!(w))).filter(|w| !w.is_empty()).collect();
        let mut all_avoid = hint_list(&hints, "avoid");
        for a in avoid {
            if !all_avoid.contains(a) {
                all_avoid.push(a.clone());
            }
        }
        hints["avoid"] = json!(all_avoid.into_iter().take(6).collect::<Vec<_>>());
        let tags: Vec<String> = hint_list(&hints, "tags").into_iter().filter(|t| !bad.contains(t)).collect();
        let styles: Vec<String> = hint_list(&hints, "styles").into_iter().filter(|t| !bad.contains(t)).collect();
        hints["tags"] = json!(tags);
        hints["styles"] = json!(styles);
    }

    if kit.fish_key().is_none() {
        return Err((503, "No Fish Audio key is configured.".to_string()));
    }
    let found = gather(kit, query_plans(&hints)).await;
    if found.is_empty() {
        return Err((502, "Fish Audio is not listing any voices right now.".to_string()));
    }
    let short = shortlist(&found, &hints, SHORTLIST);
    let ranked = settle(rerank(kit, prompt, &short, &hints).await, &hints);
    // never show a voice that speaks another language or contradicts the stated gender
    let mut picked: Vec<Value> = ranked
        .into_iter()
        .filter(|m| tier(m, &hints).0 < 2 && tier(m, &hints).1 < 2)
        .collect();
    picked.truncate(RESULTS);
    let mut final_items = picked;
    if final_items.len() < RESULTS {
        let mut used: HashSet<String> = final_items.iter().map(|m| py_str(m.get("_id").unwrap_or(&Value::Null))).collect();
        for m in settle(short.clone(), &hints) {
            if final_items.len() >= RESULTS {
                break;
            }
            let id = py_str(m.get("_id").unwrap_or(&Value::Null));
            if used.contains(&id) || tier(&m, &hints).0 == 2 || tier(&m, &hints).1 == 2 {
                continue;
            }
            let mut add = m.clone();
            if let Some(o) = add.as_object_mut() {
                o.insert("why".into(), json!(""));
                o.insert("fit".into(), Value::Null);
            }
            final_items.push(add);
            used.insert(id);
        }
    }
    let final_items = ensure_hard(final_items, &short, &hints);
    let items: Vec<Value> = final_items
        .iter()
        .map(|m| {
            let why = m.get("why").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let fit = m.get("fit").and_then(|v| v.as_f64());
            shape(m, &why, fit, score(m, &hints))
        })
        .collect();
    Ok(json!({
        "prompt": normalize_ws(prompt).chars().take(MAX_PROMPT).collect::<String>(),
        "hints": hints,
        "items": items,
        "seen": found.len(),
        "ms": started.elapsed().as_millis() as i64,
        "v": VERSION,
        "hints_from": source,
    }))
}

// ---------------------------------------------------------------- routes

fn handle<'a>(kit: &'a Kit, req: Request<'a>) -> BoxFuture<'a, Reply> {
    Box::pin(async move {
        match (req.method, req.parts.as_slice()) {
            ("POST", ["match"]) => match_route(kit, req.body).await,
            ("POST", ["refine"]) => refine_route(kit, req.body).await,
            ("POST", ["preview"]) => preview(kit, req.body).await,
            ("GET", ["clip", name]) => clip(kit, name),
            _ => Reply::not_found(),
        }
    })
}

fn prompt_of(body: &Value) -> String {
    normalize_ws(body.get("prompt").and_then(|v| v.as_str()).unwrap_or("")).chars().take(MAX_PROMPT).collect()
}

fn language_of(body: &Value) -> String {
    let l = body.get("language").and_then(|v| v.as_str()).unwrap_or("");
    if LANGUAGES.contains(&l) {
        l.to_string()
    } else {
        String::new()
    }
}

fn string_list(v: Option<&Value>) -> Vec<String> {
    v.and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str()).map(str::to_string).collect())
        .unwrap_or_default()
}

async fn match_route(kit: &Kit, body: &Value) -> Reply {
    let prompt = prompt_of(body);
    if prompt.chars().count() < 3 {
        return Reply::err(422, "Describe the narrator in a few words.");
    }
    let language = language_of(body);
    let key = cache_key(&prompt, &language);
    if let Some(mut hit) = cached(kit, &key) {
        if let Some(o) = hit.as_object_mut() {
            o.insert("cached".into(), json!(true));
            o.insert("ms".into(), json!(0));
        }
        return Reply::ok(hit);
    }
    match design(kit, &prompt, &language, &[], &[], None).await {
        Ok(mut out) => {
            remember(kit, &key, &prompt, &out);
            out["cached"] = json!(false);
            Reply::ok(out)
        }
        Err((s, m)) => Reply::err(s, m),
    }
}

async fn tags_of(kit: &Kit, ids: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for vid in ids.iter().take(6) {
        if !valid_voice(vid) {
            continue;
        }
        let Ok(v) = fish_card(kit, vid).await else { continue };
        if let Some(arr) = v.get("tags").and_then(|t| t.as_array()) {
            for t in arr {
                let w = py_str(t).trim().to_lowercase();
                if !w.is_empty() && w.chars().count() <= 24 && !out.contains(&w) {
                    out.push(w);
                }
            }
        }
    }
    out
}

/// One voice card from Fish (the client only wraps list reads, not a single id).
async fn fish_card(kit: &Kit, voice_id: &str) -> Result<Value, (u16, String)> {
    let Some(key) = kit.fish_key() else {
        return Err((503, "No Fish Audio key is configured.".to_string()));
    };
    let sent = http().get(format!("{}/model/{voice_id}", fish_base(kit))).bearer_auth(&key).send().await;
    let resp = match sent {
        Ok(r) => r,
        Err(_) => return Err((502, "Fish Audio is not reachable.".to_string())),
    };
    if resp.status().as_u16() != 200 {
        return Err((502, "Fish Audio did not answer for that voice.".to_string()));
    }
    resp.json::<Value>().await.map_err(|_| (502, "Fish Audio sent something unreadable.".to_string()))
}

async fn refine_route(kit: &Kit, body: &Value) -> Reply {
    let prompt = prompt_of(body);
    if prompt.chars().count() < 3 {
        return Reply::err(422, "Describe the narrator in a few words.");
    }
    let language = language_of(body);
    let liked = string_list(body.get("liked"));
    let disliked = string_list(body.get("disliked"));
    let liked_tags = tags_of(kit, &liked).await;
    let disliked_tags = tags_of(kit, &disliked).await;
    let avoid: Vec<String> = disliked_tags
        .iter()
        .map(|t| safe_word(&json!(t)))
        .filter(|t| !t.is_empty() && !liked_tags.contains(t))
        .take(3)
        .collect();
    let boost: Vec<String> = liked_tags
        .iter()
        .map(|t| safe_word(&json!(t)))
        .filter(|t| !t.is_empty() && !avoid.contains(t))
        .take(4)
        .collect();
    let base = cached(kit, &cache_key(&prompt, &language));
    let base_pair = base.as_ref().and_then(|b| {
        b.get("hints").map(|h| {
            let src = b.get("hints_from").and_then(|v| v.as_str()).unwrap_or("ai").to_string();
            (h.clone(), src)
        })
    });
    let base_ref = base_pair.as_ref().map(|(h, s)| (h, s.as_str()));
    match design(kit, &prompt, &language, &boost, &avoid, base_ref).await {
        Ok(mut out) => {
            out["cached"] = json!(false);
            out["nudged"] = json!({"boost": boost, "penalize": avoid});
            Reply::ok(out)
        }
        Err((s, m)) => Reply::err(s, m),
    }
}

async fn preview(kit: &Kit, body: &Value) -> Reply {
    let voice = body.get("voice").and_then(|v| v.as_str()).unwrap_or("");
    if !valid_voice(voice) {
        return Reply::err(400, "Bad voice id.");
    }
    let mut text: String = normalize_ws(body.get("text").and_then(|v| v.as_str()).unwrap_or("")).chars().take(200).collect();
    if text.is_empty() {
        text = PREVIEW_TEXT.to_string();
    }
    let key = hash32(&format!("voicedesign|{voice}|{text}"));
    let name = format!("{key}.mp3");
    let dir = kit.feature_dir("voicedesign");
    let path = dir.join(&name);
    if !path.is_file() {
        match kit.synthesize(&text, voice, &crate::core::fish::SynthOptions::default()).await {
            Ok((audio, _)) => {
                let tmp = dir.join(format!("{key}.{}.part", std::process::id()));
                if let Err(e) = std::fs::write(&tmp, &audio).and_then(|_| std::fs::rename(&tmp, &path)) {
                    let _ = std::fs::remove_file(&tmp);
                    return Reply::err(500, format!("Could not save the preview ({e})."));
                }
            }
            Err(e) => return Reply::err(502, e.message.chars().take(240).collect::<String>()),
        }
    }
    Reply::ok(json!({"url": kit.file_url("voicedesign", &name), "voice": voice, "text": text}))
}

fn clip(kit: &Kit, name: &str) -> Reply {
    let ok = name.len() == 36
        && name.ends_with(".mp3")
        && name[..32].chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase());
    if !ok {
        return Reply::err(400, "Bad clip name.");
    }
    let path = kit.feature_dir("voicedesign").join(name);
    if !path.is_file() {
        return Reply::err(404, "Not found.");
    }
    Reply::ok(json!({"url": kit.file_url("voicedesign", name)}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::{AppState, Core};
    use crate::core::engine::Engine;
    use crate::core::fish::{FishClient, RetryPolicy, FREE_MODELS};
    use crate::core::jobs::Jobs;
    use crate::plugins::{self, kit::{Kit, Request}};
    use base64::Engine as _;
    use proptest::prelude::*;
    use std::collections::HashMap;
    use std::sync::Arc;
    use wiremock::matchers::{body_string_contains, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const DEEP: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const YOUNG: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const JA: &str = "cccccccccccccccccccccccccccccccc";
    const BRIT: &str = "dddddddddddddddddddddddddddddddd";
    const KAI: &str = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";

    fn fast_retry() -> RetryPolicy {
        RetryPolicy { attempts: 1, backoff_base: 0.001, backoff_jitter: 0.0, transport_base: 0.001, transport_jitter: 0.0, disable_for: 0.0 }
    }

    /// A real app state on a temp dir, Fish and the AI endpoint pointed at `base`.
    fn kit_at(base: &str, with_ai: bool) -> (tempfile::TempDir, Kit) {
        let dir = tempfile::TempDir::new().unwrap();
        let secrets = if with_ai {
            r#"{"fish_api_key":"test-key","ai_api_key":"ai-test"}"#
        } else {
            r#"{"fish_api_key":"test-key"}"#
        };
        std::fs::write(dir.path().join("secrets.json"), secrets).unwrap();
        if with_ai {
            std::fs::write(dir.path().join("ai.json"), format!(r#"{{"base_url":"{base}","model":"m"}}"#)).unwrap();
        }
        let state = AppState::new(dir.path().to_path_buf()).unwrap().into_shared();
        let fish = Arc::new(FishClient::with_options(
            "test-key",
            base,
            FREE_MODELS.iter().map(|m| m.to_string()).collect(),
            1,
            fast_retry(),
        ));
        let engine = Arc::new(Engine::new(state.store.clone(), fish.clone()));
        let jobs = Jobs::new(state.store.clone(), engine.clone());
        *state.core.write().unwrap() = Arc::new(Core { fish, engine, jobs });
        (dir, Kit::new(state))
    }

    async fn call(kit: &Kit, method: &str, path: &str, body: Value) -> (u16, Value) {
        let parts: Vec<&str> = path.trim_matches('/').split('/').collect();
        let q = HashMap::new();
        let req = Request { method, parts: parts[1..].to_vec(), query: &q, body: &body, files: vec![] };
        let reply = plugins::route(kit, parts[0], req).await.expect("plugin exists");
        (reply.status, reply.json)
    }

    fn item(id: &str, title: &str, tags: &[&str], langs: &[&str], uses: i64, description: &str, sample: bool) -> Value {
        json!({"_id": id, "title": title, "tags": tags, "languages": langs, "task_count": uses,
               "description": description, "cover_image": null, "created_at": "2026-01-01T00:00:00Z",
               "samples": if sample { json!([{"audio": format!("https://cdn.example/{id}.mp3")}]) } else { json!([]) },
               "author": {"nickname": "Tester"}})
    }

    fn items() -> Vec<Value> {
        vec![
            item(DEEP, "Orson", &["male", "old", "narration", "deep", "calm", "serious"], &["en"], 900_000, "A low, unhurried documentary narrator.", true),
            item(YOUNG, "Mia", &["female", "young", "cheerful", "storytelling"], &["en"], 120_000, "Bright and friendly.", false),
            item(JA, "ミナ", &["female", "young", "energetic", "anime"], &["ja"], 50_000, "元気な女の子", true),
            item(BRIT, "Alistair", &["male", "old", "british", "narration", "authoritative"], &["en"], 300_000, "Measured, wry, unmistakably British.", true),
            item(KAI, "Kai", &["male", "young", "energetic", "conversational"], &["en"], 8_000, "Fast and light.", true),
        ]
    }

    fn hints() -> Value {
        json!({"gender": "male", "age": "old", "language": "en", "tags": ["narration", "deep", "calm"],
               "styles": ["serious"], "avoid": [], "search_terms": ["documentary"]})
    }

    async fn library(server: &MockServer, list: Vec<Value>) {
        Mock::given(method("GET"))
            .and(path("/model"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"total": list.len(), "items": list, "has_more": false})))
            .mount(server)
            .await;
    }

    fn llm_reply(content: &str) -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(json!({"choices": [{"message": {"content": content}}]}))
    }

    async fn ai_mocks(server: &MockServer, hints_json: &str, picks_json: &str) {
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .and(body_string_contains("search hints"))
            .respond_with(llm_reply(hints_json))
            .mount(server)
            .await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .and(body_string_contains("Candidates:"))
            .respond_with(llm_reply(picks_json))
            .mount(server)
            .await;
    }

    const HINTS_JSON: &str = r#"{"gender":"male","age":"old","language":"en","tags":["narration","deep","calm","MALE"],"styles":["serious"],"avoid":[],"search_terms":["documentary"]}"#;
    const PICKS_JSON: &str = r#"{"picks":[{"i":1,"why":"low steady voice","score":92},{"i":2,"why":"calm and measured","score":80}]}"#;

    fn sse() -> String {
        let audio = base64::engine::general_purpose::STANDARD.encode(b"ID3\x04\x00\x00\x00\x00\x00\x00AAA");
        let chunk = json!({
            "audio_base64": audio,
            "chunk_seq": 0,
            "chunk_audio_offset_sec": 0.0,
            "alignment": {"audio_duration": 2.0, "segments": [{"text": "Here", "start": 0.0, "end": 2.0}]}
        });
        format!("data: {chunk}\n\ndata: [DONE]\n\n")
    }

    // ---------------------------------------------------------------- hints

    #[test]
    fn clean_hints_keeps_only_known_short_words() {
        let h = clean_hints(&json!({"gender": "Male", "age": "Older", "language": "EN",
            "tags": ["Deep", "calm", "a whole sentence about him", "<script>", "calm"],
            "styles": ["serious"], "avoid": ["bright"], "search_terms": ["Documentary"]}));
        assert_eq!(h["gender"], "male");
        assert_eq!(h["age"], "", "older is not a library age");
        assert_eq!(h["language"], "en");
        assert_eq!(h["tags"], json!(["deep", "calm"]));
        assert_eq!(h["search_terms"], json!(["documentary"]));
    }

    #[test]
    fn clean_hints_never_wants_what_it_avoids() {
        let h = clean_hints(&json!({"tags": ["whisper", "deep"], "styles": ["whisper"], "avoid": ["whisper"]}));
        assert!(!h["tags"].as_array().unwrap().iter().any(|t| t == "whisper"));
        assert!(!h["styles"].as_array().unwrap().iter().any(|t| t == "whisper"));
        assert_eq!(h["avoid"], json!(["whisper"]));
    }

    #[test]
    fn clean_hints_survives_junk() {
        for junk in [Value::Null, json!(3), json!("male"), json!({"gender": ["male"], "tags": "deep"})] {
            let h = clean_hints(&junk);
            assert_eq!(h["gender"], "", "{junk}");
            assert_eq!(h["tags"], json!([]), "{junk}");
        }
    }

    #[test]
    fn normalize_is_the_cache_key_form() {
        assert_eq!(normalize("  A Deep, Calm MALE narrator.  "), "a deep, calm male narrator");
        assert_eq!(cache_key("Deep calm male", ""), cache_key(" deep   calm male ", ""));
    }

    #[test]
    fn keyword_hints_read_the_prompt_without_a_model() {
        let h = keyword_hints("a deep, calm man who sounds like a documentary narrator, not cheerful");
        assert_eq!(h["gender"], "male");
        assert_eq!(h["tags"], json!(["narration"]));
        let styles: Vec<&str> = h["styles"].as_array().unwrap().iter().map(|v| v.as_str().unwrap()).collect();
        assert!(styles.contains(&"deep") && styles.contains(&"calm"), "{styles:?}");
        assert!(h["avoid"].as_array().unwrap().iter().any(|v| v == "cheerful"), "{}", h["avoid"]);
        assert!(h["search_terms"].as_array().unwrap().iter().any(|v| v == "documentary"));
        let ja = keyword_hints("a young energetic girl speaking japanese");
        assert_eq!(ja["language"], "ja");
        assert_eq!(ja["age"], "young");
        assert_eq!(ja["gender"], "female");
    }

    // ---------------------------------------------------------------- scoring

    proptest! {
        #![proptest_config(ProptestConfig { cases: 80, ..ProptestConfig::default() })]

        /// The property the ranking depends on: one more wanted tag is never a demotion.
        #[test]
        fn property_adding_a_matching_tag_never_lowers_the_score(
            tags in prop::collection::vec(
                prop::sample::select(vec!["male", "old", "deep", "calm", "narration", "british"]),
                0..=5,
            ).prop_map(|v| {
                let mut seen = std::collections::HashSet::new();
                v.into_iter().filter(|t| seen.insert(*t)).collect::<Vec<_>>()
            }),
            wanted in prop::sample::select(vec!["male", "old", "deep", "calm", "narration", "british"]),
            uses in 0i64..2_000_000,
        ) {
            let h = json!({"gender": "", "age": "", "language": "", "tags": [wanted], "styles": [],
                           "avoid": [], "search_terms": []});
            let before = score(&item("x".repeat(32).as_str(), "V", &tags, &["en"], uses, "", true), &h);
            let mut more = tags.clone();
            more.push(wanted);
            let after = score(&item("x".repeat(32).as_str(), "V", &more, &["en"], uses, "", true), &h);
            prop_assert!(after >= before, "{} -> {} (wanted {wanted}, tags {:?})", before, after, tags);
        }
    }

    #[test]
    fn scoring_prefers_the_fitting_voice() {
        let it = items();
        let h = hints();
        assert!(score(&it[0], &h) > score(&it[1], &h));
        assert!(score(&it[3], &h) > score(&it[4], &h));
    }

    #[test]
    fn scoring_penalizes_avoided_words() {
        let it = items();
        let h = hints();
        let mut avoided = h.clone();
        avoided["avoid"] = json!(["british"]);
        assert!(score(&it[3], &avoided) < score(&it[3], &h));
    }

    #[test]
    fn scoring_prefers_the_asked_gender_and_age() {
        let h = json!({"gender": "female", "age": "young", "language": "en", "tags": ["storytelling"],
                       "styles": [], "avoid": [], "search_terms": []});
        let she = item(&"x".repeat(32), "F", &["female", "young", "storytelling"], &["en"], 1000, "", true);
        let he = item(&"x".repeat(32), "M", &["male", "old", "storytelling"], &["en"], 1000, "", true);
        assert!(score(&she, &h) > score(&he, &h));
    }

    #[test]
    fn scoring_is_monotone_in_popularity() {
        let h = hints();
        let a = score(&item(&"x".repeat(32), "V", &["male"], &["en"], 10, "", true), &h);
        let b = score(&item(&"x".repeat(32), "V", &["male"], &["en"], 10_000_000, "", true), &h);
        assert!(b > a);
    }

    #[test]
    fn shortlist_is_ordered_and_capped() {
        let h = hints();
        let ranked = shortlist(&items(), &h, 3);
        assert_eq!(ranked.len(), 3);
        assert_eq!(ranked[0]["_id"], DEEP);
        let scores: Vec<f64> = ranked.iter().map(|m| score(m, &h)).collect();
        let mut sorted = scores.clone();
        sorted.sort_by(|a, b| b.partial_cmp(a).unwrap());
        assert_eq!(scores, sorted);
    }

    // ---------------------------------------------------------------- tiers

    #[test]
    fn settle_puts_the_asked_gender_above_a_waffling_pick() {
        let it = items();
        let h = hints();
        let out = settle(vec![it[1].clone(), it[0].clone()], &h);
        assert_eq!(out[0]["_id"], DEEP);
        assert_eq!(tier(&it[1], &h).1, 2);
    }

    #[test]
    fn settle_puts_the_named_accent_first() {
        let h = json!({"gender": "", "age": "", "language": "en", "tags": ["british"], "styles": [], "avoid": [], "search_terms": []});
        let bare = item(&"x".repeat(32), "Plain", &["male", "narration"], &["en"], 500_000, "", true);
        let accent = item(&"y".repeat(32), "British narrator", &["male", "narration"], &["en"], 1000, "", true);
        assert_eq!(settle(vec![bare.clone(), accent.clone()], &h)[0]["_id"], "y".repeat(32));
        assert_eq!(tier(&bare, &h).2, 1);
        assert_eq!(tier(&accent, &h).2, 0);
    }

    #[test]
    fn settle_rejects_the_wrong_language() {
        let it = items();
        let h = json!({"gender": "male", "age": "old", "language": "ja", "tags": ["narration", "deep", "calm"], "styles": ["serious"], "avoid": [], "search_terms": ["documentary"]});
        assert_eq!(tier(&it[2], &h).0, 0);
        assert_eq!(tier(&it[0], &h).0, 2);
    }

    #[test]
    fn ensure_hard_lifts_a_named_accent() {
        let h = json!({"gender": "", "age": "", "language": "en", "tags": ["british"], "styles": [], "avoid": [], "search_terms": []});
        let plain = item(&"x".repeat(32), "Plain", &["male", "narration"], &["en"], 500_000, "", true);
        let accent = item(&"y".repeat(32), "British narrator", &["male", "narration"], &["en"], 1000, "", true);
        let out = ensure_hard(vec![plain.clone()], &[plain, accent], &h);
        assert_eq!(out[0]["_id"], "y".repeat(32));
        assert_eq!(out.len(), 2);
    }

    #[test]
    fn ensure_hard_leaves_a_satisfied_answer_alone() {
        let h = json!({"gender": "", "age": "", "language": "en", "tags": ["british"], "styles": [], "avoid": [], "search_terms": []});
        let plain = item(&"x".repeat(32), "Plain", &["male", "narration"], &["en"], 500_000, "", true);
        let accent = item(&"y".repeat(32), "British narrator", &["male", "narration"], &["en"], 1000, "", true);
        let out = ensure_hard(vec![accent.clone(), plain.clone()], &[plain, accent], &h);
        let ids: Vec<&str> = out.iter().map(|m| m["_id"].as_str().unwrap()).collect();
        assert_eq!(ids, vec!["y".repeat(32).as_str(), "x".repeat(32).as_str()]);
    }

    #[test]
    fn tier_flags_a_neutral_voice_when_a_gender_is_asked() {
        let m = item(&"9".repeat(32), "POLO", &["neutral", "young", "bright"], &["en"], 1000, "", true);
        assert_eq!(tier(&m, &json!({"gender": "female", "language": "en", "tags": []})).1, 2);
        assert_eq!(tier(&m, &json!({"gender": "", "language": "en", "tags": []})).1, 0);
    }

    // ---------------------------------------------------------------- plans and merging

    #[test]
    fn query_plans_cover_tags_language_titles_and_official() {
        let plans = query_plans(&hints());
        let flat: Vec<(&str, &str)> = plans.iter().flat_map(|p| p.iter().map(|(k, v)| (k.as_str(), v.as_str()))).collect();
        let tags: Vec<&str> = flat.iter().filter(|(k, _)| *k == "tag").map(|(_, v)| *v).collect();
        for want in ["narration", "deep", "calm", "serious"] {
            assert!(tags.contains(&want), "missing {want} in {tags:?}");
        }
        assert!(flat.iter().any(|(k, v)| *k == "language" && *v == "en"));
        assert!(flat.iter().any(|(k, v)| *k == "title" && *v == "documentary"));
        let official: Vec<&Vec<(String, String)>> = plans.iter().filter(|p| p.iter().any(|(k, _)| k == "author_id")).collect();
        assert_eq!(official.len(), 2);
        let pages: std::collections::HashSet<&str> = official
            .iter()
            .filter_map(|p| p.iter().find(|(k, _)| k == "page_number").map(|(_, v)| v.as_str()))
            .collect();
        assert_eq!(pages, ["1", "2"].into_iter().collect());
        assert!(plans.len() <= 16, "{} plans", plans.len());
    }

    #[test]
    fn query_plans_never_forward_unknown_hints() {
        let plans = query_plans(&json!({"tags": ["__proto__"], "styles": [], "language": "", "search_terms": []}));
        let flat: Vec<(&str, &str)> = plans.iter().flat_map(|p| p.iter().map(|(k, v)| (k.as_str(), v.as_str()))).collect();
        assert!(!flat.iter().any(|(_, v)| *v == "__proto__"));
        let allowed = ["page_size", "page_number", "sort_by", "tag", "title", "author_id"];
        assert!(flat.iter().all(|(k, _)| allowed.contains(k)), "{flat:?}");
    }

    #[tokio::test]
    async fn gather_merges_by_voice_id() {
        let server = MockServer::start().await;
        library(&server, items()).await;
        let (_dir, kit) = kit_at(&server.uri(), false);
        let found = gather(&kit, vec![
            vec![("tag".into(), "deep".into())],
            vec![("tag".into(), "narration".into())],
            vec![("tag".into(), "boom".into())],
        ])
        .await;
        let ids: std::collections::HashSet<&str> = found.iter().map(|m| m["_id"].as_str().unwrap()).collect();
        assert_eq!(ids.len(), items().len());
        assert_eq!(found.len(), ids.len(), "a voice came back twice");
    }

    #[tokio::test]
    async fn gather_ignores_a_query_that_fails() {
        let server = MockServer::start().await; // no mocks: every read 404s
        let (_dir, kit) = kit_at(&server.uri(), false);
        assert!(gather(&kit, vec![vec![("tag".into(), "deep".into())]]).await.is_empty());
    }

    // ---------------------------------------------------------------- re-rank guard

    #[test]
    fn clean_picks_drops_bad_indices_and_duplicates() {
        let picks = clean_picks(&json!({"picks": [
            {"i": 2, "why": "calm", "score": 70}, {"i": 2, "why": "again", "score": 99},
            {"i": 99, "why": "ghost", "score": 100}, {"i": "x", "why": "junk", "score": 10},
            {"i": 1, "why": "deep and steady", "score": 95}]}), 3);
        let indices: Vec<usize> = picks.iter().map(|p| p.0).collect();
        assert_eq!(indices, vec![1, 2]);
        assert_eq!(picks[0].1, "deep and steady");
    }

    #[tokio::test]
    async fn rerank_falls_back_to_the_heuristic_order() {
        let server = MockServer::start().await;
        let (_dir, kit) = kit_at(&server.uri(), false);
        let h = hints();
        let short = shortlist(&items(), &h, SHORTLIST);
        let out = rerank(&kit, "deep calm male narrator", &short, &h).await;
        assert_eq!(out[0]["_id"], DEEP);
        assert_eq!(out[0]["why"], "");
    }

    // ---------------------------------------------------------------- routes

    #[tokio::test]
    async fn match_returns_six_shaped_voices_with_reasons() {
        let server = MockServer::start().await;
        library(&server, items()).await;
        ai_mocks(&server, HINTS_JSON, PICKS_JSON).await;
        let (_dir, kit) = kit_at(&server.uri(), true);
        let (status, d) = call(&kit, "POST", "voicedesign/match", json!({"prompt": "deep calm male documentary narrator"})).await;
        assert_eq!(status, 200, "{d}");
        assert_eq!(d["cached"], false);
        assert_eq!(d["hints_from"], "ai");
        assert_eq!(d["hints"]["gender"], "male");
        assert_eq!(d["hints"]["language"], "en");
        let list = d["items"].as_array().unwrap();
        assert!(!list.is_empty() && list.len() <= 6, "{list:?}");
        let first = &list[0];
        assert_eq!(first["id"], DEEP);
        assert_eq!(first["why"], "low steady voice");
        assert_eq!(first["lang"], json!(["en"]));
        assert!(first["sample"].as_str().unwrap().ends_with(".mp3"));
        for key in ["id", "title", "why", "match", "fit", "uses"] {
            assert!(first.get(key).is_some(), "missing {key}");
        }
        assert_eq!(d["seen"], items().len());
    }

    #[tokio::test]
    async fn match_caches_per_normalized_prompt() {
        let server = MockServer::start().await;
        library(&server, items()).await;
        ai_mocks(&server, HINTS_JSON, PICKS_JSON).await;
        let (_dir, kit) = kit_at(&server.uri(), true);
        let a = call(&kit, "POST", "voicedesign/match", json!({"prompt": "Deep calm male narrator"})).await;
        let b = call(&kit, "POST", "voicedesign/match", json!({"prompt": "  deep   calm male NARRATOR "})).await;
        assert_eq!(b.1["cached"], true, "{}", b.1);
        assert_eq!(b.1["items"][0]["id"], a.1["items"][0]["id"]);
        let hint_calls = server
            .received_requests()
            .await
            .unwrap()
            .into_iter()
            .filter(|r| String::from_utf8_lossy(&r.body).contains("search hints"))
            .count();
        assert_eq!(hint_calls, 1, "the hints prompt was sent twice");
    }

    #[tokio::test]
    async fn match_honours_an_explicit_language() {
        let server = MockServer::start().await;
        library(&server, items()).await;
        ai_mocks(&server, HINTS_JSON, PICKS_JSON).await;
        let (_dir, kit) = kit_at(&server.uri(), true);
        let (status, d) = call(&kit, "POST", "voicedesign/match", json!({"prompt": "energetic young girl", "language": "ja"})).await;
        assert_eq!(status, 200, "{d}");
        assert_eq!(d["hints"]["language"], "ja");
        let asked = server
            .received_requests()
            .await
            .unwrap()
            .into_iter()
            .any(|r| r.url.query().map(|q| q.contains("language=ja")).unwrap_or(false));
        assert!(asked, "no library read asked for ja");
    }

    #[tokio::test]
    async fn match_rejects_a_too_short_prompt() {
        let server = MockServer::start().await;
        let (_dir, kit) = kit_at(&server.uri(), true);
        assert_eq!(call(&kit, "POST", "voicedesign/match", json!({"prompt": "hi"})).await.0, 422);
    }

    #[tokio::test]
    async fn match_works_without_an_ai_model_and_says_so() {
        let server = MockServer::start().await;
        library(&server, items()).await;
        let (_dir, kit) = kit_at(&server.uri(), false);
        let (status, d) = call(&kit, "POST", "voicedesign/match", json!({"prompt": "deep calm male documentary narrator"})).await;
        assert_eq!(status, 200, "{d}");
        assert_eq!(d["hints_from"], "keywords");
        assert_eq!(d["hints"]["gender"], "male");
        assert!(!d["items"].as_array().unwrap().is_empty());
        assert_eq!(d["seen"], items().len());
    }

    #[tokio::test]
    async fn refine_boosts_liked_tags_and_penalizes_disliked() {
        let server = MockServer::start().await;
        library(&server, items()).await;
        ai_mocks(&server, HINTS_JSON, PICKS_JSON).await;
        Mock::given(method("GET"))
            .and(path(format!("/model/{KAI}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": KAI, "tags": ["male", "young", "energetic", "conversational"]})))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(format!("/model/{BRIT}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": BRIT, "tags": ["male", "old", "british", "narration", "authoritative"]})))
            .mount(&server)
            .await;
        let (_dir, kit) = kit_at(&server.uri(), true);
        call(&kit, "POST", "voicedesign/match", json!({"prompt": "deep calm male documentary narrator"})).await;
        let (status, d) = call(
            &kit,
            "POST",
            "voicedesign/refine",
            json!({"prompt": "deep calm male documentary narrator", "liked": [KAI], "disliked": [BRIT]}),
        )
        .await;
        assert_eq!(status, 200, "{d}");
        let boost: Vec<&str> = d["nudged"]["boost"].as_array().unwrap().iter().map(|v| v.as_str().unwrap()).collect();
        let penalize: Vec<&str> = d["nudged"]["penalize"].as_array().unwrap().iter().map(|v| v.as_str().unwrap()).collect();
        assert!(boost.contains(&"energetic"), "{boost:?}");
        assert!(penalize.contains(&"british"), "{penalize:?}");
        assert!(d["hints"]["avoid"].as_array().unwrap().iter().any(|v| v == "british"));
        assert!(!d["hints"]["tags"].as_array().unwrap().iter().any(|v| v == "british"));
        assert!(!d["items"].as_array().unwrap().is_empty());
    }

    #[tokio::test]
    async fn match_drops_a_neutral_voice_when_a_gender_is_asked() {
        let server = MockServer::start().await;
        let neutral = item(&"7".repeat(32), "POLO", &["neutral", "young", "bright", "energetic"], &["en"], 150_000, "", true);
        let it = items();
        library(&server, vec![neutral.clone(), it[1].clone(), it[0].clone()]).await;
        ai_mocks(
            &server,
            r#"{"gender":"female","age":"young","language":"en","tags":["bright","young"],"styles":[],"avoid":[],"search_terms":[]}"#,
            r#"{"picks":[{"i":1,"why":"bright young","score":95},{"i":2,"why":"young female storyteller","score":90}]}"#,
        )
        .await;
        let (_dir, kit) = kit_at(&server.uri(), true);
        let (status, d) = call(&kit, "POST", "voicedesign/match", json!({"prompt": "a bright young woman talking"})).await;
        assert_eq!(status, 200, "{d}");
        let ids: Vec<&str> = d["items"].as_array().unwrap().iter().map(|i| i["id"].as_str().unwrap()).collect();
        assert!(!ids.contains(&neutral["_id"].as_str().unwrap()), "{ids:?}");
        assert_eq!(ids[0], YOUNG);
    }

    #[tokio::test]
    async fn preview_synthesizes_once_and_serves_mp3() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/tts/stream/with-timestamp"))
            .respond_with(ResponseTemplate::new(200).set_body_string(sse()))
            .mount(&server)
            .await;
        let (_dir, kit) = kit_at(&server.uri(), false);
        let a = call(&kit, "POST", "voicedesign/preview", json!({"voice": DEEP})).await;
        let b = call(&kit, "POST", "voicedesign/preview", json!({"voice": DEEP})).await;
        assert_eq!(a.0, 200, "{}", a.1);
        assert_eq!(a.1["url"], b.1["url"]);
        let synth_calls = server
            .received_requests()
            .await
            .unwrap()
            .into_iter()
            .filter(|r| r.url.path() == "/v1/tts/stream/with-timestamp")
            .count();
        assert_eq!(synth_calls, 1);
        let name = a.1["url"].as_str().unwrap().rsplit('/').next().unwrap();
        assert!(kit.feature_dir("voicedesign").join(name).is_file());
        assert_eq!(call(&kit, "POST", "voicedesign/preview", json!({"voice": "../../etc"})).await.0, 400);
    }

    #[tokio::test]
    async fn clip_route_answers_with_the_file_url() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/tts/stream/with-timestamp"))
            .respond_with(ResponseTemplate::new(200).set_body_string(sse()))
            .mount(&server)
            .await;
        let (_dir, kit) = kit_at(&server.uri(), false);
        let p = call(&kit, "POST", "voicedesign/preview", json!({"voice": DEEP})).await;
        let name = p.1["url"].as_str().unwrap().rsplit('/').next().unwrap().to_string();
        let (status, out) = call(&kit, "GET", &format!("voicedesign/clip/{name}"), json!(null)).await;
        assert_eq!(status, 200, "{out}");
        assert!(out["url"].as_str().unwrap().ends_with(&name));
        assert_eq!(call(&kit, "GET", "voicedesign/clip/nope.mp3", json!(null)).await.0, 400);
        assert_eq!(call(&kit, "GET", &format!("voicedesign/clip/{}.mp3", "a".repeat(32)), json!(null)).await.0, 404);
    }

    #[tokio::test]
    async fn feature_is_loaded_with_its_web_files() {
        let out = plugins::features();
        let me = out["features"].as_array().unwrap().iter().find(|f| f["name"] == "voicedesign").expect("registered");
        assert_eq!(me["ok"], true);
        assert_eq!(me["web"], true);
        assert_eq!(me["css"], true);
        assert!(out["web"].as_array().unwrap().iter().any(|w| w["name"] == "voicedesign" && w["css"] == true));
    }
}
