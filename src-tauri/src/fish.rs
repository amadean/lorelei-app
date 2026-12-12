//! Fish Audio client: free models only, word timings, voice catalog.
//!
//! Lorelei never sends a paid model id. Each request tries the free models in
//! order; a 402 (no credit) or 404 (model withdrawn) disables that model for the
//! process and moves to the next, so when Fish ends one free period the app keeps
//! working on the other without a restart.
//!
//! Port of `ref-python/fish.py`. The API key is passed in by the caller (the
//! keychain later); it is never read from a file and never logged.

use crate::align::Word;
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

pub const DEFAULT_BASE: &str = "https://api.fish.audio";
/// Free models only, tried in this order. A paid id is never sent.
pub const FREE_MODELS: [&str; 2] = ["s3-pro-free", "s2.1-pro-free"];
pub const COVER_CDN: &str = "https://public-platform.r2.fish.audio/";
/// Fish's own curated narrators, listed first when the user is browsing.
const CURATED_AUTHOR: &str = "d8b0991f96b44e489422ca2ddf0bd31d";

fn b64() -> base64::engine::general_purpose::GeneralPurpose {
    base64::engine::general_purpose::STANDARD
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FishError {
    pub status: Option<i64>,
    pub message: String,
    pub retry: bool,
}

impl FishError {
    pub fn new(status: Option<i64>, message: impl Into<String>) -> Self {
        FishError { status, message: message.into(), retry: false }
    }
    pub fn retryable(status: Option<i64>, message: impl Into<String>) -> Self {
        FishError { status, message: message.into(), retry: true }
    }
}

impl std::fmt::Display for FishError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for FishError {}

/// One segment of speech with its word timings.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Synth {
    pub audio: Vec<u8>,
    /// `[{text,start,end}]` in seconds, relative to this audio
    pub words: Vec<Word>,
    pub model: String,
    pub duration: f64,
}

#[derive(Debug, Clone, Default)]
pub struct SynthOptions {
    /// podcast hosts / character cast; wins over `voice`
    pub speakers: Option<Vec<String>>,
    pub prosody_speed: Option<f64>,
    pub temperature: Option<f64>,
    pub top_p: Option<f64>,
}

#[derive(Debug, Clone)]
pub struct RetryPolicy {
    pub attempts: u32,
    pub backoff_base: f64,
    pub backoff_jitter: f64,
    pub transport_base: f64,
    pub transport_jitter: f64,
    pub disable_for: f64,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        RetryPolicy {
            attempts: 3,
            backoff_base: 1.0,
            backoff_jitter: 0.3,
            transport_base: 0.6,
            transport_jitter: 0.2,
            disable_for: 6.0 * 3600.0,
        }
    }
}

/// The result of the first-run "Test key" button.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum KeyCheck {
    /// the key works and a free model answered
    Ok,
    /// Fish rejected the key (401/403)
    WrongKey,
    /// every free model refused (402/404): Fish ended the free tier
    NoFreeModel,
    /// Fish could not be reached, or answered with a server error
    Network,
}

struct ClientInner {
    http: reqwest::Client,
    base: String,
    key: String,
    free_models: Vec<String>,
    disabled: Mutex<HashMap<String, f64>>,
    voices: Mutex<HashMap<String, (f64, Value)>>,
    sem: tokio::sync::Semaphore,
    retry: RetryPolicy,
}

pub struct FishClient {
    inner: ClientInner,
}

fn now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn jitter(scale: f64) -> f64 {
    if scale <= 0.0 {
        return 0.0;
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as f64)
        .unwrap_or(0.0);
    (nanos / 1_000_000_000.0) * scale
}

impl FishClient {
    /// A client for `base_url` (defaults to `https://api.fish.audio`) with `api_key`.
    pub fn new(api_key: impl Into<String>) -> Self {
        Self::with_options(api_key, DEFAULT_BASE, FREE_MODELS.iter().map(|m| m.to_string()).collect(), 3, RetryPolicy::default())
    }

    pub fn with_options(
        api_key: impl Into<String>,
        base_url: impl Into<String>,
        free_models: Vec<String>,
        workers: usize,
        retry: RetryPolicy,
    ) -> Self {
        let key = api_key.into();
        let mut headers = reqwest::header::HeaderMap::new();
        if let Ok(mut v) = reqwest::header::HeaderValue::from_str(&format!("Bearer {key}")) {
            v.set_sensitive(true);
            headers.insert(reqwest::header::AUTHORIZATION, v);
        }
        headers.insert(reqwest::header::USER_AGENT, reqwest::header::HeaderValue::from_static("lorelei/0.1"));
        let http = reqwest::Client::builder()
            .default_headers(headers)
            .timeout(Duration::from_secs(180))
            .connect_timeout(Duration::from_secs(15))
            .build()
            .expect("reqwest client");
        let permits = workers.clamp(1, 5);
        FishClient {
            inner: ClientInner {
                http,
                base: base_url.into().trim_end_matches('/').to_string(),
                key,
                free_models,
                disabled: Mutex::new(HashMap::new()),
                voices: Mutex::new(HashMap::new()),
                sem: tokio::sync::Semaphore::new(permits),
                retry,
            },
        }
    }

    pub fn base(&self) -> &str {
        &self.inner.base
    }

    pub fn has_key(&self) -> bool {
        !self.inner.key.trim().is_empty()
    }

    /// The free models still believed to work, in order. When all are disabled the full list
    /// comes back so a long-running app retries instead of going silent.
    pub fn models_in_order(&self) -> Vec<String> {
        let t = now();
        let disabled = self.inner.disabled.lock().unwrap_or_else(|e| e.into_inner());
        let live: Vec<String> = self
            .inner
            .free_models
            .iter()
            .filter(|m| t - disabled.get(*m).copied().unwrap_or(0.0) > self.inner.retry.disable_for)
            .cloned()
            .collect();
        if live.is_empty() {
            self.inner.free_models.clone()
        } else {
            live
        }
    }

    pub fn disable(&self, model: &str) {
        self.inner
            .disabled
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(model.to_string(), now());
    }

    fn body(&self, text: &str, voice: Option<&str>, opts: &SynthOptions) -> Value {
        let mut body = json!({
            "text": text,
            "format": "mp3",
            "mp3_bitrate": 128,
            "latency": "balanced",
            "normalize": true,
            "chunk_length": 300,
        });
        let map = body.as_object_mut().expect("object");
        if let Some(t) = opts.temperature {
            map.insert("temperature".into(), json!(t));
        }
        if let Some(p) = opts.top_p {
            map.insert("top_p".into(), json!(p));
        }
        if let Some(speakers) = &opts.speakers {
            if !speakers.is_empty() {
                map.insert("reference_id".into(), json!(speakers));
            }
        } else if let Some(v) = voice {
            map.insert("reference_id".into(), json!(v));
        }
        if let Some(speed) = opts.prosody_speed {
            if (speed - 1.0).abs() > 0.01 {
                map.insert("prosody".into(), json!({"speed": speed, "volume": 0}));
            }
        }
        body
    }

    /// One segment of speech with word timings.
    pub async fn synthesize(&self, text: &str, voice: Option<&str>, opts: &SynthOptions) -> Result<Synth, FishError> {
        if !self.has_key() {
            return Err(FishError::new(None, "No Fish Audio key is configured."));
        }
        let body = self.body(text, voice, opts);
        let mut last: Option<FishError> = None;
        let _permit = self.inner.sem.acquire().await.expect("semaphore");
        for model in self.models_in_order() {
            for attempt in 0..self.inner.retry.attempts {
                let sent = self
                    .inner
                    .http
                    .post(format!("{}/v1/tts/stream/with-timestamp", self.inner.base))
                    .header("model", &model)
                    .header(reqwest::header::ACCEPT, "text/event-stream")
                    .json(&body)
                    .send()
                    .await;
                let resp = match sent {
                    Ok(r) => r,
                    Err(e) => {
                        last = Some(FishError::retryable(None, format!("Network error talking to Fish ({}).", transport_kind(&e))));
                        sleep(self.inner.retry.transport_base * 2f64.powi(attempt as i32) + jitter(self.inner.retry.transport_jitter)).await;
                        continue;
                    }
                };
                let status = resp.status().as_u16() as i64;
                if status == 200 {
                    let raw = resp.bytes().await.map_err(|e| FishError::retryable(None, format!("Network error talking to Fish ({}).", transport_kind(&e))))?;
                    let (audio, words, duration) = parse_sse(&String::from_utf8_lossy(&raw));
                    if audio.is_empty() {
                        last = Some(FishError::retryable(Some(200), "Fish returned no audio."));
                        sleep(0.5).await;
                        continue;
                    }
                    return Ok(Synth { audio, words, model, duration });
                }
                let msg = resp.text().await.unwrap_or_default().chars().take(300).collect::<String>();
                if status == 402 || status == 404 {
                    // no credit / model withdrawn: remember and move to the next free model
                    self.disable(&model);
                    last = Some(FishError::new(Some(status), msg));
                    break;
                }
                if status == 429 || status >= 500 {
                    last = Some(FishError::retryable(Some(status), msg));
                    sleep(self.inner.retry.backoff_base * 2f64.powi(attempt as i32) + jitter(self.inner.retry.backoff_jitter)).await;
                    continue;
                }
                return Err(FishError::new(Some(status), msg));
            }
        }
        Err(last.unwrap_or_else(|| FishError::new(None, "Fish Audio could not synthesize this text.")))
    }

    /// The first-run key check: one tiny free request.
    pub async fn check_key(&self) -> KeyCheck {
        if !self.has_key() {
            return KeyCheck::WrongKey;
        }
        let opts = SynthOptions::default();
        match self.synthesize("Hi.", None, &opts).await {
            Ok(_) => KeyCheck::Ok,
            Err(e) => match e.status {
                Some(401) | Some(403) => KeyCheck::WrongKey,
                Some(402) | Some(404) => KeyCheck::NoFreeModel,
                Some(429) => KeyCheck::Ok, // the key was accepted; we are only being throttled
                _ => KeyCheck::Network,
            },
        }
    }

    // ------------------------------------------------------------ voices

    fn cached_voice(&self, key: &str, max_age: f64) -> Option<Value> {
        let cache = self.inner.voices.lock().unwrap_or_else(|e| e.into_inner());
        cache.get(key).and_then(|(t, v)| if now() - t < max_age { Some(v.clone()) } else { None })
    }

    fn store_voice(&self, key: String, v: Value) {
        let t = now();
        let mut cache = self.inner.voices.lock().unwrap_or_else(|e| e.into_inner());
        if cache.len() > 256 {
            cache.retain(|k, (at, _)| {
                let ttl = if k.starts_with("v:") { 86_400.0 } else { 1800.0 };
                t - *at < ttl
            });
            if cache.len() > 512 {
                cache.clear();
            }
        }
        cache.insert(key, (t, v));
    }

    /// Fish's voice library, paged and searchable. `tag` narrows by a voice tag (e.g. `narration`).
    #[allow(clippy::too_many_arguments)]
    pub async fn voices(&self, query: &str, language: &str, tag: &str, mine: bool, page: u32, size: u32) -> Result<Value, FishError> {
        let key = format!("{query}\u{0}{language}\u{0}{tag}\u{0}{mine}\u{0}{page}\u{0}{size}");
        if let Some(hit) = self.cached_voice(&key, 1800.0) {
            return Ok(hit);
        }
        let mut params: Vec<(&str, String)> =
            vec![("page_size", size.to_string()), ("page_number", page.to_string()), ("sort_by", "task_count".into())];
        if mine {
            params.push(("self", "true".into()));
        }
        if !query.is_empty() {
            params.push(("title", query.to_string()));
        }
        if !language.is_empty() {
            params.push(("language", language.to_string()));
        }
        if !tag.is_empty() {
            params.push(("tag", tag.to_string()));
        }
        if query.is_empty() && !mine {
            params.push(("author_id", CURATED_AUTHOR.to_string()));
        }
        let resp = self
            .inner
            .http
            .get(format!("{}/model", self.inner.base))
            .query(&params)
            .send()
            .await
            .map_err(|e| FishError::new(None, format!("Network error talking to Fish ({}).", transport_kind(&e))))?;
        let status = resp.status().as_u16() as i64;
        if status != 200 {
            let msg: String = resp.text().await.unwrap_or_default().chars().take(200).collect();
            return Err(FishError::new(Some(status), msg));
        }
        let data: Value = resp.json().await.map_err(|e| FishError::new(Some(200), e.to_string()))?;
        let items: Vec<Value> = data
            .get("items")
            .and_then(|i| i.as_array())
            .map(|a| a.iter().map(|m| voice_dict(m, mine)).collect())
            .unwrap_or_default();
        let out = json!({"total": data.get("total").and_then(|t| t.as_i64()).unwrap_or(0), "items": items});
        self.store_voice(key, out.clone());
        Ok(out)
    }

    /// One voice's full card.
    pub async fn voice(&self, voice_id: &str) -> Result<Value, FishError> {
        let key = format!("v:{voice_id}");
        if let Some(hit) = self.cached_voice(&key, 86_400.0) {
            return Ok(hit);
        }
        let resp = self
            .inner
            .http
            .get(format!("{}/model/{voice_id}", self.inner.base))
            .send()
            .await
            .map_err(|e| FishError::new(None, format!("Network error talking to Fish ({}).", transport_kind(&e))))?;
        let status = resp.status().as_u16() as i64;
        if status != 200 {
            let msg: String = resp.text().await.unwrap_or_default().chars().take(200).collect();
            return Err(FishError::new(Some(status), msg));
        }
        let data: Value = resp.json().await.map_err(|e| FishError::new(Some(200), e.to_string()))?;
        let v = voice_dict(&data, false);
        self.store_voice(key, v.clone());
        Ok(v)
    }
}

fn transport_kind(e: &reqwest::Error) -> &'static str {
    if e.is_timeout() {
        "timeout"
    } else if e.is_connect() {
        "connect"
    } else {
        "request"
    }
}

async fn sleep(secs: f64) {
    if secs > 0.0 {
        tokio::time::sleep(Duration::from_secs_f64(secs)).await;
    }
}

/// The public shape of a Fish model record.
pub fn voice_dict(m: &Value, mine: bool) -> Value {
    let sample = m
        .get("samples")
        .and_then(|s| s.as_array())
        .and_then(|a| a.first())
        .cloned()
        .unwrap_or_else(|| json!({}));
    let cover = m.get("cover_image").and_then(|c| c.as_str()).filter(|c| !c.is_empty());
    let tags: Vec<Value> = m
        .get("tags")
        .and_then(|t| t.as_array())
        .map(|a| a.iter().take(6).cloned().collect())
        .unwrap_or_default();
    let description: String = m
        .get("description")
        .and_then(|d| d.as_str())
        .unwrap_or("")
        .chars()
        .take(160)
        .collect();
    json!({
        "id": m.get("_id").cloned().unwrap_or(Value::Null),
        "title": m.get("title").cloned().unwrap_or(Value::Null),
        "lang": m.get("languages").cloned().unwrap_or_else(|| json!([])),
        "tags": tags,
        "description": description,
        "cover": cover.map(|c| format!("{COVER_CDN}{c}")),
        "sample": sample.get("audio").cloned().unwrap_or(Value::Null),
        "uses": m.get("task_count").cloned().unwrap_or(Value::Null),
        "author": m.get("author").and_then(|a| a.get("nickname")).cloned().unwrap_or(Value::Null),
        "mine": mine,
    })
}

/// Parse Fish's SSE stream into `(mp3 bytes, words, duration seconds)`.
///
/// The audio chunks concatenate; the alignment of each chunk is cumulative for that chunk, so
/// we keep the last alignment seen per `chunk_seq` and offset its words by
/// `chunk_audio_offset_sec`.
pub fn parse_sse(raw: &str) -> (Vec<u8>, Vec<Word>, f64) {
    let mut audio: Vec<u8> = Vec::new();
    let mut latest: BTreeMap<i64, Value> = BTreeMap::new();
    for line in raw.lines() {
        let Some(rest) = line.strip_prefix("data:") else { continue };
        let payload = rest.trim();
        if payload.is_empty() || payload == "[DONE]" {
            continue;
        }
        let Ok(mut event) = serde_json::from_str::<Value>(payload) else { continue };
        let Some(obj) = event.as_object_mut() else { continue };
        if let Some(chunk) = obj.remove("audio_base64").and_then(|c| c.as_str().map(str::to_string)) {
            if !chunk.is_empty() {
                if let Ok(bytes) = b64().decode(chunk.as_bytes()) {
                    audio.extend_from_slice(&bytes);
                }
            }
        }
        if obj.get("alignment").map(|a| a.is_object()).unwrap_or(false) {
            let seq = obj.get("chunk_seq").and_then(|v| v.as_i64()).unwrap_or(0);
            latest.insert(seq, event.clone());
        }
    }
    let mut words: Vec<Word> = Vec::new();
    let mut duration = 0.0f64;
    for (_seq, ev) in latest {
        let off = ev.get("chunk_audio_offset_sec").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let Some(al) = ev.get("alignment") else { continue };
        let al_dur = al.get("audio_duration").and_then(|v| v.as_f64()).unwrap_or(0.0);
        duration = duration.max(off + al_dur);
        for w in al.get("segments").and_then(|s| s.as_array()).cloned().unwrap_or_default() {
            let text = w.get("text").map(|t| t.as_str().unwrap_or("").to_string()).unwrap_or_default();
            let start = w.get("start").and_then(|v| v.as_f64()).unwrap_or(0.0);
            let end = w.get("end").and_then(|v| v.as_f64()).unwrap_or(0.0);
            words.push(Word::new(&text, start + off, end + off));
        }
    }
    (audio, words, duration)
}

/// A process-wide default client, for callers that do not build their own.
pub fn shared_client(key: impl Into<String>) -> &'static FishClient {
    static CLIENT: OnceLock<FishClient> = OnceLock::new();
    CLIENT.get_or_init(|| FishClient::new(key))
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn b64(bytes: &[u8]) -> String {
        base64::engine::general_purpose::STANDARD.encode(bytes)
    }

    /// A captured two-chunk stream: the alignment of each chunk is cumulative for that chunk.
    fn sample_sse() -> String {
        let c0 = json!({
            "audio_base64": b64(b"ID3\x04\x00\x00\x00\x00\x00\x00AAA"),
            "chunk_seq": 0,
            "chunk_audio_offset_sec": 0.0,
            "alignment": {"audio_duration": 1.2, "segments": [
                {"text": "Hello", "start": 0.0, "end": 0.5},
                {"text": "there", "start": 0.5, "end": 1.2}
            ]}
        });
        let c1 = json!({
            "audio_base64": b64(b"BBB"),
            "chunk_seq": 1,
            "chunk_audio_offset_sec": 1.2,
            "alignment": {"audio_duration": 0.7, "segments": [
                {"text": "how", "start": 0.0, "end": 0.4},
                {"text": "are", "start": 0.4, "end": 0.7}
            ]}
        });
        // a stray event without audio or alignment, plus the terminator
        format!("event: chunk\ndata: {c0}\n\ndata: {c1}\n\ndata: [DONE]\n\n")
    }

    #[test]
    fn sse_parsing_concatenates_audio_and_offsets_alignment() {
        let (audio, words, duration) = parse_sse(&sample_sse());
        assert_eq!(audio.len(), 13 + 3);
        assert_eq!(audio[..3], *b"ID3");
        assert_eq!(duration, 1.9);
        let got: Vec<(String, f64, f64)> = words.iter().map(|w| (w.text.clone(), w.start, w.end)).collect();
        assert_eq!(
            got,
            vec![
                ("Hello".to_string(), 0.0, 0.5),
                ("there".to_string(), 0.5, 1.2),
                ("how".to_string(), 1.2, 1.6),
                ("are".to_string(), 1.6, 1.9),
            ]
        );
    }

    #[test]
    fn sse_keeps_the_last_alignment_per_chunk_seq() {
        let first = json!({
            "audio_base64": b64(b"X"),
            "chunk_seq": 0, "chunk_audio_offset_sec": 0.0,
            "alignment": {"audio_duration": 0.5, "segments": [{"text": "one", "start": 0.0, "end": 0.5}]}
        });
        let last = json!({
            "audio_base64": b64(b"Y"),
            "chunk_seq": 0, "chunk_audio_offset_sec": 0.0,
            "alignment": {"audio_duration": 2.5, "segments": [{"text": "one", "start": 0.0, "end": 2.5}]}
        });
        let raw = format!("data: {first}\ndata: {last}\n");
        let (audio, words, duration) = parse_sse(&raw);
        assert_eq!(audio, b"XY");
        assert_eq!(words.len(), 1);
        assert_eq!(duration, 2.5);
    }

    #[tokio::test]
    async fn model_falls_back_on_402() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/tts/stream/with-timestamp"))
            .and(header("model", "s3-pro-free"))
            .respond_with(ResponseTemplate::new(402).set_body_string("no credit"))
            .mount(&server)
            .await;
        let ok_body = sample_sse();
        Mock::given(method("POST"))
            .and(path("/v1/tts/stream/with-timestamp"))
            .and(header("model", "s2.1-pro-free"))
            .respond_with(ResponseTemplate::new(200).set_body_string(ok_body))
            .mount(&server)
            .await;

        let c = FishClient::with_options("k", server.uri(), FREE_MODELS.iter().map(|s| s.to_string()).collect(), 1, RetryPolicy::default());
        let out = c.synthesize("Hello there how are", Some("v1"), &SynthOptions::default()).await.unwrap();
        assert_eq!(out.model, "s2.1-pro-free");
        assert!(!out.audio.is_empty());
        // s3 is disabled for six hours, so the next call goes straight to s2.1
        assert_eq!(c.models_in_order(), vec!["s2.1-pro-free".to_string()]);
    }

    #[tokio::test]
    async fn rate_limit_is_retried_then_succeeds() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/tts/stream/with-timestamp"))
            .respond_with(ResponseTemplate::new(429).set_body_string("slow down"))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/tts/stream/with-timestamp"))
            .respond_with(ResponseTemplate::new(200).set_body_string(sample_sse()))
            .mount(&server)
            .await;
        let retry = RetryPolicy { backoff_base: 0.001, backoff_jitter: 0.0, ..RetryPolicy::default() };
        let c = FishClient::with_options("k", server.uri(), FREE_MODELS.iter().map(|s| s.to_string()).collect(), 1, retry);
        let out = c.synthesize("Hello there how are", None, &SynthOptions::default()).await.unwrap();
        assert_eq!(out.model, "s3-pro-free");
        assert!(!out.words.is_empty());
    }

    #[tokio::test]
    async fn paid_models_are_never_sent() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/tts/stream/with-timestamp"))
            .respond_with(ResponseTemplate::new(200).set_body_string(sample_sse()))
            .mount(&server)
            .await;
        let c = FishClient::with_options("k", server.uri(), FREE_MODELS.iter().map(|s| s.to_string()).collect(), 1, RetryPolicy::default());
        let _ = c.synthesize("Hello there how are", None, &SynthOptions::default()).await.unwrap();
        let reqs = server.received_requests().await.unwrap();
        for r in reqs {
            let model = r.headers.get("model").map(|v| v.to_str().unwrap().to_string()).unwrap_or_default();
            assert!(model.ends_with("-free"), "sent a non-free model: {model}");
        }
    }

    #[tokio::test]
    async fn key_check_maps_statuses() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/tts/stream/with-timestamp"))
            .respond_with(ResponseTemplate::new(401).set_body_string("bad key"))
            .mount(&server)
            .await;
        let c = FishClient::with_options("bad", server.uri(), FREE_MODELS.iter().map(|s| s.to_string()).collect(), 1, RetryPolicy::default());
        assert_eq!(c.check_key().await, KeyCheck::WrongKey);

        let server2 = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/tts/stream/with-timestamp"))
            .respond_with(ResponseTemplate::new(402).set_body_string("no credit"))
            .mount(&server2)
            .await;
        let c2 = FishClient::with_options("k", server2.uri(), FREE_MODELS.iter().map(|s| s.to_string()).collect(), 1, RetryPolicy::default());
        assert_eq!(c2.check_key().await, KeyCheck::NoFreeModel);

        let server3 = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/tts/stream/with-timestamp"))
            .respond_with(ResponseTemplate::new(200).set_body_string(sample_sse()))
            .mount(&server3)
            .await;
        let c3 = FishClient::with_options("k", server3.uri(), FREE_MODELS.iter().map(|s| s.to_string()).collect(), 1, RetryPolicy::default());
        assert_eq!(c3.check_key().await, KeyCheck::Ok);
    }

    #[test]
    fn voices_are_shaped_like_the_reference() {
        let m = json!({
            "_id": "abc", "title": "Sarah", "languages": ["en"], "tags": ["narration", "calm", "a", "b", "c", "d", "e"],
            "description": "x".repeat(200), "cover_image": "cover.png", "samples": [{"audio": "https://x/s.mp3"}],
            "task_count": 42, "author": {"nickname": "Fish"}
        });
        let v = voice_dict(&m, true);
        assert_eq!(v["id"], "abc");
        assert_eq!(v["cover"], format!("{COVER_CDN}cover.png"));
        assert_eq!(v["tags"].as_array().unwrap().len(), 6);
        assert_eq!(v["description"].as_str().unwrap().chars().count(), 160);
        assert_eq!(v["sample"], "https://x/s.mp3");
        assert_eq!(v["author"], "Fish");
        assert_eq!(v["mine"], true);
    }

    #[tokio::test]
    async fn voices_query_hits_the_model_endpoint_with_the_documented_params() {
        use wiremock::matchers::query_param;
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/model"))
            .and(query_param("page_size", "24"))
            .and(query_param("page_number", "1"))
            .and(query_param("sort_by", "task_count"))
            .and(query_param("title", "Sarah"))
            .and(query_param("language", "en"))
            .and(query_param("tag", "narration"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "total": 1,
                "items": [{"_id": "x", "title": "Sarah", "languages": ["en"]}]
            })))
            .mount(&server)
            .await;
        let c = FishClient::with_options("k", server.uri(), FREE_MODELS.iter().map(|s| s.to_string()).collect(), 1, RetryPolicy::default());
        let out = c.voices("Sarah", "en", "narration", false, 1, 24).await.unwrap();
        assert_eq!(out["total"], 1);
        assert_eq!(out["items"][0]["id"], "x");
        assert_eq!(out["items"][0]["mine"], false);
    }

    #[tokio::test]
    async fn one_voice_is_fetched_by_id() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/model/abc"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"_id": "abc", "title": "Sarah"})))
            .mount(&server)
            .await;
        let c = FishClient::with_options("k", server.uri(), FREE_MODELS.iter().map(|s| s.to_string()).collect(), 1, RetryPolicy::default());
        let v = c.voice("abc").await.unwrap();
        assert_eq!(v["id"], "abc");
        // served from the 24 h cache the second time, with no second request
        let v2 = c.voice("abc").await.unwrap();
        assert_eq!(v2["title"], "Sarah");
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }
}
