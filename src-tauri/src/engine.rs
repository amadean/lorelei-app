//! Synthesis engine: cache, single-flight, prefetch.
//!
//! `segment_audio(body, i, voice)` returns the audio entry for one segment,
//! synthesizing it once and caching it on disk forever (keyed by voice + spoken
//! text, so the same sentence in another document is free). The player asks for a
//! segment and the engine quietly prepares the next few, which is how playback
//! stays gapless without ever generating a whole book up front.
//!
//! Port of `ref-python/engine.py`.

use crate::align::MappedWord;
use crate::fish::{FishClient, FishError, SynthOptions};
use crate::segment::Body;
use crate::speech::{self, Spoken};
use crate::store::{audio_key, CachedAudio, Store};
use serde::Serialize;
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

pub const PREFETCH: usize = 3;
/// How long a failed synthesis is remembered, so a broken passage is not retried in a loop.
pub const FAILURE_TTL: f64 = 20.0;

/// The answer for one segment: the audio file plus word timings on the shown text.
#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum SegmentEntry {
    Ready {
        i: usize,
        status: &'static str,
        url: String,
        duration: f64,
        model: String,
        voice: String,
        words: Vec<MappedWord>,
    },
    Error {
        i: usize,
        status: &'static str,
        error: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        http: Option<i64>,
    },
}

impl SegmentEntry {
    pub fn is_ready(&self) -> bool {
        matches!(self, SegmentEntry::Ready { .. })
    }
    pub fn status(&self) -> &'static str {
        match self {
            SegmentEntry::Ready { status, .. } => status,
            SegmentEntry::Error { status, .. } => status,
        }
    }
    pub fn url(&self) -> Option<&str> {
        match self {
            SegmentEntry::Ready { url, .. } => Some(url),
            _ => None,
        }
    }
}

/// Everything needed to synthesize one segment, resolved without touching the network.
pub struct Resolved {
    pub i: usize,
    pub sp: Spoken,
    pub voice: String,
    pub key: String,
    pub preset: Option<Map<String, Value>>,
}

pub struct Engine {
    pub store: Arc<Store>,
    pub fish: Arc<FishClient>,
    inflight: Mutex<HashSet<String>>,
    locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    failures: Mutex<HashMap<String, (f64, String)>>,
}

fn now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn round3(x: f64) -> f64 {
    (x * 1000.0).round() / 1000.0
}

/// The voice a segment is spoken in: its cast member when it has a role, else the narrator.
pub fn voice_for_seg(seg: &crate::segment::Segment, voice: &str, speakers: Option<&[String]>) -> String {
    if let (Some(speakers), Some(role)) = (speakers, seg.role) {
        if role >= 0 && (role as usize) < speakers.len() && !speakers[role as usize].is_empty() {
            return speakers[role as usize].clone();
        }
    }
    voice.to_string()
}

impl Engine {
    pub fn new(store: Arc<Store>, fish: Arc<FishClient>) -> Self {
        Engine {
            store,
            fish,
            inflight: Mutex::new(HashSet::new()),
            locks: Mutex::new(HashMap::new()),
            failures: Mutex::new(HashMap::new()),
        }
    }

    fn preset(&self, voice: &str) -> Option<Map<String, Value>> {
        let presets = self.store.presets().unwrap_or_default();
        match presets.get(voice) {
            Some(Value::Object(m)) if !m.is_empty() => Some(m.clone()),
            _ => None,
        }
    }

    fn spoken(&self, seg: &crate::segment::Segment, lex: &std::collections::BTreeMap<String, String>) -> Spoken {
        speech::prepare(&seg.text, Some(lex), &seg.cue)
    }

    /// Resolve segment `i` to its spoken text, voice, cache key and delivery preset.
    pub fn resolve(&self, body: &Body, i: usize, voice: &str, speakers: Option<&[String]>) -> Option<Resolved> {
        let seg = body.segments.get(i)?;
        let lex = self.store.doc_lexicon(body.doc.as_deref()).unwrap_or_default();
        let sp = self.spoken(seg, &lex);
        let v = voice_for_seg(seg, voice, speakers);
        let preset = self.preset(&v);
        let key = audio_key(&v, &sp.text, preset.as_ref());
        Some(Resolved { i, sp, voice: v, key, preset })
    }

    fn entry(&self, seg: &crate::segment::Segment, cached: &CachedAudio, sp: &Spoken) -> SegmentEntry {
        let words = speech::map_words(&seg.text, sp, &cached.words);
        SegmentEntry::Ready {
            i: seg.i,
            status: "ready",
            url: format!("/audio/{}", cached.file),
            duration: round3(cached.duration),
            model: cached.model.clone(),
            voice: cached.voice.clone(),
            words,
        }
    }

    fn failure(&self, key: &str) -> Option<String> {
        let f = self.failures.lock().unwrap_or_else(|e| e.into_inner());
        f.get(key).and_then(|(t, msg)| if now() - t < FAILURE_TTL { Some(msg.clone()) } else { None })
    }

    fn record_failure(&self, key: &str, msg: &str) {
        let t = now();
        let mut failures = self.failures.lock().unwrap_or_else(|e| e.into_inner());
        if failures.len() > 128 {
            failures.retain(|_, (at, _)| t - *at < FAILURE_TTL);
        }
        failures.insert(key.to_string(), (t, msg.chars().take(240).collect()));
    }

    fn is_inflight(&self, key: &str) -> bool {
        self.inflight.lock().unwrap_or_else(|e| e.into_inner()).contains(key)
    }

    fn lock_for(&self, key: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self.locks.lock().unwrap_or_else(|e| e.into_inner());
        if locks.len() > 256 {
            locks.retain(|_, v| Arc::strong_count(v) > 1);
        }
        locks.entry(key.to_string()).or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))).clone()
    }

    fn synth_options(preset: &Option<Map<String, Value>>) -> SynthOptions {
        let mut opts = SynthOptions::default();
        if let Some(p) = preset {
            opts.temperature = p.get("temperature").and_then(|v| v.as_f64());
            opts.top_p = p.get("top_p").and_then(|v| v.as_f64());
        }
        opts
    }

    /// The audio entry for segment `i`, synthesizing it once (single-flight) and caching it.
    pub async fn segment_audio(
        &self,
        body: &Body,
        i: usize,
        voice: &str,
        speakers: Option<&[String]>,
    ) -> Result<SegmentEntry, FishError> {
        let seg = body
            .segments
            .get(i)
            .ok_or_else(|| FishError::new(None, format!("No such segment: {i}")))?
            .clone();
        let resolved = self
            .resolve(body, i, voice, speakers)
            .ok_or_else(|| FishError::new(None, format!("No such segment: {i}")))?;
        let key = resolved.key.clone();

        if let Ok(Some(hit)) = self.store.get_audio(&key) {
            return Ok(self.entry(&seg, &hit, &resolved.sp));
        }
        if let Some(msg) = self.failure(&key) {
            return Ok(SegmentEntry::Error { i, status: "error", error: msg, http: None });
        }

        // Single-flight: whoever holds the key's lock synthesizes; the rest wait and then
        // find the cached result (or the failure memo).
        let lock = self.lock_for(&key);
        let _guard = lock.lock().await;

        if let Ok(Some(hit)) = self.store.get_audio(&key) {
            return Ok(self.entry(&seg, &hit, &resolved.sp));
        }
        if let Some(msg) = self.failure(&key) {
            return Ok(SegmentEntry::Error { i, status: "error", error: msg, http: None });
        }

        self.inflight.lock().unwrap_or_else(|e| e.into_inner()).insert(key.clone());
        let opts = Self::synth_options(&resolved.preset);
        let result = self.fish.synthesize(&resolved.sp.text, Some(&resolved.voice), &opts).await;
        self.inflight.lock().unwrap_or_else(|e| e.into_inner()).remove(&key);

        match result {
            Ok(synth) => {
                let cached = self
                    .store
                    .put_audio(&key, &synth.audio, &synth.words, synth.duration, &synth.model, &resolved.voice, resolved.sp.text.chars().count())
                    .map_err(|e| FishError::new(None, format!("Could not cache the audio ({e}).")))?;
                self.failures.lock().unwrap_or_else(|e| e.into_inner()).remove(&key);
                Ok(self.entry(&seg, &cached, &resolved.sp))
            }
            Err(e) => {
                let msg: String = e.message.chars().take(240).collect();
                self.record_failure(&key, &msg);
                Ok(SegmentEntry::Error { i, status: "error", error: msg, http: e.status })
            }
        }
    }

    /// Fire-and-forget synthesis of the next `n` segments.
    pub fn prefetch(self: &Arc<Self>, body: &Body, start: usize, voice: &str, n: usize, speakers: Option<Vec<String>>) {
        let end = (start + n).min(body.segments.len());
        for j in start..end {
            let me = Arc::clone(self);
            let body = body.clone();
            let voice = voice.to_string();
            let speakers = speakers.clone();
            tokio::spawn(async move {
                let _ = me.segment_audio(&body, j, &voice, speakers.as_deref()).await;
            });
        }
    }

    /// `"ready" | "pending" | "missing"` without starting work.
    pub fn peek(&self, body: &Body, i: usize, voice: &str, speakers: Option<&[String]>) -> &'static str {
        let Some(resolved) = self.resolve(body, i, voice, speakers) else { return "missing" };
        if let Ok(Some(_)) = self.store.get_audio(&resolved.key) {
            return "ready";
        }
        if self.is_inflight(&resolved.key) {
            "pending"
        } else {
            "missing"
        }
    }

    /// Batch version of [`Engine::peek`] for `[start..end)`: loads the lexicon, presets,
    /// SQLite cache membership, and inflight set once instead of per segment.
    pub fn peek_range(&self, body: &Body, start: usize, end: usize, voice: &str, speakers: Option<&[String]>) -> Vec<&'static str> {
        let end = end.min(body.segments.len());
        if start >= end {
            return Vec::new();
        }
        let lex = self.store.doc_lexicon(body.doc.as_deref()).unwrap_or_default();
        let presets = self.store.presets().unwrap_or_default();
        let mut keys = Vec::with_capacity(end - start);
        for seg in &body.segments[start..end] {
            let sp = self.spoken(seg, &lex);
            let v = voice_for_seg(seg, voice, speakers);
            let preset = match presets.get(&v) {
                Some(Value::Object(m)) if !m.is_empty() => Some(m),
                _ => None,
            };
            keys.push(audio_key(&v, &sp.text, preset));
        }
        let ready = self.store.existing_audio_keys(&keys).unwrap_or_default();
        let inflight = self.inflight.lock().unwrap_or_else(|e| e.into_inner());
        keys.iter()
            .map(|k| {
                if ready.contains(k) {
                    "ready"
                } else if inflight.contains(k) {
                    "pending"
                } else {
                    "missing"
                }
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::segment::{build, Block, Chapter, Doc};
    use crate::store::DocMeta;
    use tempfile::TempDir;

    fn body(text: &str) -> Body {
        let doc = Doc {
            title: "T".into(),
            author: String::new(),
            kind: "txt".into(),
            source: String::new(),
            chapters: vec![Chapter::new("One", vec![Block::new("p", text)])],
        };
        build(&doc, 420)
    }

    fn engine(dir: &TempDir) -> Engine {
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let fish = Arc::new(FishClient::with_options("k", "http://127.0.0.1:9", vec!["s3-pro-free".into()], 1, Default::default()));
        Engine::new(store, fish)
    }

    #[test]
    fn book_only_pronunciations_reach_the_engine() {
        let dir = TempDir::new().unwrap();
        let eng = engine(&dir);
        let store = eng.store.clone();
        let one = Body {
            chapters: vec![],
            paras: vec![],
            segments: vec![crate::segment::Segment {
                i: 0,
                para: 0,
                o: 0,
                n: 13,
                text: "Filby smiled.".into(),
                kind: "p".into(),
                role: None,
                cue: String::new(),
            }],
            chars: 13,
            minutes: 0.1,
            doc: None,
        };
        let meta = DocMeta { title: "A".into(), kind: "txt".into(), ..Default::default() };
        store.save_doc("book-a", &meta, &one).unwrap();
        store.save_doc("book-b", &DocMeta { title: "B".into(), ..meta.clone() }, &one).unwrap();

        // without the feature table the global lexicon is used and nothing breaks
        assert!(store.doc_lexicon(Some("book-a")).unwrap().is_empty());
        store
            .lock()
            .execute_batch("create table pronounce_book (doc text, word text, say text, created real, primary key (doc, word));")
            .unwrap();
        store
            .lock()
            .execute("insert into pronounce_book values ('book-a', 'Filby', 'Fill-bee', 0)", [])
            .unwrap();
        let mut lex = std::collections::BTreeMap::new();
        lex.insert("smiled".to_string(), "smiled".to_string());
        store.put_lexicon(&lex).unwrap();

        let body_a = store.load_body("book-a").unwrap().unwrap();
        let body_b = store.load_body("book-b").unwrap().unwrap();
        let v = "v".repeat(32);
        let spoken_a = eng.resolve(&body_a, 0, &v, None).unwrap().sp.text;
        let spoken_b = eng.resolve(&body_b, 0, &v, None).unwrap().sp.text;
        assert!(spoken_a.contains("Fill-bee") && !spoken_a.contains("Filby"), "{spoken_a}");
        assert!(spoken_b.contains("Filby") && !spoken_b.contains("Fill-bee"), "{spoken_b}");
        // different text -> different cache key
        assert_eq!(eng.peek(&body_a, 0, &v, None), "missing");
        // the runtime tag never lands on disk
        store.save_doc("book-a", &meta, &body_a).unwrap();
        let on_disk = std::fs::read_to_string(dir.path().join("docs").join("book-a.json")).unwrap();
        assert!(!on_disk.contains("\"_doc\""), "{on_disk}");
    }

    #[test]
    fn voice_for_seg_follows_roles() {
        let mut seg = crate::segment::Segment {
            i: 0,
            para: 0,
            o: 0,
            n: 1,
            text: "x".into(),
            kind: "p".into(),
            role: Some(1),
            cue: String::new(),
        };
        let speakers = vec!["a".to_string(), "b".to_string()];
        assert_eq!(voice_for_seg(&seg, "narrator", Some(&speakers)), "b");
        seg.role = Some(5);
        assert_eq!(voice_for_seg(&seg, "narrator", Some(&speakers)), "narrator");
        seg.role = None;
        assert_eq!(voice_for_seg(&seg, "narrator", Some(&speakers)), "narrator");
        assert_eq!(voice_for_seg(&seg, "narrator", None), "narrator");
    }

    #[test]
    fn cache_hit_returns_the_entry_without_the_network() {
        let dir = TempDir::new().unwrap();
        let eng = engine(&dir);
        let b = body("Hello there.");
        let v = "v".repeat(32);
        let resolved = eng.resolve(&b, 0, &v, None).unwrap();
        let words = vec![crate::align::Word::new("Hello", 0.0, 0.4), crate::align::Word::new("there", 0.4, 0.8)];
        eng.store.put_audio(&resolved.key, b"ID3mp3", &words, 0.8, "s3-pro-free", &v, 12).unwrap();
        assert_eq!(eng.peek(&b, 0, &v, None), "ready");
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let entry = rt.block_on(eng.segment_audio(&b, 0, &v, None)).unwrap();
        match entry {
            SegmentEntry::Ready { url, duration, words, .. } => {
                assert_eq!(url, format!("/audio/{}.mp3", resolved.key));
                assert_eq!(duration, 0.8);
                assert_eq!(words.len(), 2);
                assert_eq!(words[0].s, Some(0));
            }
            other => panic!("{other:?}"),
        }
    }

    // ------------------------------------------------------------ against a mock Fish server

    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn sse_with_audio() -> String {
        use base64::Engine as _;
        let audio = base64::engine::general_purpose::STANDARD.encode(b"ID3fake-mp3-bytes");
        serde_json::json!({
            "audio_base64": audio,
            "chunk_seq": 0,
            "chunk_audio_offset_sec": 0.0,
            "alignment": {"audio_duration": 1.0, "segments": [
                {"text": "Hello", "start": 0.0, "end": 0.5},
                {"text": "there", "start": 0.5, "end": 1.0}
            ]}
        })
        .to_string()
    }

    async fn mock_engine(dir: &TempDir, server: &MockServer) -> Engine {
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let fish = Arc::new(FishClient::with_options("k", server.uri(), vec!["s3-pro-free".into()], 1, Default::default()));
        Engine::new(store, fish)
    }

    #[tokio::test]
    async fn two_requests_for_one_segment_synthesize_once() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/tts/stream/with-timestamp"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(format!("data: {}\n\ndata: [DONE]\n\n", sse_with_audio()))
                    .set_delay(std::time::Duration::from_millis(150)),
            )
            .mount(&server)
            .await;
        let dir = TempDir::new().unwrap();
        let eng = mock_engine(&dir, &server).await;
        let b = body("Hello there.");
        let v = "v".repeat(32);
        let (a, c) = tokio::join!(eng.segment_audio(&b, 0, &v, None), eng.segment_audio(&b, 0, &v, None));
        assert!(a.unwrap().is_ready());
        assert!(c.unwrap().is_ready());
        assert_eq!(server.received_requests().await.unwrap().len(), 1, "single-flight let two requests through");
    }

    #[tokio::test]
    async fn a_failure_is_remembered_for_twenty_seconds() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/tts/stream/with-timestamp"))
            .respond_with(ResponseTemplate::new(400).set_body_string("bad text"))
            .mount(&server)
            .await;
        let dir = TempDir::new().unwrap();
        let eng = mock_engine(&dir, &server).await;
        let b = body("Hello there.");
        let v = "v".repeat(32);
        let first = eng.segment_audio(&b, 0, &v, None).await.unwrap();
        assert_eq!(first.status(), "error");
        let second = eng.segment_audio(&b, 0, &v, None).await.unwrap();
        assert_eq!(second.status(), "error");
        // the second answer came from the memo, not from Fish
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }
}
