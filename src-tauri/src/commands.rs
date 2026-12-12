//! The shell: app state, the keychain, and the one `api` command that serves the v1
//! contract of `ref-python/server.py` out of the Rust engine.
//!
//! The web app in `ui/` was written against an HTTP backend. In the app there is no
//! server: `ui/assets/bridge.js` turns every `api.get('/api/...')` into one `invoke('api',
//! {method, path, query, body, files})`, and this module routes it to the store, the
//! importers, the synthesis engine and the job runner. The JSON shapes are the reference
//! server's, field for field, because the UI depends on them.
//!
//! Two things are deliberately different from HTTP:
//!   * audio/cover/export URLs stay as `/audio/<file>.mp3` here and the bridge rewrites
//!     them with `convertFileSrc`, so the web view can load them through the asset
//!     protocol on every platform;
//!   * there is no `live.mp3` stream. First play waits for the segment to be synthesized
//!     (the reader already shows "Preparing the voice"); everything after it is prefetched.
//!
//! The Fish key never comes back out of this module and is never logged.

use crate::core::engine::Engine;
use crate::core::fish::{FishClient, KeyCheck, DEFAULT_BASE, FREE_MODELS};
use crate::core::jobs::Jobs;
use crate::core::store::{DocMeta, DocUpdate, Store, DEFAULT_VOICE};
use crate::core::{lang, segment};
use crate::import;
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

/// The reference server's upload ceiling.
pub const MAX_UPLOAD: usize = 80 * 1024 * 1024;
/// `settings.segment_chars` in `ref-python/config.py`.
pub const SEGMENT_CHARS: usize = 420;
const FISH_KEY: &str = "fish_api_key";
const AI_KEY: &str = "ai_api_key";
const KEYCHAIN_SERVICE: &str = "app.lorelei.reader";

fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

// ---------------------------------------------------------------- the keychain

/// Where a secret lives: the OS keychain when it answers, otherwise a 0600 file in the
/// app data dir (Android has no keyring backend, and a Linux box with no Secret Service —
/// a bare Xvfb session, a server — has none either).
pub struct Secrets {
    dir: PathBuf,
    /// `Some(false)` once the keychain has said no, so we stop asking on every call.
    keychain: Mutex<Option<bool>>,
}

impl Secrets {
    pub fn new(dir: PathBuf) -> Secrets {
        Secrets { dir, keychain: Mutex::new(None) }
    }

    fn file(&self) -> PathBuf {
        self.dir.join("secrets.json")
    }

    fn read_file(&self) -> Map<String, Value> {
        std::fs::read_to_string(self.file())
            .ok()
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default()
    }

    fn write_file(&self, map: &Map<String, Value>) -> Result<(), String> {
        let path = self.file();
        let body = serde_json::to_string(map).map_err(|e| e.to_string())?;
        #[cfg(unix)]
        {
            use std::io::Write;
            use std::os::unix::fs::OpenOptionsExt;
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&path)
                .map_err(|e| format!("Could not save the key ({e})."))?;
            f.write_all(body.as_bytes()).map_err(|e| format!("Could not save the key ({e})."))?;
        }
        #[cfg(not(unix))]
        {
            std::fs::write(&path, body).map_err(|e| format!("Could not save the key ({e})."))?;
        }
        Ok(())
    }

    fn keychain_works(&self) -> bool {
        let mut slot = self.keychain.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(v) = *slot {
            return v;
        }
        #[cfg(target_os = "android")]
        let ok = false;
        #[cfg(not(target_os = "android"))]
        let ok = keyring::Entry::new(KEYCHAIN_SERVICE, "probe").and_then(|e| e.get_password().map(|_| ())).is_ok()
            || keyring::Entry::new(KEYCHAIN_SERVICE, "probe").and_then(|e| e.set_password("1")).is_ok();
        *slot = Some(ok);
        ok
    }

    pub fn get(&self, name: &str) -> Option<String> {
        #[cfg(not(target_os = "android"))]
        if self.keychain_works() {
            if let Ok(entry) = keyring::Entry::new(KEYCHAIN_SERVICE, name) {
                if let Ok(v) = entry.get_password() {
                    if !v.trim().is_empty() {
                        return Some(v);
                    }
                }
            }
        }
        self.read_file().get(name).and_then(|v| v.as_str()).map(str::to_string).filter(|s| !s.trim().is_empty())
    }

    pub fn set(&self, name: &str, value: &str) -> Result<(), String> {
        #[cfg(not(target_os = "android"))]
        if self.keychain_works() {
            if let Ok(entry) = keyring::Entry::new(KEYCHAIN_SERVICE, name) {
                if entry.set_password(value).is_ok() {
                    // Do not leave a copy in the file once the keychain holds it.
                    let mut map = self.read_file();
                    if map.remove(name).is_some() {
                        let _ = self.write_file(&map);
                    }
                    return Ok(());
                }
            }
        }
        let mut map = self.read_file();
        map.insert(name.to_string(), json!(value));
        self.write_file(&map)
    }

    pub fn clear(&self, name: &str) {
        #[cfg(not(target_os = "android"))]
        if self.keychain_works() {
            if let Ok(entry) = keyring::Entry::new(KEYCHAIN_SERVICE, name) {
                let _ = entry.delete_credential();
            }
        }
        let mut map = self.read_file();
        if map.remove(name).is_some() {
            let _ = self.write_file(&map);
        }
    }
}

// ---------------------------------------------------------------- app state

/// The engine pieces that depend on the Fish key. Rebuilt when the key changes.
pub struct Core {
    pub fish: Arc<FishClient>,
    pub engine: Arc<Engine>,
    pub jobs: Arc<Jobs>,
}

/// The optional OpenAI-compatible endpoint for v1.1 features (never the Fish key).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AiConfig {
    #[serde(default)]
    pub base_url: String,
    #[serde(default)]
    pub model: String,
}

pub struct AppState {
    pub store: Arc<Store>,
    pub data_dir: PathBuf,
    pub secrets: Secrets,
    pub core: RwLock<Arc<Core>>,
    pub ai: RwLock<AiConfig>,
    pub http: reqwest::Client,
    pub llm_http: reqwest::Client,
    pub platform: &'static str,
    /// `http://127.0.0.1:<port>/a/<token>`: where the web view fetches audio on desktop
    /// (WebKitGTK's media pipeline cannot read the asset protocol). `None` on Android,
    /// where the native queue plays local file paths.
    pub media_base: Option<String>,
    /// the most-used voice per language, for documents that do not speak English
    lang_voice: Mutex<HashMap<String, (f64, String)>>,
    /// A shared handle to this state for plugins (their jobs outlive one request).
    me: std::sync::OnceLock<std::sync::Weak<AppState>>,
}

impl AppState {
    pub fn new(data_dir: PathBuf) -> anyhow::Result<AppState> {
        std::fs::create_dir_all(&data_dir)?;
        let store = Arc::new(Store::open(&data_dir)?);
        let secrets = Secrets::new(data_dir.clone());
        let key = secrets.get(FISH_KEY).unwrap_or_default();
        let ai = std::fs::read_to_string(data_dir.join("ai.json"))
            .ok()
            .and_then(|raw| serde_json::from_str::<AiConfig>(&raw).ok())
            .unwrap_or_default();
        let http = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(30))
            .user_agent("lorelei/0.10")
            .build()?;
        let llm_http = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(240))
            .connect_timeout(std::time::Duration::from_secs(15))
            .user_agent("lorelei/0.10")
            .build()?;
        #[cfg(not(target_os = "android"))]
        let media_base = crate::media::MediaServer::start(data_dir.join("audio")).ok().map(|s| s.base);
        #[cfg(target_os = "android")]
        let media_base: Option<String> = None;
        Ok(AppState {
            core: RwLock::new(build_core(store.clone(), &key)),
            store,
            data_dir,
            secrets,
            ai: RwLock::new(ai),
            http,
            llm_http,
            platform: std::env::consts::OS,
            media_base,
            lang_voice: Mutex::new(HashMap::new()),
            me: std::sync::OnceLock::new(),
        })
    }

    /// Wrap the state for Tauri and give plugins a handle to it; runs the plugins' schemas.
    pub fn into_shared(self) -> Arc<AppState> {
        let arc = Arc::new(self);
        let _ = arc.me.set(Arc::downgrade(&arc));
        crate::plugins::setup(&crate::plugins::kit::Kit::new(arc.clone()));
        arc
    }

    pub fn me(&self) -> Option<Arc<AppState>> {
        self.me.get().and_then(|w| w.upgrade())
    }

    pub fn ai_key(&self) -> Option<String> {
        self.secrets.get(AI_KEY).filter(|k| !k.trim().is_empty())
    }

    pub fn fish_key(&self) -> Option<String> {
        self.secrets.get(FISH_KEY).filter(|k| !k.trim().is_empty())
    }

    pub fn default_voice_pub(&self) -> String {
        self.default_voice()
    }

    pub fn core(&self) -> Arc<Core> {
        self.core.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// After a key change: a fresh Fish client and engine, so the new key is in force.
    pub fn rebuild_core(&self) {
        let key = self.secrets.get(FISH_KEY).unwrap_or_default();
        let core = build_core(self.store.clone(), &key);
        *self.core.write().unwrap_or_else(|e| e.into_inner()) = core;
    }

    pub fn has_fish_key(&self) -> bool {
        self.secrets.get(FISH_KEY).map(|k| !k.trim().is_empty()).unwrap_or(false)
    }

    pub fn ai_config(&self) -> AiConfig {
        self.ai.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn save_ai(&self, cfg: &AiConfig) -> Result<(), String> {
        std::fs::write(self.data_dir.join("ai.json"), serde_json::to_string(cfg).map_err(|e| e.to_string())?)
            .map_err(|e| format!("Could not save that ({e})."))
    }

    fn settings(&self) -> Map<String, Value> {
        self.store.settings().unwrap_or_default()
    }

    fn default_voice(&self) -> String {
        self.settings().get("voice").and_then(|v| v.as_str()).unwrap_or(DEFAULT_VOICE).to_string()
    }
}

fn build_core(store: Arc<Store>, key: &str) -> Arc<Core> {
    let fish = Arc::new(FishClient::with_options(
        key,
        DEFAULT_BASE,
        FREE_MODELS.iter().map(|m| m.to_string()).collect(),
        3,
        Default::default(),
    ));
    let engine = Arc::new(Engine::new(store.clone(), fish.clone()));
    let jobs = Jobs::new(store, engine.clone());
    Arc::new(Core { fish, engine, jobs })
}

// ---------------------------------------------------------------- the command

#[derive(Debug, Serialize)]
pub struct ApiResponse {
    pub status: u16,
    pub json: Value,
}

/// One file from a `FormData` upload, base64 so a 20 MB PDF crosses the IPC bridge as
/// one string instead of a 20-million-entry JSON array.
#[derive(Debug, Deserialize)]
pub struct FilePart {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub mime: String,
    pub data: String,
}

fn ok(json: Value) -> ApiResponse {
    ApiResponse { status: 200, json }
}
fn err(status: u16, message: impl Into<String>) -> ApiResponse {
    ApiResponse { status, json: json!({ "detail": message.into() }) }
}

/// The single command the bridge calls: `invoke('api', {method, path, query, body, files})`.
#[tauri::command]
pub async fn api(
    state: tauri::State<'_, Arc<AppState>>,
    method: String,
    path: String,
    query: Option<String>,
    body: Option<Value>,
    files: Option<Vec<FilePart>>,
) -> Result<ApiResponse, String> {
    let method = method.to_uppercase();
    let query = query.unwrap_or_default();
    Ok(route(&state, &method, &path, &query, body.unwrap_or(Value::Null), files.unwrap_or_default()).await)
}

async fn route(state: &AppState, method: &str, path: &str, query: &str, body: Value, files: Vec<FilePart>) -> ApiResponse {
    let parts: Vec<&str> = path.trim_matches('/').split('/').filter(|p| !p.is_empty()).collect();
    let q: HashMap<String, String> = url::form_urlencoded::parse(query.as_bytes()).into_owned().collect();
    let qs = |k: &str| q.get(k).cloned().unwrap_or_default();
    let qn = |k: &str, d: i64| q.get(k).and_then(|v| v.parse::<i64>().ok()).unwrap_or(d);

    match parts.as_slice() {
        ["api", "health"] => health(state),
        ["api", "settings"] => match method {
            "GET" => settings_get(state),
            "PUT" => settings_put(state, &body),
            _ => err(405, "Method not allowed."),
        },
        ["api", "lexicon"] => match method {
            "PUT" => lexicon_put(state, &body),
            _ => err(405, "Method not allowed."),
        },
        ["api", "presets"] => match method {
            "GET" => json_ok(json!({ "presets": state.store.presets().unwrap_or_default() })),
            "PUT" => presets_put(state, &body),
            _ => err(405, "Method not allowed."),
        },
        ["api", "library"] => match state.store.list_docs() {
            Ok(items) => json_ok(json!({ "items": items })),
            Err(e) => err(500, format!("Could not read the library ({e}).")),
        },
        ["api", "import"] => import_doc(state, &body, files).await,
        ["api", "features"] => json_ok(crate::plugins::features()),
        ["api", "discover"] => discover(&qs("q"), qn("page", 1).max(1) as u32).await,
        ["api", "discover", "add"] => discover_add(state, &body).await,
        ["api", "voices"] => voices(state, &qs("q"), &qs("lang"), &qs("mine"), qn("page", 1).max(1) as u32).await,
        ["api", "voices", id] => one_voice(state, id).await,
        ["api", "jobs"] => {
            let doc = q.get("doc").map(String::as_str);
            match state.store.jobs(doc) {
                Ok(items) => json_ok(json!({ "items": items })),
                Err(e) => err(500, format!("Could not read the jobs ({e}).")),
            }
        }
        ["api", "jobs", id] => match state.store.job(id) {
            Ok(Some(row)) => json_ok(serde_json::to_value(row).unwrap_or(Value::Null)),
            Ok(None) => err(404, "No such job."),
            Err(e) => err(500, format!("Could not read that job ({e}).")),
        },
        ["api", "docs", id] => match method {
            "GET" => doc_get(state, id).await,
            "PATCH" => doc_patch(state, id, &body),
            "DELETE" => doc_delete(state, id),
            _ => err(405, "Method not allowed."),
        },
        ["api", "docs", id, "seg", i] => segment_get(state, id, i, &qs("voice"), qn("prefetch", 3)).await,
        ["api", "docs", id, "seg", i, "live.mp3"] => {
            let _ = (id, i);
            err(501, "The app prepares each part before it plays; there is no live stream.")
        }
        ["api", "docs", id, "ready"] => ready(state, id, qn("start", 0), qn("n", 40), &qs("voice")).await,
        ["api", "docs", id, "progress"] => progress_put(state, id, &body),
        ["api", "docs", id, "bookmarks"] => mark_add(state, id, &body),
        ["api", "docs", id, "bookmarks", bid] => mark_del(state, id, bid),
        ["api", "docs", id, "export"] => export(state, id, &body),
        ["api", "docs", id, "download"] | ["api", "docs", id, "download", "manifest"] => {
            let _ = id;
            err(501, "The app keeps the audio on this device already; offline copies are for the web version.")
        }
        ["api", name, rest @ ..] => plugin_route(state, method, name, rest, &q, &body, files).await,
        _ => err(404, "Not found."),
    }
}

/// `/api/<plugin>/...`: hand the request to that plugin (see `crate::plugins`).
async fn plugin_route(
    state: &AppState,
    method: &str,
    name: &str,
    rest: &[&str],
    q: &HashMap<String, String>,
    body: &Value,
    files: Vec<FilePart>,
) -> ApiResponse {
    let Some(arc) = state.me() else { return err(500, "The app is still starting. Try again.") };
    let mut decoded = Vec::with_capacity(files.len());
    for f in files {
        match base64::engine::general_purpose::STANDARD.decode(f.data.as_bytes()) {
            Ok(d) if d.len() <= MAX_UPLOAD => decoded.push((f.name, d)),
            Ok(_) => return err(413, "That file is larger than 80 MB."),
            Err(_) => return err(400, "That file did not arrive whole. Try again."),
        }
    }
    let kit = crate::plugins::kit::Kit::new(arc);
    let req = crate::plugins::kit::Request { method, parts: rest.to_vec(), query: q, body, files: decoded };
    match crate::plugins::route(&kit, name, req).await {
        Some(reply) => ApiResponse { status: reply.status, json: reply.json },
        None => err(404, "Not found."),
    }
}

fn json_ok(v: Value) -> ApiResponse {
    ok(v)
}

// ---------------------------------------------------------------- health, settings

fn health(state: &AppState) -> ApiResponse {
    let core = state.core();
    json_ok(json!({
        "ok": true,
        "version": env!("CARGO_PKG_VERSION"),
        "fish": state.has_fish_key(),
        "conversations": state.secrets.get(AI_KEY).map(|k| !k.is_empty()).unwrap_or(false),
        "models": core.fish.models_in_order(),
        "auth": false,
    }))
}

fn settings_get(state: &AppState) -> ApiResponse {
    let core = state.core();
    json_ok(json!({
        "settings": Value::Object(state.settings()),
        "lexicon": state.store.lexicon().unwrap_or_default(),
        "cache": state.store.audio_stats().unwrap_or_else(|_| json!({"segments": 0, "chars": 0, "hours": 0.0})),
        "presets": state.store.presets().unwrap_or_default(),
        "models": core.fish.models_in_order(),
    }))
}

fn settings_put(state: &AppState, body: &Value) -> ApiResponse {
    let Some(map) = body.as_object() else { return err(400, "Send the settings as an object.") };
    match state.store.put_settings(map) {
        Ok(out) => json_ok(Value::Object(out)),
        Err(e) => err(500, format!("Could not save the settings ({e}).")),
    }
}

fn lexicon_put(state: &AppState, body: &Value) -> ApiResponse {
    let Some(map) = body.as_object() else { return err(400, "Send the words as an object.") };
    let entries: std::collections::BTreeMap<String, String> = map
        .iter()
        .map(|(k, v)| (k.clone(), v.as_str().unwrap_or_default().to_string()))
        .collect();
    match state.store.put_lexicon(&entries) {
        Ok(out) => json_ok(json!(out)),
        Err(e) => err(500, format!("Could not save the pronunciations ({e}).")),
    }
}

fn valid_voice(id: &str) -> bool {
    id.len() == 32 && id.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
}

fn presets_put(state: &AppState, body: &Value) -> ApiResponse {
    let voice = body.get("voice").and_then(|v| v.as_str()).unwrap_or("");
    if !valid_voice(voice) {
        return err(400, "Bad voice id.");
    }
    let preset = body.get("preset").filter(|v| !v.is_null());
    match state.store.put_presets(voice, preset) {
        Ok(out) => json_ok(json!({ "presets": out })),
        Err(e) => err(500, format!("Could not save that ({e}).")),
    }
}

// ---------------------------------------------------------------- import

/// `import::model::Doc` -> the engine's segmentation input.
fn to_segment_doc(d: &import::Doc) -> segment::Doc {
    segment::Doc {
        title: d.title.clone(),
        author: d.author.clone(),
        kind: d.kind.as_str().to_string(),
        source: d.source.clone(),
        chapters: d
            .chapters
            .iter()
            .map(|c| segment::Chapter {
                title: c.title.clone(),
                blocks: c
                    .blocks
                    .iter()
                    .map(|b| segment::Block {
                        kind: b.kind.as_str().to_string(),
                        text: b.text.clone(),
                        skip: b.skip,
                        role: b.role.map(|r| r as i64),
                        cue: b.cue.clone(),
                    })
                    .collect(),
            })
            .collect(),
    }
}

fn save_cover(store: &Store, doc_id: &str, doc: &import::Doc) -> String {
    let Some(bytes) = &doc.cover else { return String::new() };
    let mut ext = doc.cover_ext.to_lowercase();
    if !matches!(ext.as_str(), "jpg" | "jpeg" | "png" | "webp" | "gif") {
        ext = "jpg".to_string();
    }
    let name = format!("{doc_id}.{ext}");
    match std::fs::write(store.covers_dir().join(&name), bytes) {
        Ok(_) => name,
        Err(_) => String::new(),
    }
}

/// Store an imported document: segment it, remember its language, write it down.
fn store_doc(state: &AppState, doc: &import::Doc, extra: Option<Value>) -> Result<Value, (u16, String)> {
    let body = segment::build(&to_segment_doc(doc), SEGMENT_CHARS);
    if body.segments.is_empty() {
        return Err((422, "Nothing to read in that document.".to_string()));
    }
    let doc_id = crate::core::store::new_id(if doc.title.trim().is_empty() { "Untitled" } else { &doc.title });
    let mut extra = match extra {
        Some(Value::Object(m)) => m,
        _ => Map::new(),
    };
    if !extra.get("lang").and_then(|v| v.as_str()).map(|s| !s.is_empty()).unwrap_or(false) {
        let sample: String = body.segments.iter().take(400).map(|s| s.text.as_str()).collect::<Vec<_>>().join(" ");
        extra.insert("lang".into(), json!(lang::detect(&sample)));
    }
    let title: String = doc.title.trim().chars().take(200).collect();
    let meta = DocMeta {
        title: if title.is_empty() { "Untitled".to_string() } else { title },
        author: doc.author.trim().chars().take(200).collect(),
        kind: doc.kind.as_str().to_string(),
        source: doc.source.clone(),
        cover: save_cover(&state.store, &doc_id, doc),
        created: Some(now()),
        voice: String::new(),
        extra: Value::Object(extra),
    };
    state.store.save_doc(&doc_id, &meta, &body).map_err(|e| (500, format!("Could not save that document ({e}).")))?;
    state
        .store
        .doc_row(&doc_id)
        .map_err(|e| (500, format!("The document was saved but could not be read back ({e}).")))?
        .ok_or((500, "The document was saved but could not be read back.".to_string()))
}

async fn import_doc(state: &AppState, body: &Value, files: Vec<FilePart>) -> ApiResponse {
    let field = |k: &str| body.get(k).and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
    let url = field("url");
    let title = field("title");
    let text = body.get("text").and_then(|v| v.as_str()).unwrap_or("").to_string();

    let doc: import::Doc = if let Some(file) = files.into_iter().next() {
        let data = match base64::engine::general_purpose::STANDARD.decode(file.data.as_bytes()) {
            Ok(d) => d,
            Err(_) => return err(400, "That file did not arrive whole. Try again."),
        };
        if data.len() > MAX_UPLOAD {
            return err(413, "That file is larger than 80 MB.");
        }
        let name = if file.name.is_empty() { "upload".to_string() } else { file.name.clone() };
        let kind_hint = name.to_lowercase();
        let parsed = tokio::task::spawn_blocking(move || {
            let mut d = import::from_file(&data, &name)?;
            if kind_hint.ends_with(".txt") {
                let head: String = String::from_utf8_lossy(&data[..data.len().min(6000)]).into_owned();
                import::guess_gutenberg_meta(&mut d, &head);
            }
            Ok::<import::Doc, import::ImportError>(d)
        })
        .await;
        match parsed {
            Ok(Ok(d)) => d,
            Ok(Err(e)) => return err(422, e.0),
            Err(_) => return err(500, "That import stopped unexpectedly."),
        }
    } else if !url.is_empty() {
        match import::from_url(&url).await {
            Ok(d) => d,
            Err(e) => return err(422, e.0),
        }
    } else if !text.trim().is_empty() {
        match import::from_text(&text, &title, "paste") {
            Ok(mut d) => {
                d.kind = import::DocKind::Paste;
                if !title.is_empty() {
                    d.title = title.clone();
                }
                d
            }
            Err(e) => return err(422, e.0),
        }
    } else {
        return err(400, "Send a file, a link or some text.");
    };

    let mut doc = doc;
    if !title.is_empty() && doc.kind != import::DocKind::Paste {
        doc.title = title.clone();
    }
    match store_doc(state, &doc, None) {
        Ok(row) => ok(row),
        Err((status, message)) => err(status, message),
    }
}

// ---------------------------------------------------------------- documents

/// For plugins: store an imported document exactly like `/api/import` does.
pub fn store_doc_pub(state: &AppState, doc: &import::Doc, extra: Option<Value>) -> Result<Value, (u16, String)> {
    store_doc(state, doc, extra)
}

/// For plugins: one book segment's audio entry (synthesized and cached if needed), in the
/// document's voice (or `voice`) and with its cast/podcast speakers.
pub async fn segment_entry_pub(state: &AppState, doc_id: &str, i: usize, voice: &str) -> Result<Value, String> {
    let (meta, body) = doc_or_404(state, doc_id).map_err(|_| "No such document.".to_string())?;
    if i >= body.segments.len() {
        return Err("No such part of that document.".into());
    }
    let v = voice_for_doc(state, &meta, &body, voice).await;
    let speakers = speakers_for(state, &meta);
    let entry = state.core().engine.segment_audio(&body, i, &v, speakers.as_deref()).await.map_err(|e| e.message)?;
    serde_json::to_value(&entry).map_err(|e| e.to_string())
}

/// Voices indexed by segment `role` for documents with a cast (podcasts, Character Voices).
/// The Rust twin of `kit.speakers_for` in the reference.
pub fn speakers_for_row(store: &Store, meta: &Value) -> Option<Vec<String>> {
    let extra = meta.get("extra").cloned().unwrap_or(Value::Null);
    let list = |v: Option<&Value>| -> Option<Vec<String>> {
        let arr = v?.as_array()?;
        let out: Vec<String> = arr.iter().filter_map(|x| x.as_str().map(str::to_string)).filter(|s| valid_voice(s)).collect();
        (!out.is_empty()).then_some(out)
    };
    if meta.get("kind").and_then(|k| k.as_str()) == Some("podcast") {
        let fallback = store.settings().ok().and_then(|s| list(s.get("podcast_voices")));
        return list(extra.get("hosts")).filter(|h| h.len() >= 2).or(fallback);
    }
    let cast = extra.get("cast")?;
    if cast.get("enabled").and_then(|e| e.as_bool()) == Some(true) {
        return list(cast.get("voices"));
    }
    None
}

pub fn speakers_for(state: &AppState, meta: &Value) -> Option<Vec<String>> {
    speakers_for_row(&state.store, meta)
}

fn doc_or_404(state: &AppState, doc_id: &str) -> Result<(Value, segment::Body), ApiResponse> {
    let meta = state.store.doc_row(doc_id).ok().flatten();
    let body = state.store.load_body(doc_id).ok().flatten();
    match (meta, body) {
        (Some(meta), Some(body)) => Ok((meta, body)),
        _ => Err(err(404, "No such document.")),
    }
}

fn doc_lang(meta: &Value, body: &segment::Body) -> String {
    let code = meta
        .get("extra")
        .and_then(|e| e.get("lang"))
        .and_then(|l| l.as_str())
        .unwrap_or("")
        .trim()
        .to_lowercase();
    if !code.is_empty() {
        return code;
    }
    let sample: String = body.segments.iter().take(400).map(|s| s.text.as_str()).collect::<Vec<_>>().join(" ");
    lang::detect(&sample)
}

async fn default_voice(state: &AppState, meta: &Value, body: &segment::Body) -> String {
    let fallback = state.default_voice();
    let code = doc_lang(meta, body);
    if code.is_empty() || code == "en" {
        return fallback;
    }
    if let Some((at, voice)) = state.lang_voice.lock().unwrap_or_else(|e| e.into_inner()).get(&code).cloned() {
        if now() - at < 86_400.0 {
            return voice;
        }
    }
    let core = state.core();
    let found = core.fish.voices("", &code, "", false, 1, 24).await;
    let Ok(found) = found else { return fallback };
    let items = found.get("items").and_then(|i| i.as_array()).cloned().unwrap_or_default();
    let primary: Vec<&Value> = items
        .iter()
        .filter(|v| v.get("lang").and_then(|l| l.as_array()).and_then(|a| a.first()).and_then(|l| l.as_str()) == Some(code.as_str()))
        .collect();
    let pick = primary.first().copied().or_else(|| items.first());
    let Some(id) = pick.and_then(|v| v.get("id")).and_then(|v| v.as_str()) else { return fallback };
    state
        .lang_voice
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(code, (now(), id.to_string()));
    id.to_string()
}

async fn voice_for_doc(state: &AppState, meta: &Value, body: &segment::Body, override_voice: &str) -> String {
    if !override_voice.is_empty() {
        return override_voice.to_string();
    }
    if let Some(v) = meta.get("voice").and_then(|v| v.as_str()).filter(|v| !v.is_empty()) {
        return v.to_string();
    }
    default_voice(state, meta, body).await
}

async fn doc_get(state: &AppState, doc_id: &str) -> ApiResponse {
    let (meta, body) = match doc_or_404(state, doc_id) {
        Ok(pair) => pair,
        Err(e) => return e,
    };
    let _ = state.store.update_doc(doc_id, &DocUpdate { opened: Some(now()), ..Default::default() });
    let voice = voice_for_doc(state, &meta, &body, "").await;
    let segments: Vec<Value> = body
        .segments
        .iter()
        .map(|s| json!({"i": s.i, "para": s.para, "o": s.o, "n": s.n, "role": s.role}))
        .collect();
    json_ok(json!({
        "doc": meta,
        "chapters": body.chapters,
        "paras": body.paras,
        "segments": segments,
        "bookmarks": state.store.bookmarks(doc_id).unwrap_or_default(),
        "voice_default": voice,
        "lang": doc_lang(&meta, &body),
    }))
}

fn doc_patch(state: &AppState, doc_id: &str, body: &Value) -> ApiResponse {
    if let Err(e) = doc_or_404(state, doc_id) {
        return e;
    }
    let upd = DocUpdate {
        title: body.get("title").and_then(|v| v.as_str()).map(str::to_string),
        author: body.get("author").and_then(|v| v.as_str()).map(str::to_string),
        voice: body.get("voice").and_then(|v| v.as_str()).map(str::to_string),
        opened: None,
    };
    if let Err(e) = state.store.update_doc(doc_id, &upd) {
        return err(500, format!("Could not save that ({e})."));
    }
    match state.store.doc_row(doc_id) {
        Ok(Some(row)) => ok(row),
        _ => err(404, "No such document."),
    }
}

fn doc_delete(state: &AppState, doc_id: &str) -> ApiResponse {
    if let Err(e) = doc_or_404(state, doc_id) {
        return e;
    }
    match state.store.delete_doc(doc_id) {
        Ok(_) => json_ok(json!({ "ok": true })),
        Err(e) => err(500, format!("Could not remove that ({e}).")),
    }
}

/// The absolute file behind `/audio/<name>`, so the Android queue player can hand the
/// native player a path instead of a URL.
fn audio_file(state: &AppState, url: &str) -> Option<String> {
    let name = Path::new(url).file_name()?.to_string_lossy().to_string();
    let path = state.store.audio_dir().join(name);
    path.is_file().then(|| path.to_string_lossy().to_string())
}

async fn segment_get(state: &AppState, doc_id: &str, i: &str, voice: &str, prefetch: i64) -> ApiResponse {
    let (meta, body) = match doc_or_404(state, doc_id) {
        Ok(pair) => pair,
        Err(e) => return e,
    };
    if !voice.is_empty() && !valid_voice(voice) {
        return err(400, "Bad voice id.");
    }
    let index: usize = match i.parse() {
        Ok(v) => v,
        Err(_) => return err(404, "No such segment."),
    };
    if index >= body.segments.len() {
        return err(404, "No such segment.");
    }
    let v = voice_for_doc(state, &meta, &body, voice).await;
    let speakers = speakers_for(state, &meta);
    let core = state.core();
    core.engine.prefetch(&body, index + 1, &v, prefetch.clamp(0, 6) as usize, speakers.clone());
    let entry = core.engine.segment_audio(&body, index, &v, speakers.as_deref()).await;
    let mut value = match entry {
        Ok(e) => serde_json::to_value(&e).unwrap_or(Value::Null),
        Err(e) => {
            return err(502, e.message);
        }
    };
    let failed = matches!(entry_status(&value), Some(s) if s == "error");
    if !failed {
        if let Some(url) = value.get("url").and_then(|u| u.as_str()) {
            if let Some(path) = audio_file(state, url) {
                if let Some(obj) = value.as_object_mut() {
                    obj.insert("file".into(), json!(path));
                }
            }
        }
    }
    let status = if failed { 502 } else { 200 };
    ApiResponse { status, json: value }
}

fn entry_status(v: &Value) -> Option<&str> {
    v.get("status").and_then(|s| s.as_str())
}

async fn ready(state: &AppState, doc_id: &str, start: i64, n: i64, voice: &str) -> ApiResponse {
    let (meta, body) = match doc_or_404(state, doc_id) {
        Ok(pair) => pair,
        Err(e) => return e,
    };
    if !voice.is_empty() && !valid_voice(voice) {
        return err(400, "Bad voice id.");
    }
    let v = voice_for_doc(state, &meta, &body, voice).await;
    let speakers = speakers_for(state, &meta);
    let core = state.core();
    let start = start.max(0) as usize;
    let end = (start + n.clamp(1, 400) as usize).min(body.segments.len());
    let states = core.engine.peek_range(&body, start, end, &v, speakers.as_deref());
    json_ok(json!({ "start": start, "states": states }))
}

fn progress_put(state: &AppState, doc_id: &str, body: &Value) -> ApiResponse {
    let (_, doc) = match doc_or_404(state, doc_id) {
        Ok(pair) => pair,
        Err(e) => return e,
    };
    let seg = body.get("seg").and_then(|v| v.as_i64()).unwrap_or(0).clamp(0, doc.segments.len().saturating_sub(1) as i64);
    let t = body.get("t").and_then(|v| v.as_f64()).unwrap_or(0.0).max(0.0);
    match state.store.set_progress(doc_id, seg, t) {
        Ok(_) => json_ok(json!({ "ok": true })),
        Err(e) => err(500, format!("Could not save the position ({e}).")),
    }
}

fn mark_add(state: &AppState, doc_id: &str, body: &Value) -> ApiResponse {
    let (_, doc) = match doc_or_404(state, doc_id) {
        Ok(pair) => pair,
        Err(e) => return e,
    };
    let seg = body.get("seg").and_then(|v| v.as_i64()).unwrap_or(-1);
    if seg < 0 || seg >= doc.segments.len() as i64 {
        return err(400, "No such segment.");
    }
    let para = doc.segments[seg as usize].para as i64;
    let note = body.get("note").and_then(|v| v.as_str()).unwrap_or("");
    match state.store.add_bookmark(doc_id, seg, para, note) {
        Ok(id) => json_ok(json!({ "id": id, "bookmarks": state.store.bookmarks(doc_id).unwrap_or_default() })),
        Err(e) => err(500, format!("Could not save the bookmark ({e}).")),
    }
}

fn mark_del(state: &AppState, doc_id: &str, bid: &str) -> ApiResponse {
    let Ok(bid) = bid.parse::<i64>() else { return err(400, "Bad bookmark id.") };
    match state.store.delete_bookmark(doc_id, bid) {
        Ok(_) => json_ok(json!({ "bookmarks": state.store.bookmarks(doc_id).unwrap_or_default() })),
        Err(e) => err(500, format!("Could not remove that bookmark ({e}).")),
    }
}

fn export(state: &AppState, doc_id: &str, body: &Value) -> ApiResponse {
    if let Err(e) = doc_or_404(state, doc_id) {
        return e;
    }
    let chapter = body.get("chapter").and_then(|v| v.as_i64()).map(|c| c.max(0) as usize);
    let voice = body.get("voice").and_then(|v| v.as_str()).map(str::to_string).filter(|v| !v.is_empty());
    let core = state.core();
    let job = core.jobs.start_export(doc_id, chapter, voice);
    json_ok(json!({ "job": job }))
}

// ---------------------------------------------------------------- discover

async fn discover(q: &str, page: u32) -> ApiResponse {
    match import::gutenberg_discover(q, page).await {
        Ok(page) => json_ok(json!({ "items": page.items, "next": page.next })),
        Err(e) => err(502, e.0),
    }
}

async fn discover_add(state: &AppState, body: &Value) -> ApiResponse {
    let Some(gid) = body.get("gid").and_then(|v| v.as_u64()) else { return err(400, "Send a book id.") };
    let source = import::gutenberg::gutenberg_url(gid);
    if let Ok(items) = state.store.list_docs() {
        if let Some(hit) = items.into_iter().find(|d| d.get("source").and_then(|s| s.as_str()) == Some(source.as_str())) {
            return ok(hit);
        }
    }
    match import::gutenberg_add(gid).await {
        Ok(mut doc) => {
            doc.source = source;
            match store_doc(state, &doc, None) {
                Ok(row) => ok(row),
                Err((status, message)) => err(status, message),
            }
        }
        Err(e) => err(422, e.0),
    }
}

// ---------------------------------------------------------------- voices

async fn voices(state: &AppState, q: &str, lang: &str, mine: &str, page: u32) -> ApiResponse {
    let mine = matches!(mine, "true" | "1" | "yes");
    let core = state.core();
    match core.fish.voices(q.chars().take(60).collect::<String>().as_str(), lang.chars().take(8).collect::<String>().as_str(), "", mine, page, 24).await {
        Ok(v) => ok(v),
        Err(e) => err(502, e.message),
    }
}

async fn one_voice(state: &AppState, id: &str) -> ApiResponse {
    if !valid_voice(id) {
        return err(400, "Bad voice id.");
    }
    let core = state.core();
    match core.fish.voice(id).await {
        Ok(v) => ok(v),
        Err(e) => err(502, e.message),
    }
}

// ---------------------------------------------------------------- keys

#[derive(Debug, Serialize)]
pub struct KeyResult {
    pub ok: bool,
    pub status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

impl KeyResult {
    fn good() -> KeyResult {
        KeyResult { ok: true, status: "ok", message: None }
    }
    fn bad(status: &'static str, message: &str) -> KeyResult {
        KeyResult { ok: false, status, message: Some(message.to_string()) }
    }
}

/// Validate a Fish key with one tiny free request, and store it only if it works.
/// The key is never echoed back and never logged.
#[tauri::command]
pub async fn set_fish_key(state: tauri::State<'_, Arc<AppState>>, key: String) -> Result<KeyResult, String> {
    let key = key.trim().to_string();
    if key.len() < 8 {
        return Ok(KeyResult::bad("empty", "Paste the key from your Fish Audio account."));
    }
    let probe = FishClient::new(&key);
    let result = match probe.check_key().await {
        KeyCheck::Ok => {
            state.secrets.set(FISH_KEY, &key)?;
            state.rebuild_core();
            KeyResult::good()
        }
        KeyCheck::WrongKey => KeyResult::bad("wrong_key", "That key was not accepted."),
        KeyCheck::NoFreeModel => KeyResult::bad("no_free", "Fish free voices are unavailable right now."),
        KeyCheck::Network => KeyResult::bad("network", "No internet connection to Fish Audio."),
    };
    Ok(result)
}

#[tauri::command]
pub fn has_fish_key(state: tauri::State<'_, Arc<AppState>>) -> bool {
    state.has_fish_key()
}

#[tauri::command]
pub fn clear_fish_key(state: tauri::State<'_, Arc<AppState>>) -> Value {
    state.secrets.clear(FISH_KEY);
    state.rebuild_core();
    json!({ "ok": true })
}

#[derive(Debug, Serialize)]
pub struct AiInfo {
    pub base_url: String,
    pub model: String,
    pub has_key: bool,
}

#[tauri::command]
pub fn get_ai_config(state: tauri::State<'_, Arc<AppState>>) -> AiInfo {
    let cfg = state.ai_config();
    AiInfo {
        base_url: cfg.base_url,
        model: cfg.model,
        has_key: state.secrets.get(AI_KEY).map(|k| !k.is_empty()).unwrap_or(false),
    }
}

async fn check_ai(http: &reqwest::Client, base_url: &str, key: &str) -> Result<(), String> {
    let base = base_url.trim().trim_end_matches('/');
    if base.is_empty() {
        return Err("Add the endpoint's base URL first.".into());
    }
    let resp = http
        .get(format!("{base}/models"))
        .bearer_auth(key)
        .send()
        .await
        .map_err(|e| if e.is_connect() || e.is_timeout() { "Could not reach that endpoint.".to_string() } else { format!("Could not reach that endpoint ({e}).") })?;
    let status = resp.status().as_u16();
    if (200..300).contains(&status) {
        Ok(())
    } else if status == 401 || status == 403 {
        Err("That key was not accepted.".into())
    } else {
        Err(format!("That endpoint answered HTTP {status}."))
    }
}

#[tauri::command]
pub async fn set_ai_key(state: tauri::State<'_, Arc<AppState>>, base_url: String, key: String, model: String) -> Result<KeyResult, String> {
    let key = key.trim().to_string();
    let cfg = AiConfig { base_url: base_url.trim().to_string(), model: model.trim().to_string() };
    if key.is_empty() {
        return Ok(KeyResult::bad("empty", "Paste the key for that endpoint."));
    }
    match check_ai(&state.http, &cfg.base_url, &key).await {
        Ok(()) => {
            state.secrets.set(AI_KEY, &key)?;
            state.save_ai(&cfg)?;
            *state.ai.write().unwrap_or_else(|e| e.into_inner()) = cfg;
            Ok(KeyResult::good())
        }
        Err(message) => Ok(KeyResult::bad("failed", &message)),
    }
}

#[tauri::command]
pub async fn test_ai_key(state: tauri::State<'_, Arc<AppState>>, base_url: String, key: String, model: String) -> Result<KeyResult, String> {
    let _ = model;
    let key = if key.trim().is_empty() {
        state.secrets.get(AI_KEY).unwrap_or_default()
    } else {
        key.trim().to_string()
    };
    let base = if base_url.trim().is_empty() { state.ai_config().base_url } else { base_url };
    match check_ai(&state.http, &base, &key).await {
        Ok(()) => Ok(KeyResult::good()),
        Err(message) => Ok(KeyResult::bad("failed", &message)),
    }
}

#[tauri::command]
pub fn clear_ai_key(state: tauri::State<'_, Arc<AppState>>) -> Value {
    state.secrets.clear(AI_KEY);
    let cfg = AiConfig::default();
    let _ = state.save_ai(&cfg);
    *state.ai.write().unwrap_or_else(|e| e.into_inner()) = cfg;
    json!({ "ok": true })
}

// ---------------------------------------------------------------- small app services

#[derive(Debug, Serialize)]
pub struct AppInfo {
    pub version: String,
    pub data_dir: String,
    pub platform: String,
    pub selftest: bool,
    /// Where the web view should fetch audio (loopback, desktop only).
    pub media_base: Option<String>,
}

#[tauri::command]
pub fn app_info(state: tauri::State<'_, Arc<AppState>>) -> AppInfo {
    AppInfo {
        version: env!("CARGO_PKG_VERSION").to_string(),
        data_dir: state.data_dir.to_string_lossy().to_string(),
        platform: state.platform.to_string(),
        selftest: selftest_enabled(),
        media_base: state.media_base.clone(),
    }
}

fn selftest_enabled() -> bool {
    cfg!(debug_assertions) && std::env::var("LORELEI_SELFTEST").map(|v| v == "1").unwrap_or(false)
}

/// Open a link in the system browser (the Fish key page on the first-run card).
#[tauri::command]
pub fn open_external(url: String) -> Result<(), String> {
    let url = url.trim().to_string();
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        return Err("Only web links can be opened.".into());
    }
    tauri_plugin_opener::open_url(url, None::<&str>).map_err(|e| format!("Could not open the browser ({e})."))
}

/// Open an exported MP3 or plugin export file (e.g., notes Markdown) with the system handler.
#[tauri::command]
pub fn open_export(state: tauri::State<'_, Arc<AppState>>, path: String) -> Result<(), String> {
    let exports = state.store.exports_dir();
    let features = state.data_dir.join("features");
    let candidate = PathBuf::from(&path);
    let canonical = candidate.canonicalize().map_err(|_| "That file is not there any more.".to_string())?;
    let exports_root = exports.canonicalize().unwrap_or(exports);
    let features_root = features.canonicalize().unwrap_or(features);
    if !canonical.starts_with(&exports_root) && !canonical.starts_with(&features_root) {
        return Err("Only exported files can be opened.".into());
    }
    tauri_plugin_opener::open_path(canonical, None::<&str>).map_err(|e| format!("Could not open that file ({e})."))
}

// ---------------------------------------------------------------- self-test (debug only)
//
// `LORELEI_SELFTEST=1` in a debug build turns the web view into a scripted run: it pastes
// the real key, imports a text, plays six seconds and exports an MP3, then writes a JSON
// report. Release builds do not contain these commands at all.

#[derive(Debug, Serialize)]
pub struct SelftestConfig {
    pub enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
}

#[cfg(debug_assertions)]
fn key_from_env_file() -> Option<String> {
    let home = std::env::var("HOME").ok()?;
    let raw = std::fs::read_to_string(Path::new(&home).join(".config/lorelei/env")).ok()?;
    for line in raw.lines() {
        let line = line.trim();
        let line = line.strip_prefix("export ").unwrap_or(line);
        if let Some(rest) = line.strip_prefix("FISH_API_KEY=") {
            let value = rest.trim().trim_matches('"').trim_matches('\'').to_string();
            if !value.is_empty() {
                return Some(value);
            }
        }
    }
    None
}

#[cfg(debug_assertions)]
#[tauri::command]
pub fn selftest_config() -> SelftestConfig {
    if !selftest_enabled() {
        return SelftestConfig { enabled: false, key: None };
    }
    let key = std::env::var("LORELEI_SELFTEST_KEY").ok().filter(|k| !k.trim().is_empty()).or_else(key_from_env_file);
    SelftestConfig { enabled: true, key }
}

#[cfg(debug_assertions)]
#[tauri::command]
pub fn selftest_stage(state: tauri::State<'_, Arc<AppState>>, stage: String, note: String) -> Result<String, String> {
    if !selftest_enabled() {
        return Err("self-test is off".into());
    }
    let path = state.data_dir.join("selftest-status.json");
    let body = json!({ "stage": stage, "note": note, "at": now() });
    std::fs::write(&path, serde_json::to_string_pretty(&body).unwrap_or_default()).map_err(|e| e.to_string())?;
    Ok(path.to_string_lossy().to_string())
}

#[cfg(debug_assertions)]
#[tauri::command]
pub fn selftest_report(state: tauri::State<'_, Arc<AppState>>, report: Value) -> Result<String, String> {
    if !selftest_enabled() {
        return Err("self-test is off".into());
    }
    let body = serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?;
    let path = state.data_dir.join("selftest-report.json");
    std::fs::write(&path, &body).map_err(|e| e.to_string())?;
    if let Ok(dir) = std::env::var("LORELEI_SELFTEST_OUT") {
        if !dir.trim().is_empty() {
            let _ = std::fs::create_dir_all(&dir);
            let _ = std::fs::write(Path::new(&dir).join("selftest-report.json"), &body);
        }
    }
    Ok(path.to_string_lossy().to_string())
}

#[cfg(debug_assertions)]
#[tauri::command]
pub fn selftest_quit(app: tauri::AppHandle) {
    if selftest_enabled() {
        app.exit(0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn voice_ids_are_thirty_two_lowercase_hex() {
        assert!(valid_voice("933563129e564b19a115bedd57b7406a"));
        assert!(!valid_voice("933563129E564B19A115BEDD57B7406A"));
        assert!(!valid_voice("933563129e564b19a115bedd57b7406"));
        assert!(!valid_voice(""));
    }

    #[test]
    fn secrets_fall_back_to_a_six_hundred_file() {
        let dir = tempfile::TempDir::new().unwrap();
        let secrets = Secrets::new(dir.path().to_path_buf());
        // pretend the keychain said no, so this is deterministic on any host
        *secrets.keychain.lock().unwrap() = Some(false);
        assert!(secrets.get("fish_api_key").is_none());
        secrets.set("fish_api_key", "sk-test-123").unwrap();
        assert_eq!(secrets.get("fish_api_key").as_deref(), Some("sk-test-123"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.path().join("secrets.json")).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "the key file must not be world readable");
        }
        secrets.clear("fish_api_key");
        assert!(secrets.get("fish_api_key").is_none());
    }

    #[test]
    fn imported_docs_become_segments_with_the_reference_kinds() {
        let doc = import::from_markdown("# A Short Book\n\nIt was a dark and stormy night. Then it cleared.\n\n> A quote.", "A Short Book").unwrap();
        let body = segment::build(&to_segment_doc(&doc), SEGMENT_CHARS);
        assert!(!body.segments.is_empty());
        assert_eq!(body.paras[0].kind, "h", "markdown headings stay headings");
        let texts: Vec<&str> = body.segments.iter().map(|s| s.text.as_str()).collect();
        assert!(texts.iter().any(|t| t.contains("dark and stormy night")), "{texts:?}");
        assert!(texts.iter().any(|t| t.contains("Then it cleared.")), "{texts:?}");
    }

    #[test]
    fn speakers_for_row_resolves_podcasts_and_enabled_casts_only() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = Store::open(dir.path().to_path_buf()).unwrap();
        let v0 = "11111111111111111111111111111111";
        let v1 = "22222222222222222222222222222222";
        let v2 = "33333333333333333333333333333333";
        let pod = json!({
            "kind": "podcast",
            "extra": { "hosts": [v0, v1] }
        });
        assert_eq!(speakers_for_row(&store, &pod), Some(vec![v0.into(), v1.into()]));

        let cast_on = json!({
            "kind": "epub",
            "extra": { "cast": { "enabled": true, "voices": [v0, v1, v2] } }
        });
        assert_eq!(speakers_for_row(&store, &cast_on), Some(vec![v0.into(), v1.into(), v2.into()]));

        let cast_off = json!({
            "kind": "epub",
            "extra": { "cast": { "enabled": false, "voices": [v0, v1] } }
        });
        assert_eq!(speakers_for_row(&store, &cast_off), None);
    }
}
