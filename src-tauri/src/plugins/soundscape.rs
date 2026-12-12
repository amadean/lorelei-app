//! Soundscape: an ambience bed under the narration, chosen from each chapter's mood.
//!
//! Every scene is synthesised in the browser with the Web Audio API, so there are no audio
//! files anywhere; this plugin only decides which scene belongs to which chapter. A job asks
//! the language model once per chapter (the first 3000 characters are plenty to set a mood)
//! for a scene from the fixed list and an intensity, then stores the answer in the document's
//! `extra.soundscape`. Answers are validated: an unknown scene or a wild intensity is never
//! stored as-is.
//!
//! Port of `ref-python/features/soundscape.py`. The manual scenes (the catalogue and the
//! stored moods) work without an AI model; only the mood job needs one, and answers
//! `409` with [`NO_LLM`] when Settings has no model.

use super::kit::{BoxFuture, Kit, Plugin, Reply, Request, NO_LLM};
use crate::segment::Body;
use serde_json::{json, Value};

pub const CHARS: usize = 3000;
pub const MAX_CHAPTERS: usize = 40;
pub const DEFAULT_INTENSITY: f64 = 0.4;

/// One entry of the scene catalogue. `use_for` is serialised as `use`, which tells the model
/// what the scene is for; the browser has the matching generator in
/// `ui/assets/features/soundscape-audio.js` (same ids, same order).
pub struct Scene {
    pub id: &'static str,
    pub label: &'static str,
    pub hint: &'static str,
    pub use_for: &'static str,
}

pub const SCENES: [Scene; 10] = [
    Scene { id: "rain", label: "Rain", hint: "Steady rain on a window", use_for: "storms, grief, waiting, a grey afternoon" },
    Scene { id: "fireplace", label: "Fireplace", hint: "Low embers and soft crackle", use_for: "a warm room, comfort, an intimate story being told" },
    Scene { id: "ocean", label: "Ocean", hint: "Slow waves breaking and drawing back", use_for: "the sea, distance, longing, slow time" },
    Scene { id: "forest", label: "Forest", hint: "Leaves, air and distant birds", use_for: "daylight outdoors, walking, a green and living world" },
    Scene { id: "cafe", label: "Cafe", hint: "A room of low conversation", use_for: "company, a public room, ordinary life going on" },
    Scene { id: "night", label: "Night", hint: "Crickets in warm darkness", use_for: "night outdoors, heat, sleeplessness, being watched" },
    Scene { id: "library", label: "Library", hint: "The quiet of a reading room", use_for: "calm exposition, study, a neutral bed for plain prose" },
    Scene { id: "pad-d", label: "Drone in D", hint: "A soft score, low and grave", use_for: "dread, awe, the sublime, a serious turn" },
    Scene { id: "pad-a", label: "Drone in A", hint: "A soft score, open and bright", use_for: "wonder, tenderness, a hopeful passage" },
    Scene { id: "pad-f", label: "Drone in F", hint: "A soft score, warm and still", use_for: "memory, elegy, the end of something" },
];

fn scene_json(s: &Scene) -> Value {
    json!({ "id": s.id, "label": s.label, "hint": s.hint, "use": s.use_for })
}

fn catalog() -> Value {
    Value::Array(SCENES.iter().map(scene_json).collect())
}

/// Loose names a model may reach for instead of the exact id.
fn alias(key: &str) -> Option<&'static str> {
    Some(match key {
        "fire" | "fire-place" | "hearth" | "crackling" => "fireplace",
        "sea" | "waves" | "beach" | "surf" => "ocean",
        "rainfall" | "rainstorm" | "storm" | "thunder" => "rain",
        "birds" | "woods" | "nature" | "jungle" => "forest",
        "cafe-murmur" | "coffee-shop" | "restaurant" | "crowd" => "cafe",
        "crickets" | "nighttime" | "dark" | "insects" => "night",
        "room" | "room-tone" | "study" | "quiet" | "silence" => "library",
        "drone" | "pad" | "music" | "score" | "strings" => "pad-d",
        "pad-d-minor" => "pad-d",
        "pad-a-minor" => "pad-a",
        "pad-f-major" => "pad-f",
        _ => return None,
    })
}

// ---------------------------------------------------------------- validation

/// A scene id from a model answer, or `None` when it is not one of ours.
pub fn coerce_scene(value: Option<&Value>) -> Option<&'static str> {
    let raw = value?.as_str()?;
    let key = raw.trim().to_lowercase().replace('_', "-").replace(' ', "-");
    if let Some(id) = alias(&key) {
        return Some(id);
    }
    if let Some(s) = SCENES.iter().find(|s| s.id == key) {
        return Some(s.id);
    }
    // "rain (light)" or "scene: ocean" still name a scene, while "nightmare"/"rainbow"/"cafeteria" do not.
    let tokens: Vec<&str> = key
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|t| !t.is_empty())
        .collect();
    SCENES
        .iter()
        .find(|s| {
            if s.id.contains('-') {
                let parts: Vec<&str> = s.id.split('-').collect();
                tokens.windows(parts.len()).any(|w| w == parts.as_slice())
            } else {
                tokens.iter().any(|t| *t == s.id)
            }
        })
        .map(|s| s.id)
}

/// `0..1`, rounded to two places; anything unusable becomes the default.
pub fn clamp_intensity(value: Option<&Value>) -> f64 {
    let parsed = match value {
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::String(s)) => s.trim().parse::<f64>().ok(),
        Some(Value::Bool(b)) => Some(if *b { 1.0 } else { 0.0 }),
        _ => None,
    };
    match parsed {
        Some(f) if !f.is_nan() => round2(f.clamp(0.0, 1.0)),
        _ => DEFAULT_INTENSITY,
    }
}

fn round2(x: f64) -> f64 {
    (x * 100.0).round() / 100.0
}

/// Truthiness as Python's `or` sees it.
fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|f| f != 0.0).unwrap_or(true),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

fn short_string(v: &Value, limit: usize) -> String {
    let s = match v {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    };
    s.chars().take(limit).collect()
}

/// One stored mood from a model answer, or `None` when the answer cannot be used.
pub fn coerce_mood(data: &Value, title: &str, chapter: usize) -> Option<Value> {
    let mut d = data;
    if let Value::Array(items) = d {
        d = items.first()?;
    }
    if let Value::Object(map) = d {
        if !map.contains_key("scene") {
            for key in ["mood", "chapter", "result", "answer"] {
                if let Some(Value::Object(_)) = map.get(key) {
                    d = &map[key];
                    break;
                }
            }
        }
    }
    let Value::Object(map) = d else { return None };
    let scene = coerce_scene(map.get("scene"))?;
    let why = ["why", "reason"]
        .iter()
        .find_map(|k| map.get(*k).filter(|v| truthy(v)))
        .map(|v| short_string(v, 120))
        .unwrap_or_default();
    Some(json!({
        "chapter": chapter,
        "title": title.chars().take(120).collect::<String>(),
        "scene": scene,
        "intensity": clamp_intensity(map.get("intensity")),
        "why": why,
    }))
}

// ---------------------------------------------------------------- prompts

/// `(first paragraph, one past the last)` for every chapter.
pub fn chapter_spans(body: &Body) -> Vec<(usize, usize)> {
    let mut out = Vec::with_capacity(body.chapters.len());
    for (c, ch) in body.chapters.iter().enumerate() {
        let p1 = body.chapters.get(c + 1).map(|n| n.para).unwrap_or(body.paras.len());
        out.push((ch.para, p1));
    }
    out
}

/// The readable start of one chapter, at most `limit` characters.
pub fn chapter_text(body: &Body, p0: usize, p1: usize, limit: usize) -> String {
    let mut parts: Vec<&str> = Vec::new();
    let mut total = 0usize;
    for p in p0..p1.min(body.paras.len()) {
        let para = &body.paras[p];
        if para.skip {
            continue;
        }
        let text = para.text.trim();
        if text.is_empty() {
            continue;
        }
        parts.push(text);
        total += text.chars().count() + 2;
        if total >= limit {
            break;
        }
    }
    parts.join("\n\n").chars().take(limit).collect()
}

fn scene_list_text() -> String {
    SCENES.iter().map(|s| format!("- {}: {}. For {}.", s.id, s.hint, s.use_for)).collect::<Vec<_>>().join("\n")
}

pub fn build_messages(doc_title: &str, chapter: usize, of: usize, title: &str, text: &str) -> Value {
    let system = "You choose the background ambience for one chapter of an audiobook. Pick exactly one \
                  scene from the list and an intensity between 0 and 1. The ambience sits far under a \
                  spoken voice: it sets a mood and never competes with the words. Plain prose usually \
                  wants a quiet bed (library, rain). Answer with JSON only.";
    let titled = if title.trim().is_empty() { "untitled" } else { title };
    let user = format!(
        "Book: \"{doc_title}\". Chapter {} of {of}, titled \"{titled}\".\n\nScenes:\n{}\n\n\
         Chapter text (first {CHARS} characters):\n{text}\n\n\
         Return {{\"scene\": \"<one id from the list>\", \"intensity\": <number 0 to 1>, \
         \"why\": \"<eight words at most>\"}}.",
        chapter + 1,
        scene_list_text()
    );
    json!([
        { "role": "system", "content": system },
        { "role": "user", "content": user },
    ])
}

// ---------------------------------------------------------------- document plumbing

fn stored(meta: &Value) -> Value {
    meta.get("extra")
        .and_then(|e| e.get("soundscape"))
        .filter(|v| v.is_object())
        .cloned()
        .unwrap_or_else(|| json!({}))
}

// ---------------------------------------------------------------- the job

/// Score up to `limit` chapters and store the result on the document. Returns the doc id.
///
/// `progress(detail, fraction)` is called as chapters are read. The whole chapter walk, the
/// answer validation and the stored payload live here so the job closure stays thin.
pub async fn score<F>(kit: &Kit, doc_id: &str, limit: usize, progress: F) -> Result<String, String>
where
    F: Fn(&str, f64),
{
    let Some((meta, body)) = kit.doc(doc_id) else { return Err("That document is not in the library.".into()) };
    let all = chapter_spans(&body);
    if all.is_empty() {
        return Err("This document has no chapters to score.".into());
    }
    let spans: Vec<(usize, usize)> = all.iter().copied().take(limit.max(1)).collect();
    let doc_title = meta.get("title").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let mut moods: Vec<Value> = Vec::new();
    let mut skipped = 0usize;
    let mut last = String::new();
    for (idx, (p0, p1)) in spans.iter().copied().enumerate() {
        let title = body.chapters.get(idx).map(|c| c.title.trim().to_string()).unwrap_or_default();
        progress(
            &format!("Listening to chapter {} of {}", idx + 1, spans.len()),
            0.03 + 0.92 * idx as f64 / spans.len() as f64,
        );
        let text = chapter_text(&body, p0, p1, CHARS);
        if text.trim().is_empty() {
            skipped += 1;
            continue;
        }
        let messages = build_messages(&doc_title, idx, spans.len(), &title, &text);
        match kit.llm_json(messages, 160, 0.4).await {
            Ok(data) => match coerce_mood(&data, &title, idx) {
                Some(mood) => moods.push(mood),
                None => skipped += 1,
            },
            Err(e) => {
                last = e.0.chars().take(200).collect();
                skipped += 1;
            }
        }
    }
    if moods.is_empty() {
        return Err(if last.is_empty() { "The language model did not choose a scene for any chapter.".into() } else { last });
    }
    progress("Saving the scenes", 0.97);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    let payload = json!({
        "created": now,
        "scenes": moods,
        "skipped": skipped,
        "chapters": spans.len(),
        "of": all.len(),
    });
    let mut values = serde_json::Map::new();
    values.insert("soundscape".into(), payload);
    kit.set_doc_extra(doc_id, values)?;
    Ok(doc_id.to_string())
}

// ---------------------------------------------------------------- routes

pub fn plugin() -> Plugin {
    Plugin { name: "soundscape", title: "Soundscape", web: true, css: true, schema: "", handle }
}

fn handle<'a>(kit: &'a Kit, req: Request<'a>) -> BoxFuture<'a, Reply> {
    Box::pin(async move {
        match (req.method, req.parts.as_slice()) {
            ("GET", ["scenes"]) => Reply::ok(json!({ "scenes": catalog() })),
            ("POST", [doc_id, "moods"]) => start(kit, doc_id, req.body).await,
            ("GET", [doc_id, "moods"]) => moods(kit, doc_id),
            ("DELETE", [doc_id, "moods"]) => clear(kit, doc_id),
            _ => Reply::not_found(),
        }
    })
}

async fn start(kit: &Kit, doc_id: &str, body: &Value) -> Reply {
    if kit.doc(doc_id).is_none() {
        return Reply::err(404, "That document is not in the library.");
    }
    let want = body
        .get("chapters")
        .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)))
        .unwrap_or(0);
    let limit = if want <= 0 { MAX_CHAPTERS } else { (want as usize).clamp(1, MAX_CHAPTERS) };
    if !kit.has_llm() {
        return Reply::err(409, NO_LLM);
    }
    let owned = doc_id.to_string();
    let kit2 = kit.clone();
    let job = kit.start_job("soundscape", Some(doc_id), move |p| {
        let kit2 = kit2.clone();
        let id = owned.clone();
        async move { score(&kit2, &id, limit, |detail, fraction| p.set(detail, fraction)).await }
    });
    Reply::ok(json!({ "job": job, "doc": doc_id, "chapters": limit }))
}

fn moods(kit: &Kit, doc_id: &str) -> Reply {
    let Some((meta, _)) = kit.doc(doc_id) else { return Reply::err(404, "That document is not in the library.") };
    let sc = stored(&meta);
    let items = sc.get("scenes").filter(|v| v.is_array()).cloned().unwrap_or_else(|| json!([]));
    Reply::ok(json!({
        "doc": doc_id,
        "scenes": items,
        "created": sc.get("created").and_then(|v| v.as_f64()).unwrap_or(0.0),
        "chapters": sc.get("chapters").and_then(|v| v.as_i64()).unwrap_or(0),
        "of": sc.get("of").and_then(|v| v.as_i64()).unwrap_or(0),
        "skipped": sc.get("skipped").and_then(|v| v.as_i64()).unwrap_or(0),
        "catalog": catalog(),
    }))
}

fn clear(kit: &Kit, doc_id: &str) -> Reply {
    if kit.doc(doc_id).is_none() {
        return Reply::err(404, "That document is not in the library.");
    }
    let mut values = serde_json::Map::new();
    values.insert("soundscape".into(), Value::Null);
    match kit.set_doc_extra(doc_id, values) {
        Ok(_) => Reply::ok(json!({ "ok": true, "doc": doc_id })),
        Err(e) => Reply::err(500, e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::AppState;
    use crate::import::{Block, Chapter, Doc, DocKind};
    use crate::plugins::{self, kit::{Kit, Request}};
    use crate::store::JobRow;
    use serde_json::{json, Value};
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    pub(crate) async fn call_async(kit: &Kit, method: &str, path: &str, body: Value) -> (u16, Value) {
        let parts: Vec<&str> = path.trim_matches('/').split('/').collect();
        let q = HashMap::new();
        let req = Request { method, parts: parts[1..].to_vec(), query: &q, body: &body, files: vec![] };
        let reply = plugins::route(kit, parts[0], req).await.expect("plugin exists");
        (reply.status, reply.json)
    }

    fn kit_on(dir: &tempfile::TempDir) -> Kit {
        Kit::new(AppState::new(dir.path().to_path_buf()).unwrap().into_shared())
    }

    /// A real state whose AI endpoint is a mock server; answers are served in order.
    async fn kit_with_llm(answers: Vec<Answer>) -> (MockServer, tempfile::TempDir, Kit) {
        let server = MockServer::start().await;
        let queue = Arc::new(Mutex::new(std::collections::VecDeque::from(answers)));
        let q = queue.clone();
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(move |_req: &wiremock::Request| {
                // Like the Python fixture: the last answer repeats once the list runs out.
                let next = {
                    let mut q = q.lock().unwrap();
                    if q.len() > 1 {
                        q.pop_front()
                    } else {
                        q.front().cloned()
                    }
                }
                .unwrap_or(Answer::Json("{}".into()));
                match next {
                    Answer::Json(content) => ResponseTemplate::new(200)
                        .set_body_json(json!({ "choices": [{ "message": { "content": content } }] })),
                    Answer::Status(code) => ResponseTemplate::new(code).set_body_string("nope"),
                }
            })
            .mount(&server)
            .await;
        let dir = tempfile::TempDir::new().unwrap();
        std::fs::write(dir.path().join("ai.json"), json!({ "base_url": server.uri(), "model": "test" }).to_string()).unwrap();
        std::fs::write(dir.path().join("secrets.json"), json!({ "ai_api_key": "test-key" }).to_string()).unwrap();
        let state = AppState::new(dir.path().to_path_buf()).unwrap().into_shared();
        (server, dir, Kit::new(state))
    }

    #[derive(Clone)]
    enum Answer {
        Json(String),
        Status(u16),
    }

    fn mood(scene: &str, intensity: f64) -> Answer {
        Answer::Json(json!({ "scene": scene, "intensity": intensity }).to_string())
    }

    fn book(title: &str) -> Doc {
        Doc {
            title: title.into(),
            author: "A. Writer".into(),
            kind: DocKind::Txt,
            source: "test".into(),
            ..Doc::default()
        }
        .with_chapters(vec![
            Chapter::new(
                "I. The Start",
                vec![
                    Block::h("I. The Start"),
                    Block::p("The machine stood in the corner of the room, humming."),
                    Block::p("Nobody knew what it would do next."),
                    Block::p("A footnote nobody reads.").skipped(),
                ],
            ),
            Chapter::new("II. The Rain", vec![Block::h("II. The Rain"), Block::p("It rained for three days without stopping.")]),
            Chapter::new("III. The Sea", vec![Block::h("III. The Sea"), Block::p("At last the water came into view, grey and endless.")]),
        ])
    }

    trait WithChapters {
        fn with_chapters(self, chapters: Vec<Chapter>) -> Doc;
    }
    impl WithChapters for Doc {
        fn with_chapters(mut self, chapters: Vec<Chapter>) -> Doc {
            self.chapters = chapters;
            self
        }
    }

    fn save(kit: &Kit, doc: Doc) -> String {
        kit.save_new_doc(&doc, None).unwrap()["id"].as_str().unwrap().to_string()
    }

    async fn wait_job(kit: &Kit, job: &str) -> JobRow {
        for _ in 0..2000 {
            if let Some(row) = kit.store().job(job).unwrap() {
                if row.status == "done" || row.status == "error" {
                    return row;
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("the job never finished");
    }

    fn soundscape_of(kit: &Kit, doc: &str) -> Value {
        let (meta, _) = kit.doc(doc).unwrap();
        stored(&meta)
    }

    // ------------------------------------------------------------ validation

    #[test]
    fn scene_ids_are_the_ones_the_browser_can_build() {
        let ids: Vec<&str> = SCENES.iter().map(|s| s.id).collect();
        assert_eq!(ids, ["rain", "fireplace", "ocean", "forest", "cafe", "night", "library", "pad-d", "pad-a", "pad-f"]);
        assert!(SCENES.iter().all(|s| !s.hint.is_empty() && !s.use_for.is_empty() && !s.label.is_empty()));
    }

    #[test]
    fn coerce_scene_accepts_ours() {
        let table = [
            ("rain", "rain"),
            (" RAIN ", "rain"),
            ("Rain", "rain"),
            ("fire", "fireplace"),
            ("sea", "ocean"),
            ("crickets", "night"),
            ("room tone", "library"),
            ("drone", "pad-d"),
            ("pad-f-major", "pad-f"),
            ("rain (light)", "rain"),
            ("ocean waves", "ocean"),
        ];
        for (value, want) in table {
            assert_eq!(coerce_scene(Some(&json!(value))), Some(want), "value {value:?}");
        }
    }

    #[test]
    fn coerce_scene_rejects_everything_else() {
        for value in [
            json!("thunderstorm"),
            json!("nightmare"),
            json!("rainbow"),
            json!("cafeteria"),
            json!("raindrop"),
            json!(""),
            json!("  "),
            Value::Null,
            json!(7),
            json!(["rain"]),
            json!("purple noise"),
        ] {
            assert_eq!(coerce_scene(Some(&value)), None, "value {value:?}");
        }
        assert_eq!(coerce_scene(None), None);
    }

    #[test]
    fn intensity_is_clamped() {
        let table: [(Value, f64); 8] = [
            (json!(0.5), 0.5),
            (json!("0.25"), 0.25),
            (json!(3), 1.0),
            (json!(-2), 0.0),
            (Value::Null, 0.4),
            (json!("loud"), 0.4),
            (json!(f64::NAN), 0.4),
            (json!(0.876), 0.88),
        ];
        for (value, want) in table {
            assert_eq!(clamp_intensity(Some(&value)), want, "value {value:?}");
        }
    }

    #[test]
    fn a_mood_is_built_from_loose_answers() {
        let wrapped = json!({ "mood": { "scene": "sea", "intensity": 5, "reason": "the sea" } });
        let m = coerce_mood(&wrapped, "III. The Sea", 2).unwrap();
        assert_eq!(m["scene"], "ocean");
        assert_eq!(m["intensity"], 1.0);
        assert_eq!(m["why"], "the sea");
        assert_eq!(m["chapter"], 2);
        assert_eq!(m["title"], "III. The Sea");
        let listed = json!([{ "scene": "rain" }]);
        assert_eq!(coerce_mood(&listed, "x", 0).unwrap()["intensity"], 0.4);
        assert!(coerce_mood(&json!({ "scene": "???" }), "x", 0).is_none());
        assert!(coerce_mood(&json!("not json"), "x", 0).is_none());
    }

    // ------------------------------------------------------------ the job

    #[tokio::test]
    async fn moods_job_scores_every_chapter() {
        let (_server, _dir, kit) = kit_with_llm(vec![
            Answer::Json(json!({ "scene": "library", "intensity": 0.3, "why": "quiet start" }).to_string()),
            mood("Rain", 1.7),
            mood("sea", 0.6),
        ])
        .await;
        let id = save(&kit, book("A Small Book"));
        let (status, out) = call_async(&kit, "POST", &format!("soundscape/{id}/moods"), json!({})).await;
        assert_eq!(status, 200, "{out}");
        assert_eq!(out["chapters"], 40);
        let job = wait_job(&kit, out["job"].as_str().unwrap()).await;
        assert_eq!(job.status, "done", "{job:?}");
        assert_eq!(job.result, id);

        let sc = soundscape_of(&kit, &id);
        let scenes = sc["scenes"].as_array().unwrap();
        assert_eq!(scenes.iter().map(|m| m["chapter"].as_i64().unwrap()).collect::<Vec<_>>(), [0, 1, 2]);
        assert_eq!(scenes.iter().map(|m| m["scene"].as_str().unwrap()).collect::<Vec<_>>(), ["library", "rain", "ocean"]);
        assert_eq!(scenes.iter().map(|m| m["intensity"].as_f64().unwrap()).collect::<Vec<_>>(), [0.3, 1.0, 0.6]);
        assert_eq!(
            scenes.iter().map(|m| m["title"].as_str().unwrap()).collect::<Vec<_>>(),
            ["I. The Start", "II. The Rain", "III. The Sea"]
        );
        assert_eq!(sc["skipped"], 0);
        assert_eq!(sc["chapters"], 3);
        assert_eq!(sc["of"], 3);

        let (status, got) = call_async(&kit, "GET", &format!("soundscape/{id}/moods"), Value::Null).await;
        assert_eq!(status, 200);
        assert_eq!(got["scenes"].as_array().unwrap().len(), 3);
        assert_eq!(got["catalog"].as_array().unwrap().len(), SCENES.len());
    }

    #[tokio::test]
    async fn prompt_offers_the_scenes_and_grounds_the_chapter() {
        let (server, _dir, kit) = kit_with_llm(vec![mood("library", 0.2)]).await;
        let id = save(&kit, book("A Small Book"));
        let (_, out) = call_async(&kit, "POST", &format!("soundscape/{id}/moods"), json!({ "chapters": 1 })).await;
        wait_job(&kit, out["job"].as_str().unwrap()).await;

        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        let body: Value = serde_json::from_slice(&requests[0].body).unwrap();
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages[0]["role"], "system");
        let user = messages.last().unwrap()["content"].as_str().unwrap();
        for scene in SCENES.iter() {
            assert!(user.contains(scene.id), "prompt is missing {}", scene.id);
        }
        assert!(user.contains("The machine stood in the corner of the room"));
        assert!(!user.contains("A footnote nobody reads"), "skipped paragraphs are never sent");
        assert!(!user.contains("II. The Rain"), "only this chapter");
    }

    #[tokio::test]
    async fn chapter_text_is_capped_at_3000_characters() {
        let long_para = format!("{}UNIQUETAILEND", "The desert went on and on. ".repeat(400));
        let (server, _dir, kit) = kit_with_llm(vec![mood("pad-d", 0.5)]).await;
        let doc = Doc { title: "Long".into(), kind: DocKind::Txt, ..Doc::default() }
            .with_chapters(vec![Chapter::new("One", vec![Block::p(long_para)])]);
        let id = save(&kit, doc);
        let (_, out) = call_async(&kit, "POST", &format!("soundscape/{id}/moods"), json!({})).await;
        wait_job(&kit, out["job"].as_str().unwrap()).await;

        let requests = server.received_requests().await.unwrap();
        let body: Value = serde_json::from_slice(&requests[0].body).unwrap();
        let user = body["messages"].as_array().unwrap().last().unwrap()["content"].as_str().unwrap().to_string();
        let text = user.split("Chapter text (first 3000 characters):").nth(1).unwrap();
        assert!(text.chars().count() < 3400, "{}", text.chars().count());
        assert!(text.contains("The desert went on and on."));
        assert!(!user.contains("UNIQUETAILEND"), "text past 3000 characters was sent");
    }

    #[tokio::test]
    async fn a_junk_answer_is_skipped_and_the_rest_are_kept() {
        let (_server, _dir, kit) =
            kit_with_llm(vec![mood("library", 0.3), mood("a thunderstorm at midnight", 0.4), mood("ocean", 0.5)]).await;
        let id = save(&kit, book("A Small Book"));
        let (_, out) = call_async(&kit, "POST", &format!("soundscape/{id}/moods"), json!({})).await;
        let job = wait_job(&kit, out["job"].as_str().unwrap()).await;
        assert_eq!(job.status, "done", "{job:?}");
        let sc = soundscape_of(&kit, &id);
        let chapters: Vec<i64> = sc["scenes"].as_array().unwrap().iter().map(|m| m["chapter"].as_i64().unwrap()).collect();
        assert_eq!(chapters, [0, 2]);
        assert_eq!(sc["skipped"], 1);
    }

    #[tokio::test]
    async fn a_gateway_failure_skips_that_chapter() {
        let (_server, _dir, kit) =
            kit_with_llm(vec![Answer::Status(402), mood("rain", 0.4), mood("forest", 0.4)]).await;
        let id = save(&kit, book("A Small Book"));
        let (_, out) = call_async(&kit, "POST", &format!("soundscape/{id}/moods"), json!({})).await;
        let job = wait_job(&kit, out["job"].as_str().unwrap()).await;
        assert_eq!(job.status, "done", "{job:?}");
        let sc = soundscape_of(&kit, &id);
        let chapters: Vec<i64> = sc["scenes"].as_array().unwrap().iter().map(|m| m["chapter"].as_i64().unwrap()).collect();
        assert_eq!(chapters, [1, 2]);
        assert_eq!(sc["skipped"], 1);
    }

    #[tokio::test]
    async fn nothing_usable_fails_the_job_and_stores_nothing() {
        let (_server, _dir, kit) = kit_with_llm(vec![
            mood("???", 0.2),
            Answer::Json("not json".into()),
            Answer::Json(json!({ "nope": 1 }).to_string()),
        ])
        .await;
        let id = save(&kit, book("A Small Book"));
        let (_, out) = call_async(&kit, "POST", &format!("soundscape/{id}/moods"), json!({})).await;
        let job = wait_job(&kit, out["job"].as_str().unwrap()).await;
        assert_eq!(job.status, "error");
        let sc = soundscape_of(&kit, &id);
        assert!(sc.as_object().map(|o| o.is_empty()).unwrap_or(true), "{sc}");
    }

    #[tokio::test]
    async fn chapters_parameter_limits_the_job() {
        let (server, _dir, kit) = kit_with_llm(vec![mood("library", 0.2)]).await;
        let id = save(&kit, book("A Small Book"));
        let (_, out) = call_async(&kit, "POST", &format!("soundscape/{id}/moods"), json!({ "chapters": 2 })).await;
        assert_eq!(out["chapters"], 2);
        let job = wait_job(&kit, out["job"].as_str().unwrap()).await;
        assert_eq!(job.status, "done");
        assert_eq!(server.received_requests().await.unwrap().len(), 2);
        let sc = soundscape_of(&kit, &id);
        assert_eq!(sc["scenes"].as_array().unwrap().len(), 2);
        assert_eq!(sc["chapters"], 2);
        assert_eq!(sc["of"], 3);
    }

    #[tokio::test]
    async fn rerun_replaces_the_previous_scenes() {
        let (_server, _dir, kit) = kit_with_llm(vec![mood("library", 0.2), mood("night", 0.8)]).await;
        let id = save(&kit, book("A Small Book"));
        let (_, first) = call_async(&kit, "POST", &format!("soundscape/{id}/moods"), json!({})).await;
        wait_job(&kit, first["job"].as_str().unwrap()).await;
        let (_, second) = call_async(&kit, "POST", &format!("soundscape/{id}/moods"), json!({})).await;
        wait_job(&kit, second["job"].as_str().unwrap()).await;
        let sc = soundscape_of(&kit, &id);
        let scenes: std::collections::BTreeSet<&str> =
            sc["scenes"].as_array().unwrap().iter().map(|m| m["scene"].as_str().unwrap()).collect();
        assert_eq!(scenes, ["night"].into_iter().collect());
    }

    // ------------------------------------------------------------ reading and clearing

    #[tokio::test]
    async fn moods_are_empty_before_the_job_and_clear_after() {
        let dir = tempfile::TempDir::new().unwrap();
        let kit = kit_on(&dir);
        let id = save(&kit, book("A Small Book"));
        let (status, d) = call_async(&kit, "GET", &format!("soundscape/{id}/moods"), Value::Null).await;
        assert_eq!(status, 200);
        assert_eq!(d["scenes"], json!([]));
        assert_eq!(d["doc"], id);
        let (status, gone) = call_async(&kit, "DELETE", &format!("soundscape/{id}/moods"), Value::Null).await;
        assert_eq!(status, 200);
        assert_eq!(gone["ok"], true);
    }

    #[tokio::test]
    async fn unknown_document_is_404() {
        let dir = tempfile::TempDir::new().unwrap();
        let kit = kit_on(&dir);
        assert_eq!(call_async(&kit, "GET", "soundscape/nope/moods", Value::Null).await.0, 404);
        assert_eq!(call_async(&kit, "POST", "soundscape/nope/moods", json!({})).await.0, 404);
        assert_eq!(call_async(&kit, "DELETE", "soundscape/nope/moods", Value::Null).await.0, 404);
    }

    #[tokio::test]
    async fn scene_catalog_route() {
        let dir = tempfile::TempDir::new().unwrap();
        let kit = kit_on(&dir);
        let (status, d) = call_async(&kit, "GET", "soundscape/scenes", Value::Null).await;
        assert_eq!(status, 200);
        assert_eq!(d["scenes"].as_array().unwrap().len(), 10);
        assert_eq!(d["scenes"].as_array().unwrap().iter().filter(|s| s["id"].is_string()).count(), 10);
        assert!(d["scenes"][0]["use"].is_string());
    }

    #[tokio::test]
    async fn without_an_ai_model_the_job_is_refused_and_manual_scenes_still_work() {
        let dir = tempfile::TempDir::new().unwrap();
        let kit = kit_on(&dir);
        assert!(!kit.has_llm());
        let id = save(&kit, book("A Small Book"));
        let (status, out) = call_async(&kit, "POST", &format!("soundscape/{id}/moods"), json!({})).await;
        assert_eq!(status, 409);
        assert_eq!(out["detail"], NO_LLM);
        assert!(kit.store().jobs(None).unwrap().is_empty(), "no job was queued");

        // The catalogue, the stored moods and clearing need no model.
        assert_eq!(call_async(&kit, "GET", "soundscape/scenes", Value::Null).await.0, 200);
        let (status, d) = call_async(&kit, "GET", &format!("soundscape/{id}/moods"), Value::Null).await;
        assert_eq!(status, 200);
        assert_eq!(d["scenes"], json!([]));
        assert_eq!(call_async(&kit, "DELETE", &format!("soundscape/{id}/moods"), Value::Null).await.0, 200);
    }

    #[test]
    fn plugin_is_registered_with_its_web_assets() {
        let feats = plugins::features();
        let me = feats["features"].as_array().unwrap().iter().find(|f| f["name"] == "soundscape").unwrap().clone();
        assert_eq!(me["ok"], true);
        assert_eq!(me["css"], true);
        assert!(feats["web"].as_array().unwrap().iter().any(|w| w["name"] == "soundscape"));
    }
}
