//! Two-host audio conversations about a document (Lorelei's answer to GenFM).
//!
//! Port of `ref-python/podcast.py` and the `/api/docs/{id}/podcast` route, exposed here as the
//! `podcast` plugin at `POST /api/podcast/{doc}`. An LLM (the user's own OpenAI-compatible
//! endpoint) writes a grounded dialogue as JSON; each line becomes a segment spoken by its host's
//! voice with an optional Fish emotion cue. The result is stored as a normal document of kind
//! `podcast` so it plays, highlights and resumes like a book.

use super::kit::{BoxFuture, Kit, Plugin, Progress, Reply, Request, NO_LLM};
use crate::import::{Block, BlockKind, Chapter, Doc, DocKind};
use crate::segment::Body;
use regex::Regex;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::OnceLock;

pub fn plugin() -> Plugin {
    Plugin { name: "podcast", title: "Conversations", web: false, css: false, schema: "", handle }
}

fn handle<'a>(kit: &'a Kit, req: Request<'a>) -> BoxFuture<'a, Reply> {
    Box::pin(async move {
        match (req.method, req.parts.as_slice()) {
            ("POST", [doc_id]) => make(kit, doc_id, req.body),
            _ => Reply::not_found(),
        }
    })
}

fn cues() -> &'static HashSet<&'static str> {
    static SET: OnceLock<HashSet<&'static str>> = OnceLock::new();
    SET.get_or_init(|| {
        [
            "curious", "excited", "calm", "confident", "surprised", "delighted", "amused", "thoughtful", "skeptical", "warm",
            "serious", "laughing", "chuckling", "sighing", "emphasis", "relaxed", "hopeful", "doubtful",
        ]
        .into_iter()
        .collect()
    })
}

fn stage_dir_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\[[^\]]*\]").unwrap())
}

fn parse_script(content: &str) -> Result<Value, String> {
    let data = super::kit::parse_json(content).or_else(|| {
        static RE: OnceLock<Regex> = OnceLock::new();
        let re = RE.get_or_init(|| Regex::new(r"(?s)\{.*\}").unwrap());
        re.find(content).and_then(|m| serde_json::from_str::<Value>(m.as_str()).ok())
    }).ok_or_else(|| "The model did not return a script.".to_string())?;
    let turns: Vec<Value> = data
        .get("turns")
        .and_then(|t| t.as_array())
        .map(|a| {
            a.iter()
                .filter(|t| {
                    if !t.is_object() {
                        return false;
                    }
                    let raw = t.get("text").and_then(|x| x.as_str()).unwrap_or("");
                    let collapsed = collapse_ws(raw);
                    let cleaned = stage_dir_re().replace_all(&collapsed, "");
                    !cleaned.trim().is_empty()
                })
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    if turns.len() < 4 {
        return Err("The script was too short.".to_string());
    }
    let title = data.get("title").and_then(|t| t.as_str()).unwrap_or("").trim().to_string();
    Ok(json!({ "title": title, "turns": turns }))
}

async fn write_script(kit: &Kit, body: &Body, title: &str, hosts: (&str, &str), minutes: i64, lang: &str) -> Result<Value, String> {
    let words = (minutes * 150).clamp(300, 2600);
    let turns = (words / 45).max(8);
    let mut cue_list: Vec<&str> = cues().iter().copied().collect();
    cue_list.sort();
    let doc_body = kit.doc_text(body, 60000, true);
    // Single-pass assembly avoids chained `.replace()` injecting `{body}` into user titles/names.
    let prompt = format!(
        "You write the script for a short two-host audio conversation that explains a document to a listener.\n\n\
Hosts:\n\
- {} (host 0): leads, frames the big picture, asks the questions a smart newcomer would ask.\n\
- {} (host 1): has read the document closely, explains with concrete specifics from it.\n\n\
Rules:\n\
- Ground every claim in the DOCUMENT below. Quote short phrases from it when useful. Never invent facts,\n  \
numbers, names or results that are not in it. If the document does not say, the hosts say so.\n\
- Sound like two people talking: short turns (1 to 3 sentences), natural reactions, one or two moments of\n  \
disagreement or surprise, no lists, no headings, no stage directions in the text.\n\
- Target length: about {words} spoken words in {turns} turns. Open with a hook, close with the one idea to keep.\n\
- Language: {lang}.\n\
- Output ONLY JSON: {{\"title\": \"...\", \"turns\": [{{\"host\": 0, \"cue\": \"curious\", \"text\": \"...\"}}, ...]}}\n  \
\"cue\" is optional, one word from: {}.\n\n\
DOCUMENT TITLE: {title}\n\
DOCUMENT:\n\
{doc_body}\n",
        hosts.0,
        hosts.1,
        cue_list.join(", "),
    );
    let messages = json!([{ "role": "user", "content": prompt }]);
    let mut last = String::new();
    for attempt in 0..2 {
        match kit.llm(messages.clone(), attempt == 0, 6000, 0.7).await {
            Ok(content) => match parse_script(&content) {
                Ok(v) => return Ok(v),
                Err(e) => last = e,
            },
            Err(e) => last = e.0,
        }
    }
    Err(if last.is_empty() { "Could not write the conversation.".to_string() } else { last })
}

fn script_to_doc(script: &Value, source_title: &str, hosts: (&str, &str)) -> Doc {
    let mut blocks: Vec<Block> = Vec::new();
    if let Some(turns) = script.get("turns").and_then(|t| t.as_array()) {
        for t in turns {
            let host = if t.get("host").and_then(|h| h.as_i64()).unwrap_or(0) == 1 { 1u32 } else { 0 };
            let cue = t.get("cue").and_then(|c| c.as_str()).unwrap_or("").trim().to_lowercase();
            let raw = t.get("text").and_then(|x| x.as_str()).unwrap_or("");
            let text = collapse_ws(raw);
            let text = stage_dir_re().replace_all(&text, "").to_string();
            let text = collapse_ws(text.trim());
            if !text.is_empty() {
                blocks.push(Block {
                    kind: BlockKind::P,
                    text,
                    skip: false,
                    role: Some(host),
                    cue: if cues().contains(cue.as_str()) { cue } else { String::new() },
                });
            }
        }
    }
    let title = script
        .get("title")
        .and_then(|t| t.as_str())
        .map(str::to_string)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("{source_title}: a conversation"));
    Doc {
        title: title.clone(),
        author: format!("{} and {}", hosts.0, hosts.1),
        kind: DocKind::Podcast,
        source: String::new(),
        cover: None,
        cover_ext: "jpg".to_string(),
        chapters: vec![Chapter::new(title, blocks)],
    }
}

fn collapse_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn valid_voice(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

fn choose_hosts(kit: &Kit, body: &Value) -> Vec<String> {
    let mut hosts: Vec<String> = body
        .get("hosts")
        .and_then(|h| h.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str()).filter(|s| valid_voice(s)).map(str::to_string).collect())
        .unwrap_or_default();
    if hosts.len() < 2 {
        let stored: Vec<String> = kit
            .store()
            .settings()
            .ok()
            .and_then(|m| m.get("podcast_voices").and_then(|v| v.as_array()).map(|a| a.iter().filter_map(|x| x.as_str()).map(str::to_string).collect()))
            .unwrap_or_default();
        for v in stored {
            if valid_voice(&v) && hosts.len() < 2 {
                hosts.push(v);
            }
        }
    }
    while hosts.len() < 2 {
        hosts.push(kit.default_voice());
    }
    hosts.truncate(2);
    hosts
}

async fn host_names(kit: &Kit, hosts: &[String]) -> (String, String) {
    let mut names: Vec<String> = Vec::new();
    for h in hosts.iter().take(2) {
        let mut n = "Host".to_string();
        if kit.state.has_fish_key() {
            if let Ok(v) = kit.state.core().fish.voice(h).await {
                if let Some(t) = v.get("title").and_then(|x| x.as_str()) {
                    let first = t.split_whitespace().next().unwrap_or("");
                    if !first.is_empty() {
                        n = first.to_string();
                    }
                }
            }
        }
        names.push(n);
    }
    while names.len() < 2 {
        names.push("Host".to_string());
    }
    if names[0] == names[1] {
        names[1] = format!("{} B", names[1]);
    }
    (names[0].clone(), names[1].clone())
}

async fn run(kit: &Kit, doc_id: &str, minutes: i64, language: &str, hosts: Vec<String>, progress: &Progress) -> Result<String, String> {
    let (meta, body) = kit.doc(doc_id).ok_or_else(|| "That document is gone.".to_string())?;
    let title = meta.get("title").and_then(|t| t.as_str()).unwrap_or("").to_string();
    let (a, b) = host_names(kit, &hosts).await;
    progress.set("Writing the conversation", 0.15);
    let script = write_script(kit, &body, &title, (&a, &b), minutes, language).await?;
    let doc = script_to_doc(&script, &title, (&a, &b));
    let row = kit.save_new_doc(&doc, Some(json!({ "hosts": hosts, "source_doc": doc_id })))?;
    let id = row.get("id").and_then(|i| i.as_str()).unwrap_or("").to_string();
    if id.is_empty() {
        return Err("The conversation could not be saved.".into());
    }
    // Pre-record the first line so playback starts quickly; only when a Fish key exists.
    if kit.state.has_fish_key() {
        if let Some(new_body) = kit.doc(&id).map(|(_, b)| b) {
            if !new_body.segments.is_empty() {
                progress.set("Recording the first lines", 0.6);
                let _ = kit.segment_entry(&id, 0, &hosts[0]).await;
            }
        }
    }
    Ok(id)
}

fn make(kit: &Kit, doc_id: &str, body: &Value) -> Reply {
    if kit.doc(doc_id).is_none() {
        return Reply::err(404, "No such document.");
    }
    if !kit.has_llm() {
        return Reply::err(409, NO_LLM);
    }
    let minutes = body
        .get("minutes")
        .and_then(|m| m.as_i64().or_else(|| m.as_f64().map(|f| f.round() as i64)))
        .unwrap_or(8)
        .clamp(2, 20);
    let raw_lang = body.get("language").and_then(|l| l.as_str()).unwrap_or("").trim();
    let language: String = if raw_lang.is_empty() {
        "English".to_string()
    } else {
        raw_lang.chars().take(40).collect()
    };
    let hosts = choose_hosts(kit, body);
    let kit2 = kit.clone();
    let doc = doc_id.to_string();
    let job = kit.start_job("podcast", Some(doc_id), move |progress| async move {
        run(&kit2, &doc, minutes, &language, hosts, &progress).await
    });
    Reply::ok(json!({ "job": job }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::{AiConfig, AppState};
    use crate::import::{Block, Chapter, Doc, DocKind};
    use crate::plugins::{self, kit::{Kit, Request}};
    use serde_json::{json, Value};
    use std::collections::HashMap;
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
    async fn call(kit: &Kit, m: &str, p: &str, body: Value) -> (u16, Value) {
        let parts: Vec<&str> = p.trim_matches('/').split('/').collect();
        let q = HashMap::new();
        let req = Request { method: m, parts: parts[1..].to_vec(), query: &q, body: &body, files: vec![] };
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
    struct Llm { content: String }
    impl Respond for Llm {
        fn respond(&self, _req: &wiremock::Request) -> ResponseTemplate {
            ResponseTemplate::new(200).set_body_json(json!({ "choices": [{ "message": { "content": self.content } }] }))
        }
    }
    async fn mount(server: &MockServer, script: Value) {
        Mock::given(method("POST")).and(path("/chat/completions")).respond_with(Llm { content: serde_json::to_string(&script).unwrap() }).mount(server).await;
    }

    fn source_doc() -> Doc {
        Doc {
            title: "The Lantern".into(),
            author: "A. Writer".into(),
            kind: DocKind::Txt,
            source: String::new(),
            cover: None,
            cover_ext: "jpg".into(),
            chapters: vec![Chapter::new("One", vec![Block::h("One"), Block::p("Mara carried a brass lantern to the harbour before dawn."), Block::p("Ostry counted the boats and wrote nothing down.")])],
        }
    }

    fn script() -> Value {
        json!({
            "title": "A Talk About The Lantern",
            "turns": [
                { "host": 0, "cue": "curious", "text": "Welcome to the show." },
                { "host": 1, "cue": "", "text": "Thanks for having me. [laughs] It is good to be here." },
                { "host": 0, "text": "Let us begin with the harbour." },
                { "host": 1, "cue": "excited", "text": "Absolutely, let us dig in." }
            ]
        })
    }

    #[test]
    fn parse_script_rejects_short_scripts_and_keeps_turns() {
        assert!(parse_script("no json here").is_err());
        assert!(parse_script(&json!({"turns": [{"text": "a"}, {"text": "b"}]}).to_string()).is_err());
        let ok = parse_script(&script().to_string()).unwrap();
        assert_eq!(ok["turns"].as_array().unwrap().len(), 4);
        assert_eq!(ok["title"], "A Talk About The Lantern");
    }

    #[test]
    fn script_to_doc_maps_hosts_cues_and_strips_stage_directions() {
        let d = script_to_doc(&script(), "The Lantern", ("Ann", "Bob"));
        assert_eq!(d.kind, DocKind::Podcast);
        assert_eq!(d.author, "Ann and Bob");
        let blocks = &d.chapters[0].blocks;
        assert_eq!(blocks.len(), 4);
        assert_eq!(blocks[0].role, Some(0));
        assert_eq!(blocks[1].role, Some(1));
        assert_eq!(blocks[1].text, "Thanks for having me. It is good to be here.");
        assert_eq!(blocks[0].cue, "curious");
        assert_eq!(blocks[1].cue, "");
        assert_eq!(blocks[3].cue, "excited");
    }

    #[tokio::test]
    async fn podcast_is_409_without_a_model_and_404_for_unknown() {
        let (_d, kit) = kit_plain();
        let id = kit.save_new_doc(&source_doc(), None).unwrap()["id"].as_str().unwrap().to_string();
        assert_eq!(call(&kit, "POST", &format!("podcast/{id}"), json!({"minutes": 8})).await.0, 409);
        assert_eq!(call(&kit, "POST", "podcast/nope-000000", json!({"minutes": 8})).await.0, 404);
    }

    #[tokio::test]
    async fn a_conversation_is_written_saved_and_voiced_as_a_document() {
        let server = MockServer::start().await;
        let (_d, kit) = kit_ai(&server.uri());
        mount(&server, script()).await;
        let src = kit.save_new_doc(&source_doc(), None).unwrap()["id"].as_str().unwrap().to_string();
        let host0 = "1".repeat(32);
        let host1 = "2".repeat(32);
        let (status, r) = call(&kit, "POST", &format!("podcast/{src}"), json!({"minutes": 6, "hosts": [host0, host1]})).await;
        assert_eq!(status, 200, "{r}");
        let job = wait_job(&kit, r["job"].as_str().unwrap()).await;
        assert_eq!(job["status"], "done", "{job}");
        let new_id = job["result"].as_str().unwrap().to_string();
        let (meta, body) = kit.doc(&new_id).unwrap();
        assert_eq!(meta["kind"], "podcast");
        assert_eq!(meta["title"], "A Talk About The Lantern");
        assert_eq!(meta["extra"]["hosts"], json!([host0, host1]));
        assert_eq!(meta["extra"]["source_doc"], src);
        assert_eq!(body.segments.len(), 4);
        assert_eq!(body.segments.iter().map(|s| s.role).collect::<Vec<_>>(), vec![Some(0), Some(1), Some(0), Some(1)]);
        assert_eq!(body.segments[0].cue, "curious");
        assert_eq!(body.segments[3].cue, "excited");
    }

    #[test]
    fn plugin_is_registered_without_web_assets() {
        let feats = plugins::features();
        let me = feats["features"].as_array().unwrap().iter().find(|f| f["name"] == "podcast").unwrap();
        assert_eq!(me["ok"], true);
        assert_eq!(me["web"], false);
    }
}
