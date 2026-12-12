//! Translate: listen to any document in another language, or read it bilingually.
//!
//! Port of `ref-python/features/translate.py`. Two results from one job:
//!
//! * `new` builds a second library document, "Title (Spanish)", with the same chapters, the
//!   headings translated, skip flags kept and the most popular Fish voice for that language.
//! * `bilingual` keeps the translation beside the original, one translated paragraph per
//!   original paragraph, in `features/translate/<doc>-<lang>.json`.
//!
//! Paragraphs are translated in batches of 25. Every batch must come back with exactly one
//! translation per input paragraph, in order; a bad answer is retried once with a stricter
//! prompt and, if it is still wrong, the batch is split in half and each half is translated
//! again. A gateway failure fails the job instead of being mistaken for a bad translation.

use super::kit::{BoxFuture, Kit, Plugin, Progress, Reply, Request, NO_LLM};
use crate::import::{Block, BlockKind, Chapter, Doc, DocKind};
use crate::segment::Body;
use crate::store::DocUpdate;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::sync::OnceLock;
use std::time::Duration;

const BATCH: usize = 25;
const MAX_CHAPTERS: usize = 60;
const LANG_TTL: f64 = 6.0 * 3600.0;

pub fn plugin() -> Plugin {
    Plugin { name: "translate", title: "Translate", web: true, css: true, schema: "", handle }
}

fn handle<'a>(kit: &'a Kit, req: Request<'a>) -> BoxFuture<'a, Reply> {
    Box::pin(async move {
        match (req.method, req.parts.as_slice()) {
            ("GET", ["languages"]) => languages(kit).await,
            ("POST", [doc_id]) => start(kit, doc_id, req.body),
            ("GET", [doc_id, "bilingual"]) => get_bilingual(kit, doc_id, &req),
            ("DELETE", [doc_id, "bilingual"]) => delete_bilingual(kit, doc_id, &req),
            _ => Reply::not_found(),
        }
    })
}

fn languages_map() -> &'static HashMap<&'static str, &'static str> {
    static MAP: OnceLock<HashMap<&'static str, &'static str>> = OnceLock::new();
    MAP.get_or_init(|| {
        [
            ("en", "English"),
            ("es", "Spanish"),
            ("fr", "French"),
            ("de", "German"),
            ("it", "Italian"),
            ("pt", "Portuguese"),
            ("hi", "Hindi"),
            ("ja", "Japanese"),
            ("ko", "Korean"),
            ("zh", "Chinese"),
            ("ar", "Arabic"),
            ("ru", "Russian"),
            ("nl", "Dutch"),
            ("pl", "Polish"),
            ("tr", "Turkish"),
            ("id", "Indonesian"),
            ("vi", "Vietnamese"),
            ("th", "Thai"),
            ("sv", "Swedish"),
            ("uk", "Ukrainian"),
            ("cs", "Czech"),
            ("el", "Greek"),
            ("he", "Hebrew"),
            ("fa", "Persian"),
            ("ms", "Malay"),
            ("tl", "Filipino"),
            ("bn", "Bengali"),
            ("ur", "Urdu"),
            ("ta", "Tamil"),
        ]
        .into_iter()
        .collect()
    })
}

fn resolve_lang(value: &str) -> Result<(String, String), Reply> {
    let raw = value.trim().to_lowercase();
    if raw.is_empty() {
        return Err(Reply::err(400, "Pick a language."));
    }
    if let Some(name) = languages_map().get(raw.as_str()) {
        return Ok((raw.clone(), name.to_string()));
    }
    for (code, name) in languages_map() {
        if name.to_lowercase() == raw {
            return Ok((code.to_string(), name.to_string()));
        }
    }
    Err(Reply::err(400, format!("\u{201c}{value}\u{201d} is not a language this app has a voice for.")))
}

async fn probe(kit: Kit, code: String, name: String) -> Option<Value> {
    let d = tokio::time::timeout(Duration::from_secs(25), kit.voices("", &code, "", false, 1, 1)).await.ok()?.ok()?;
    let items = d.get("items").and_then(|i| i.as_array()).cloned().unwrap_or_default();
    let v = items.first()?;
    Some(json!({
        "code": code,
        "name": name,
        "voices": d.get("total").and_then(|t| t.as_i64()).unwrap_or(0),
        "voice": {
            "id": v.get("id"),
            "title": v.get("title"),
            "lang": v.get("lang").cloned().unwrap_or_else(|| json!([code])),
            "sample": v.get("sample"),
            "cover": v.get("cover"),
        },
    }))
}

async fn language_list(kit: &Kit) -> Vec<Value> {
    let now = now();
    if let Some(stored) = kit.kv_get("translate", "languages") {
        let at = stored.get("at").and_then(|v| v.as_f64()).unwrap_or(0.0);
        if let Some(items) = stored.get("items").and_then(|v| v.as_array()) {
            if !items.is_empty() && now - at < LANG_TTL {
                return items.clone();
            }
        }
    }
    let sem = std::sync::Arc::new(tokio::sync::Semaphore::new(5));
    let futs: Vec<_> = languages_map()
        .iter()
        .map(|(c, n)| {
            let sem = std::sync::Arc::clone(&sem);
            let kit = kit.clone();
            let code = c.to_string();
            let name = n.to_string();
            async move {
                let _permit = sem.acquire_owned().await.ok()?;
                probe(kit, code, name).await
            }
        })
        .collect();
    let items: Vec<Value> = futures::future::join_all(futs).await.into_iter().flatten().collect();
    if !items.is_empty() {
        let _ = kit.kv_set("translate", "languages", &json!({ "at": now, "items": items }));
    }
    items
}

async fn languages(kit: &Kit) -> Reply {
    Reply::ok(json!({ "languages": language_list(kit).await }))
}

async fn top_voice(kit: &Kit, code: &str, name: &str) -> Result<Value, String> {
    if let Some(stored) = kit.kv_get("translate", "languages") {
        let at = stored.get("at").and_then(|v| v.as_f64()).unwrap_or(0.0);
        if now() - at < LANG_TTL {
            if let Some(items) = stored.get("items").and_then(|v| v.as_array()) {
                if let Some(it) = items.iter().find(|i| i.get("code").and_then(|c| c.as_str()) == Some(code)) {
                    if let Some(v) = it.get("voice") {
                        if v.get("id").and_then(|i| i.as_str()).is_some() {
                            return Ok(v.clone());
                        }
                    }
                }
            }
        }
    }
    let d = kit.voices("", code, "", false, 1, 1).await.map_err(|e| format!("Fish voices are not answering ({}).", e.message))?;
    d.get("items").and_then(|i| i.as_array()).and_then(|a| a.first()).cloned().ok_or_else(|| format!("Fish has no voice for {name}."))
}

// ---------------------------------------------------------------- prompts and one batch

fn build_messages(texts: &[String], lang_name: &str, strict: bool) -> Value {
    let system = format!(
        "You are a careful literary translator. Translate the document's text into {lang_name}. \
Keep the meaning, tone and punctuation of every paragraph. Keep names, numbers and \
quoted speech unchanged. Translate headings as headings. Never add, drop, merge or \
split paragraphs. Answer with JSON only."
    );
    let body = serde_json::to_string(texts).unwrap_or_else(|_| "[]".into());
    let mut user = format!(
        "Translate these {} paragraphs into {lang_name}.\n{body}\nReturn a JSON object {{\"translations\": [...]}} with exactly {} strings, one per paragraph, in the same order.",
        texts.len(),
        texts.len()
    );
    if strict {
        user.push_str(
            "\nYour previous answer did not have exactly the right number of translations. Return one translated string for every paragraph above, in the same order, and nothing else.",
        );
    }
    json!([{ "role": "system", "content": system }, { "role": "user", "content": user }])
}

fn coerce(data: Option<Value>, n: usize) -> Option<Vec<String>> {
    let mut data = data?;
    if data.is_object() {
        let mut found: Option<Value> = None;
        for key in ["translations", "translation", "items", "paragraphs", "result"] {
            if let Some(arr) = data.get(key).and_then(|v| v.as_array()) {
                found = Some(Value::Array(arr.clone()));
                break;
            }
        }
        data = found?;
    }
    let arr = data.as_array()?;
    if arr.len() != n {
        return None;
    }
    let mut out: Vec<String> = Vec::new();
    for item in arr {
        let s = if let Some(obj) = item.as_object() {
            obj.get("text").or_else(|| obj.get("translation")).and_then(|v| v.as_str()).unwrap_or("").to_string()
        } else {
            item.as_str().unwrap_or("").to_string()
        };
        let s = s.trim().to_string();
        if s.is_empty() {
            return None;
        }
        out.push(s);
    }
    Some(out)
}

fn budget(texts: &[String]) -> u32 {
    let sum: usize = texts.iter().map(|t| t.chars().count()).sum();
    (8000usize.min(1200usize.max((sum as f64 * 1.1) as usize + 400))) as u32
}

/// One batch translated: retry once with a stricter prompt, then split the batch in half.
fn translate_batch(kit: &Kit, texts: Vec<String>, lang: String, strict: bool) -> BoxFuture<'_, Result<Vec<String>, String>> {
    Box::pin(async move {
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        let messages = build_messages(&texts, &lang, strict);
        let data = match kit.llm_json(messages, budget(&texts), 0.3).await {
            Ok(v) => Some(v),
            Err(e) => {
                let msg = e.0;
                // A wrong/absent JSON answer is worth another try; a dead gateway is not worth 100 calls.
                let retryable = ["JSON", "malformed", "did not return"].iter().any(|s| msg.contains(s));
                if !retryable {
                    return Err(msg.chars().take(200).collect());
                }
                None
            }
        };
        if let Some(out) = coerce(data, texts.len()) {
            return Ok(out);
        }
        if !strict {
            return translate_batch(kit, texts, lang, true).await;
        }
        if texts.len() > 1 {
            let mid = texts.len() / 2;
            let left = translate_batch(kit, texts[..mid].to_vec(), lang.clone(), false).await?;
            let right = translate_batch(kit, texts[mid..].to_vec(), lang.clone(), false).await?;
            let mut out = left;
            out.extend(right);
            return Ok(out);
        }
        Err(format!("The model would not translate a paragraph into {lang}. Try again."))
    })
}

// ---------------------------------------------------------------- document plumbing

fn chapter_spans(body: &Body) -> Vec<(usize, usize)> {
    let chs = &body.chapters;
    let mut out = Vec::new();
    for (c, ch) in chs.iter().enumerate() {
        let p1 = if c + 1 < chs.len() { chs[c + 1].para } else { body.paras.len() };
        out.push((ch.para, p1));
    }
    out
}

fn collect_items(body: &Body, spans: &[(usize, usize)]) -> Vec<(String, String)> {
    let mut items: Vec<(String, String)> = Vec::new();
    for (c, (p0, p1)) in spans.iter().enumerate() {
        let title = body.chapters[c].title.trim().to_string();
        if !title.is_empty() {
            items.push((format!("t{c}"), title));
        }
        for p in *p0..(*p1).min(body.paras.len()) {
            let para = &body.paras[p];
            if para.skip {
                continue;
            }
            let text = para.text.trim().to_string();
            if !text.is_empty() {
                items.push((format!("p{p}"), text));
            }
        }
    }
    items
}

fn cover_bytes(kit: &Kit, meta: &Value) -> (Option<Vec<u8>>, String) {
    let name = meta.get("cover").and_then(|c| c.as_str()).unwrap_or("").rsplit('/').next().unwrap_or("");
    if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_') {
        return (None, "jpg".into());
    }
    let p = kit.store().covers_dir().join(name);
    match std::fs::read(&p) {
        Ok(bytes) => {
            let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("").to_lowercase();
            (Some(bytes), if ext.is_empty() { "jpg".into() } else { ext })
        }
        Err(_) => (None, "jpg".into()),
    }
}

fn build_doc(kit: &Kit, meta: &Value, body: &Body, spans: &[(usize, usize)], out: &HashMap<String, String>, lang_name: &str) -> Doc {
    let mut chapters: Vec<Chapter> = Vec::new();
    for (c, ch) in body.chapters.iter().enumerate() {
        let (p0, p1) = spans[c];
        let mut blocks: Vec<Block> = Vec::new();
        for p in p0..p1.min(body.paras.len()) {
            let para = &body.paras[p];
            let text = out.get(&format!("p{p}")).cloned().unwrap_or_else(|| para.text.clone());
            blocks.push(Block {
                kind: BlockKind::from(para.kind.as_str()),
                text,
                skip: para.skip,
                role: para.role.map(|r| r.max(0) as u32),
                cue: String::new(),
            });
        }
        if !blocks.is_empty() {
            let title = out.get(&format!("t{c}")).cloned().unwrap_or_else(|| ch.title.clone());
            chapters.push(Chapter::new(title, blocks));
        }
    }
    let (cover, cover_ext) = cover_bytes(kit, meta);
    let title: String = format!("{} ({})", meta.get("title").and_then(|t| t.as_str()).unwrap_or(""), lang_name).chars().take(200).collect();
    Doc {
        title,
        author: meta.get("author").and_then(|a| a.as_str()).unwrap_or("").to_string(),
        kind: DocKind::from(meta.get("kind").and_then(|k| k.as_str()).unwrap_or("text")),
        source: meta.get("source").and_then(|s| s.as_str()).unwrap_or("").to_string(),
        cover,
        cover_ext,
        chapters,
    }
}

fn bilingual_path(kit: &Kit, doc_id: &str, code: &str) -> std::path::PathBuf {
    kit.feature_dir("translate").join(format!("{doc_id}-{code}.json"))
}

fn available(kit: &Kit, doc_id: &str) -> Vec<Value> {
    let prefix = format!("{doc_id}-");
    let mut out: Vec<Value> = Vec::new();
    let dir = kit.feature_dir("translate");
    if let Ok(rd) = std::fs::read_dir(&dir) {
        for entry in rd.flatten() {
            let fname = entry.file_name().to_string_lossy().to_string();
            let Some(rest) = fname.strip_prefix(&prefix).and_then(|s| s.strip_suffix(".json")) else {
                continue;
            };
            // Ensure suffix is a valid language code so `doc` never collides with `doc-2-es.json`.
            if !languages_map().contains_key(rest) {
                continue;
            }
            let Ok(raw) = std::fs::read_to_string(entry.path()) else { continue };
            let Ok(d) = serde_json::from_str::<Value>(&raw) else { continue };
            let lang = d.get("lang").and_then(|l| l.as_str()).map(str::to_string).unwrap_or_else(|| {
                fname.trim_end_matches(".json").rsplit('-').next().unwrap_or("").to_string()
            });
            out.push(json!({
                "lang": lang,
                "language": d.get("language").and_then(|l| l.as_str()).unwrap_or(""),
                "created": d.get("created").and_then(|c| c.as_f64()).unwrap_or(0.0),
                "count": d.get("paras").and_then(|p| p.as_object()).map(|m| m.len()).unwrap_or(0),
            }));
        }
    }
    out.sort_by(|a, b| {
        b.get("created").and_then(|c| c.as_f64()).unwrap_or(0.0).partial_cmp(&a.get("created").and_then(|c| c.as_f64()).unwrap_or(0.0)).unwrap_or(std::cmp::Ordering::Equal)
    });
    out
}

// ---------------------------------------------------------------- the job

async fn work(kit: &Kit, doc_id: &str, code: &str, name: &str, mode: &str, chapters: usize, progress: &Progress) -> Result<String, String> {
    let (meta, body) = kit.doc(doc_id).ok_or_else(|| "That document is not in the library.".to_string())?;
    let all_spans = chapter_spans(&body);
    let spans = &all_spans[..chapters.min(all_spans.len())];
    let items = collect_items(&body, spans);
    if items.is_empty() {
        return Err("There is no text to translate in those chapters.".into());
    }
    progress.set(&format!("Translating {} paragraphs into {}", items.len(), name), 0.04);
    let mut out: HashMap<String, String> = HashMap::new();
    let mut done = 0usize;
    for batch in items.chunks(BATCH) {
        progress.set(
            &format!("Translating paragraphs {} to {} of {}", done + 1, done + batch.len(), items.len()),
            0.04 + 0.86 * done as f64 / items.len() as f64,
        );
        let texts: Vec<String> = batch.iter().map(|(_, t)| t.clone()).collect();
        let translated = translate_batch(kit, texts, name.to_string(), false).await?;
        for ((key, _), text) in batch.iter().zip(translated.into_iter()) {
            out.insert(key.clone(), text);
        }
        done += batch.len();
    }
    if mode == "bilingual" {
        progress.set("Saving the bilingual text", 0.95);
        let mut titles = Map::new();
        let mut paras = Map::new();
        for (k, v) in &out {
            if let Some(rest) = k.strip_prefix('t') {
                titles.insert(rest.to_string(), json!(v));
            } else if let Some(rest) = k.strip_prefix('p') {
                paras.insert(rest.to_string(), json!(v));
            }
        }
        let payload = json!({
            "doc": doc_id,
            "lang": code,
            "language": name,
            "title": meta.get("title"),
            "created": now(),
            "chapters": spans.len(),
            "titles": titles,
            "paras": paras,
        });
        let path = bilingual_path(kit, doc_id, code);
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, serde_json::to_string(&payload).unwrap_or_default()).map_err(|e| e.to_string())?;
        std::fs::rename(&tmp, &path).map_err(|e| e.to_string())?;
        return Ok(doc_id.to_string());
    }
    progress.set("Choosing the voice and building the new document", 0.93);
    let voice = top_voice(kit, code, name).await?;
    let doc = build_doc(kit, &meta, &body, &all_spans, &out, name);
    let row = kit.save_new_doc(&doc, Some(json!({ "lang": code, "source_doc": doc_id, "language": name })))?;
    let id = row.get("id").and_then(|i| i.as_str()).unwrap_or("").to_string();
    if id.is_empty() {
        return Err("The translated copy could not be saved.".into());
    }
    kit.store()
        .update_doc(&id, &DocUpdate { voice: Some(voice.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string()), ..Default::default() })
        .map_err(|e| e.to_string())?;
    kit.set_doc_extra(&id, {
        let mut m = Map::new();
        m.insert("voice_title".into(), json!(voice.get("title").and_then(|t| t.as_str()).unwrap_or("")));
        m
    })?;
    Ok(id)
}

// ---------------------------------------------------------------- routes

fn start(kit: &Kit, doc_id: &str, body: &Value) -> Reply {
    let Some((_, b)) = kit.doc(doc_id) else { return Reply::err(404, "That document is not in the library.") };
    let (code, name) = match resolve_lang(body.get("lang").and_then(|l| l.as_str()).unwrap_or("")) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let mode = body.get("mode").and_then(|m| m.as_str()).unwrap_or("new").trim().to_lowercase();
    if mode != "new" && mode != "bilingual" {
        return Reply::err(400, "Choose a new document or a bilingual copy.");
    }
    let total = b.chapters.len();
    if total == 0 || b.paras.is_empty() {
        return Reply::err(422, "This document has no chapters to translate.");
    }
    let req_ch = body.get("chapters").and_then(|c| c.as_i64()).unwrap_or(1);
    let chapters = req_ch.max(1).min(total.min(MAX_CHAPTERS) as i64);
    if !kit.has_llm() {
        return Reply::err(409, NO_LLM);
    }
    let kit2 = kit.clone();
    let doc = doc_id.to_string();
    let (code2, name2, mode2) = (code.clone(), name.clone(), mode.clone());
    let job = kit.start_job("translate", Some(doc_id), move |progress| async move {
        work(&kit2, &doc, &code2, &name2, &mode2, chapters as usize, &progress).await
    });
    Reply::ok(json!({ "job": job, "lang": code, "language": name, "mode": mode, "chapters": chapters, "of": total }))
}

fn get_bilingual(kit: &Kit, doc_id: &str, req: &Request<'_>) -> Reply {
    if kit.doc(doc_id).is_none() {
        return Reply::err(404, "That document is not in the library.");
    }
    let lang = req.q("lang");
    if lang.trim().is_empty() {
        return Reply::ok(json!({ "doc": doc_id, "available": available(kit, doc_id) }));
    }
    let (code, name) = match resolve_lang(&lang) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let path = bilingual_path(kit, doc_id, &code);
    if !path.exists() {
        return Reply::err(404, format!("There is no {name} translation of this document yet."));
    }
    match std::fs::read_to_string(&path).ok().and_then(|raw| serde_json::from_str::<Value>(&raw).ok()) {
        Some(v) => Reply::ok(v),
        None => Reply::err(500, "That translation file could not be read."),
    }
}

fn delete_bilingual(kit: &Kit, doc_id: &str, req: &Request<'_>) -> Reply {
    if kit.doc(doc_id).is_none() {
        return Reply::err(404, "That document is not in the library.");
    }
    let (code, _) = match resolve_lang(&req.q("lang")) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let path = bilingual_path(kit, doc_id, &code);
    let removed = path.exists();
    let _ = std::fs::remove_file(&path);
    Reply::ok(json!({ "ok": true, "doc": doc_id, "lang": code, "removed": removed }))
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

    fn small_book() -> Doc {
        Doc {
            title: "A Small Book".into(),
            author: "A. Writer".into(),
            kind: DocKind::Txt,
            source: "test".into(),
            cover: None,
            cover_ext: "jpg".into(),
            chapters: vec![
                Chapter::new("I. The Start", vec![
                    Block::h("I. The Start"),
                    Block::p("The machine stood in the corner of the room."),
                    Block::p("Nobody knew what it would do next."),
                    Block::p("Appendix note one.").skipped(),
                ]),
                Chapter::new("II. The Middle", vec![Block::h("II. The Middle"), Block::p("Weeks passed without a single sound.")]),
                Chapter::new("III. The End", vec![Block::h("III. The End"), Block::p("Then it spoke, quietly, in another tongue.")]),
            ],
        }
    }

    fn paragraphs_of(content: &str) -> Vec<String> {
        content.split('\n').nth(1).and_then(|l| serde_json::from_str::<Vec<String>>(l).ok()).unwrap_or_default()
    }

    #[derive(Clone)]
    struct Echo { prefix: String }
    impl Respond for Echo {
        fn respond(&self, req: &wiremock::Request) -> ResponseTemplate {
            let body = req.body_json::<Value>().unwrap_or(Value::Null);
            let content = body.get("messages").and_then(|m| m.as_array()).and_then(|a| a.last()).and_then(|m| m.get("content")).and_then(|c| c.as_str()).unwrap_or("");
            let translations: Vec<String> = paragraphs_of(content).iter().map(|p| format!("{}{}", self.prefix, p)).collect();
            let inner = json!({ "translations": translations });
            ResponseTemplate::new(200).set_body_json(json!({ "choices": [{ "message": { "content": serde_json::to_string(&inner).unwrap() } }] }))
        }
    }

    #[derive(Clone)]
    enum Mode { WrongThenRight(String), Split, Empty }
    #[derive(Clone)]
    struct Tr { mode: Mode, calls: Arc<Mutex<Vec<usize>>> }
    impl Respond for Tr {
        fn respond(&self, req: &wiremock::Request) -> ResponseTemplate {
            let body = req.body_json::<Value>().unwrap_or(Value::Null);
            let content = body.get("messages").and_then(|m| m.as_array()).and_then(|a| a.last()).and_then(|m| m.get("content")).and_then(|c| c.as_str()).unwrap_or("");
            let paras = paragraphs_of(content);
            let idx = {
                let mut c = self.calls.lock().unwrap();
                c.push(paras.len());
                c.len() - 1
            };
            let inner = match &self.mode {
                Mode::WrongThenRight(prefix) => {
                    if idx == 0 {
                        json!({ "translations": ["only one"] })
                    } else {
                        json!({ "translations": paras.iter().map(|p| format!("{prefix}{p}")).collect::<Vec<_>>() })
                    }
                }
                Mode::Split => {
                    if paras.len() > 1 {
                        json!({ "translations": ["bad"] })
                    } else {
                        json!({ "translations": [format!("T({})", paras[0])] })
                    }
                }
                Mode::Empty => json!({ "translations": [] }),
            };
            ResponseTemplate::new(200).set_body_json(json!({ "choices": [{ "message": { "content": serde_json::to_string(&inner).unwrap() } }] }))
        }
    }

    async fn mount(server: &MockServer, responder: impl Respond + 'static) {
        Mock::given(method("POST")).and(path("/chat/completions")).respond_with(responder).mount(server).await;
    }

    #[derive(Clone)]
    struct Status { code: u16, calls: Arc<Mutex<usize>> }
    impl Respond for Status {
        fn respond(&self, _req: &wiremock::Request) -> ResponseTemplate {
            *self.calls.lock().unwrap() += 1;
            ResponseTemplate::new(self.code)
        }
    }

    // ------------------------------------------------------------ one batch

    #[test]
    fn coerce_needs_exactly_one_non_empty_string_per_paragraph() {
        assert_eq!(coerce(Some(json!({"translations": ["a", "b"]})), 2), Some(vec!["a".into(), "b".into()]));
        assert_eq!(coerce(Some(json!({"translation": ["a"]})), 1), Some(vec!["a".into()]));
        assert_eq!(coerce(Some(json!(["a", "b"])), 2), Some(vec!["a".into(), "b".into()]));
        assert_eq!(coerce(Some(json!({"translations": ["only one"]})), 3), None);
        assert_eq!(coerce(Some(json!(["a", ""])), 2), None);
        assert_eq!(coerce(Some(json!({"translations": [{"text": "a"}, {"translation": "b"}]})), 2), Some(vec!["a".into(), "b".into()]));
        assert_eq!(coerce(Some(json!({"nope": []})), 1), None);
    }

    #[tokio::test]
    async fn wrong_count_is_retried_once_with_a_stricter_prompt() {
        let server = MockServer::start().await;
        let (_d, kit) = kit_ai(&server.uri());
        let calls = Arc::new(Mutex::new(Vec::new()));
        mount(&server, Tr { mode: Mode::WrongThenRight("ES ".into()), calls: calls.clone() }).await;
        let out = translate_batch(&kit, vec!["one".into(), "two".into(), "three".into()], "Spanish".into(), false).await.unwrap();
        assert_eq!(out, vec!["ES one", "ES two", "ES three"]);
        assert_eq!(calls.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn a_batch_that_stays_wrong_is_split_in_half() {
        let server = MockServer::start().await;
        let (_d, kit) = kit_ai(&server.uri());
        let calls = Arc::new(Mutex::new(Vec::new()));
        mount(&server, Tr { mode: Mode::Split, calls: calls.clone() }).await;
        let out = translate_batch(&kit, vec!["a".into(), "b".into(), "c".into(), "d".into()], "Spanish".into(), false).await.unwrap();
        assert_eq!(out, vec!["T(a)", "T(b)", "T(c)", "T(d)"]);
        assert_eq!(*calls.lock().unwrap(), vec![4, 4, 2, 2, 1, 1, 2, 2, 1, 1]);
    }

    #[tokio::test]
    async fn a_single_paragraph_that_stays_wrong_raises() {
        let server = MockServer::start().await;
        let (_d, kit) = kit_ai(&server.uri());
        let calls = Arc::new(Mutex::new(Vec::new()));
        mount(&server, Tr { mode: Mode::Empty, calls: calls.clone() }).await;
        assert!(translate_batch(&kit, vec!["a".into()], "Spanish".into(), false).await.is_err());
        assert_eq!(calls.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn a_dead_gateway_is_not_mistaken_for_a_bad_translation() {
        let server = MockServer::start().await;
        let (_d, kit) = kit_ai(&server.uri());
        let calls = Arc::new(Mutex::new(0usize));
        mount(&server, Status { code: 401, calls: calls.clone() }).await;
        assert!(translate_batch(&kit, vec!["a".into(), "b".into(), "c".into(), "d".into()], "Spanish".into(), false).await.is_err());
        assert_eq!(*calls.lock().unwrap(), 1, "no split storm while the gateway is down");
    }

    // ------------------------------------------------------------ the new document

    fn seed_languages(kit: &Kit, code: &str, vid: &str, title: &str) {
        let _ = kit.kv_set("translate", "languages", &json!({
            "at": now(),
            "items": [{ "code": code, "name": "Spanish", "voices": 50, "voice": { "id": vid, "title": title, "lang": [code] } }]
        }));
    }

    #[tokio::test]
    async fn new_document_keeps_structure_and_gets_a_native_voice() {
        let server = MockServer::start().await;
        let (_d, kit) = kit_ai(&server.uri());
        let vid = "e".repeat(32);
        seed_languages(&kit, "es", &vid, "Carmen");
        mount(&server, Echo { prefix: "ES: ".into() }).await;
        let src = kit.save_new_doc(&small_book(), None).unwrap()["id"].as_str().unwrap().to_string();
        let (status, r) = call(&kit, "POST", &format!("translate/{src}"), json!({"lang": "es", "mode": "new", "chapters": 2}), &[]).await;
        assert_eq!(status, 200, "{r}");
        assert_eq!(r["chapters"], 2);
        assert_eq!(r["of"], 3);
        let job = wait_job(&kit, r["job"].as_str().unwrap()).await;
        assert_eq!(job["status"], "done", "{job}");
        let new_id = job["result"].as_str().unwrap().to_string();
        let (new_meta, new) = kit.doc(&new_id).unwrap();
        let (_, old) = kit.doc(&src).unwrap();
        assert_eq!(new_meta["title"], "A Small Book (Spanish)");
        assert_eq!(new_meta["voice"], json!(vid));
        assert_eq!(new_meta["extra"]["lang"], "es");
        assert_eq!(new_meta["extra"]["source_doc"], json!(src));
        let titles: Vec<&str> = new.chapters.iter().map(|c| c.title.as_str()).collect();
        assert_eq!(titles, vec!["ES: I. The Start", "ES: II. The Middle", "III. The End"]);
        assert_eq!(new.paras.len(), old.paras.len());
        assert_eq!(new.paras.iter().map(|p| p.kind.clone()).collect::<Vec<_>>(), old.paras.iter().map(|p| p.kind.clone()).collect::<Vec<_>>());
        assert_eq!(new.paras.iter().map(|p| p.skip).collect::<Vec<_>>(), old.paras.iter().map(|p| p.skip).collect::<Vec<_>>());
        assert_eq!(new.paras[1].text, "ES: The machine stood in the corner of the room.");
        assert_eq!(new.paras[3].text, "Appendix note one.");
        assert_eq!(new.paras.last().unwrap().text, "Then it spoke, quietly, in another tongue.");
    }

    // ------------------------------------------------------------ bilingual

    #[tokio::test]
    async fn bilingual_file_roundtrip_and_delete() {
        let server = MockServer::start().await;
        let (_d, kit) = kit_ai(&server.uri());
        mount(&server, Echo { prefix: "HI: ".into() }).await;
        let src = kit.save_new_doc(&small_book(), None).unwrap()["id"].as_str().unwrap().to_string();
        let (status, r) = call(&kit, "POST", &format!("translate/{src}"), json!({"lang": "hi", "mode": "bilingual", "chapters": 1}), &[]).await;
        assert_eq!(status, 200, "{r}");
        let job = wait_job(&kit, r["job"].as_str().unwrap()).await;
        assert_eq!(job["status"], "done", "{job}");
        assert_eq!(job["result"], json!(src));

        let (status, d) = call(&kit, "GET", &format!("translate/{src}/bilingual"), json!(null), &[("lang", "hi")]).await;
        assert_eq!(status, 200);
        assert_eq!(d["language"], "Hindi");
        assert_eq!(d["chapters"], 1);
        assert_eq!(d["paras"]["1"], "HI: The machine stood in the corner of the room.");
        assert_eq!(d["titles"]["0"], "HI: I. The Start");
        assert!(d["paras"].get("4").is_none(), "only chapter one was translated");
        assert!(bilingual_path(&kit, &src, "hi").exists());

        let (_, avail) = call(&kit, "GET", &format!("translate/{src}/bilingual"), json!(null), &[]).await;
        assert_eq!(avail["available"].as_array().unwrap().iter().map(|a| a["lang"].as_str().unwrap()).collect::<Vec<_>>(), vec!["hi"]);

        let (_, del) = call(&kit, "DELETE", &format!("translate/{src}/bilingual"), json!(null), &[("lang", "hi")]).await;
        assert_eq!(del["removed"], true);
        assert_eq!(call(&kit, "GET", &format!("translate/{src}/bilingual"), json!(null), &[("lang", "hi")]).await.0, 404);
    }

    // ------------------------------------------------------------ languages and refusals

    #[tokio::test]
    async fn languages_lists_what_is_cached() {
        let (_d, kit) = kit_plain();
        seed_languages(&kit, "es", &"a".repeat(32), "Carmen");
        let (status, d) = call(&kit, "GET", "translate/languages", json!(null), &[]).await;
        assert_eq!(status, 200);
        let items = d["languages"].as_array().unwrap();
        assert_eq!(items.iter().map(|l| l["code"].as_str().unwrap()).collect::<Vec<_>>(), vec!["es"]);
        assert_eq!(items[0]["voice"]["title"], "Carmen");
        assert_eq!(items[0]["voices"], 50);
    }

    #[tokio::test]
    async fn bad_requests_are_clear() {
        let (_d, kit) = kit_plain();
        let src = kit.save_new_doc(&small_book(), None).unwrap()["id"].as_str().unwrap().to_string();
        assert_eq!(call(&kit, "POST", &format!("translate/{src}"), json!({"lang": "klingon"}), &[]).await.0, 400);
        assert_eq!(call(&kit, "POST", &format!("translate/{src}"), json!({"lang": "es", "mode": "maybe"}), &[]).await.0, 400);
        assert_eq!(call(&kit, "POST", &format!("translate/{src}"), json!({"mode": "new"}), &[]).await.0, 400);
        assert_eq!(call(&kit, "POST", "translate/no-such-doc", json!({"lang": "es"}), &[]).await.0, 404);
        assert_eq!(call(&kit, "GET", "translate/no-such-doc/bilingual", json!(null), &[("lang", "es")]).await.0, 404);
    }

    #[tokio::test]
    async fn translate_is_409_without_a_model() {
        let (_d, kit) = kit_plain();
        let src = kit.save_new_doc(&small_book(), None).unwrap()["id"].as_str().unwrap().to_string();
        assert_eq!(call(&kit, "POST", &format!("translate/{src}"), json!({"lang": "es", "mode": "new"}), &[]).await.0, 409);
    }

    #[test]
    fn plugin_is_registered() {
        let feats = plugins::features();
        assert!(feats["features"].as_array().unwrap().iter().any(|f| f["name"] == "translate" && f["ok"] == true));
    }
}
