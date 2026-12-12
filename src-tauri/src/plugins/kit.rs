//! The plugin kit: everything a Lorelei plugin may use. The Rust twin of `ref-python/kit.py`.
//!
//! A plugin is one module in `src/plugins/<name>.rs` that exposes a [`Plugin`] value. It
//! answers its own routes (`/api/<name>/...`) and talks to the app only through [`Kit`], so
//! the core can change underneath without breaking plugins and plugins never edit each other.
//!
//! What a plugin gets:
//! * documents: [`Kit::doc`], [`Kit::doc_text`], [`Kit::save_new_doc`], [`Kit::update_doc_body`],
//!   [`Kit::set_doc_extra`]
//! * an optional language model: [`Kit::llm`], [`Kit::llm_json`] (the user's own
//!   OpenAI-compatible endpoint from Settings; [`Kit::has_llm`] says whether one is set)
//! * speech: [`Kit::segment_entry`] (a book segment, cached), [`Kit::synthesize`] (any text),
//!   [`Kit::voices`]
//! * background work: [`Kit::start_job`]; the UI polls `GET /api/jobs/{id}`
//! * storage: [`Kit::kv_get`]/[`Kit::kv_set`] (small JSON in settings), [`Kit::execute_schema`]
//!   (the plugin's own tables, prefixed `<name>_`), [`Kit::feature_dir`] (a private folder),
//!   and [`Kit::file_url`] to hand a file in that folder to the web view (`/files/<name>/<file>`)

use crate::commands::{AiConfig, AppState};
use crate::core::fish::{FishError, SynthOptions};
use crate::core::segment::{self, Body};
use crate::core::store::Store;
use crate::import;
use rusqlite::OptionalExtension;
use serde_json::{json, Map, Value};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// What one plugin route returns: an HTTP-like status and JSON (`{"detail": "..."}` on errors,
/// like the reference server, because the UI shows `detail` to the user).
pub struct Reply {
    pub status: u16,
    pub json: Value,
}

impl Reply {
    pub fn ok(json: Value) -> Reply {
        Reply { status: 200, json }
    }
    pub fn err(status: u16, message: impl Into<String>) -> Reply {
        Reply { status, json: json!({ "detail": message.into() }) }
    }
    pub fn not_found() -> Reply {
        Reply::err(404, "Not found.")
    }
}

/// One request routed to a plugin. `parts` is the path after `/api/<plugin>/`.
pub struct Request<'a> {
    pub method: &'a str,
    pub parts: Vec<&'a str>,
    pub query: &'a std::collections::HashMap<String, String>,
    pub body: &'a Value,
    /// uploaded files (name, bytes), already decoded
    pub files: Vec<(String, Vec<u8>)>,
}

impl Request<'_> {
    pub fn q(&self, key: &str) -> String {
        self.query.get(key).cloned().unwrap_or_default()
    }
    pub fn qn(&self, key: &str, default: i64) -> i64 {
        self.query.get(key).and_then(|v| v.parse().ok()).unwrap_or(default)
    }
    pub fn str(&self, key: &str) -> String {
        self.body.get(key).and_then(|v| v.as_str()).unwrap_or("").to_string()
    }
}

/// A plugin: its name (also its route prefix and folder), whether it ships web assets, its
/// tables, and its request handler.
pub struct Plugin {
    pub name: &'static str,
    pub title: &'static str,
    /// ships `ui/assets/features/<name>.js`
    pub web: bool,
    /// ships `ui/assets/features/<name>.css`
    pub css: bool,
    /// `create table if not exists <name>_...` statements, run once at startup
    pub schema: &'static str,
    pub handle: for<'a> fn(&'a Kit, Request<'a>) -> BoxFuture<'a, Reply>,
}

/// The kit handed to every plugin call.
#[derive(Clone)]
pub struct Kit {
    pub(crate) state: Arc<AppState>,
}

#[derive(Debug, Clone)]
pub struct LlmError(pub String);

impl std::fmt::Display for LlmError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

pub const NO_LLM: &str = "This needs an AI model. Add one in Settings → AI features (any OpenAI-compatible service works).";

impl Kit {
    pub fn new(state: Arc<AppState>) -> Kit {
        Kit { state }
    }

    pub fn store(&self) -> &Store {
        &self.state.store
    }

    // ------------------------------------------------------------ documents

    /// (meta, body) for a document, or `None` when it does not exist.
    pub fn doc(&self, doc_id: &str) -> Option<(Value, Body)> {
        let meta = self.state.store.doc_row(doc_id).ok().flatten()?;
        let body = self.state.store.load_body(doc_id).ok().flatten()?;
        Some((meta, body))
    }

    /// The readable text of a document (skipped paragraphs left out), cut at `limit` chars.
    pub fn doc_text(&self, body: &Body, limit: usize, with_headings: bool) -> String {
        let mut parts: Vec<String> = Vec::new();
        let mut total = 0usize;
        for p in &body.paras {
            if p.skip {
                continue;
            }
            let t = if p.kind == "h" && with_headings { format!("\n## {}", p.text) } else { p.text.clone() };
            total += t.chars().count();
            parts.push(t);
            if total > limit {
                parts.push("\n[document truncated]".into());
                break;
            }
        }
        parts.join("\n\n")
    }

    /// Segment and store a new document; returns its library row (with `id`).
    pub fn save_new_doc(&self, doc: &import::Doc, extra: Option<Value>) -> Result<Value, String> {
        crate::commands::store_doc_pub(&self.state, doc, extra).map_err(|(_, m)| m)
    }

    /// Replace a document's body (e.g. Character Voices re-splitting dialogue into roles)
    /// without resetting metadata, progress, bookmarks or cover paths.
    pub fn update_doc_body(&self, doc_id: &str, body: &Body) -> Result<(), String> {
        self.state.store.update_doc_body(doc_id, body).map_err(|e| e.to_string())
    }

    /// Merge keys into a document's `extra` JSON atomically (per-document plugin state lives here).
    pub fn set_doc_extra(&self, doc_id: &str, values: Map<String, Value>) -> Result<Value, String> {
        self.state
            .store
            .tx(|c| {
                let raw_opt: Option<String> = c
                    .query_row("select extra from docs where id = ?1", rusqlite::params![doc_id], |r| r.get(0))
                    .optional()?;
                let Some(existing) = raw_opt else {
                    anyhow::bail!("No such document.");
                };
                let mut extra = serde_json::from_str::<Value>(&existing)
                    .ok()
                    .and_then(|v| v.as_object().cloned())
                    .unwrap_or_default();
                for (k, v) in values {
                    extra.insert(k, v);
                }
                let raw = serde_json::to_string(&extra)?;
                c.execute("update docs set extra = ?1 where id = ?2", rusqlite::params![raw, doc_id])?;
                Ok(Value::Object(extra))
            })
            .map_err(|e| e.to_string())
    }

    /// Re-run segmentation for a document built from blocks (see `segment::build`).
    pub fn build_body(&self, doc: &segment::Doc) -> Body {
        segment::build(doc, crate::commands::SEGMENT_CHARS)
    }

    // ------------------------------------------------------------ language model

    pub fn has_llm(&self) -> bool {
        let cfg = self.state.ai_config();
        !cfg.base_url.trim().is_empty() && self.state.ai_key().is_some()
    }

    pub fn llm_config(&self) -> AiConfig {
        self.state.ai_config()
    }

    /// One chat completion on the user's own endpoint. `messages` is an OpenAI messages array
    /// or a plain prompt string.
    pub async fn llm(&self, messages: Value, json_mode: bool, max_tokens: u32, temperature: f64) -> Result<String, LlmError> {
        let cfg = self.state.ai_config();
        let key = self.state.ai_key().ok_or_else(|| LlmError(NO_LLM.into()))?;
        let base = cfg.base_url.trim().trim_end_matches('/').to_string();
        if base.is_empty() {
            return Err(LlmError(NO_LLM.into()));
        }
        let model = if cfg.model.trim().is_empty() { "gpt-4o-mini".to_string() } else { cfg.model.trim().to_string() };
        let messages = match messages {
            Value::String(s) => json!([{ "role": "user", "content": s }]),
            other => other,
        };
        let mut payload = json!({ "model": model, "messages": messages, "temperature": temperature, "max_tokens": max_tokens });
        if json_mode {
            payload["response_format"] = json!({ "type": "json_object" });
        }
        let client = &self.state.llm_http;
        let mut last = String::new();
        for attempt in 0..3u64 {
            let sent = client.post(format!("{base}/chat/completions")).bearer_auth(&key).json(&payload).send().await;
            let resp = match sent {
                Ok(r) => r,
                Err(e) => {
                    last = if e.is_timeout() { "The AI model took too long to answer.".into() } else { "Could not reach the AI model.".into() };
                    if attempt < 2 {
                        tokio::time::sleep(std::time::Duration::from_millis(1500 * (attempt + 1))).await;
                    }
                    continue;
                }
            };
            let status = resp.status().as_u16();
            let text = resp.text().await.unwrap_or_default();
            if status == 200 {
                let parsed: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
                if let Some(content) = parsed.pointer("/choices/0/message/content").and_then(|c| c.as_str()) {
                    return Ok(content.to_string());
                }
                last = "The AI model sent an answer Lorelei could not read.".into();
                continue;
            }
            last = match status {
                401 | 403 => "The AI model did not accept the key in Settings.".into(),
                402 => "The AI service says the account is out of credit.".into(),
                404 => "The AI service does not know that model name.".into(),
                _ => format!("The AI model answered HTTP {status}."),
            };
            if status == 400 && payload.get("response_format").is_some() {
                payload.as_object_mut().map(|o| o.remove("response_format"));
                continue;
            }
            if matches!(status, 429 | 500 | 502 | 503 | 504) {
                if attempt < 2 {
                    tokio::time::sleep(std::time::Duration::from_millis(2000 * (attempt + 1))).await;
                }
                continue;
            }
            break;
        }
        Err(LlmError(if last.is_empty() { "The AI model did not answer.".into() } else { last }))
    }

    /// Like [`Kit::llm`] but parses the first JSON object or array in the answer.
    pub async fn llm_json(&self, messages: Value, max_tokens: u32, temperature: f64) -> Result<Value, LlmError> {
        let text = self.llm(messages, true, max_tokens, temperature).await?;
        parse_json(&text).ok_or_else(|| LlmError("The AI model did not return the expected format.".into()))
    }

    // ------------------------------------------------------------ speech

    /// The audio entry for one book segment (`{i,status,url,duration,words}`), synthesized and
    /// cached if needed. `voice` empty = the document's voice.
    pub async fn segment_entry(&self, doc_id: &str, i: usize, voice: &str) -> Result<Value, String> {
        crate::commands::segment_entry_pub(&self.state, doc_id, i, voice).await
    }

    /// Speak any text (previews, spoken answers). Returns mp3 bytes and the duration.
    pub async fn synthesize(&self, text: &str, voice: &str, opts: &SynthOptions) -> Result<(Vec<u8>, f64), FishError> {
        let core = self.state.core();
        let v = if voice.is_empty() { None } else { Some(voice) };
        let s = core.fish.synthesize(text, v, opts).await?;
        Ok((s.audio, s.duration))
    }

    /// The Fish public voice library (same shape as `/api/voices`).
    pub async fn voices(&self, query: &str, language: &str, tag: &str, mine: bool, page: u32, size: u32) -> Result<Value, FishError> {
        self.state.core().fish.voices(query, language, tag, mine, page, size).await
    }

    /// The default narrator from Settings.
    pub fn default_voice(&self) -> String {
        self.state.default_voice_pub()
    }

    /// The Fish key itself, for plugins that call Fish endpoints the client does not wrap
    /// (voice cloning, deleting a cloned voice). Never send it anywhere but api.fish.audio.
    pub fn fish_key(&self) -> Option<String> {
        self.state.fish_key()
    }

    // ------------------------------------------------------------ jobs

    /// Run `work` in the background. `progress(detail, fraction)` updates the job row; `work`
    /// returns the job's result string (a doc id, a file URL...). Returns the job id.
    pub fn start_job<F, Fut>(&self, kind: &str, doc_id: Option<&str>, work: F) -> String
    where
        F: FnOnce(Progress) -> Fut + Send + 'static,
        Fut: Future<Output = Result<String, String>> + Send + 'static,
    {
        let mut b = [0u8; 4];
        crate::store::getrandom(&mut b);
        let job_id = format!("{}-{}", kind.chars().take(6).collect::<String>(), hex::encode(b));
        let store = self.state.store.clone();
        let doc = doc_id.map(str::to_string);
        let _ = store.put_job(&job_id, doc.as_deref(), kind, "queued", "Queued", 0.02, "");
        let progress = Progress { store: store.clone(), job_id: job_id.clone(), doc: doc.clone(), kind: kind.to_string() };
        let (jid, k) = (job_id.clone(), kind.to_string());
        tauri::async_runtime::spawn(async move {
            let fut = std::panic::AssertUnwindSafe(work(progress));
            let result = match futures::FutureExt::catch_unwind(fut).await {
                Ok(r) => r,
                Err(_) => Err("That task stopped unexpectedly.".to_string()),
            };
            let _ = match result {
                Ok(r) => store.put_job(&jid, doc.as_deref(), &k, "done", "Ready", 1.0, &r),
                Err(e) => store.put_job(&jid, doc.as_deref(), &k, "error", &e.chars().take(300).collect::<String>(), 1.0, ""),
            };
        });
        job_id
    }

    // ------------------------------------------------------------ storage

    /// A private folder for one plugin's files: `<data>/features/<name>/`.
    pub fn feature_dir(&self, name: &str) -> PathBuf {
        let p = self.state.data_dir.join("features").join(name);
        let _ = std::fs::create_dir_all(&p);
        p
    }

    /// The URL the web view uses for a file in [`Kit::feature_dir`]: `/files/<name>/<file>`.
    /// The bridge turns it into a loadable address (audio through the media server).
    pub fn file_url(&self, name: &str, file: &str) -> String {
        format!("/files/{name}/{file}")
    }

    pub fn kv_get(&self, feature: &str, key: &str) -> Option<Value> {
        let conn = self.state.store.lock();
        let raw: Option<String> = conn
            .query_row("select v from settings where k = ?1", [format!("{feature}:{key}")], |r| r.get(0))
            .ok();
        raw.and_then(|r| serde_json::from_str(&r).ok())
    }

    pub fn kv_set(&self, feature: &str, key: &str, value: &Value) -> Result<(), String> {
        let raw = serde_json::to_string(value).map_err(|e| e.to_string())?;
        let k = format!("{feature}:{key}");
        self.state
            .store
            .tx(|c| c.execute("insert or replace into settings (k, v) values (?1, ?2)", rusqlite::params![k, raw]).map(|_| ()).map_err(Into::into))
            .map_err(|e| e.to_string())
    }

    pub fn execute_schema(&self, sql: &str) -> Result<(), String> {
        if sql.trim().is_empty() {
            return Ok(());
        }
        self.state.store.lock().execute_batch(sql).map_err(|e| e.to_string())
    }

    /// Run a closure on the database connection (plugins' own tables).
    pub fn with_db<T>(&self, f: impl FnOnce(&rusqlite::Connection) -> rusqlite::Result<T>) -> Result<T, String> {
        let conn = self.state.store.lock();
        f(&conn).map_err(|e| e.to_string())
    }
}

/// Progress handle for a running job.
#[derive(Clone)]
pub struct Progress {
    store: Arc<Store>,
    job_id: String,
    doc: Option<String>,
    kind: String,
}

impl Progress {
    pub fn set(&self, detail: &str, fraction: f64) {
        let d: String = detail.chars().take(300).collect();
        let _ = self.store.put_job(&self.job_id, self.doc.as_deref(), &self.kind, "working", &d, fraction.clamp(0.0, 0.99), "");
    }
    pub fn id(&self) -> &str {
        &self.job_id
    }
}

/// The first JSON object or array in a model answer (code fences tolerated).
pub fn parse_json(text: &str) -> Option<Value> {
    let mut t = text.trim();
    if let Some(rest) = t.strip_prefix("```") {
        let after_lang = rest.split_once('\n').map(|(_, r)| r).unwrap_or(rest);
        t = after_lang.split_once("```").map(|(inner, _)| inner).unwrap_or(after_lang).trim();
    }
    if let Ok(v) = serde_json::from_str::<Value>(t) {
        if v.is_object() || v.is_array() {
            return Some(v);
        }
    }
    // Try whichever delimiter starts first so `[{"a": 1}]` parses as an array, not `{"a": 1}`.
    let mut order = [('{', '}', t.find('{')), ('[', ']', t.find('['))];
    order.sort_by_key(|(_, _, pos)| pos.unwrap_or(usize::MAX));
    for (open, close, pos) in order {
        let Some(a) = pos else { continue };
        let _ = open;
        if let Some(b) = t.rfind(close) {
            if b > a {
                if let Ok(v) = serde_json::from_str::<Value>(&t[a..=b]) {
                    return Some(v);
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_json_finds_objects_arrays_and_fenced_answers() {
        assert_eq!(parse_json("sure: {\"a\": 1} done"), Some(json!({"a": 1})));
        assert_eq!(parse_json("```json\n[1, 2]\n```"), Some(json!([1, 2])));
        assert_eq!(parse_json("```json\n[{\"a\": 1}]\n```\nHope this helps!"), Some(json!([{"a": 1}])));
        assert_eq!(parse_json("{\"nested\": {\"x\": [1]}}"), Some(json!({"nested": {"x": [1]}})));
        assert_eq!(parse_json("no json here"), None);
        assert_eq!(parse_json("{broken"), None);
    }
}
