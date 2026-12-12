//! Ask the book: grounded answers with citations, spoken answers and spoiler-free summaries.
//!
//! Port of `ref-python/features/ask.py`. Every document gets a small BM25 index built lazily on
//! first use and kept in `features/ask/<doc>.json`. A question retrieves the strongest paragraphs
//! plus the ones around the listener's position, and the model answers from those passages alone.
//! Every quote it returns is checked against the paragraph it claims to come from and snapped to
//! the exact words on the page, so a citation can only ever point at real text.
//!
//! Summaries run as background jobs; long scopes are summarised chunk by chunk and folded into one
//! piece, and `sofar` stops at the listener's position so nothing ahead is spoiled.

use super::kit::{BoxFuture, Kit, Plugin, Reply, Request, NO_LLM};
use crate::segment::Body;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};

const INDEX_VERSION: u32 = 2;
const TOP_K: usize = 7;
const NEAR: usize = 4;
const MAX_PASSAGES: usize = 12;
const MAX_PASSAGE: usize = 900;
const MIN_QUOTE: usize = 8;
const MAX_QUOTE: usize = 400;
const NOT_IN_TEXT: &str = "That is not in the text.";

pub fn plugin() -> Plugin {
    Plugin { name: "ask", title: "Ask the book", web: true, css: true, schema: "", handle }
}

fn handle<'a>(kit: &'a Kit, req: Request<'a>) -> BoxFuture<'a, Reply> {
    Box::pin(async move {
        match (req.method, req.parts.as_slice()) {
            ("POST", [doc_id]) => ask(kit, doc_id, req.body).await,
            ("POST", [doc_id, "speak"]) => speak(kit, doc_id, req.body).await,
            ("POST", [doc_id, "summary"]) => summary_start(kit, doc_id, req.body),
            ("GET", [doc_id, "summary"]) => summary_read(kit, doc_id, &req),
            ("GET", [doc_id, "suggest"]) => suggest(kit, doc_id, &req).await,
            _ => Reply::not_found(),
        }
    })
}

// ---------------------------------------------------------------- text and terms

fn is_cjk(c: char) -> bool {
    matches!(
        c as u32,
        0x3040..=0x30FF // Hiragana / Katakana
            | 0x3400..=0x4DBF // CJK Ext A
            | 0x4E00..=0x9FFF // CJK Unified
            | 0xAC00..=0xD7AF // Hangul Syllables
            | 0xF900..=0xFAFF
    )
}

fn stem(w: &str) -> String {
    if !w.is_ascii() {
        return w.to_string();
    }
    let n = w.len();
    if n > 4 && w.ends_with("ies") {
        return format!("{}y", &w[..w.len() - 3]);
    }
    if n > 4 && (w.ends_with("ches") || w.ends_with("shes") || w.ends_with("sses") || w.ends_with("xes")) {
        return w[..w.len() - 2].to_string();
    }
    if n > 3 && w.ends_with('s') && !(w.ends_with("ss") || w.ends_with("us") || w.ends_with("is")) {
        return w[..w.len() - 1].to_string();
    }
    w.to_string()
}

fn tokenize(text: &str) -> Vec<String> {
    let lower = text.to_lowercase();
    let mut out: Vec<String> = Vec::new();
    let mut word = String::new();
    let mut cjk_run: Vec<char> = Vec::new();
    let flush_word = |w: &mut String, out: &mut Vec<String>| {
        if !w.is_empty() {
            out.push(stem(w));
            w.clear();
        }
    };
    let flush_cjk = |run: &mut Vec<char>, out: &mut Vec<String>| {
        if run.is_empty() {
            return;
        }
        if run.len() == 1 {
            out.push(run[0].to_string());
        } else {
            for pair in run.windows(2) {
                let mut s = String::with_capacity(8);
                s.push(pair[0]);
                s.push(pair[1]);
                out.push(s);
            }
        }
        run.clear();
    };
    for ch in lower.chars() {
        if is_cjk(ch) {
            flush_word(&mut word, &mut out);
            cjk_run.push(ch);
        } else if ch.is_alphanumeric() {
            flush_cjk(&mut cjk_run, &mut out);
            word.push(ch);
        } else {
            flush_word(&mut word, &mut out);
            flush_cjk(&mut cjk_run, &mut out);
        }
    }
    flush_word(&mut word, &mut out);
    flush_cjk(&mut cjk_run, &mut out);
    out
}

fn stop_words() -> &'static HashSet<&'static str> {
    static SET: OnceLock<HashSet<&'static str>> = OnceLock::new();
    SET.get_or_init(|| {
        [
            "a", "about", "above", "after", "again", "against", "all", "am", "an", "and", "any", "are", "as", "at",
            "be", "because", "been", "before", "being", "below", "between", "both", "but", "by", "can", "could", "did",
            "do", "does", "doing", "down", "during", "each", "few", "for", "from", "further", "had", "has", "have",
            "having", "he", "her", "here", "hers", "herself", "him", "himself", "his", "how", "i", "if", "in", "into",
            "is", "it", "its", "itself", "just", "me", "more", "most", "my", "myself", "no", "nor", "not", "now", "of",
            "off", "on", "once", "only", "or", "other", "our", "ours", "ourselves", "out", "over", "own", "same", "she",
            "should", "so", "some", "such", "than", "that", "the", "their", "theirs", "them", "themselves", "then",
            "there", "these", "they", "this", "those", "through", "to", "too", "under", "until", "up", "very", "was",
            "we", "were", "what", "when", "where", "which", "while", "who", "whom", "why", "will", "with", "would",
            "you", "your", "yours", "yourself", "yourselves", "tell", "say", "says", "said", "book", "text",
        ]
        .into_iter()
        .collect()
    })
}

fn terms_for(question: &str) -> Vec<String> {
    let stop = stop_words();
    tokenize(question).into_iter().filter(|t| t.chars().count() > 1 && !stop.contains(t.as_str())).collect()
}

fn squash(text: &str) -> (Vec<char>, Vec<usize>) {
    let mut out: Vec<char> = Vec::new();
    let mut idx: Vec<usize> = Vec::new();
    let mut space = true;
    for (i, ch) in text.chars().enumerate() {
        if ch.is_whitespace() {
            if space {
                continue;
            }
            out.push(' ');
            idx.push(i);
            space = true;
        } else {
            out.push(ch);
            idx.push(i);
            space = false;
        }
    }
    while out.last() == Some(&' ') {
        out.pop();
        idx.pop();
    }
    (out, idx)
}

fn find_sub(hay: &[char], needle: &[char]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    if needle.len() > hay.len() {
        return None;
    }
    hay.windows(needle.len()).position(|w| w == needle)
}

/// The exact slice of `text` that `quote` stands for, or `None` if it is not in there.
fn verify_quote(quote: &str, text: &str) -> Option<String> {
    let q = quote.trim().trim_matches('\u{2026}').trim();
    if q.chars().count() < MIN_QUOTE || text.is_empty() {
        return None;
    }
    let found: String = if let Some(_pos) = text.find(q) {
        q.to_string()
    } else {
        let (flat_text, idx) = squash(text);
        let (flat_q, _) = squash(q);
        if flat_q.len() < MIN_QUOTE {
            return None;
        }
        let k = find_sub(&flat_text, &flat_q)?;
        let start = idx[k];
        let end = idx[k + flat_q.len() - 1];
        let chars: Vec<char> = text.chars().collect();
        chars[start..=end].iter().collect()
    };
    let fchars: Vec<char> = found.chars().collect();
    let found = if fchars.len() > MAX_QUOTE {
        let mut cut: String = fchars[..MAX_QUOTE].iter().collect();
        if let Some(p) = cut.rfind(' ') {
            cut.truncate(p);
        }
        cut.trim_end().to_string()
    } else {
        found
    };
    if found.is_empty() {
        None
    } else {
        Some(found)
    }
}

// ---------------------------------------------------------------- the index

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Index {
    v: u32,
    sig: String,
    n: usize,
    avgdl: f64,
    map: Vec<usize>,
    len: Vec<usize>,
    df: HashMap<String, u32>,
    post: HashMap<String, Vec<(usize, u32)>>,
    built: f64,
}

fn sig(body: &Body) -> String {
    format!("{}:{}:{}", body.paras.len(), body.chars, body.segments.len())
}

fn build_index(body: &Body) -> Index {
    let mut texts: Vec<&str> = Vec::new();
    let mut mapping: Vec<usize> = Vec::new();
    for (p, para) in body.paras.iter().enumerate() {
        if para.skip {
            continue;
        }
        if para.text.trim().is_empty() {
            continue;
        }
        mapping.push(p);
        texts.push(&para.text);
    }
    let mut post: HashMap<String, Vec<(usize, u32)>> = HashMap::new();
    let mut df: HashMap<String, u32> = HashMap::new();
    let mut lens: Vec<usize> = Vec::new();
    for (i, text) in texts.iter().enumerate() {
        let toks = tokenize(text);
        lens.push(toks.len());
        let mut counts: HashMap<&str, u32> = HashMap::new();
        for t in &toks {
            *counts.entry(t.as_str()).or_insert(0) += 1;
        }
        for (term, count) in counts {
            post.entry(term.to_string()).or_default().push((i, count));
            *df.entry(term.to_string()).or_insert(0) += 1;
        }
    }
    let n = texts.len();
    let avgdl = if n > 0 { lens.iter().sum::<usize>() as f64 / n as f64 } else { 0.0 };
    Index { v: INDEX_VERSION, sig: sig(body), n, avgdl, map: mapping, len: lens, df, post, built: now() }
}

fn index_path(kit: &Kit, doc_id: &str) -> std::path::PathBuf {
    kit.feature_dir("ask").join(format!("{doc_id}.json"))
}

fn get_index(kit: &Kit, doc_id: &str, body: &Body) -> Index {
    let s = sig(body);
    let path = index_path(kit, doc_id);
    if let Ok(raw) = std::fs::read_to_string(&path) {
        if let Ok(data) = serde_json::from_str::<Index>(&raw) {
            if data.v == INDEX_VERSION && data.sig == s {
                return data;
            }
        }
    }
    let data = build_index(body);
    if let Ok(raw) = serde_json::to_string(&data) {
        let tmp = path.with_extension("tmp");
        if std::fs::write(&tmp, raw).is_ok() {
            let _ = std::fs::rename(&tmp, &path);
        }
    }
    data
}

fn score(index: &Index, question: &str) -> Vec<(usize, f64)> {
    let terms = terms_for(question);
    if terms.is_empty() || index.n == 0 {
        return Vec::new();
    }
    let n = index.n as f64;
    let avgdl = if index.avgdl == 0.0 { 1.0 } else { index.avgdl };
    let (k1, b) = (1.2_f64, 0.75_f64);
    let mut scores: HashMap<usize, f64> = HashMap::new();
    let unique: HashSet<&String> = terms.iter().collect();
    for term in unique {
        let Some(post) = index.post.get(term) else { continue };
        let df = *index.df.get(term).unwrap_or(&0) as f64;
        let idf = (1.0 + (n - df + 0.5) / (df + 0.5)).ln();
        for (i, tf) in post {
            let dl = index.len[*i] as f64;
            let tf = *tf as f64;
            *scores.entry(*i).or_insert(0.0) += idf * tf * (k1 + 1.0) / (tf + k1 * (1.0 - b + b * dl / avgdl));
        }
    }
    let mut ranked: Vec<(usize, f64)> = scores.into_iter().collect();
    ranked.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal).then(a.0.cmp(&b.0)));
    ranked
}

fn para_at_seg(body: &Body, seg: Option<i64>) -> Option<usize> {
    let segs = &body.segments;
    let s = seg?;
    if segs.is_empty() {
        return None;
    }
    let i = s.max(0) as usize;
    let i = i.min(segs.len() - 1);
    Some(segs[i].para)
}

fn seg_for_para(body: &Body, para: usize) -> usize {
    for (i, s) in body.segments.iter().enumerate() {
        if s.para == para {
            return i;
        }
    }
    for (i, s) in body.segments.iter().enumerate() {
        if s.para > para {
            return i;
        }
    }
    body.segments.len().saturating_sub(1)
}

#[derive(Debug, Clone)]
struct Passage {
    para: usize,
    text: String,
}

fn passage_text(text: &str) -> String {
    if text.chars().count() > MAX_PASSAGE {
        let cut: String = text.chars().take(MAX_PASSAGE).collect();
        let base = cut.rsplit_once(' ').map(|(a, _)| a).unwrap_or(cut.as_str());
        format!("{base}\u{2026}")
    } else {
        text.to_string()
    }
}

fn passages_for(index: &Index, body: &Body, question: &str, pos_seg: Option<i64>) -> Vec<Passage> {
    let ranked = score(index, question);
    let mut picked: Vec<usize> = ranked.iter().take(TOP_K).map(|(i, _)| *i).collect();
    if let Some(here) = para_at_seg(body, pos_seg) {
        for (i, para) in index.map.iter().enumerate() {
            if picked.len() >= MAX_PASSAGES {
                break;
            }
            if here.saturating_sub(1) <= *para && *para <= here + NEAR && !picked.contains(&i) {
                picked.push(i);
            }
        }
    }
    let mut out = Vec::new();
    for i in picked.into_iter().take(MAX_PASSAGES) {
        let para = index.map[i];
        let text = passage_text(&body.paras[para].text);
        out.push(Passage { para, text });
    }
    out
}

fn chapter_title(body: &Body, para: usize) -> String {
    let mut title = String::new();
    for ch in &body.chapters {
        if ch.para <= para {
            title = ch.title.clone();
        } else {
            break;
        }
    }
    title
}

// ---------------------------------------------------------------- answers

fn history_block(history: Option<&Value>) -> String {
    let mut lines: Vec<String> = Vec::new();
    let turns: Vec<&Value> = history.and_then(|h| h.as_array()).map(|a| a.iter().collect()).unwrap_or_default();
    let start = turns.len().saturating_sub(6);
    for turn in &turns[start..] {
        let role = if turn.get("role").and_then(|r| r.as_str()) == Some("user") { "Reader" } else { "You" };
        let content = turn.get("content").and_then(|c| c.as_str()).unwrap_or("");
        let text: String = content.split_whitespace().collect::<Vec<_>>().join(" ");
        if !text.is_empty() {
            lines.push(format!("{role}: {}", text.chars().take(400).collect::<String>()));
        }
    }
    if lines.is_empty() {
        String::new()
    } else {
        format!("EARLIER IN THIS CONVERSATION\n{}\n\n", lines.join("\n"))
    }
}

const ASK_SYS: &str = "You answer questions about one book using only the passages you are given. \
Never add facts, names or events that are not in the passages. \
If the passages do not answer the question, set found to false and say plainly that it is not in the text. \
Copy each quote word for word from a single passage, under 25 words, without ellipses. \
Answer in at most four sentences of plain prose, no lists, no headings.";

fn ask_messages(meta: &Value, body: &Body, question: &str, psg: &[Passage], history: Option<&Value>) -> Value {
    let mut blocks: Vec<String> = Vec::new();
    for (n, p) in psg.iter().enumerate() {
        let ch = chapter_title(body, p.para);
        let head = if ch.is_empty() { format!("[{}]", n + 1) } else { format!("[{}] chapter: {ch}", n + 1) };
        blocks.push(format!("{head}\n{}", p.text));
    }
    let title = meta.get("title").and_then(|t| t.as_str()).unwrap_or("");
    let author = meta.get("author").and_then(|a| a.as_str()).unwrap_or("");
    let mut user = format!("BOOK: {title}");
    if !author.is_empty() {
        user.push_str(&format!(" by {author}"));
    }
    user.push_str("\n\n");
    user.push_str(&history_block(history));
    user.push_str("PASSAGES\n");
    user.push_str(&blocks.join("\n\n"));
    user.push_str(&format!(
        "\n\nQUESTION: {}\n\nReply with one JSON object: {{\"found\": true or false, \"answer\": \"your answer\", \
\"quotes\": [{{\"passage\": 1, \"quote\": \"exact words from that passage\"}}]}}. \
Use two or three quotes. Empty quotes when found is false.",
        question.trim().chars().take(600).collect::<String>()
    ));
    json!([{ "role": "system", "content": ASK_SYS }, { "role": "user", "content": user }])
}

fn as_int(v: Option<&Value>) -> Option<i64> {
    let v = v?;
    if let Some(i) = v.as_i64() {
        return Some(i);
    }
    v.as_str().and_then(|s| s.trim().parse::<i64>().ok())
}

#[derive(Debug, Clone)]
struct Citation {
    para: usize,
    seg: usize,
    quote: String,
}

fn citations(body: &Body, psg: &[Passage], quotes: Option<&Value>) -> Vec<Citation> {
    let mut out: Vec<Citation> = Vec::new();
    let mut seen: HashSet<(usize, String)> = HashSet::new();
    let Some(arr) = quotes.and_then(|q| q.as_array()) else { return out };
    for q in arr.iter().take(6) {
        let Some(obj) = q.as_object() else { continue };
        let Some(n) = as_int(obj.get("passage")) else { continue };
        if n < 1 || n as usize > psg.len() {
            continue;
        }
        let para = psg[n as usize - 1].para;
        let raw = obj.get("quote").and_then(|v| v.as_str()).unwrap_or("");
        let Some(quote) = verify_quote(raw, &body.paras[para].text) else { continue };
        if !seen.insert((para, quote.clone())) {
            continue;
        }
        out.push(Citation { para, seg: seg_for_para(body, para), quote });
    }
    out
}

fn goto_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)\b(take me to|go to|goto|jump to|where (?:is|are|does|did|do)|show me (?:the )?part|find (?:the )?(?:part|place|scene)|which chapter)\b",
        )
        .unwrap()
    })
}

fn not_in_text() -> Reply {
    Reply::ok(json!({ "answer": NOT_IN_TEXT, "citations": [], "goto": null, "not_in_text": true }))
}

async fn ask(kit: &Kit, doc_id: &str, body: &Value) -> Reply {
    let Some((meta, b)) = kit.doc(doc_id) else { return Reply::err(404, "No such document.") };
    let question = body.get("question").and_then(|q| q.as_str()).unwrap_or("").trim().to_string();
    if question.chars().count() < 2 {
        return Reply::err(400, "Ask a question about the book.");
    }
    if !kit.has_llm() {
        return Reply::err(409, NO_LLM);
    }
    let pos_seg = body.get("position_seg").and_then(|v| v.as_i64());
    let history = body.get("history");
    let index = get_index(kit, doc_id, &b);
    let psg = passages_for(&index, &b, &question, pos_seg);
    if psg.is_empty() {
        return not_in_text();
    }
    let messages = ask_messages(&meta, &b, &question, &psg, history);
    let data = match kit.llm_json(messages, 800, 0.2).await {
        Ok(v) => v,
        Err(e) => return Reply::err(502, format!("The book assistant could not answer ({}).", e.0)),
    };
    let cites = citations(&b, &psg, data.get("quotes"));
    let answer: String = data
        .get("answer")
        .and_then(|a| a.as_str())
        .unwrap_or("")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let found = data.get("found").and_then(|f| f.as_bool()).unwrap_or(false) && !cites.is_empty() && !answer.is_empty();
    if !found {
        return not_in_text();
    }
    let mut goto = Value::Null;
    if goto_re().is_match(&question) {
        let para = cites.first().map(|c| c.para).unwrap_or(psg[0].para);
        goto = json!({ "seg": seg_for_para(&b, para), "para": para });
    }
    let cites_json: Vec<Value> = cites.iter().map(|c| json!({ "para": c.para, "seg": c.seg, "quote": c.quote })).collect();
    Reply::ok(json!({ "answer": answer, "citations": cites_json, "goto": goto, "not_in_text": false }))
}

// ---------------------------------------------------------------- spoken answers

fn speak_name(voice: &str, text: &str) -> String {
    use sha2::{Digest, Sha256};
    let head: String = text.chars().take(1500).collect();
    let mut h = Sha256::new();
    h.update(format!("ask|{voice}|{head}").as_bytes());
    let digest = h.finalize();
    format!("{}.mp3", &hex::encode(digest)[..24])
}

fn valid_voice(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

async fn speak(kit: &Kit, doc_id: &str, body: &Value) -> Reply {
    let Some((meta, _)) = kit.doc(doc_id) else { return Reply::err(404, "No such document.") };
    let text: String = body
        .get("text")
        .and_then(|t| t.as_str())
        .unwrap_or("")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if text.is_empty() {
        return Reply::err(400, "There is nothing to read out.");
    }
    let req_voice = body.get("voice").and_then(|v| v.as_str()).map(str::trim).filter(|v| !v.is_empty());
    if let Some(v) = req_voice {
        if !valid_voice(v) {
            return Reply::err(400, "Bad voice id.");
        }
    }
    let voice = req_voice
        .map(str::to_string)
        .or_else(|| meta.get("voice").and_then(|v| v.as_str()).filter(|v| !v.is_empty()).map(str::to_string))
        .unwrap_or_else(|| kit.default_voice());
    let name = speak_name(&voice, &text);
    let path = kit.feature_dir("ask").join(&name);
    let mut duration = 0.0_f64;
    let mut cached = true;
    if !path.exists() {
        cached = false;
        let clip: String = text.chars().take(1500).collect();
        match kit.synthesize(&clip, &voice, &Default::default()).await {
            Ok((audio, dur)) => {
                let tmp = kit.feature_dir("ask").join(format!("{name}.{}.part", std::process::id()));
                if std::fs::write(&tmp, audio).and_then(|_| std::fs::rename(&tmp, &path)).is_err() {
                    let _ = std::fs::remove_file(&tmp);
                    return Reply::err(500, "The spoken answer could not be saved.");
                }
                duration = dur;
            }
            Err(e) => return Reply::err(502, format!("The voice could not read that ({}).", e.message)),
        }
    }
    Reply::ok(json!({
        "url": kit.file_url("ask", &name),
        "duration": (duration * 100.0).round() / 100.0,
        "cached": cached,
    }))
}

// ---------------------------------------------------------------- summaries

static CACHE_LOCK: Mutex<()> = Mutex::new(());

fn sum_path(kit: &Kit, doc_id: &str) -> std::path::PathBuf {
    kit.feature_dir("ask").join(format!("{doc_id}.summaries.json"))
}

fn sum_load(kit: &Kit, doc_id: &str) -> serde_json::Map<String, Value> {
    std::fs::read_to_string(sum_path(kit, doc_id))
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

fn sum_put(kit: &Kit, doc_id: &str, key: &str, summary: &str, scope: &str) {
    let _guard = CACHE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut data = sum_load(kit, doc_id);
    data.insert(key.to_string(), json!({ "summary": summary, "scope": scope, "at": now() }));
    let path = sum_path(kit, doc_id);
    let tmp = path.with_extension("tmp");
    if std::fs::write(&tmp, serde_json::to_string(&Value::Object(data)).unwrap_or_default()).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

fn scope_paras(body: &Body, scope: &str, chapter: Option<i64>, position_seg: Option<i64>, title: &str) -> (Vec<usize>, String) {
    let paras = &body.paras;
    let fallback = [crate::segment::ChapterSpan { title: String::new(), para: 0, seg: 0 }];
    let chapters: &[crate::segment::ChapterSpan] = if body.chapters.is_empty() { &fallback } else { &body.chapters };
    let (lo, hi, label) = if scope == "book" {
        (0usize, paras.len(), "the whole book".to_string())
    } else if scope == "sofar" {
        let here = para_at_seg(body, position_seg).unwrap_or_else(|| paras.len().saturating_sub(1));
        (0usize, (here + 1).min(paras.len()), "the story so far".to_string())
    } else {
        let c = chapter.filter(|c| *c >= 0 && (*c as usize) < chapters.len()).unwrap_or(0) as usize;
        let lo = chapters[c].para;
        let hi = if c + 1 < chapters.len() { chapters[c + 1].para } else { paras.len() };
        let mut label = if chapters[c].title.trim().is_empty() { format!("chapter {}", c + 1) } else { chapters[c].title.clone() };
        if !title.trim().is_empty() && label.trim().to_lowercase() == title.trim().to_lowercase() {
            label = "The opening".to_string();
        }
        (lo, hi.min(paras.len()), label)
    };
    let mut out = Vec::new();
    for p in lo..hi {
        if !paras[p].skip && !paras[p].text.trim().is_empty() {
            out.push(p);
        }
    }
    (out, label)
}

fn chunks(texts: &[String], size: usize) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut buf: Vec<String> = Vec::new();
    let mut n = 0usize;
    for t in texts {
        if !buf.is_empty() && n + t.chars().count() > size {
            out.push(buf.join("\n\n"));
            buf.clear();
            n = 0;
        }
        buf.push(t.clone());
        n += t.chars().count() + 2;
    }
    if !buf.is_empty() {
        out.push(buf.join("\n\n"));
    }
    out
}

async fn summarize(kit: &Kit, title: &str, texts: &[String], scope: &str, progress: &super::kit::Progress) -> Result<String, String> {
    let total: usize = texts.iter().map(|t| t.chars().count()).sum();
    let size = 6000usize.max(total / 20);
    let cs = chunks(texts, size);
    if cs.is_empty() {
        return Err("There is no text to summarise yet.".into());
    }
    if cs.len() == 1 {
        progress.set("Reading it", 0.35);
        let prompt = format!(
            "Summarise this part of \"{title}\" for a listener in about 130 words. \
Use only what is on the page, keep the order of events, no headings, no lists. \
Write it in your own words instead of copying sentences.\n\n{}",
            cs[0]
        );
        return Ok(kit.llm(json!(prompt), false, 500, 0.3).await.map_err(|e| e.0)?.trim().to_string());
    }
    let mut parts: Vec<String> = Vec::new();
    for (i, chunk) in cs.iter().enumerate() {
        progress.set(&format!("Reading part {} of {}", i + 1, cs.len()), 0.1 + 0.7 * i as f64 / cs.len() as f64);
        let prompt = format!(
            "Summarise this part of \"{title}\" in two or three sentences of your own words. \
Only what is on the page, no copying.\n\n{chunk}"
        );
        parts.push(kit.llm(json!(prompt), false, 260, 0.3).await.map_err(|e| e.0)?.trim().to_string());
    }
    progress.set("Folding it together", 0.85);
    let note = if scope == "sofar" { " The listener has read only this far, so never hint at anything later." } else { "" };
    let joined: Vec<String> = parts.iter().enumerate().map(|(i, p)| format!("Part {}: {p}", i + 1)).collect();
    let prompt = format!(
        "These are summaries of consecutive parts of \"{title}\". Write one continuous summary of about 140 \
words for a listener, in order, plain prose in your own words, no headings and no lists.{note}\n\n{}",
        joined.join("\n\n")
    );
    Ok(kit.llm(json!(prompt), false, 600, 0.3).await.map_err(|e| e.0)?.trim().to_string())
}

fn scope_key(scope: &str, chapter: Option<i64>, last: Option<usize>) -> String {
    let ch = if scope == "chapter" { chapter.map(|c| c.to_string()).unwrap_or_default() } else { String::new() };
    let last = if scope == "sofar" { last.map(|l| l.to_string()).unwrap_or_default() } else { String::new() };
    format!("{scope}|{ch}|{last}|")
}

fn summary_start(kit: &Kit, doc_id: &str, body: &Value) -> Reply {
    let Some((meta, b)) = kit.doc(doc_id) else { return Reply::err(404, "No such document.") };
    let scope = match body.get("scope").and_then(|s| s.as_str()) {
        Some(s) if ["chapter", "book", "sofar"].contains(&s) => s.to_string(),
        _ => "chapter".to_string(),
    };
    let chapter = body.get("chapter").and_then(|c| c.as_i64());
    let position_seg = body.get("position_seg").and_then(|v| v.as_i64());
    let title = meta.get("title").and_then(|t| t.as_str()).unwrap_or("").to_string();
    let (paras, label) = scope_paras(&b, &scope, chapter, position_seg, &title);
    if paras.len() < 2 {
        return Reply::err(400, "There is nothing to summarise yet.");
    }
    if !kit.has_llm() {
        return Reply::err(409, NO_LLM);
    }
    let key = format!("{}{}", scope_key(&scope, chapter, paras.last().copied()), paras.len());
    if let Some(cached) = sum_load(kit, doc_id).get(&key) {
        if let Some(summary) = cached.get("summary").and_then(|s| s.as_str()).filter(|s| !s.is_empty()) {
            return Reply::ok(json!({ "summary": summary, "scope": scope, "label": label, "cached": true }));
        }
    }
    let texts: Vec<String> = paras.iter().map(|p| b.paras[*p].text.clone()).collect();
    let kit2 = kit.clone();
    let doc = doc_id.to_string();
    let title2 = title.clone();
    let scope2 = scope.clone();
    let key2 = key.clone();
    let job = kit.start_job("ask", Some(doc_id), move |progress| async move {
        let text = summarize(&kit2, &title2, &texts, &scope2, &progress).await?;
        if text.trim().is_empty() {
            return Err("The model returned an empty summary.".into());
        }
        sum_put(&kit2, &doc, &key2, &text, &scope2);
        Ok(text)
    });
    Reply::ok(json!({ "job": job, "scope": scope, "label": label, "cached": false }))
}

fn summary_read(kit: &Kit, doc_id: &str, req: &Request<'_>) -> Reply {
    let Some((meta, b)) = kit.doc(doc_id) else { return Reply::err(404, "No such document.") };
    let scope = match req.q("scope") {
        s if ["chapter", "book", "sofar"].contains(&s.as_str()) => s,
        _ => "chapter".to_string(),
    };
    let chapter = req.query.get("chapter").and_then(|v| v.parse::<i64>().ok());
    let position_seg = req.query.get("position_seg").and_then(|v| v.parse::<i64>().ok());
    let title = meta.get("title").and_then(|t| t.as_str()).unwrap_or("").to_string();
    let (paras, label) = scope_paras(&b, &scope, chapter, position_seg, &title);
    let key = format!("{}{}", scope_key(&scope, chapter, paras.last().copied()), paras.len());
    if let Some(cached) = sum_load(kit, doc_id).get(&key) {
        if let Some(summary) = cached.get("summary").and_then(|s| s.as_str()) {
            return Reply::ok(json!({ "summary": summary, "scope": scope, "label": label, "cached": true }));
        }
    }
    Reply::ok(json!({ "summary": "", "scope": scope, "label": label, "cached": false }))
}

// ---------------------------------------------------------------- suggested questions

fn sug_path(kit: &Kit, doc_id: &str) -> std::path::PathBuf {
    kit.feature_dir("ask").join(format!("{doc_id}.suggest.json"))
}

const DEFAULT_QUESTIONS: [&str; 4] = [
    "What is happening in this chapter?",
    "Who is in this scene?",
    "What does this part mean?",
    "What happened just before this?",
];

fn defaults_reply() -> Reply {
    Reply::ok(json!({ "questions": DEFAULT_QUESTIONS, "cached": false }))
}

async fn suggest(kit: &Kit, doc_id: &str, req: &Request<'_>) -> Reply {
    let Some((meta, b)) = kit.doc(doc_id) else { return Reply::err(404, "No such document.") };
    let chapters = if b.chapters.is_empty() {
        vec![crate::segment::ChapterSpan { title: String::new(), para: 0, seg: 0 }]
    } else {
        b.chapters.clone()
    };
    let chapter = req.query.get("chapter").and_then(|v| v.parse::<i64>().ok());
    let c = chapter.filter(|c| *c >= 0 && (*c as usize) < chapters.len()).unwrap_or(0) as usize;
    let cache: serde_json::Map<String, Value> = std::fs::read_to_string(sug_path(kit, doc_id))
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    if let Some(hit) = cache.get(&c.to_string()) {
        if hit.as_array().map(|a| !a.is_empty()).unwrap_or(false) {
            return Reply::ok(json!({ "questions": hit, "cached": true }));
        }
    }
    if !kit.has_llm() {
        return Reply::err(409, NO_LLM);
    }
    let lo = chapters[c].para;
    let hi = if c + 1 < chapters.len() { chapters[c + 1].para } else { b.paras.len() };
    let mut text: String = (lo..hi.min(b.paras.len()))
        .filter(|p| !b.paras[*p].skip)
        .map(|p| b.paras[p].text.clone())
        .collect::<Vec<_>>()
        .join("\n\n");
    text = text.chars().take(3500).collect();
    if text.chars().count() < 200 {
        return defaults_reply();
    }
    let title = meta.get("title").and_then(|t| t.as_str()).unwrap_or("");
    let prompt = format!(
        "From this part of \"{title}\", write four short questions a curious reader might ask about it. \
They must be answerable from the text, under 80 characters each, no numbering.\n\n\
Reply as JSON: {{\"questions\": [\"...\", \"...\"]}}\n\n{text}"
    );
    let qs: Vec<String> = match kit.llm_json(json!(prompt), 300, 0.5).await {
        Ok(data) => data
            .get("questions")
            .and_then(|q| q.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|q| q.as_str())
                    .map(|q| q.trim().to_string())
                    .filter(|q| !q.is_empty())
                    .map(|q| if q.ends_with('?') { q } else { format!("{q}?") })
                    .take(4)
                    .collect()
            })
            .unwrap_or_default(),
        Err(_) => Vec::new(),
    };
    if qs.len() < 2 {
        return defaults_reply();
    }
    {
        let _guard = CACHE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let path = sug_path(kit, doc_id);
        let mut latest: serde_json::Map<String, Value> = std::fs::read_to_string(&path)
            .ok()
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();
        latest.insert(c.to_string(), json!(qs));
        let tmp = path.with_extension("tmp");
        if std::fs::write(&tmp, serde_json::to_string(&Value::Object(latest)).unwrap_or_default()).is_ok() {
            let _ = std::fs::rename(&tmp, &path);
        }
    }
    Reply::ok(json!({ "questions": qs, "cached": false }))
}

fn now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::{AiConfig, AppState};
    use crate::import::{Block, Chapter, Doc, DocKind};
    use crate::plugins::{self, kit::{Kit, Request}};
    use crate::store::DEFAULT_VOICE;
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

    /// Answers every completion with `content`, recording each prompt it saw.
    #[derive(Clone)]
    struct Llm {
        content: String,
        seen: Arc<Mutex<Vec<String>>>,
    }
    impl Respond for Llm {
        fn respond(&self, req: &wiremock::Request) -> ResponseTemplate {
            if let Ok(body) = req.body_json::<Value>() {
                if let Some(msg) = body.get("messages").and_then(|m| m.as_array()).and_then(|a| a.last()) {
                    if let Some(c) = msg.get("content").and_then(|c| c.as_str()) {
                        self.seen.lock().unwrap().push(c.to_string());
                    }
                }
            }
            ResponseTemplate::new(200).set_body_json(json!({ "choices": [{ "message": { "content": self.content } }] }))
        }
    }

    async fn mount_llm(server: &MockServer, content: Value) -> Arc<Mutex<Vec<String>>> {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let resp = Llm { content: content.as_str().map(str::to_string).unwrap_or_else(|| serde_json::to_string(&content).unwrap()), seen: seen.clone() };
        Mock::given(method("POST")).and(path("/chat/completions")).respond_with(resp).mount(server).await;
        seen
    }

    fn lantern_doc() -> Doc {
        let one = Chapter::new(
            "I. The Harbour",
            vec![
                Block::h("I. The Harbour"),
                Block::p("Mara Vell arrived at the harbour before dawn, carrying a brass lantern that her father had mended the winter before."),
                Block::p("The harbour master, a thin man named Ostry, counted the boats twice and wrote nothing down."),
                Block::p("By noon the tide had turned and the fishing fleet came in under a low grey sky."),
            ],
        );
        let two = Chapter::new(
            "II. The Cellar",
            vec![
                Block::h("II. The Cellar"),
                Block::p("Under the house, Mara found the ledger of salt debts that Ostry had hidden behind a loose brick."),
                Block::p("The ledger named every boat that had ever paid the harbour in silver, and the last entry was her father's."),
                Block::p("She burned the ledger at midnight and told no one."),
            ],
        );
        Doc { title: "The Lantern Test".into(), author: "A. Writer".into(), kind: DocKind::Txt, source: String::new(), cover: None, cover_ext: "jpg".into(), chapters: vec![one, two] }
    }

    fn para_with(body: &Body, needle: &str) -> usize {
        body.paras.iter().position(|p| p.text.contains(needle)).unwrap_or_else(|| panic!("no paragraph has {needle:?}"))
    }

    fn save(kit: &Kit) -> (String, Body) {
        let row = kit.save_new_doc(&lantern_doc(), None).unwrap();
        let id = row["id"].as_str().unwrap().to_string();
        let body = kit.doc(&id).unwrap().1;
        (id, body)
    }

    // ------------------------------------------------------------ retrieval

    #[tokio::test]
    async fn bm25_puts_the_unique_phrase_first() {
        let (_d, kit) = kit_plain();
        let (id, body) = save(&kit);
        let index = get_index(&kit, &id, &body);
        let ranked = score(&index, "who carried the brass lantern");
        assert!(!ranked.is_empty());
        assert_eq!(index.map[ranked[0].0], para_with(&body, "brass lantern"));
        assert_eq!(ranked.len(), 1, "the phrase belongs to exactly one paragraph");
        let spread = score(&index, "harbour");
        assert!(spread.len() > 1);
        assert!(spread.windows(2).all(|w| w[0].1 >= w[1].1));
    }

    #[tokio::test]
    async fn index_is_built_once_and_reused() {
        let (_d, kit) = kit_plain();
        let (id, body) = save(&kit);
        let first = get_index(&kit, &id, &body);
        assert!(index_path(&kit, &id).exists(), "the index should be cached on disk under the feature folder");
        let again = get_index(&kit, &id, &body);
        assert_eq!(again.n, first.n);
        assert_eq!(again.map, first.map);
    }

    // ------------------------------------------------------------ citations

    proptest::proptest! {
        #[test]
        fn verify_quote_only_ever_returns_real_substrings(text in ".*", quote in ".*") {
            if let Some(got) = verify_quote(&quote, &text) {
                proptest::prop_assert!(text.contains(&got), "a verified quote must be an exact substring: {got:?} not in {text:?}");
                proptest::prop_assert!(got.chars().count() <= MAX_QUOTE);
            }
        }
    }

    #[tokio::test]
    async fn verify_quote_rejects_invented_words_and_too_short() {
        let (_d, kit) = kit_plain();
        let (_, body) = save(&kit);
        let text = &body.paras[para_with(&body, "brass lantern")].text;
        assert!(verify_quote("Ostry sold the lantern for silver", text).is_none());
        assert!(verify_quote("Mara", text).is_none());
        assert!(verify_quote("brass lantern that her father had mended", text).is_some());
        let loose = text.replacen(' ', "  ", 3);
        let got = verify_quote(&loose, text).unwrap();
        assert!(text.contains(&got));
    }

    #[tokio::test]
    async fn fabricated_citations_are_dropped_through_the_router() {
        let server = MockServer::start().await;
        let (_d, kit) = kit_ai(&server.uri());
        let (id, body) = save(&kit);
        let real = "carrying a brass lantern that her father had mended";
        mount_llm(&server, json!(serde_json::to_string(&json!({
            "found": true,
            "answer": "Mara Vell carries a brass lantern her father mended.",
            "quotes": [
                {"passage": 1, "quote": real},
                {"passage": 1, "quote": "a lantern made of silver and whalebone"},
                {"passage": 99, "quote": real}
            ]
        })).unwrap()))
        .await;
        let (status, data) = call(&kit, "POST", &format!("ask/{id}"), json!({"question": "Where is the brass lantern?"}), &[]).await;
        assert_eq!(status, 200, "{data}");
        assert_eq!(data["not_in_text"], false);
        let cites = data["citations"].as_array().unwrap();
        assert_eq!(cites.len(), 1, "invented quotes and bad passage numbers must be dropped");
        let para = para_with(&body, "brass lantern");
        assert_eq!(cites[0]["para"], json!(para));
        assert!(body.paras[para].text.contains(cites[0]["quote"].as_str().unwrap()));
    }

    #[tokio::test]
    async fn answer_not_in_the_text_says_so() {
        let server = MockServer::start().await;
        let (_d, kit) = kit_ai(&server.uri());
        let (id, _) = save(&kit);
        mount_llm(&server, json!(serde_json::to_string(&json!({"found": false, "answer": "", "quotes": []})).unwrap())).await;
        let (status, data) = call(&kit, "POST", &format!("ask/{id}"), json!({"question": "What does Ostry eat for breakfast?"}), &[]).await;
        assert_eq!(status, 200);
        assert_eq!(data["not_in_text"], true);
        assert_eq!(data["citations"], json!([]));
        assert_eq!(data["answer"], NOT_IN_TEXT);
    }

    #[tokio::test]
    async fn answer_with_no_valid_quote_is_not_trusted() {
        let server = MockServer::start().await;
        let (_d, kit) = kit_ai(&server.uri());
        let (id, _) = save(&kit);
        mount_llm(&server, json!(serde_json::to_string(&json!({"found": true, "answer": "He eats porridge.", "quotes": [{"passage": 1, "quote": "porridge and honey"}]})).unwrap())).await;
        let (_, data) = call(&kit, "POST", &format!("ask/{id}"), json!({"question": "What does Ostry eat?"}), &[]).await;
        assert_eq!(data["not_in_text"], true);
        assert_eq!(data["citations"], json!([]));
    }

    #[tokio::test]
    async fn take_me_to_returns_a_segment_and_a_plain_question_does_not() {
        let server = MockServer::start().await;
        let (_d, kit) = kit_ai(&server.uri());
        let (id, body) = save(&kit);
        mount_llm(&server, json!(serde_json::to_string(&json!({"found": true, "answer": "The cellar scene.", "quotes": [{"passage": 1, "quote": "the ledger of salt debts"}]})).unwrap())).await;
        let (_, data) = call(&kit, "POST", &format!("ask/{id}"), json!({"question": "Take me to the ledger of salt debts"}), &[]).await;
        let goto = &data["goto"];
        assert!(goto.is_object());
        let seg = goto["seg"].as_i64().unwrap() as usize;
        assert_eq!(body.segments[seg].para as i64, data["citations"][0]["para"].as_i64().unwrap());
        assert_eq!(data["citations"][0]["seg"].as_i64().unwrap(), seg as i64);

        let server2 = MockServer::start().await;
        let (_d2, kit2) = kit_ai(&server2.uri());
        let (id2, _) = save(&kit2);
        mount_llm(&server2, json!(serde_json::to_string(&json!({"found": true, "answer": "A lantern.", "quotes": [{"passage": 1, "quote": "brass lantern"}]})).unwrap())).await;
        let (_, data2) = call(&kit2, "POST", &format!("ask/{id2}"), json!({"question": "What is Mara carrying?"}), &[]).await;
        assert!(data2["goto"].is_null());
    }

    #[tokio::test]
    async fn retrieved_passages_follow_the_listener() {
        let (_d, kit) = kit_plain();
        let (id, body) = save(&kit);
        let index = get_index(&kit, &id, &body);
        let cellar_seg = seg_for_para(&body, para_with(&body, "burned the ledger"));
        let psg = passages_for(&index, &body, "what happens next", Some(cellar_seg as i64));
        assert!(psg.iter().any(|p| p.para == para_with(&body, "burned the ledger")));
    }

    // ------------------------------------------------------------ summaries

    #[tokio::test]
    async fn chapter_summary_runs_as_a_job_and_is_cached() {
        let server = MockServer::start().await;
        let (_d, kit) = kit_ai(&server.uri());
        let (id, _) = save(&kit);
        mount_llm(&server, json!("Mara waits at the harbour while the fleet comes in.")).await;
        let (status, r) = call(&kit, "POST", &format!("ask/{id}/summary"), json!({"scope": "chapter", "chapter": 0}), &[]).await;
        assert_eq!(status, 200, "{r}");
        assert_eq!(r["cached"], false);
        let done = wait_job(&kit, r["job"].as_str().unwrap()).await;
        assert_eq!(done["status"], "done", "{done}");
        assert!(done["result"].as_str().unwrap().contains("harbour"));
        let (_, again) = call(&kit, "POST", &format!("ask/{id}/summary"), json!({"scope": "chapter", "chapter": 0}), &[]).await;
        assert_eq!(again["cached"], true);
        assert_eq!(again["summary"], done["result"]);
    }

    #[tokio::test]
    async fn sofar_never_touches_later_text() {
        let server = MockServer::start().await;
        let (_d, kit) = kit_ai(&server.uri());
        let (id, body) = save(&kit);
        let seen = mount_llm(&server, json!("Mara is at the harbour before the fleet arrives.")).await;
        let seg = seg_for_para(&body, para_with(&body, "harbour master"));
        let (_, r) = call(&kit, "POST", &format!("ask/{id}/summary"), json!({"scope": "sofar", "position_seg": seg}), &[]).await;
        let done = wait_job(&kit, r["job"].as_str().unwrap()).await;
        assert_eq!(done["status"], "done", "{done}");
        let joined = seen.lock().unwrap().join("\n");
        assert!(joined.contains("harbour master"));
        assert!(!joined.to_lowercase().contains("ledger"), "a so-far summary must not see the cellar");
    }

    #[tokio::test]
    async fn book_summary_calls_the_model() {
        let server = MockServer::start().await;
        let (_d, kit) = kit_ai(&server.uri());
        let (id, _) = save(&kit);
        let seen = mount_llm(&server, json!("One thing follows another.")).await;
        let (_, r) = call(&kit, "POST", &format!("ask/{id}/summary"), json!({"scope": "book"}), &[]).await;
        let done = wait_job(&kit, r["job"].as_str().unwrap()).await;
        assert_eq!(done["status"], "done", "{done}");
        assert!(!seen.lock().unwrap().is_empty());
    }

    // ------------------------------------------------------------ spoken answers

    #[tokio::test]
    async fn spoken_answer_is_saved_and_served() {
        let (_d, kit) = kit_plain();
        let (id, _) = save(&kit);
        let text = "Mara carries a brass lantern.";
        let name = speak_name(&DEFAULT_VOICE, text);
        std::fs::write(kit.feature_dir("ask").join(&name), b"ID3\x00\x00").unwrap();
        let (status, r) = call(&kit, "POST", &format!("ask/{id}/speak"), json!({"text": text}), &[]).await;
        assert_eq!(status, 200, "{r}");
        assert_eq!(r["url"], format!("/files/ask/{name}"));
        assert_eq!(r["cached"], true);
        // the old web file route is gone: the bridge serves /files instead
        assert_eq!(call(&kit, "GET", "ask/audio/not-a-name.mp3", json!(null), &[]).await.0, 404);
    }

    // ------------------------------------------------------------ refusals

    #[tokio::test]
    async fn every_ai_route_is_409_without_a_model() {
        let (_d, kit) = kit_plain();
        let (id, _) = save(&kit);
        assert_eq!(call(&kit, "POST", &format!("ask/{id}"), json!({"question": "Who is Ostry?"}), &[]).await.0, 409);
        assert_eq!(call(&kit, "POST", &format!("ask/{id}/summary"), json!({"scope": "chapter", "chapter": 0}), &[]).await.0, 409);
        assert_eq!(call(&kit, "GET", &format!("ask/{id}/suggest"), json!(null), &[("chapter", "0")]).await.0, 409);
    }

    #[tokio::test]
    async fn unknown_document_is_404() {
        let (_d, kit) = kit_plain();
        assert_eq!(call(&kit, "POST", "ask/nope-000000", json!({"question": "who?"}), &[]).await.0, 404);
    }

    #[test]
    fn tokenizer_supports_unicode_and_cjk_bigrams() {
        let fr = tokenize("Café résumé naïve");
        assert!(fr.iter().any(|t| t == "café"));
        let zh = tokenize("明月几时有");
        assert!(zh.iter().any(|t| t == "明月"));
        assert!(zh.iter().any(|t| t == "几时"));
    }

    #[test]
    fn plugin_is_registered_and_serves_web_assets() {
        let feats = plugins::features();
        let me = feats["features"].as_array().unwrap().iter().find(|f| f["name"] == "ask").unwrap();
        assert_eq!(me["ok"], true);
        assert!(feats["web"].as_array().unwrap().iter().any(|w| w["name"] == "ask"));
    }
}
