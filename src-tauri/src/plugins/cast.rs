//! Character voices: who speaks each quoted line, and a Fish voice of their own.
//!
//! Port of `ref-python/features/cast.py`. The analysis finds quoted speech in the paragraphs of
//! the first chapters, asks the LLM to attribute every quote to a character (with a deterministic
//! fallback for explicit tags such as "said Elizabeth"), gives every speaking character a distinct
//! Fish voice beside the narrator, and rewrites the document body so each quoted span is its own
//! segment with `role = character index + 1`. The core maps that role to a voice (`speakers_for`),
//! so playback, highlighting, caching and prefetching all keep working.

use super::kit::{BoxFuture, Kit, Plugin, Progress, Reply, Request, NO_LLM};
use crate::segment::{char_slice, Body, Para, Segment};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::OnceLock;

const BATCH: usize = 40;
const MAX_CHARS: usize = 14;
const DEFAULT_CHAPTERS: i64 = 3;
const VOICE_TTL: f64 = 86400.0;

pub fn plugin() -> Plugin {
    Plugin { name: "cast", title: "Character voices", web: true, css: true, schema: "", handle }
}

fn handle<'a>(kit: &'a Kit, req: Request<'a>) -> BoxFuture<'a, Reply> {
    Box::pin(async move {
        match (req.method, req.parts.as_slice()) {
            ("POST", [doc_id, "analyze"]) => analyze(kit, doc_id, req.qn("chapters", DEFAULT_CHAPTERS)).await,
            ("POST", [doc_id, "toggle"]) => toggle(kit, doc_id, req.body),
            ("GET", [doc_id, "preview", k]) => preview(kit, doc_id, k).await,
            ("GET", [doc_id]) => view(kit, doc_id),
            ("PUT", [doc_id]) => put_cast(kit, doc_id, req.body),
            _ => Reply::not_found(),
        }
    })
}

// ---------------------------------------------------------------- quotes

fn open_before(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '(' | '[' | '{' | '\u{2014}' | '\u{2013}' | '-' | '*' | '\u{201c}' | '\u{2018}' | '\u{2019}' | '\'' | '"')
}

fn looks_open(chars: &[char], i: usize) -> bool {
    if i > 0 && !open_before(chars[i - 1]) {
        return false;
    }
    chars[i + 1..].contains(&'"')
}

/// Quoted spans in one paragraph (character offsets), and whether a quote runs past its end.
fn quote_spans(text: &str, carry: bool) -> (Vec<(usize, usize)>, bool) {
    let chars: Vec<char> = text.chars().collect();
    let n = chars.len();
    let mut spans: Vec<(usize, usize)> = Vec::new();
    let mut i = 0usize;
    if carry {
        let e1 = chars.iter().position(|&c| c == '\u{201d}');
        let e2 = chars.iter().position(|&c| c == '"');
        let end = match (e1, e2) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        match end {
            None => {
                let has = chars.iter().collect::<String>().trim().to_string();
                return (if has.is_empty() { vec![] } else { vec![(0, n)] }, true);
            }
            Some(end) => {
                spans.push((0, end + 1));
                i = end + 1;
            }
        }
    }
    while i < n {
        let ch = chars[i];
        let mut closer = match ch {
            '\u{201c}' => Some('\u{201d}'),
            '\u{2018}' => Some('\u{2019}'),
            _ => None,
        };
        if closer.is_none() && ch == '"' && looks_open(&chars, i) {
            closer = Some('"');
        }
        let Some(cl) = closer else {
            i += 1;
            continue;
        };
        // For curly single quotes, skip apostrophes inside contractions (alphanumeric on both sides).
        let end_pos = if cl == '\u{2019}' {
            let mut k = i + 1;
            let mut found = None;
            while k < n {
                if chars[k] == '\u{2019}' {
                    let prev_alnum = k > 0 && chars[k - 1].is_alphanumeric();
                    let next_alnum = k + 1 < n && chars[k + 1].is_alphanumeric();
                    if !(prev_alnum && next_alnum) {
                        found = Some(k);
                        break;
                    }
                }
                k += 1;
            }
            found
        } else {
            chars[i + 1..].iter().position(|&c| c == cl).map(|p| p + i + 1)
        };
        match end_pos {
            None => {
                let tail: String = chars[i..].iter().collect();
                if !tail.trim().is_empty() {
                    spans.push((i, n));
                }
                return (spans, ch != '\u{2018}');
            }
            Some(end) => {
                spans.push((i, end + 1));
                i = end + 1;
            }
        }
    }
    (spans, false)
}

#[derive(Debug, Clone)]
struct DialogueLine {
    p: usize,
    o: usize,
    n: usize,
    text: String,
}

fn find_dialogue(paras: &[Para], p0: usize, p1: usize) -> Vec<DialogueLine> {
    let mut out: Vec<DialogueLine> = Vec::new();
    let mut carry = false;
    for p in p0.max(0)..p1.min(paras.len()) {
        let para = &paras[p];
        if para.skip || para.kind == "h" {
            carry = false;
            continue;
        }
        let (spans, c) = quote_spans(&para.text, carry);
        carry = c;
        for (s, e) in spans {
            out.push(DialogueLine { p, o: s, n: e - s, text: char_slice(&para.text, s, e) });
        }
    }
    out
}

/// Cut a paragraph into segments that tile it exactly; a quoted piece keeps its span index.
fn plan_segments(text: &str, spans: &[(usize, usize)], limit: usize) -> Vec<(usize, usize, Option<usize>)> {
    let chars: Vec<char> = text.chars().collect();
    let mut raw: Vec<(usize, usize, Option<usize>)> = Vec::new();
    let mut cur = 0usize;
    for (k, (s, e)) in spans.iter().enumerate() {
        if *s > cur {
            raw.push((cur, *s, None));
        }
        raw.push((*s, *e, Some(k)));
        cur = *e;
    }
    if cur < chars.len() {
        raw.push((cur, chars.len(), None));
    }
    let mut pieces: Vec<(usize, usize, Option<usize>)> = Vec::new();
    for (s, e, k) in raw {
        if e.saturating_sub(s) <= limit {
            pieces.push((s, e, k));
            continue;
        }
        let sub: String = chars[s..e].iter().collect();
        for (a, b) in crate::segment::split_paragraph(&sub, limit) {
            pieces.push((s + a, s + b, k));
        }
    }
    let mut out: Vec<(usize, usize, Option<usize>)> = Vec::new();
    for (_s, e, k) in pieces {
        let start = if out.is_empty() { 0 } else { out.last().unwrap().1 };
        if e <= start {
            continue;
        }
        out.push((start, e, k));
    }
    if out.is_empty() {
        return vec![(0, chars.len(), None)];
    }
    let last = out.len() - 1;
    out[last].1 = chars.len();
    out.into_iter().map(|(s, e, k)| (s, e - s, k)).collect()
}

/// A body whose paragraphs in `[p0, p1)` are cut at their quotes and carry their roles.
fn rewrite(
    body: &Body,
    p0: usize,
    p1: usize,
    spans_by_para: &HashMap<usize, Vec<(usize, usize)>>,
    roles: &HashMap<(usize, usize), i64>,
) -> Body {
    let mut old: HashMap<usize, Vec<Segment>> = HashMap::new();
    for s in &body.segments {
        old.entry(s.para).or_default().push(s.clone());
    }
    let mut segs: Vec<Segment> = Vec::new();
    for (p, para) in body.paras.iter().enumerate() {
        if !(p0 <= p && p < p1) {
            if let Some(v) = old.get(&p) {
                for seg in v {
                    let mut s = seg.clone();
                    s.i = segs.len();
                    segs.push(s);
                }
            }
            continue;
        }
        if para.skip {
            continue;
        }
        let empty: Vec<(usize, usize)> = Vec::new();
        let spans = spans_by_para.get(&p).unwrap_or(&empty);
        for (o, n, k) in plan_segments(&para.text, spans, 420) {
            let role = k.and_then(|k| roles.get(&(p, k)).copied());
            segs.push(Segment {
                i: segs.len(),
                para: p,
                o,
                n,
                text: char_slice(&para.text, o, o + n),
                kind: para.kind.clone(),
                role,
                cue: String::new(),
            });
        }
    }
    let mut chapters = body.chapters.clone();
    for ch in chapters.iter_mut() {
        ch.seg = segs.iter().position(|s| s.para >= ch.para).unwrap_or(segs.len());
    }
    let chars: usize = segs.iter().map(|s| s.text.chars().count()).sum();
    Body { chapters, paras: body.paras.clone(), segments: segs, chars, minutes: round1(chars as f64 / 15.0 / 60.0), doc: None }
}

fn round1(x: f64) -> f64 {
    (x * 10.0).round() / 10.0
}

// ---------------------------------------------------------------- naming

const SPEECH_VERBS: &str = "said|cried|replied|answered|asked|exclaimed|added|continued|observed|returned|remarked|whispered|shouted|repeated|interrupted|protested|persisted|resumed|murmured|laughed|began";
const TITLE: &str = r"(?:Mr\.|Mrs\.|Miss|Lady|Sir|Colonel|Captain|Dr\.|Aunt|Uncle)";

fn tail_tag_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(&format!(r"\b(?:{SPEECH_VERBS})\b[, ]{{0,2}}(?:(?:the|his|her)\s+)?((?:{TITLE})\s)?([A-Z][a-z]+)")).unwrap())
}

fn head_tag_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(&format!(r"((?:{TITLE})\s)?([A-Z][a-z]+)\s+(?:{SPEECH_VERBS})\b[^.!?“”]{{0,24}}$")).unwrap())
}

fn not_a_name() -> &'static HashSet<&'static str> {
    static SET: OnceLock<HashSet<&'static str>> = OnceLock::new();
    SET.get_or_init(|| {
        [
            "narrator", "unknown", "someone", "somebody", "he", "she", "they", "it", "i", "you", "we", "the", "a", "an", "his",
            "her", "their", "man", "woman", "voice", "everyone", "nobody",
        ]
        .into_iter()
        .collect()
    })
}

fn collapse_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn clean_name(raw: &str) -> String {
    let mut name = collapse_ws(raw);
    name = name
        .trim_matches(|c: char| "\"'.,;:!?\u{201c}\u{201d}\u{2018}\u{2019}*_ ".contains(c))
        .to_string();
    let lower = name.to_lowercase();
    for art in ["the ", "a ", "an "] {
        if lower.starts_with(art) {
            name = name[art.len()..].to_string();
            break;
        }
    }
    if name.is_empty() || not_a_name().contains(name.to_lowercase().as_str()) || name.chars().count() > 60 || !name.chars().any(|c| c.is_ascii_alphabetic()) {
        return String::new();
    }
    name
}

fn tag_name(text: &str, o: usize, n: usize) -> String {
    let tail = char_slice(text, o + n, o + n + 80);
    if let Some(c) = tail_tag_re().captures(&tail) {
        let g1 = c.get(1).map(|m| m.as_str()).unwrap_or("");
        let g2 = c.get(2).map(|m| m.as_str()).unwrap_or("");
        let name = clean_name(&format!("{g1}{g2}"));
        if !name.is_empty() {
            return name;
        }
    }
    let head = char_slice(text, o.saturating_sub(60), o);
    if let Some(c) = head_tag_re().captures(&head) {
        let g1 = c.get(1).map(|m| m.as_str()).unwrap_or("");
        let g2 = c.get(2).map(|m| m.as_str()).unwrap_or("");
        return clean_name(&format!("{g1}{g2}"));
    }
    String::new()
}

fn canonical_map(counts: &HashMap<String, usize>) -> HashMap<String, String> {
    let alpha = Regex::new(r"[a-z]+").unwrap();
    let toks: HashMap<String, HashSet<String>> = counts
        .keys()
        .map(|n| (n.clone(), alpha.find_iter(&n.to_lowercase()).map(|m| m.as_str().to_string()).collect()))
        .collect();
    let mut out: HashMap<String, String> = HashMap::new();
    for n in counts.keys() {
        let mut best = n.clone();
        for m in counts.keys() {
            let tn = &toks[n];
            let tm = &toks[m];
            let proper_subset = tn.len() < tm.len() && tn.is_subset(tm);
            let same_more = m != n && tn == tm && counts.get(m).copied().unwrap_or(0) > counts.get(n).copied().unwrap_or(0);
            if proper_subset || same_more {
                let bm = &toks[&best];
                if tm.len() > bm.len() || (tm.len() == bm.len() && counts.get(m).copied().unwrap_or(0) > counts.get(&best).copied().unwrap_or(0)) {
                    best = m.clone();
                }
            }
        }
        out.insert(n.clone(), best);
    }
    out
}

// ---------------------------------------------------------------- LLM attribution

const PROMPT: &str = "You are casting the voices for an audiobook. Say which character speaks each quoted line.\n\nBook: $title\n$context$known\nPARAGRAPHS AND THEIR QUOTED LINES (\"p\" is the paragraph number, \"line\" counts inside the paragraph):\n$lines\n\nRules:\n- Use the name the book uses for the character (\"Elizabeth\", \"Mr. Bennet\", \"Lady Catherine\").\n- Only real speaking characters. Never answer \"narrator\", \"unknown\" or \"someone\". A line may be spoken by a\n  person the narration only implies (\"said his lady\", \"replied she\"): pick the most likely person from the\n  paragraphs around it. The narration's pronouns are evidence: \"said he\" or \"replied he\" is a man, \"said she\",\n  \"returned she\" or \"cried his wife\" is a woman.\n- Follow the conversation: a question is usually answered by the other person, and a speaker rarely answers\n  themselves twice in a row without a break in the text.\n- Several lines in one paragraph usually belong to the same speaker unless the paragraph says otherwise.\n- For each character give gender (male, female or unknown), age (young, middle-aged, old or unknown) and a\n  one line voice description of ten words or less that fits how they sound and behave.\n- Output ONLY JSON:\n  {\"characters\": [{\"name\": \"Elizabeth\", \"gender\": \"female\", \"age\": \"young\", \"description\": \"quick, amused, warm\"}],\n   \"lines\": [{\"p\": 22, \"q\": 0, \"name\": \"Mrs. Bennet\"}]}\n  Every quoted line you were given must appear once in \"lines\".\n";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct CharMeta {
    name: String,
    #[serde(default)]
    gender: String,
    #[serde(default)]
    age: String,
    #[serde(default)]
    description: String,
}

fn context_block(paras: &[Para], p: usize) -> String {
    let mut parts: Vec<String> = Vec::new();
    for i in p.saturating_sub(2)..p {
        if !paras[i].skip {
            parts.push(paras[i].text.chars().take(400).collect());
        }
    }
    if parts.is_empty() {
        return String::new();
    }
    format!("What comes just before, to show who is present:\n{}\n\n", parts.join("\n\n"))
}

fn known_block(meta: &BTreeMap<String, CharMeta>) -> String {
    if meta.is_empty() {
        return String::new();
    }
    let rows: Vec<String> = meta
        .values()
        .map(|m| {
            let g = if m.gender.is_empty() { "unknown" } else { &m.gender };
            let a = if m.age.is_empty() { "unknown" } else { &m.age };
            format!("- {} ({}, {}): {}", m.name, g, a, m.description)
        })
        .collect();
    format!("Characters already named earlier in the book (keep these names):\n{}\n\n", rows.join("\n"))
}

fn lines_block_full(paras: &[Para], group: &[usize], by_para: &BTreeMap<usize, Vec<DialogueLine>>) -> String {
    let mut out: Vec<String> = Vec::new();
    for p in group {
        let text = &paras[*p].text;
        let t = if text.chars().count() <= 600 { text.clone() } else { format!("{}\u{2026}", text.chars().take(600).collect::<String>()) };
        out.push(format!("PARAGRAPH {p}: {t}"));
        if let Some(lines) = by_para.get(p) {
            for (q, line) in lines.iter().enumerate() {
                let lt = if line.text.chars().count() <= 300 { line.text.clone() } else { format!("{}\u{2026}", line.text.chars().take(300).collect::<String>()) };
                out.push(format!("  line {q}: {lt}"));
            }
        }
    }
    out.join("\n")
}

fn as_int(v: Option<&Value>) -> Option<i64> {
    let v = v?;
    if let Some(i) = v.as_i64() {
        return Some(i);
    }
    v.as_str().and_then(|s| s.trim().parse::<i64>().ok())
}

async fn attribute(
    kit: &Kit,
    title: &str,
    paras: &[Para],
    dialogue: &[DialogueLine],
    progress: &Progress,
) -> (HashMap<(usize, usize), String>, BTreeMap<String, CharMeta>) {
    let mut by_para: BTreeMap<usize, Vec<DialogueLine>> = BTreeMap::new();
    for line in dialogue {
        by_para.entry(line.p).or_default().push(line.clone());
    }
    let order: Vec<usize> = by_para.keys().copied().collect();
    let groups: Vec<Vec<usize>> = order.chunks(BATCH).map(|c| c.to_vec()).collect();
    let mut names: HashMap<(usize, usize), String> = HashMap::new();
    let mut meta: BTreeMap<String, CharMeta> = BTreeMap::new();
    for (gi, group) in groups.iter().enumerate() {
        progress.set(&format!("Reading who speaks, part {} of {}", gi + 1, groups.len()), 0.15 + 0.6 * gi as f64 / groups.len().max(1) as f64);
        let mut wanted: Vec<(usize, usize)> = Vec::new();
        for p in group {
            for q in 0..by_para.get(p).map(|v| v.len()).unwrap_or(0) {
                wanted.push((*p, q));
            }
        }
        let ctx = context_block(paras, group[0]);
        let known = known_block(&meta);
        let lines = lines_block_full(paras, group, &by_para);
        let prompt = PROMPT.replace("$title", title).replace("$context", &ctx).replace("$known", &known).replace("$lines", &lines);
        let data = kit.llm_json(json!([{ "role": "user", "content": prompt }]), 3000, 0.2).await.ok();
        if let Some(data) = data {
            if let Some(chars) = data.get("characters").and_then(|c| c.as_array()) {
                for c in chars {
                    let Some(obj) = c.as_object() else { continue };
                    let name = clean_name(obj.get("name").and_then(|v| v.as_str()).unwrap_or(""));
                    if name.is_empty() {
                        continue;
                    }
                    let prev = meta.get(&name).cloned().unwrap_or_default();
                    let gender = obj.get("gender").and_then(|v| v.as_str()).unwrap_or("").trim().to_lowercase();
                    let age = obj.get("age").and_then(|v| v.as_str()).unwrap_or("").trim().to_lowercase();
                    let desc = obj.get("description").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
                    meta.insert(
                        name.clone(),
                        CharMeta {
                            name: name.clone(),
                            gender: if !gender.is_empty() { gender.chars().take(12).collect() } else if !prev.gender.is_empty() { prev.gender } else { "unknown".into() },
                            age: if !age.is_empty() { age.chars().take(12).collect() } else if !prev.age.is_empty() { prev.age } else { "unknown".into() },
                            description: if !desc.is_empty() { desc.chars().take(120).collect() } else { prev.description },
                        },
                    );
                }
            }
            if let Some(ls) = data.get("lines").and_then(|l| l.as_array()) {
                for ln in ls {
                    let Some(obj) = ln.as_object() else { continue };
                    let (Some(p), Some(q)) = (as_int(obj.get("p")), as_int(obj.get("q"))) else { continue };
                    if p < 0 || q < 0 {
                        continue;
                    }
                    let name = clean_name(obj.get("name").and_then(|v| v.as_str()).unwrap_or(""));
                    if !name.is_empty() && wanted.contains(&(p as usize, q as usize)) {
                        names.insert((p as usize, q as usize), name);
                    }
                }
            }
        }
        for (p, q) in wanted {
            if names.contains_key(&(p, q)) {
                continue;
            }
            let line = &by_para[&p][q];
            let tagged = tag_name(&paras[p].text, line.o, line.n);
            if !tagged.is_empty() {
                names.insert((p, q), tagged);
            }
        }
    }
    for name in names.values() {
        meta.entry(name.clone()).or_insert_with(|| CharMeta { name: name.clone(), gender: "unknown".into(), age: "unknown".into(), description: String::new() });
    }
    (names, meta)
}

// ---------------------------------------------------------------- voices

fn lang_ok(v: &Value) -> bool {
    v.get("lang")
        .and_then(|l| l.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str()).any(|s| s.to_lowercase().starts_with("en")))
        .unwrap_or(false)
}

fn pick_voices(characters: &[Character], pool: &[Value], narrator: &str, keep: &HashMap<String, String>) -> Vec<String> {
    let mut used: HashSet<String> = HashSet::new();
    used.insert(narrator.to_string());
    for v in keep.values() {
        if !v.is_empty() {
            used.insert(v.clone());
        }
    }
    let mut out: Vec<String> = Vec::new();
    for c in characters {
        if let Some(held) = keep.get(&c.name) {
            if !held.is_empty() && held != narrator {
                out.push(held.clone());
                continue;
            }
        }
        let want_g = c.gender.to_lowercase();
        let want_a = c.age.to_lowercase();
        let mut best: Option<&Value> = None;
        let mut best_score: Option<f64> = None;
        for v in pool {
            let id = v.get("id").and_then(|x| x.as_str()).unwrap_or("");
            if id.is_empty() || used.contains(id) || !lang_ok(v) {
                continue;
            }
            let tags: HashSet<String> = v
                .get("tags")
                .and_then(|t| t.as_array())
                .map(|a| a.iter().filter_map(|x| x.as_str()).map(|s| s.to_lowercase()).collect())
                .unwrap_or_default();
            let mut score = 0.0_f64;
            if want_g == "male" || want_g == "female" {
                if tags.contains(&want_g) {
                    score += 5.0;
                } else if tags.contains("neutral") {
                    score += 1.0;
                } else {
                    continue;
                }
            }
            if want_a == "young" || want_a == "middle-aged" || want_a == "old" {
                if tags.contains(&want_a) {
                    score += 3.0;
                } else if want_a == "young" && (tags.contains("teen") || tags.contains("child")) {
                    score += 2.0;
                } else if want_a == "old" && (tags.contains("elderly") || tags.contains("aged")) {
                    score += 2.0;
                }
            }
            if tags.contains("character-voice") {
                score -= 3.0;
            }
            if tags.contains("narration") || tags.contains("narrative") || tags.contains("storytelling") {
                score += 2.0;
            }
            if tags.contains("conversational") || tags.contains("warm") || tags.contains("clear") {
                score += 1.0;
            }
            let uses = v.get("uses").and_then(|u| u.as_f64()).unwrap_or(0.0);
            score += (uses / 25000.0).min(2.0);
            if best_score.is_none() || score > best_score.unwrap() {
                best = Some(v);
                best_score = Some(score);
            }
        }
        let chosen = best
            .and_then(|v| v.get("id").and_then(|x| x.as_str()))
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| {
                pool.iter()
                    .find(|v| {
                        let id = v.get("id").and_then(|x| x.as_str()).unwrap_or("");
                        !id.is_empty() && !used.contains(id) && lang_ok(v)
                    })
                    .and_then(|v| v.get("id").and_then(|x| x.as_str()).map(str::to_string))
            });
        match chosen {
            Some(id) => {
                used.insert(id.clone());
                out.push(id);
            }
            None => out.push(String::new()),
        }
    }
    out
}

async fn voice_pool(kit: &Kit) -> Result<Vec<Value>, String> {
    let dir = kit.feature_dir("cast");
    let cache = dir.join("voices-en.json");
    if let Ok(meta) = std::fs::metadata(&cache) {
        if let Some(age) = meta.modified().ok().and_then(|m| m.elapsed().ok()) {
            if age.as_secs_f64() < VOICE_TTL {
                if let Ok(raw) = std::fs::read_to_string(&cache) {
                    if let Ok(data) = serde_json::from_str::<Value>(&raw) {
                        if let Some(arr) = data.as_array() {
                            if !arr.is_empty() {
                                return Ok(arr.clone());
                            }
                        }
                    }
                }
            }
        }
    }
    let mut items: Vec<Value> = Vec::new();
    for page in [1u32, 2u32] {
        let d = kit.voices("", "en", "", false, page, 100).await.map_err(|e| e.message)?;
        let batch = d.get("items").and_then(|i| i.as_array()).cloned().unwrap_or_default();
        let total = d.get("total").and_then(|t| t.as_i64()).unwrap_or(0);
        let empty = batch.is_empty();
        items.extend(batch);
        if empty || items.len() as i64 >= total {
            break;
        }
    }
    let slim: Vec<Value> = items
        .iter()
        .filter(|v| v.get("id").map(|i| !i.is_null()).unwrap_or(false))
        .map(|v| json!({ "id": v.get("id"), "title": v.get("title"), "lang": v.get("lang"), "tags": v.get("tags"), "uses": v.get("uses"), "cover": v.get("cover"), "sample": v.get("sample") }))
        .collect();
    if !slim.is_empty() {
        let tmp = dir.join("voices-en.json.tmp");
        if std::fs::write(&tmp, serde_json::to_string(&slim).unwrap_or_default()).is_ok() {
            let _ = std::fs::rename(&tmp, &cache);
        }
    }
    Ok(slim)
}

// ---------------------------------------------------------------- the document

#[derive(Debug, Clone, Serialize, Deserialize)]
struct LineRef {
    p: usize,
    o: usize,
    #[serde(default)]
    n: usize,
}

fn unknown() -> String {
    "unknown".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Character {
    name: String,
    #[serde(default)]
    description: String,
    #[serde(default = "unknown")]
    gender: String,
    #[serde(default = "unknown")]
    age: String,
    #[serde(default)]
    voice: String,
    #[serde(default)]
    lines: Vec<LineRef>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Cast {
    enabled: bool,
    #[serde(default)]
    voices: Vec<String>,
    #[serde(default)]
    characters: Vec<Character>,
    #[serde(default)]
    lines: i64,
    #[serde(default)]
    kept: usize,
    #[serde(default)]
    chapters: i64,
    #[serde(default)]
    total_chapters: i64,
    #[serde(default)]
    updated: f64,
}

fn cast_of(meta: &Value) -> Option<Cast> {
    meta.get("extra").and_then(|e| e.get("cast")).and_then(|c| serde_json::from_value(c.clone()).ok())
}

fn chapter_range(body: &Body, title: &str, chapters: i64) -> (usize, usize, i64) {
    let chs = &body.chapters;
    if chs.is_empty() {
        return (0, body.paras.len(), 0);
    }
    let mut idx: Vec<usize> = (0..chs.len()).collect();
    if chs.len() > 1 && norm_title(&chs[0].title) == norm_title(title) {
        idx.remove(0);
    }
    let take_n = (chapters.max(1) as usize).min(idx.len());
    let take = &idx[..take_n];
    let first = take[0];
    let last = *take.last().unwrap();
    let p0 = chs[first].para;
    let p1 = if last + 1 < chs.len() { chs[last + 1].para } else { body.paras.len() };
    (p0, p1, take.len() as i64)
}

fn norm_title(s: &str) -> String {
    let mut out = String::new();
    for ch in s.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
        } else {
            out.push(' ');
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn narrator_of(kit: &Kit, meta: &Value) -> String {
    meta.get("voice").and_then(|v| v.as_str()).filter(|v| !v.is_empty()).map(str::to_string).unwrap_or_else(|| kit.default_voice())
}

fn build_cast(
    names: &HashMap<(usize, usize), String>,
    meta_chars: &BTreeMap<String, CharMeta>,
    dialogue: &[DialogueLine],
    narrator: &str,
    pool: &[Value],
    keep: &HashMap<String, String>,
) -> (Cast, HashMap<(usize, usize), i64>) {
    let mut counts: HashMap<String, usize> = HashMap::new();
    for n in names.values() {
        *counts.entry(n.clone()).or_insert(0) += 1;
    }
    let canon = canonical_map(&counts);
    let mut by_para: BTreeMap<usize, Vec<&DialogueLine>> = BTreeMap::new();
    for line in dialogue {
        by_para.entry(line.p).or_default().push(line);
    }
    let mut order: Vec<String> = Vec::new();
    let mut chars: HashMap<String, Character> = HashMap::new();
    for ((p, q), raw) in names {
        let name = canon.get(raw).cloned().unwrap_or_else(|| raw.clone());
        let line = by_para.get(p).and_then(|v| v.get(*q)).unwrap();
        let c = chars.entry(name.clone()).or_insert_with(|| {
            order.push(name.clone());
            Character { name: name.clone(), description: String::new(), gender: "unknown".into(), age: "unknown".into(), voice: String::new(), lines: Vec::new() }
        });
        c.lines.push(LineRef { p: *p, o: line.o, n: line.n });
    }
    for (raw, m) in meta_chars {
        let name = canon.get(raw).cloned().unwrap_or_else(|| raw.clone());
        if let Some(c) = chars.get_mut(&name) {
            for (key, val) in [("description", &m.description), ("gender", &m.gender), ("age", &m.age)] {
                if !val.is_empty() {
                    let slot = match key {
                        "description" => &mut c.description,
                        "gender" => &mut c.gender,
                        _ => &mut c.age,
                    };
                    if slot.is_empty() || slot == "unknown" {
                        *slot = val.clone();
                    }
                }
            }
        }
    }
    let mut ordered: Vec<Character> = order.into_iter().filter_map(|n| chars.get(&n).cloned()).collect();
    ordered.sort_by(|a, b| b.lines.len().cmp(&a.lines.len()).then(a.name.cmp(&b.name)));
    ordered.truncate(MAX_CHARS);
    let voices = pick_voices(&ordered, pool, narrator, keep);
    for (c, v) in ordered.iter_mut().zip(voices.iter()) {
        c.voice = v.clone();
    }
    let mut roles: HashMap<(usize, usize), i64> = HashMap::new();
    for (ci, c) in ordered.iter().enumerate() {
        for line in &c.lines {
            if let Some(q) = by_para.get(&line.p).and_then(|v| v.iter().position(|d| d.o == line.o)) {
                roles.insert((line.p, q), ci as i64 + 1);
            }
        }
    }
    let mut all_voices = vec![narrator.to_string()];
    all_voices.extend(ordered.iter().map(|c| c.voice.clone()));
    let kept = ordered.len();
    (
        Cast { enabled: true, voices: all_voices, characters: ordered, lines: dialogue.len() as i64, kept, chapters: 0, total_chapters: 0, updated: 0.0 },
        roles,
    )
}

fn view(kit: &Kit, doc_id: &str) -> Reply {
    let Some((meta, body)) = kit.doc(doc_id) else { return Reply::err(404, "No such document.") };
    let cast = cast_of(&meta);
    let paras = &body.paras;
    let mut chars_out: Vec<Value> = Vec::new();
    if let Some(c) = &cast {
        for ch in &c.characters {
            let mut v = serde_json::to_value(ch).unwrap_or(json!({}));
            v["count"] = json!(ch.lines.len());
            let says = ch
                .lines
                .first()
                .map(|l| if l.p < paras.len() { char_slice(&paras[l.p].text, l.o, l.o + l.n) } else { String::new() })
                .unwrap_or_default();
            v["says"] = json!(says);
            chars_out.push(v);
        }
    }
    let mut cast_obj = cast.as_ref().and_then(|c| serde_json::to_value(c).ok()).and_then(|v| v.as_object().cloned()).unwrap_or_default();
    cast_obj.insert("characters".into(), json!(chars_out));
    let enabled = cast.as_ref().map(|c| c.enabled).unwrap_or(false);
    let analyzed = cast.as_ref().map(|c| c.chapters).unwrap_or(0);
    let lines = cast.as_ref().map(|c| c.lines).unwrap_or(0);
    let narrator = narrator_of(kit, &meta);
    let title = meta.get("title").and_then(|t| t.as_str()).unwrap_or("").to_string();
    Reply::ok(json!({
        "doc": doc_id,
        "cast": Value::Object(cast_obj),
        "enabled": enabled,
        "narrator": narrator,
        "chapters": { "analyzed": analyzed, "total": body.chapters.len() },
        "lines": lines,
        "title": title,
    }))
}

// ---------------------------------------------------------------- the job

async fn analyze(kit: &Kit, doc_id: &str, chapters: i64) -> Reply {
    if kit.doc(doc_id).is_none() {
        return Reply::err(404, "No such document.");
    }
    if !kit.has_llm() {
        return Reply::err(409, NO_LLM);
    }
    let chapters = chapters.clamp(1, 40);
    let kit2 = kit.clone();
    let doc = doc_id.to_string();
    let job = kit.start_job("cast", Some(doc_id), move |progress| async move {
        let (meta, body) = kit2.doc(&doc).ok_or_else(|| "That document is gone.".to_string())?;
        let title = meta.get("title").and_then(|t| t.as_str()).unwrap_or("").to_string();
        let (p0, p1, count) = chapter_range(&body, &title, chapters);
        progress.set("Finding the spoken lines", 0.04);
        let dialogue = find_dialogue(&body.paras, p0, p1);
        if dialogue.is_empty() {
            return Err("No quoted speech in those chapters.".into());
        }
        let (names, meta_chars) = attribute(&kit2, &title, &body.paras, &dialogue, &progress).await;
        if names.is_empty() {
            return Err("Could not tell who speaks in those chapters.".into());
        }
        progress.set("Choosing a voice for each character", 0.8);
        let pool = voice_pool(&kit2).await.unwrap_or_default();
        let old = cast_of(&meta);
        let keep: HashMap<String, String> = old
            .as_ref()
            .map(|c| c.characters.iter().filter(|c| !c.voice.is_empty()).map(|c| (c.name.clone(), c.voice.clone())).collect())
            .unwrap_or_default();
        let narrator = narrator_of(&kit2, &meta);
        let (mut cast, roles) = build_cast(&names, &meta_chars, &dialogue, &narrator, &pool, &keep);
        cast.chapters = count;
        cast.total_chapters = body.chapters.len() as i64;
        cast.updated = now();
        progress.set("Cutting each line into its own passage", 0.9);
        let mut spans_by_para: HashMap<usize, Vec<(usize, usize)>> = HashMap::new();
        let mut carry = false;
        for p in p0..p1 {
            let para = &body.paras[p];
            if para.skip || para.kind == "h" {
                carry = false;
                continue;
            }
            let (spans, next_carry) = quote_spans(&para.text, carry);
            carry = next_carry;
            spans_by_para.insert(p, spans);
        }
        let new_body = rewrite(&body, p0, p1, &spans_by_para, &roles);
        kit2.update_doc_body(&doc, &new_body).map_err(|e| e)?;
        kit2.set_doc_extra(&doc, {
            let mut m = serde_json::Map::new();
            m.insert("cast".into(), serde_json::to_value(&cast).unwrap_or(json!({})));
            m
        })
        .map_err(|e| e)?;
        progress.set("Ready", 0.99);
        Ok(doc)
    });
    Reply::ok(json!({ "job": job }))
}

// ---------------------------------------------------------------- the editor

fn put_cast(kit: &Kit, doc_id: &str, body: &Value) -> Reply {
    let Some((meta, mut b)) = kit.doc(doc_id) else { return Reply::err(404, "No such document.") };
    let Some(mut cast) = cast_of(&meta) else { return Reply::err(409, "This document has no cast yet. Analyze it first.") };
    let mut changed_body = false;

    let character = body.get("character").and_then(|v| v.as_i64());
    let voice = body.get("voice").and_then(|v| v.as_str()).unwrap_or("");
    if let Some(character) = character {
        if !voice.is_empty() {
            if character < 0 || character as usize >= cast.characters.len() {
                return Reply::err(400, "No such character.");
            }
            if voice.len() != 32 || !voice.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()) {
                return Reply::err(400, "Bad voice id.");
            }
            let idx = character as usize;
            cast.characters[idx].voice = voice.to_string();
            while cast.voices.len() <= idx + 1 {
                cast.voices.push(String::new());
            }
            cast.voices[idx + 1] = voice.to_string();
        }
    }

    if let (Some(line), Some(to)) = (body.get("line").and_then(|l| l.as_object()), body.get("to").and_then(|v| v.as_i64())) {
        if !(-1..cast.characters.len() as i64).contains(&to) {
            return Reply::err(400, "No such character.");
        }
        let p = line.get("p").and_then(|v| v.as_i64()).unwrap_or(-1);
        let o = line.get("o").and_then(|v| v.as_i64()).unwrap_or(-1);
        let n = line.get("n").and_then(|v| v.as_i64()).unwrap_or(0);
        // Resolve the quote's full span (so quotes >420 chars split across multiple segments are all reassigned).
        let span_len = if n > 0 {
            n
        } else {
            cast.characters
                .iter()
                .flat_map(|c| c.lines.iter())
                .find(|ln| ln.p as i64 == p && ln.o as i64 == o && ln.n > 0)
                .map(|ln| ln.n as i64)
                .unwrap_or(0)
        };
        let hit: Vec<usize> = b
            .segments
            .iter()
            .enumerate()
            .filter(|(_, s)| {
                p >= 0
                    && o >= 0
                    && s.para as i64 == p
                    && (s.o as i64 == o || (span_len > 0 && (s.o as i64) >= o && (s.o as i64) < o + span_len))
            })
            .map(|(i, _)| i)
            .collect();
        if hit.is_empty() {
            return Reply::err(404, "No such line.");
        }
        for i in hit {
            b.segments[i].role = if to < 0 { None } else { Some(to + 1) };
        }
        for c in cast.characters.iter_mut() {
            c.lines.retain(|ln| !(ln.p as i64 == p && ln.o as i64 == o));
        }
        if to >= 0 {
            cast.characters[to as usize].lines.push(LineRef { p: p as usize, o: o as usize, n: n.max(0) as usize });
            cast.characters[to as usize].lines.sort_by(|a, b| a.p.cmp(&b.p).then(a.o.cmp(&b.o)));
        }
        if let Err(e) = kit.update_doc_body(doc_id, &b) {
            return Reply::err(500, e);
        }
        changed_body = true;
    }

    let enabled_present = body.get("enabled").and_then(|v| v.as_bool());
    if let Some(enabled) = enabled_present {
        cast.enabled = enabled;
    }
    cast.updated = now();
    if let Err(e) = kit.set_doc_extra(doc_id, {
        let mut m = serde_json::Map::new();
        m.insert("cast".into(), serde_json::to_value(&cast).unwrap_or(json!({})));
        m
    }) {
        return Reply::err(500, e);
    }
    let mut out = match view(kit, doc_id) {
        Reply { status: 200, json } => json,
        other => return other,
    };
    out["changed"] = json!(changed_body || enabled_present.is_some());
    Reply::ok(out)
}

fn toggle(kit: &Kit, doc_id: &str, body: &Value) -> Reply {
    let Some((meta, _)) = kit.doc(doc_id) else { return Reply::err(404, "No such document.") };
    let Some(mut cast) = cast_of(&meta) else { return Reply::err(409, "This document has no cast yet. Analyze it first.") };
    let want = body.get("enabled").and_then(|v| v.as_bool()).unwrap_or(!cast.enabled);
    cast.enabled = want;
    cast.updated = now();
    if let Err(e) = kit.set_doc_extra(doc_id, {
        let mut m = serde_json::Map::new();
        m.insert("cast".into(), serde_json::to_value(&cast).unwrap_or(json!({})));
        m
    }) {
        return Reply::err(500, e);
    }
    view(kit, doc_id)
}

async fn preview(kit: &Kit, doc_id: &str, k: &str) -> Reply {
    let Some((meta, body)) = kit.doc(doc_id) else { return Reply::err(404, "No such document.") };
    let Some(cast) = cast_of(&meta) else { return Reply::err(404, "No such character.") };
    let k: i64 = k.parse().unwrap_or(-1);
    if k < 0 || k as usize >= cast.characters.len() {
        return Reply::err(404, "No such character.");
    }
    let c = &cast.characters[k as usize];
    let Some(line) = c.lines.first() else { return Reply::err(409, "That character has no lines yet.") };
    let Some(i) = body.segments.iter().position(|s| s.para == line.p && s.o == line.o) else {
        return Reply::err(404, "That line is not in the document any more.");
    };
    let entry = match kit.segment_entry(doc_id, i, &c.voice).await {
        Ok(e) => e,
        Err(e) => return Reply::err(502, e),
    };
    if entry.get("status").and_then(|s| s.as_str()) != Some("ready") {
        return Reply::err(502, entry.get("error").and_then(|e| e.as_str()).unwrap_or("That line could not be voiced.").to_string());
    }
    let text: String = if line.p < body.paras.len() { char_slice(&body.paras[line.p].text, line.o, line.o + line.n) } else { String::new() };
    Reply::ok(json!({
        "url": entry.get("url"),
        "duration": entry.get("duration"),
        "voice": entry.get("voice"),
        "name": c.name,
        "text": text.chars().take(200).collect::<String>(),
    }))
}

fn now() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::{AiConfig, AppState};
    use crate::import::{Block, Chapter, Doc, DocKind};
    use crate::plugins::{self, kit::{Kit, Request}};
    use proptest::prelude::*;
    use serde_json::{json, Value};
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, Respond, ResponseTemplate};

    fn kit_plain() -> (tempfile::TempDir, Kit) {
        let dir = tempfile::TempDir::new().unwrap();
        let state = AppState::new(dir.path().to_path_buf()).unwrap().into_shared();
        (dir, Kit::new(state))
    }

    fn kit_ai(base: &str) -> (tempfile::TempDir, Kit) {
        let dir = tempfile::TempDir::new().unwrap();
        let state = AppState::new(dir.path().to_path_buf()).unwrap().into_shared();
        state.secrets.set("ai_api_key", "test-key").unwrap();
        *state.ai.write().unwrap() = AiConfig { base_url: base.to_string(), model: "test-model".to_string() };
        (dir, Kit::new(state))
    }

    async fn call(kit: &Kit, m: &str, p: &str, body: Value, q: &[(&str, &str)]) -> (u16, Value) {
        let parts: Vec<&str> = p.trim_matches('/').split('/').collect();
        let query: HashMap<String, String> = q.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        let req = Request { method: m, parts: parts[1..].to_vec(), query: &query, body: &body, files: vec![] };
        let reply = plugins::route(kit, parts[0], req).await.expect("plugin exists");
        (reply.status, reply.json)
    }

    async fn wait_job(kit: &Kit, id: &str) -> Value {
        for _ in 0..400 {
            if let Ok(Some(row)) = kit.store().job(id) {
                if row.status == "done" || row.status == "error" {
                    return serde_json::to_value(row).unwrap();
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        panic!("job never finished");
    }

    #[derive(Clone)]
    struct Llm { content: String, seen: Arc<Mutex<Vec<String>>> }
    impl Respond for Llm {
        fn respond(&self, req: &wiremock::Request) -> ResponseTemplate {
            if let Ok(body) = req.body_json::<Value>() {
                if let Some(c) = body.get("messages").and_then(|m| m.as_array()).and_then(|a| a.last()).and_then(|m| m.get("content")).and_then(|c| c.as_str()) {
                    self.seen.lock().unwrap().push(c.to_string());
                }
            }
            ResponseTemplate::new(200).set_body_json(json!({ "choices": [{ "message": { "content": self.content } }] }))
        }
    }
    async fn mount_llm(server: &MockServer, content: Value) {
        let resp = Llm { content: content.as_str().map(str::to_string).unwrap_or_else(|| serde_json::to_string(&content).unwrap()), seen: Arc::new(Mutex::new(Vec::new())) };
        Mock::given(method("POST")).and(path("/chat/completions")).respond_with(resp).mount(server).await;
    }

    // ------------------------------------------------------------ quote spans

    fn word() -> impl Strategy<Value = String> {
        let letter = proptest::char::range('A', 'Z').prop_union(proptest::char::range('a', 'z'));
        proptest::collection::vec(letter, 1..=9).prop_map(|cs: Vec<char>| cs.into_iter().collect())
    }
    fn part() -> impl Strategy<Value = String> {
        let words = proptest::collection::vec(word(), 1..=6).prop_map(|w: Vec<String>| w.join(" "));
        (proptest::sample::select(vec!["plain", "curly", "straight"]), words).prop_map(|(k, w)| match k {
            "plain" => w,
            "curly" => format!("\u{201c}{w}\u{201d}"),
            _ => format!("\"{w}\""),
        })
    }
    fn quoted_paragraph() -> impl Strategy<Value = String> {
        (1..=5usize).prop_flat_map(|n| proptest::collection::vec(part(), n)).prop_map(|parts: Vec<String>| parts.join(" "))
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 250, ..Default::default() })]
        #[test]
        fn quote_spans_are_inside_sorted_disjoint_and_cover_every_quote(text in quoted_paragraph()) {
            let (spans, carry) = quote_spans(&text, false);
            prop_assert!(!carry);
            let chars: Vec<char> = text.chars().collect();
            let mut last = 0usize;
            for (s, e) in &spans {
                prop_assert!(*s < *e && *e <= chars.len());
                prop_assert!(*s >= last);
                last = *e;
            }
            let quoted: HashSet<usize> = chars.iter().enumerate().filter(|(_, c)| matches!(**c, '\u{201c}' | '\u{201d}' | '"')).map(|(i, _)| i).collect();
            let mut inside: HashSet<usize> = HashSet::new();
            for (s, e) in &spans {
                for i in *s..*e { inside.insert(i); }
            }
            prop_assert!(quoted.is_subset(&inside), "{}", text);
            for (s, e) in &spans {
                let first = chars[*s];
                let lastc = chars[*e - 1];
                prop_assert!(first == '“' || first == '"');
                prop_assert!(lastc == '”' || lastc == '"');
            }
        }
    }

    #[test]
    fn speech_that_runs_over_paragraphs_stays_one_quote() {
        let text = "He went on, \u{201c}I have never seen such a thing, and";
        let (first, carry) = quote_spans(text, false);
        assert!(carry);
        let qpos = text.chars().position(|c| c == '\u{201c}').unwrap();
        assert_eq!(first, vec![(qpos, text.chars().count())]);
        let tail = "I do not expect to again.\u{201d} Then he left.";
        let (second, carry2) = quote_spans(tail, carry);
        assert!(!carry2);
        let close = tail.chars().position(|c| c == '\u{201d}').unwrap();
        assert_eq!(second, vec![(0, close + 1)]);
    }

    #[test]
    fn a_paragraph_that_starts_inside_a_quote_ends_it() {
        let text = "still speaking, and then stopped.\u{201d}";
        let (spans, carry) = quote_spans(text, true);
        assert!(!carry);
        assert_eq!(spans, vec![(0, text.chars().count())]);
    }

    #[test]
    fn straight_quotes_pair_up_and_narration_between_them_is_left_alone() {
        let text = "She said, \"I will go.\" He said, \"You will not.\"";
        let (spans, _) = quote_spans(text, false);
        let got: Vec<String> = spans.iter().map(|(s, e)| char_slice(text, *s, *e)).collect();
        assert_eq!(got, vec!["\"I will go.\"", "\"You will not.\""]);
    }

    #[test]
    fn an_apostrophe_is_not_a_quote() {
        let (spans, carry) = quote_spans("Elizabeth\u{2019}s nerves were a favourite subject.", false);
        assert!(spans.is_empty());
        assert!(!carry);
    }

    #[test]
    fn find_dialogue_walks_paragraphs_and_skips_headings() {
        let paras = vec![
            Para { kind: "h".into(), text: "Chapter I.".into(), skip: false, role: None },
            Para { kind: "p".into(), text: "Nothing here.".into(), skip: false, role: None },
            Para { kind: "p".into(), text: "\u{201c}One,\u{201d} he said.".into(), skip: false, role: None },
            Para { kind: "p".into(), text: "Skipped \u{201c}quote\u{201d} here.".into(), skip: true, role: None },
        ];
        let lines = find_dialogue(&paras, 0, paras.len());
        assert_eq!(lines.iter().map(|d| (d.p, d.o)).collect::<Vec<_>>(), vec![(2, 0)]);
        assert_eq!(lines[0].text, "\u{201c}One,\u{201d}");
    }

    // ------------------------------------------------------------ the rewrite

    proptest! {
        #![proptest_config(ProptestConfig { cases: 200, ..Default::default() })]
        #[test]
        fn segments_tile_the_paragraph_exactly(text in quoted_paragraph(), limit in 40usize..200) {
            let (spans, _) = quote_spans(&text, false);
            let pieces = plan_segments(&text, &spans, limit);
            let chars: Vec<char> = text.chars().collect();
            prop_assert_eq!(pieces[0].0, 0);
            prop_assert_eq!(pieces.last().unwrap().0 + pieces.last().unwrap().1, chars.len());
            for w in pieces.windows(2) {
                prop_assert_eq!(w[0].0 + w[0].1, w[1].0);
            }
            let joined: String = pieces.iter().map(|(o, n, _)| char_slice(&text, *o, *o + *n)).collect();
            prop_assert_eq!(joined, text);
            prop_assert!(pieces.iter().all(|(_, n, _)| *n > 0));
        }
    }

    fn body_of(paras: Vec<Para>, segments: Vec<Segment>, chapters: Vec<crate::segment::ChapterSpan>) -> Body {
        let chars: usize = segments.iter().map(|s| s.text.chars().count()).sum();
        Body { chapters, paras, segments, chars, minutes: 0.0, doc: None }
    }

    #[test]
    fn rewrite_puts_each_quote_in_its_own_segment_with_a_role() {
        let text = "\u{201c}Go,\u{201d} she said, \u{201c}now.\u{201d}";
        let paras = vec![
            Para { kind: "p".into(), text: text.into(), skip: false, role: None },
            Para { kind: "p".into(), text: "He went.".into(), skip: false, role: None },
            Para { kind: "p".into(), text: "Later, \u{201c}again,\u{201d} she said.".into(), skip: false, role: None },
        ];
        let segs = vec![
            Segment { i: 0, para: 0, o: 0, n: 22, text: String::new(), kind: "p".into(), role: None, cue: String::new() },
            Segment { i: 1, para: 1, o: 0, n: 8, text: String::new(), kind: "p".into(), role: None, cue: String::new() },
            Segment { i: 2, para: 2, o: 0, n: 25, text: String::new(), kind: "p".into(), role: None, cue: String::new() },
        ];
        let chapters = vec![
            crate::segment::ChapterSpan { title: "One".into(), para: 0, seg: 0 },
            crate::segment::ChapterSpan { title: "Two".into(), para: 2, seg: 2 },
        ];
        let body = body_of(paras, segs, chapters);
        let (spans, _) = quote_spans(text, false);
        let mut by: HashMap<usize, Vec<(usize, usize)>> = HashMap::new();
        by.insert(0, spans);
        let mut roles: HashMap<(usize, usize), i64> = HashMap::new();
        roles.insert((0, 0), 1);
        roles.insert((0, 1), 2);
        let out = rewrite(&body, 0, 1, &by, &roles);
        let segs0: Vec<&Segment> = out.segments.iter().filter(|s| s.para == 0).collect();
        let joined: String = segs0.iter().map(|s| s.text.clone()).collect();
        assert_eq!(joined, text);
        assert_eq!(segs0.iter().map(|s| s.role).collect::<Vec<_>>(), vec![Some(1), None, Some(2)]);
        assert!(segs0.iter().all(|s| s.text == char_slice(text, s.o, s.o + s.n)));
        assert_eq!(out.segments.iter().filter(|s| s.para == 2).count(), 1);
        assert_eq!(out.chapters[1].seg, out.segments.iter().position(|s| s.para >= 2).unwrap());
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 150, ..Default::default() })]
        #[test]
        fn body_rewrite_tiles_the_paragraph(text in quoted_paragraph()) {
            let (spans, _) = quote_spans(&text, false);
            let chars: Vec<char> = text.chars().collect();
            let paras = vec![Para { kind: "p".into(), text: text.clone(), skip: false, role: None }];
            let chapters = vec![crate::segment::ChapterSpan { title: "One".into(), para: 0, seg: 0 }];
            let body = body_of(paras, vec![], chapters);
            let mut by: HashMap<usize, Vec<(usize, usize)>> = HashMap::new();
            by.insert(0, spans.clone());
            let mut roles: HashMap<(usize, usize), i64> = HashMap::new();
            for (k, _) in spans.iter().enumerate() { roles.insert((0, k), k as i64 + 1); }
            let out = rewrite(&body, 0, 1, &by, &roles);
            let segs: Vec<&Segment> = out.segments.iter().filter(|s| s.para == 0).collect();
            prop_assert_eq!(segs.first().unwrap().o, 0);
            prop_assert_eq!(segs.last().unwrap().o + segs.last().unwrap().n, chars.len());
            for w in segs.windows(2) { prop_assert_eq!(w[0].o + w[0].n, w[1].o); }
            let joined: String = segs.iter().map(|s| s.text.clone()).collect();
            prop_assert_eq!(joined.as_str(), text.as_str());
            prop_assert!(segs.iter().all(|s| s.text == char_slice(&text, s.o, s.o + s.n)));
        }
    }

    #[test]
    fn a_long_quoted_speech_is_split_without_losing_the_role() {
        let text = format!("\u{201c}{}\u{201d}", vec!["word"; 200].join(" "));
        let n = text.chars().count();
        let pieces = plan_segments(&text, &[(0, n)], 200);
        assert!(pieces.len() > 1);
        assert!(pieces.iter().all(|(_, _, k)| *k == Some(0)));
        let joined: String = pieces.iter().map(|(o, nn, _)| char_slice(&text, *o, *o + *nn)).collect();
        assert_eq!(joined, text);
    }

    // ------------------------------------------------------------ names and voices

    #[test]
    fn explicit_tags_name_the_speaker() {
        let text = "\u{201c}I shall go,\u{201d} said Elizabeth, and left.";
        let n = text.chars().position(|c| c == '\u{201d}').unwrap() + 1;
        assert_eq!(tag_name(text, 0, n), "Elizabeth");
        let text2 = "\u{201c}No,\u{201d} said Mrs. Bennet, \u{201c}never.\u{201d}";
        let n2 = text2.chars().position(|c| c == '\u{201d}').unwrap() + 1;
        assert_eq!(tag_name(text2, 0, n2), "Mrs. Bennet");
        assert_eq!(tag_name("\u{201c}Never,\u{201d} said his lady.", 0, 8), "");
        assert_eq!(tag_name("Mr. Bennet replied at once.", 0, 0), "");
    }

    #[test]
    fn short_names_fold_into_the_full_one() {
        let mut counts = HashMap::new();
        counts.insert("Elizabeth".to_string(), 9);
        counts.insert("Elizabeth Bennet".to_string(), 4);
        counts.insert("Mr. Bennet".to_string(), 3);
        counts.insert("Mrs. Bennet".to_string(), 5);
        let canon = canonical_map(&counts);
        assert_eq!(canon["Elizabeth"], "Elizabeth Bennet");
        assert_eq!(canon["Mr. Bennet"], "Mr. Bennet");
        assert_eq!(canon["Mrs. Bennet"], "Mrs. Bennet");
    }

    fn pool() -> Vec<Value> {
        let id = |c: &str| json!(c.repeat(32));
        vec![
            json!({"id": id("a"), "title": "Sarah", "lang": ["en"], "tags": ["female","young","narration"], "uses": 9000}),
            json!({"id": id("b"), "title": "Adrian", "lang": ["en"], "tags": ["male","middle-aged","narration"], "uses": 8000}),
            json!({"id": id("c"), "title": "Selene", "lang": ["en"], "tags": ["female","middle-aged","narration"], "uses": 7000}),
            json!({"id": id("d"), "title": "Jordan", "lang": ["en"], "tags": ["male","old","narration"], "uses": 6000}),
            json!({"id": id("e"), "title": "Chloe", "lang": ["en"], "tags": ["female","young","conversational"], "uses": 5000}),
            json!({"id": id("f"), "title": "Satoru", "lang": ["ja"], "tags": ["male","young","narration"], "uses": 4000}),
        ]
    }

    #[test]
    fn every_character_gets_a_distinct_voice_that_is_not_the_narrator() {
        let chars = vec![
            Character { name: "Mrs. Bennet".into(), description: String::new(), gender: "female".into(), age: "middle-aged".into(), voice: String::new(), lines: vec![] },
            Character { name: "Mr. Bennet".into(), description: String::new(), gender: "male".into(), age: "middle-aged".into(), voice: String::new(), lines: vec![] },
            Character { name: "Lydia".into(), description: String::new(), gender: "female".into(), age: "young".into(), voice: String::new(), lines: vec![] },
        ];
        let narrator = "a".repeat(32);
        let voices = pick_voices(&chars, &pool(), &narrator, &HashMap::new());
        assert_eq!(voices.iter().collect::<HashSet<_>>().len(), 3);
        assert!(!voices.contains(&narrator));
        assert_eq!(voices[0], "c".repeat(32));
        assert_eq!(voices[1], "b".repeat(32));
        assert_eq!(voices[2], "e".repeat(32));
        assert!(voices.iter().all(|v| *v != "f".repeat(32)));
    }

    #[test]
    fn a_voice_already_chosen_survives_a_second_analysis() {
        let chars = vec![Character { name: "Mrs. Bennet".into(), description: String::new(), gender: "female".into(), age: "middle-aged".into(), voice: String::new(), lines: vec![] }];
        let mut keep = HashMap::new();
        keep.insert("Mrs. Bennet".to_string(), "e".repeat(32));
        assert_eq!(pick_voices(&chars, &pool(), &"a".repeat(32), &keep), vec!["e".repeat(32)]);
    }

    // ------------------------------------------------------------ the whole round trip

    fn book() -> Doc {
        let one = Chapter::new("Chapter I.", vec![
            Block::h("Chapter I."),
            Block::p("It is a truth universally acknowledged, that a single man must be in want of a wife."),
            Block::p("\u{201c}My dear Mr. Bennet,\u{201d} said his lady, \u{201c}have you heard the news?\u{201d}"),
            Block::p("Mr. Bennet replied that he had not."),
            Block::p("\u{201c}But it is,\u{201d} returned she."),
        ]);
        let two = Chapter::new("Chapter II.", vec![
            Block::h("Chapter II."),
            Block::p("\u{201c}What is his name?\u{201d}"),
            Block::p("\u{201c}Bingley.\u{201d}"),
        ]);
        Doc { title: "Test Book".into(), author: String::new(), kind: DocKind::Txt, source: String::new(), cover: None, cover_ext: "jpg".into(), chapters: vec![one, two] }
    }

    fn attribution_for(body: &Body) -> Value {
        let dialogue = find_dialogue(&body.paras, 0, body.paras.len());
        let mut by: BTreeMap<usize, usize> = BTreeMap::new();
        let mut lines: Vec<Value> = Vec::new();
        for d in &dialogue {
            let q = by.entry(d.p).or_insert(0);
            let name = if d.p % 2 == 1 { "Mrs. Bennet" } else { "Mr. Bennet" };
            lines.push(json!({ "p": d.p, "q": *q, "name": name }));
            *q += 1;
        }
        json!({
            "characters": [
                {"name": "Mrs. Bennet", "gender": "female", "age": "middle-aged", "description": "nervous and eager"},
                {"name": "Mr. Bennet", "gender": "male", "age": "middle-aged", "description": "dry and quiet"}
            ],
            "lines": lines
        })
    }

    async fn run_analysis(kit: &Kit, id: &str) {
        let (status, r) = call(kit, "POST", &format!("cast/{id}/analyze"), json!(null), &[("chapters", "2")]).await;
        assert_eq!(status, 200, "{r}");
        let done = wait_job(kit, r["job"].as_str().unwrap()).await;
        assert_eq!(done["status"], "done", "{done}");
    }

    #[tokio::test]
    async fn analyze_play_and_update() {
        let server = MockServer::start().await;
        let (_d, kit) = kit_ai(&server.uri());
        let row = kit.save_new_doc(&book(), None).unwrap();
        let id = row["id"].as_str().unwrap().to_string();
        let body = kit.doc(&id).unwrap().1;
        // a fresh voice pool in the cache, so no Fish call is made
        std::fs::write(kit.feature_dir("cast").join("voices-en.json"), serde_json::to_string(&pool()).unwrap()).unwrap();
        mount_llm(&server, json!(serde_json::to_string(&attribution_for(&body)).unwrap())).await;
        run_analysis(&kit, &id).await;

        let (_, view) = call(&kit, "GET", &format!("cast/{id}"), json!(null), &[]).await;
        let chars = view["cast"]["characters"].as_array().unwrap();
        assert_eq!(view["enabled"], true);
        let mut names: Vec<&str> = chars.iter().map(|c| c["name"].as_str().unwrap()).collect();
        names.sort();
        assert_eq!(names, vec!["Mr. Bennet", "Mrs. Bennet"]);
        assert!(chars.iter().all(|c| c["count"].as_i64().unwrap() > 0));
        let voices = view["cast"]["voices"].as_array().unwrap();
        assert_eq!(voices[0], view["narrator"]);
        let tail: Vec<&Value> = voices[1..].iter().collect();
        let distinct: HashSet<&Value> = tail.iter().copied().collect();
        assert_eq!(distinct.len(), 2);
        assert!(!tail.contains(&&view["narrator"]));
        assert!(view["lines"].as_i64().unwrap() >= 4);

        let body = kit.doc(&id).unwrap().1;
        let roles: HashSet<Option<i64>> = body.segments.iter().map(|s| s.role).collect();
        assert!(roles.contains(&None) && roles.contains(&Some(1)) && roles.contains(&Some(2)));
        for p in 0..body.paras.len() {
            let joined: String = body.segments.iter().filter(|s| s.para == p).map(|s| s.text.clone()).collect();
            assert_eq!(joined, body.paras[p].text, "paragraph {p} must tile");
        }

        let (_, r) = call(&kit, "PUT", &format!("cast/{id}"), json!({"enabled": false}), &[]).await;
        assert_eq!(r["enabled"], false);
        let (_, g) = call(&kit, "GET", &format!("cast/{id}"), json!(null), &[]).await;
        assert_eq!(g["enabled"], false);

        let new_voice = "9".repeat(32);
        let (_, r) = call(&kit, "PUT", &format!("cast/{id}"), json!({"character": 1, "voice": new_voice}), &[]).await;
        assert_eq!(r["cast"]["characters"][1]["voice"], json!(new_voice));
        assert_eq!(r["cast"]["voices"][2], json!(new_voice));

        let line = chars[0]["lines"][0].clone();
        let (_, r) = call(&kit, "PUT", &format!("cast/{id}"), json!({"line": line, "to": 1}), &[]).await;
        let moved = kit.doc(&id).unwrap().1;
        let p = line["p"].as_i64().unwrap();
        let o = line["o"].as_i64().unwrap();
        let seg = moved.segments.iter().find(|s| s.para as i64 == p && s.o as i64 == o).unwrap();
        assert_eq!(seg.role, Some(2));
        assert_eq!(r["cast"]["characters"][1]["count"].as_i64().unwrap(), chars[1]["count"].as_i64().unwrap() + 1);

        let (_, t) = call(&kit, "POST", &format!("cast/{id}/toggle"), json!(null), &[]).await;
        assert_eq!(t["enabled"], true);

        assert_eq!(call(&kit, "GET", &format!("cast/{id}/preview/9"), json!(null), &[]).await.0, 404);
        assert_eq!(call(&kit, "PUT", &format!("cast/{id}"), json!({"character": 0, "voice": "bad"}), &[]).await.0, 400);
    }

    #[tokio::test]
    async fn analyze_says_so_when_there_is_no_speech() {
        let server = MockServer::start().await;
        let (_d, kit) = kit_ai(&server.uri());
        let doc = Doc { title: "Quiet".into(), author: String::new(), kind: DocKind::Txt, source: String::new(), cover: None, cover_ext: "jpg".into(), chapters: vec![Chapter::new("Chapter I.", vec![Block::h("Chapter I."), Block::p("No one speaks here at all.")])] };
        let id = kit.save_new_doc(&doc, None).unwrap()["id"].as_str().unwrap().to_string();
        let (_, r) = call(&kit, "POST", &format!("cast/{id}/analyze"), json!(null), &[]).await;
        let done = wait_job(&kit, r["job"].as_str().unwrap()).await;
        assert_eq!(done["status"], "error");
        assert!(done["detail"].as_str().unwrap().contains("quoted speech"));
    }

    #[tokio::test]
    async fn unknown_document_and_missing_cast_are_reported() {
        let (_d, kit) = kit_plain();
        assert_eq!(call(&kit, "GET", "cast/nope", json!(null), &[]).await.0, 404);
        let row = kit.save_new_doc(&book(), None).unwrap();
        let id = row["id"].as_str().unwrap();
        assert_eq!(call(&kit, "PUT", &format!("cast/{id}"), json!({"enabled": true}), &[]).await.0, 409);
    }

    #[tokio::test]
    async fn analyze_is_409_without_a_model() {
        let (_d, kit) = kit_plain();
        let row = kit.save_new_doc(&book(), None).unwrap();
        let id = row["id"].as_str().unwrap();
        assert_eq!(call(&kit, "POST", &format!("cast/{id}/analyze"), json!(null), &[]).await.0, 409);
    }

    #[test]
    fn rewrite_keeps_monotonic_segment_indices_and_carried_quote_end() {
        let paras = vec![
            Para { text: "\u{201c}I began speaking here without closing.".into(), kind: "p".into(), skip: false, role: None },
            Para { text: "And I finished here.\u{201d} Then he paused.".into(), kind: "p".into(), skip: false, role: None },
            Para { text: "Unanalyzed trailing paragraph stays numbered.".into(), kind: "p".into(), skip: false, role: None },
        ];
        let lines = find_dialogue(&paras, 0, 2);
        assert_eq!(lines.len(), 2);
        assert!(lines[1].text.contains("And I finished here."));
        assert!(!lines[1].text.contains("Then he paused."));

        let body = crate::segment::build(
            &crate::segment::Doc {
                title: "Carry".into(),
                author: String::new(),
                kind: "txt".into(),
                source: String::new(),
                chapters: vec![crate::segment::Chapter {
                    title: "One".into(),
                    blocks: paras.iter().map(|p| crate::segment::Block { kind: "p".into(), text: p.text.clone(), skip: false, role: None, cue: String::new() }).collect(),
                }],
            },
            420,
        );
        let mut spans_by_para: HashMap<usize, Vec<(usize, usize)>> = HashMap::new();
        let mut roles: HashMap<(usize, usize), i64> = HashMap::new();
        for l in &lines {
            let entry = spans_by_para.entry(l.p).or_default();
            let k = entry.len();
            entry.push((l.o, l.n));
            roles.insert((l.p, k), 1);
        }
        let updated = rewrite(&body, 0, 2, &spans_by_para, &roles);
        assert!(updated.segments.len() >= 4);
        for (idx, seg) in updated.segments.iter().enumerate() {
            assert_eq!(seg.i, idx, "segment indices must remain monotonic after role splits");
        }
    }
}
