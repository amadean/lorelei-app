//! Voicelab: the voice library, cloning, previews and per-voice delivery presets.
//!
//! Browse Fish Audio's public voices with real filters (language, gender, age, style), keep
//! favorites, preview any voice with a short synthesized line, clone the owner's own voice from
//! a recording, and store a delivery preset per voice.
//!
//! Storage:
//!   voicelab_favs   favorites, with the voice snapshot so the list survives a Fish outage
//!   voicelab_clips  preview audio metadata, cached by voice + text
//!
//! Settings key `voicelab:presets` is `{voice_id: {temperature, top_p}}`; the core synthesis
//! path reads exactly that key, so this module is the only writer.
//!
//! Differences from the web version, because the app has no ffmpeg and no HTTP file routes:
//!   * a clone upload is sent to Fish as-is (webm/ogg/m4a/mp3/wav), not converted to a trimmed
//!     mono mp3 first; duration is read from mp3/wav headers in pure Rust, else the client's
//!     own 10–30 s timer is trusted (`seconds` form field), else it is not checked;
//!   * preview mp3s live directly in `features/voicelab/` (the bridge serves `/files/voicelab/
//!     <name>`, which cannot address a sub-folder), and `GET /clip/<name>` answers with that
//!     URL instead of the bytes.

use super::kit::{BoxFuture, Kit, Plugin, Reply, Request};
use crate::core::fish::{voice_dict, SynthOptions};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::sync::LazyLock;
use std::time::Duration;

pub fn plugin() -> Plugin {
    Plugin { name: "voicelab", title: "Voices", web: true, css: true, schema: SCHEMA, handle }
}

const SCHEMA: &str = "
create table if not exists voicelab_favs (
    voice text primary key,
    title text not null default '',
    data text not null default '{}',
    created real not null
);
create table if not exists voicelab_clips (
    key text primary key,
    file text not null,
    voice text not null,
    text text not null default '',
    duration real not null default 0,
    created real not null
);
";

const COVER_CDN: &str = "https://public-platform.r2.fish.audio/";
/// The codes Fish documents as its language filter (GET /model/languages).
const FILTER_LANGS: [&str; 8] = ["en", "zh", "de", "ja", "fr", "es", "ko", "ar"];
const GENDERS: [(&str, &str); 2] = [("female", "Female"), ("male", "Male")];
const AGES: [(&str, &str); 3] = [("young", "Young"), ("middle-aged", "Middle aged"), ("old", "Older")];
const STYLES: [(&str, &str); 6] = [
    ("narration", "Narration"),
    ("conversational", "Conversational"),
    ("calm", "Calm"),
    ("storytelling", "Storytelling"),
    ("character-voice", "Character"),
    ("social-media", "Social media"),
];

const PAGE: i64 = 24; // rows per browse page
const FETCH: i64 = 48; // what we ask Fish for, so a strict filter still fills the page
const FREE_VOICES: i64 = 20; // Fish clones the first 20 voices free

const PREVIEW_TEXT: &str = "Here is how this voice reads. A steady pace, soft edges, and a little room to breathe.";

const MIN_SECONDS: f64 = 8.0;
const MAX_SECONDS: f64 = 60.0;
const MAX_SAMPLE: usize = 25 * 1024 * 1024;
const AUDIO_EXT: [&str; 10] = ["webm", "ogg", "oga", "opus", "m4a", "mp4", "mp3", "wav", "aac", "flac"];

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
fn round3(x: f64) -> f64 {
    (x * 1000.0).round() / 1000.0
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

fn valid_voice(id: &str) -> bool {
    id.len() == 32 && id.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
}

fn levels() -> Value {
    json!({
        "subtle": {"temperature": 0.45, "top_p": 0.55},
        "balanced": {"temperature": 0.7, "top_p": 0.7},
        "expressive": {"temperature": 1.0, "top_p": 0.9},
    })
}

const LANG_NAMES: &[(&str, &str)] = &[
    ("en", "English"), ("es", "Spanish"), ("fr", "French"), ("de", "German"), ("ja", "Japanese"),
    ("ko", "Korean"), ("zh", "Chinese"), ("ar", "Arabic"), ("it", "Italian"), ("ru", "Russian"),
    ("pt", "Portuguese"), ("nl", "Dutch"), ("pl", "Polish"), ("tr", "Turkish"), ("hi", "Hindi"),
    ("id", "Indonesian"), ("vi", "Vietnamese"), ("uk", "Ukrainian"), ("sv", "Swedish"), ("da", "Danish"),
    ("no", "Norwegian"), ("fi", "Finnish"), ("cs", "Czech"), ("el", "Greek"), ("he", "Hebrew"),
    ("hu", "Hungarian"), ("ro", "Romanian"), ("sk", "Slovak"), ("bg", "Bulgarian"), ("hr", "Croatian"),
    ("ms", "Malay"), ("tl", "Filipino"), ("fa", "Persian"), ("bn", "Bengali"), ("ta", "Tamil"),
    ("te", "Telugu"), ("ur", "Urdu"), ("sr", "Serbian"), ("ca", "Catalan"), ("et", "Estonian"),
    ("lv", "Latvian"), ("lt", "Lithuanian"), ("sl", "Slovenian"), ("az", "Azerbaijani"), ("kk", "Kazakh"),
    ("sw", "Swahili"), ("af", "Afrikaans"), ("sq", "Albanian"), ("hy", "Armenian"), ("ka", "Georgian"),
    ("uz", "Uzbek"),
];

fn lang_label(code: &str) -> Option<&'static str> {
    LANG_NAMES.iter().find(|(c, _)| *c == code).map(|(_, l)| *l)
}

fn is_gender(s: &str) -> bool {
    GENDERS.iter().any(|(c, _)| *c == s)
}
fn is_age(s: &str) -> bool {
    AGES.iter().any(|(c, _)| *c == s)
}
fn is_style(s: &str) -> bool {
    STYLES.iter().any(|(c, _)| *c == s)
}

// ---------------------------------------------------------------- Fish requests

fn http() -> &'static reqwest::Client {
    static CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
        reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .connect_timeout(Duration::from_secs(10))
            .user_agent("lorelei/0.1")
            .build()
            .unwrap_or_else(|_| reqwest::Client::new())
    });
    &CLIENT
}

fn clone_http() -> &'static reqwest::Client {
    static CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
        reqwest::Client::builder()
            .timeout(Duration::from_secs(180))
            .connect_timeout(Duration::from_secs(15))
            .user_agent("lorelei/0.1")
            .build()
            .unwrap_or_else(|_| reqwest::Client::new())
    });
    &CLIENT
}

fn fish_base(kit: &Kit) -> String {
    kit.state.core().fish.base().to_string()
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

/// One GET against the Fish API with the app's own key (the same helper the Python file had).
async fn fish_get(kit: &Kit, path: &str, params: &[(String, String)]) -> Result<Value, (u16, String)> {
    let Some(key) = kit.fish_key() else {
        return Err((503, "No Fish Audio key is configured.".to_string()));
    };
    let sent = http().get(format!("{}{}", fish_base(kit), path)).query(params).bearer_auth(&key).send().await;
    let resp = match sent {
        Ok(r) => r,
        Err(e) => return Err((502, format!("Fish Audio is not reachable ({}).", transport_kind(&e)))),
    };
    let status = resp.status().as_u16();
    if status != 200 {
        return Err((502, format!("Fish Audio answered HTTP {status}.")));
    }
    resp.json::<Value>().await.map_err(|_| (502, "Fish Audio sent something unreadable.".to_string()))
}

async fn fish_delete(kit: &Kit, path: &str) -> Result<(), (u16, String)> {
    let Some(key) = kit.fish_key() else {
        return Err((503, "No Fish Audio key is configured.".to_string()));
    };
    let sent = http().delete(format!("{}{}", fish_base(kit), path)).bearer_auth(&key).send().await;
    let resp = match sent {
        Ok(r) => r,
        Err(e) => return Err((502, format!("Fish Audio is not reachable ({}).", transport_kind(&e)))),
    };
    match resp.status().as_u16() {
        200 | 202 | 204 => Ok(()),
        s => Err((502, format!("Fish Audio answered HTTP {s}."))),
    }
}

// ---------------------------------------------------------------- filters

/// The Fish /model query for these filters. Unknown filter values are dropped, never forwarded.
fn params_for(lang: &str, gender: &str, age: &str, style: &str, q: &str, sort: &str, page: i64, size: i64) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = vec![
        ("page_size".into(), size.clamp(1, 50).to_string()),
        ("page_number".into(), page.max(1).to_string()),
        ("sort_by".into(), if sort == "new" { "created_at".into() } else { "task_count".into() }),
    ];
    if !q.trim().is_empty() {
        out.push(("title".into(), normalize_ws(q).chars().take(60).collect()));
    }
    if lang_label(lang).is_some() {
        out.push(("language".into(), lang.to_string()));
    }
    for (value, allowed) in [(gender, is_gender as fn(&str) -> bool), (age, is_age), (style, is_style)] {
        if allowed(value) {
            out.push(("tag".into(), value.to_string()));
        }
    }
    out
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

/// Does this Fish model carry every requested tag and the requested language?
///
/// Fish's own tag filter is fuzzy (it returns near misses), so this is the strict pass the
/// library actually shows.
fn matches(item: &Value, lang: &str, gender: &str, age: &str, style: &str) -> bool {
    let tags = tag_set(item);
    if !gender.is_empty() && !tags.contains(gender) {
        return false;
    }
    if !age.is_empty() && !tags.contains(age) {
        return false;
    }
    if !style.is_empty() && !tags.contains(style) {
        return false;
    }
    if !lang.is_empty() && !lang_set(item).contains(lang) {
        return false;
    }
    true
}

fn shape(m: &Value, mine: bool, lead: &[String]) -> Value {
    let cover = m.get("cover_image").and_then(|c| c.as_str()).filter(|c| !c.is_empty());
    let title: String = normalize_ws(&py_str(m.get("title").unwrap_or(&Value::Null))).chars().take(80).collect();
    let tags: Vec<String> = m
        .get("tags")
        .and_then(|t| t.as_array())
        .map(|a| a.iter().map(py_str).collect())
        .unwrap_or_default();
    // The tags the current filter asked for come first, so a row always shows why it matched,
    // then the other filter tags (gender, age, style), then the rest.
    let mut asked: Vec<String> = Vec::new();
    for t in lead {
        if tags.contains(t) && !asked.contains(t) {
            asked.push(t.clone());
        }
    }
    let facets: Vec<String> = tags
        .iter()
        .filter(|t| (is_gender(t) || is_age(t) || is_style(t)) && !asked.contains(t))
        .cloned()
        .collect();
    let rest: Vec<String> = tags.iter().filter(|t| !asked.contains(t) && !facets.contains(t)).cloned().collect();
    let shown: Vec<String> = asked.iter().chain(facets.iter()).chain(rest.iter()).take(8).cloned().collect();
    let langs: Vec<String> = m
        .get("languages")
        .and_then(|t| t.as_array())
        .map(|a| a.iter().map(py_str).collect())
        .unwrap_or_default();
    let description: String = normalize_ws(&py_str(m.get("description").unwrap_or(&Value::Null))).chars().take(160).collect();
    let uses = m.get("task_count").and_then(|v| v.as_i64()).unwrap_or(0);
    let author = m
        .get("author")
        .and_then(|a| a.get("nickname"))
        .map(py_str)
        .unwrap_or_default();
    let created = m.get("created_at").map(py_str).unwrap_or_default();
    json!({
        "id": m.get("_id").cloned().unwrap_or(Value::Null),
        "title": if title.is_empty() { "Untitled voice".to_string() } else { title },
        "lang": langs,
        "tags": shown,
        "description": description,
        "cover": cover.map(|c| format!("{COVER_CDN}{c}")),
        "uses": uses,
        "author": author,
        "created": created,
        "mine": mine,
    })
}

// ---------------------------------------------------------------- favorites

fn fav_ids(kit: &Kit) -> HashSet<String> {
    kit.with_db(|c| {
        let mut st = c.prepare("select voice from voicelab_favs")?;
        let rows = st.query_map([], |r| r.get::<_, String>(0))?;
        Ok(rows.filter_map(Result::ok).collect::<HashSet<String>>())
    })
    .unwrap_or_default()
}

fn fav_items(kit: &Kit) -> Vec<Value> {
    let rows: Vec<(String, String, String)> = kit
        .with_db(|c| {
            let mut st = c.prepare("select voice, title, data from voicelab_favs order by created desc")?;
            let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
            rows.collect()
        })
        .unwrap_or_default();
    let mut out = Vec::new();
    for (voice, title, raw) in rows {
        let parsed = serde_json::from_str::<Value>(&raw).ok();
        let mut data = match parsed {
            Some(Value::Object(m)) if m.get("id").map(|v| !v.is_null()).unwrap_or(false) => Value::Object(m),
            _ => json!({"id": voice, "title": title, "lang": [], "tags": [], "cover": null}),
        };
        if let Some(o) = data.as_object_mut() {
            o.insert("fav".into(), json!(true));
        }
        out.push(data);
    }
    out
}

fn save_fav(kit: &Kit, voice: &str, data: &Value) -> Result<(), String> {
    let title: String = py_str(data.get("title").unwrap_or(&Value::Null)).chars().take(80).collect();
    let raw = serde_json::to_string(data).map_err(|e| e.to_string())?;
    kit.with_db(|c| {
        c.execute(
            "insert or replace into voicelab_favs (voice, title, data, created) values (?1,?2,?3,?4)",
            rusqlite::params![voice, title, raw, now()],
        )
        .map(|_| ())
    })
}

// ---------------------------------------------------------------- presets

fn presets(kit: &Kit) -> Map<String, Value> {
    match kit.kv_get("voicelab", "presets") {
        Some(Value::Object(m)) => m,
        _ => Map::new(),
    }
}

fn num(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    }
}

/// A preset with both numbers in range, or an error sentence.
fn preset_value(v: &Value) -> Result<Value, String> {
    if !v.is_object() {
        return Err("A preset needs temperature and top_p.".into());
    }
    let (Some(t), Some(p)) = (
        v.get("temperature").and_then(num),
        v.get("top_p").and_then(num),
    ) else {
        return Err("A preset needs numeric temperature and top_p.".into());
    };
    if !(0.0..=2.0).contains(&t) {
        return Err("temperature must be between 0 and 2.".into());
    }
    if !(0.0..=1.0).contains(&p) {
        return Err("top_p must be between 0 and 1.".into());
    }
    Ok(json!({"temperature": round3(t), "top_p": round3(p)}))
}

// ---------------------------------------------------------------- audio duration (no ffmpeg)

/// The upload's extension when it is one we take, else `None` (HTTP 415 at the caller).
fn sample_ext(filename: &str) -> Option<String> {
    let ext = filename.rsplit_once('.').map(|(_, e)| e.to_lowercase()).unwrap_or_default();
    if AUDIO_EXT.contains(&ext.as_str()) {
        Some(ext)
    } else {
        None
    }
}

/// Reject a sample that is too short to clone from or too long to be one clean take.
fn check_duration(seconds: f64) -> Result<f64, (u16, String)> {
    if !seconds.is_finite() {
        return Err((422, "That recording has no readable audio.".into()));
    }
    if seconds < MIN_SECONDS {
        return Err((422, format!("That recording is {seconds:.1} s. Use at least {MIN_SECONDS:.0} seconds.")));
    }
    if seconds > MAX_SECONDS {
        return Err((422, format!("That recording is {seconds:.1} s. Keep it under {MAX_SECONDS:.0} seconds.")));
    }
    Ok(seconds)
}

/// Seconds of audio from a RIFF/WAVE header (data size / byte rate).
fn wav_seconds(b: &[u8]) -> Option<f64> {
    if b.len() < 44 || &b[0..4] != b"RIFF" || &b[8..12] != b"WAVE" {
        return None;
    }
    let mut i = 12usize;
    let mut byte_rate = 0u32;
    let mut data = 0u32;
    while i + 8 <= b.len() {
        let id = &b[i..i + 4];
        let size = u32::from_le_bytes(b[i + 4..i + 8].try_into().ok()?) as usize;
        if id == b"fmt " && i + 20 <= b.len() {
            byte_rate = u32::from_le_bytes(b[i + 16..i + 20].try_into().ok()?);
        } else if id == b"data" {
            data = size as u32;
        }
        i += 8 + size + (size & 1);
    }
    if byte_rate == 0 || data == 0 {
        return None;
    }
    Some(data as f64 / byte_rate as f64)
}

/// Seconds of audio from the first MPEG Layer III frame header (CBR estimate by file size).
fn mp3_seconds(b: &[u8]) -> Option<f64> {
    let mut start = 0usize;
    if b.len() > 10 && &b[0..3] == b"ID3" {
        let sz = ((b[6] as usize & 0x7f) << 21)
            | ((b[7] as usize & 0x7f) << 14)
            | ((b[8] as usize & 0x7f) << 7)
            | (b[9] as usize & 0x7f);
        start = 10 + sz;
    }
    if start + 4 > b.len() {
        return None;
    }
    let mut i = start;
    while i + 4 <= b.len() {
        if b[i] == 0xFF && (b[i + 1] & 0xE0) == 0xE0 {
            let ver = (b[i + 1] >> 3) & 0x03; // 3 = MPEG1, 2 = MPEG2, 0 = MPEG2.5
            let layer = (b[i + 1] >> 1) & 0x03; // 1 = Layer III
            let br_idx = ((b[i + 2] >> 4) & 0x0F) as usize;
            let sr_idx = ((b[i + 2] >> 2) & 0x03) as usize;
            if ver == 1 {
                i += 1;
                continue;
            }
            if layer == 1 && br_idx != 0 && br_idx != 15 && sr_idx != 3 {
                // VBR headers (Xing/Info/VBRI) make frame-0 CBR division inaccurate; fall back to client duration.
                let probe = &b[i..b.len().min(i + 256)];
                if probe.windows(4).any(|w| w == b"Xing" || w == b"Info" || w == b"VBRI") {
                    return None;
                }
                let mpeg1 = ver == 3;
                let bitrate = if mpeg1 {
                    [0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320][br_idx]
                } else {
                    [0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160][br_idx]
                };
                let sample_rate = match ver {
                    3 => [44100, 48000, 32000, 0][sr_idx],
                    2 => [22050, 24000, 16000, 0][sr_idx],
                    _ => [11025, 12000, 8000, 0][sr_idx],
                };
                if bitrate == 0 || sample_rate == 0 {
                    return None;
                }
                let audio_len = (b.len() - i) as f64;
                return Some(audio_len * 8.0 / (bitrate as f64 * 1000.0));
            }
        }
        i += 1;
    }
    None
}

fn audio_seconds(ext: &str, data: &[u8]) -> Option<f64> {
    match ext {
        "wav" => wav_seconds(data),
        "mp3" => mp3_seconds(data),
        _ => None,
    }
}

// ---------------------------------------------------------------- clone request body

fn push_field(body: &mut Vec<u8>, boundary: &str, name: &str, value: &str) {
    body.extend_from_slice(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n").as_bytes());
}

fn push_file(body: &mut Vec<u8>, boundary: &str, name: &str, filename: &str, mime: &str, data: &[u8]) {
    body.extend_from_slice(
        format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"; filename=\"{filename}\"\r\nContent-Type: {mime}\r\n\r\n").as_bytes(),
    );
    body.extend_from_slice(data);
    body.extend_from_slice(b"\r\n");
}

fn mime_for(ext: &str) -> &'static str {
    match ext {
        "webm" => "audio/webm",
        "ogg" | "oga" | "opus" => "audio/ogg",
        "m4a" | "mp4" => "audio/mp4",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "aac" => "audio/aac",
        "flac" => "audio/flac",
        _ => "application/octet-stream",
    }
}

/// POST the recording to Fish's clone endpoint; returns the new voice id.
async fn fish_clone(kit: &Kit, title: &str, filename: &str, ext: &str, audio: &[u8], transcript: Option<&str>) -> Result<String, (u16, String)> {
    let Some(key) = kit.fish_key() else {
        return Err((503, "No Fish Audio key is configured.".to_string()));
    };
    let mut rnd = [0u8; 12];
    crate::store::getrandom(&mut rnd);
    let boundary = format!("----lorelei{}", hex::encode(rnd));
    let mut body: Vec<u8> = Vec::with_capacity(audio.len() + 512);
    push_field(&mut body, &boundary, "title", title);
    push_field(&mut body, &boundary, "type", "tts");
    push_field(&mut body, &boundary, "train_mode", "fast");
    push_field(&mut body, &boundary, "visibility", "private");
    if let Some(t) = transcript {
        push_field(&mut body, &boundary, "texts", t);
    }
    push_file(&mut body, &boundary, "voices", filename, mime_for(ext), audio);
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());

    let sent = clone_http()
        .post(format!("{}/model", fish_base(kit)))
        .bearer_auth(&key)
        .header(reqwest::header::CONTENT_TYPE, format!("multipart/form-data; boundary={boundary}"))
        .body(body)
        .send()
        .await;
    let resp = match sent {
        Ok(r) => r,
        Err(e) => return Err((502, format!("Fish Audio is not reachable ({}).", transport_kind(&e)))),
    };
    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap_or_default();
    if status != 200 {
        return Err((502, format!("Fish Audio answered HTTP {status}.")));
    }
    let parsed: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    let id = parsed
        .get("_id")
        .or_else(|| parsed.get("id"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if id.is_empty() {
        return Err((502, "Fish Audio did not return the new voice.".to_string()));
    }
    Ok(id)
}

/// How many voices this account owns (the first 20 clones are free).
async fn self_count(kit: &Kit) -> Result<i64, (u16, String)> {
    let d = fish_get(
        kit,
        "/model",
        &[("page_size".into(), "1".into()), ("page_number".into(), "1".into()), ("self".into(), "true".into())],
    )
    .await?;
    Ok(d.get("total").and_then(|t| t.as_i64()).unwrap_or(0))
}

fn truthy(v: Option<&Value>) -> bool {
    match v {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().map(|f| f != 0.0).unwrap_or(false),
        Some(Value::String(s)) => matches!(s.trim().to_lowercase().as_str(), "true" | "1" | "yes" | "on"),
        _ => false,
    }
}

// ---------------------------------------------------------------- routes

fn handle<'a>(kit: &'a Kit, req: Request<'a>) -> BoxFuture<'a, Reply> {
    Box::pin(async move {
        match (req.method, req.parts.as_slice()) {
            ("GET", ["languages"]) => languages(kit).await,
            ("GET", ["browse"]) => browse(kit, &req).await,
            ("GET", ["favs"]) => Reply::ok(json!({"items": fav_items(kit)})),
            ("PUT", ["favs", voice_id]) => put_fav(kit, voice_id, req.body).await,
            ("DELETE", ["favs", voice_id]) => del_fav(kit, voice_id),
            ("GET", ["presets"]) => Reply::ok(json!({"presets": Value::Object(presets(kit)), "levels": levels()})),
            ("PUT", ["presets"]) => put_presets(kit, req.body),
            ("POST", ["preview"]) => preview(kit, req.body).await,
            ("GET", ["clip", name]) => clip(kit, name),
            ("POST", ["clone"]) => clone_start(kit, &req).await,
            ("GET", ["clone", job]) => clone_state(kit, job).await,
            ("DELETE", ["mine", voice_id]) => delete_mine(kit, voice_id).await,
            _ => Reply::not_found(),
        }
    })
}

/// The languages Fish offers for filtering, plus the filter vocabularies the UI uses.
async fn languages(kit: &Kit) -> Reply {
    let mut live = true;
    let codes: Vec<String> = match fish_get(kit, "/model/languages", &[]).await {
        Ok(Value::Array(a)) if !a.is_empty() => a.iter().map(py_str).filter(|s| !s.is_empty()).collect(),
        _ => {
            live = false;
            FILTER_LANGS.iter().map(|s| s.to_string()).collect()
        }
    };
    let items: Vec<Value> = codes
        .iter()
        .map(|c| json!({"code": c, "label": lang_label(c).unwrap_or(&c.to_uppercase())}))
        .collect();
    let mut names = Map::new();
    for (code, label) in LANG_NAMES {
        names.insert((*code).to_string(), json!(label));
    }
    Reply::ok(json!({
        "items": items,
        "names": Value::Object(names),
        "genders": GENDERS.iter().map(|(c, l)| json!({"code": c, "label": l})).collect::<Vec<_>>(),
        "ages": AGES.iter().map(|(c, l)| json!({"code": c, "label": l})).collect::<Vec<_>>(),
        "styles": STYLES.iter().map(|(c, l)| json!({"code": c, "label": l})).collect::<Vec<_>>(),
        "live": live,
    }))
}

async fn browse(kit: &Kit, req: &Request<'_>) -> Reply {
    let page = req.qn("page", 1).clamp(1, 60);
    let mine = req.qn("mine", 0) != 0;
    if mine {
        let params = vec![
            ("page_size".to_string(), PAGE.to_string()),
            ("page_number".to_string(), page.to_string()),
            ("self".to_string(), "true".to_string()),
        ];
        let d = match fish_get(kit, "/model", &params).await {
            Ok(v) => v,
            Err((s, m)) => return Reply::err(s, m),
        };
        let raw = d.get("items").and_then(|i| i.as_array()).cloned().unwrap_or_default();
        let mut items: Vec<Value> = raw.iter().map(|m| shape(m, true, &[])).collect();
        let favs = fav_ids(kit);
        for it in &mut items {
            let id = py_str(it.get("id").unwrap_or(&Value::Null));
            it["fav"] = json!(favs.contains(&id));
        }
        let total = d.get("total").and_then(|t| t.as_i64()).unwrap_or(0);
        let more = d
            .get("has_more")
            .and_then(|v| v.as_bool())
            .unwrap_or_else(|| items.len() > PAGE as usize || page * PAGE < total);
        let shown: Vec<Value> = items.into_iter().take(PAGE as usize).collect();
        return Reply::ok(json!({"items": shown, "total": total, "page": page, "more": more, "mine": true}));
    }

    let lang = req.q("lang").trim().to_lowercase();
    let gender = req.q("gender").trim().to_lowercase();
    let age = req.q("age").trim().to_lowercase();
    let style = req.q("style").trim().to_lowercase();
    let q = req.q("q");
    let sort = {
        let s = req.q("sort").trim().to_lowercase();
        if s.is_empty() { "popular".to_string() } else { s }
    };
    let filtered = !lang.is_empty() || !gender.is_empty() || !age.is_empty() || !style.is_empty();
    let fetch_size = if filtered { FETCH } else { PAGE };
    let params = params_for(&lang, &gender, &age, &style, &q, &sort, page, fetch_size);
    let d = match fish_get(kit, "/model", &params).await {
        Ok(v) => v,
        Err((s, m)) => return Reply::err(s, m),
    };
    let raw = d.get("items").and_then(|i| i.as_array()).cloned().unwrap_or_default();
    let asked: Vec<String> = [gender.clone(), age.clone(), style.clone()].into_iter().filter(|s| !s.is_empty()).collect();
    let mut items: Vec<Value> = raw
        .iter()
        .filter(|m| matches(m, &lang, &gender, &age, &style))
        .map(|m| shape(m, false, &asked))
        .collect();
    let mut more = d.get("has_more").and_then(|v| v.as_bool()).unwrap_or(false) || items.len() > PAGE as usize;
    if items.len() > PAGE as usize {
        more = true;
    }
    items.truncate(PAGE as usize);
    let favs = fav_ids(kit);
    for it in &mut items {
        let id = py_str(it.get("id").unwrap_or(&Value::Null));
        it["fav"] = json!(favs.contains(&id));
    }
    let total = d.get("total").and_then(|t| t.as_i64()).unwrap_or(0);
    let mut filters = Map::new();
    for (k, v) in [("lang", &lang), ("gender", &gender), ("age", &age), ("style", &style)] {
        if !v.is_empty() {
            filters.insert(k.to_string(), json!(v));
        }
    }
    Reply::ok(json!({"items": items, "total": total, "page": page, "more": more, "mine": false, "filters": Value::Object(filters)}))
}

fn sanitize_fav_snapshot(voice_id: &str, m: &Map<String, Value>) -> Value {
    let title: String = normalize_ws(&py_str(m.get("title").unwrap_or(&Value::Null))).chars().take(80).collect();
    let description: String = normalize_ws(&py_str(m.get("description").unwrap_or(&Value::Null))).chars().take(200).collect();
    let author: String = normalize_ws(&py_str(m.get("author").unwrap_or(&Value::Null))).chars().take(80).collect();
    let created: String = py_str(m.get("created").unwrap_or(&Value::Null)).chars().take(40).collect();
    let lang: Vec<String> = m
        .get("lang")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().take(8).map(|v| py_str(v).chars().take(16).collect()).collect())
        .unwrap_or_default();
    let tags: Vec<String> = m
        .get("tags")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().take(12).map(|v| py_str(v).chars().take(32).collect()).collect())
        .unwrap_or_default();
    let cover = m
        .get("cover")
        .and_then(|v| v.as_str())
        .filter(|s| s.starts_with("https://") && s.len() <= 300)
        .map(|s| json!(s))
        .unwrap_or(Value::Null);
    let uses = m.get("uses").and_then(|v| v.as_i64()).unwrap_or(0).max(0);
    let mine = m.get("mine").and_then(|v| v.as_bool()).unwrap_or(false);
    json!({
        "id": voice_id,
        "title": if title.is_empty() { "Untitled voice".to_string() } else { title },
        "lang": lang,
        "tags": tags,
        "description": description,
        "cover": cover,
        "uses": uses,
        "author": author,
        "created": created,
        "mine": mine,
        "fav": true,
    })
}

async fn put_fav(kit: &Kit, voice_id: &str, body: &Value) -> Reply {
    if !valid_voice(voice_id) {
        return Reply::err(400, "Bad voice id.");
    }
    let snapshot = body.get("voice").cloned();
    let data = match snapshot {
        Some(Value::Object(m)) if m.get("id").and_then(|v| v.as_str()) == Some(voice_id) => {
            sanitize_fav_snapshot(voice_id, &m)
        }
        _ => match fish_get(kit, &format!("/model/{voice_id}"), &[]).await {
            Ok(v) => {
                let mut d = voice_dict(&v, false);
                if let Some(o) = d.as_object_mut() {
                    o.insert("id".into(), json!(voice_id));
                    o.insert("fav".into(), json!(true));
                    o.remove("sample");
                }
                d
            }
            Err((_, m)) => return Reply::err(502, m.chars().take(200).collect::<String>()),
        },
    };
    if let Err(e) = save_fav(kit, voice_id, &data) {
        return Reply::err(500, format!("Could not save that favorite ({e})."));
    }
    Reply::ok(json!({"items": fav_items(kit), "voice": voice_id}))
}

fn del_fav(kit: &Kit, voice_id: &str) -> Reply {
    if !valid_voice(voice_id) {
        return Reply::err(400, "Bad voice id.");
    }
    if let Err(e) = kit.with_db(|c| c.execute("delete from voicelab_favs where voice = ?1", [voice_id]).map(|_| ())) {
        return Reply::err(500, format!("Could not remove that favorite ({e})."));
    }
    Reply::ok(json!({"items": fav_items(kit)}))
}

fn put_presets(kit: &Kit, body: &Value) -> Reply {
    let Some(incoming) = body.as_object() else {
        return Reply::err(422, "Send the presets as an object.");
    };
    let mut merged = presets(kit);
    for (voice, value) in incoming {
        if !valid_voice(voice) {
            return Reply::err(400, "Bad voice id in the presets.");
        }
        if value.is_null() {
            merged.remove(voice);
            continue;
        }
        match preset_value(value) {
            Ok(v) => {
                merged.insert(voice.clone(), v);
            }
            Err(m) => return Reply::err(422, m),
        }
    }
    if merged.len() > 500 {
        return Reply::err(413, "Too many voice presets.");
    }
    if let Err(e) = kit.kv_set("voicelab", "presets", &Value::Object(merged.clone())) {
        return Reply::err(500, format!("Could not save the presets ({e})."));
    }
    Reply::ok(json!({"presets": Value::Object(merged), "levels": levels()}))
}

async fn preview(kit: &Kit, body: &Value) -> Reply {
    let voice = body.get("voice").and_then(|v| v.as_str()).unwrap_or("");
    if !valid_voice(voice) {
        return Reply::err(400, "Bad voice id.");
    }
    let mut text: String = normalize_ws(body.get("text").and_then(|v| v.as_str()).unwrap_or("")).chars().take(240).collect();
    if text.is_empty() {
        text = PREVIEW_TEXT.to_string();
    }
    let key = hash32(&format!("voicelab|{voice}|{text}"));
    let name = format!("{key}.mp3");
    let dir = kit.feature_dir("voicelab");
    let path = dir.join(&name);
    let cached_dur: Option<f64> = kit
        .with_db(|c| {
            let r = c.query_row("select duration from voicelab_clips where key = ?1", [&key], |r| r.get::<_, f64>(0));
            Ok(r.ok())
        })
        .unwrap_or(None);
    let cached = cached_dur.is_some() && path.is_file();
    let duration = if cached {
        cached_dur.unwrap_or(0.0)
    } else {
        match kit.synthesize(&text, voice, &SynthOptions::default()).await {
            Ok((audio, dur)) => {
                let tmp = dir.join(format!("{key}.{}.part", std::process::id()));
                if let Err(e) = std::fs::write(&tmp, &audio).and_then(|_| std::fs::rename(&tmp, &path)) {
                    let _ = std::fs::remove_file(&tmp);
                    return Reply::err(500, format!("Could not save the preview ({e})."));
                }
                let _ = kit.with_db(|c| {
                    c.execute(
                        "insert or replace into voicelab_clips (key, file, voice, text, duration, created) values (?1,?2,?3,?4,?5,?6)",
                        rusqlite::params![key, name, voice, text, dur, now()],
                    )
                    .map(|_| ())
                });
                dur
            }
            Err(e) => return Reply::err(502, e.message.chars().take(240).collect::<String>()),
        }
    };
    Reply::ok(json!({
        "url": kit.file_url("voicelab", &name),
        "duration": round2(duration),
        "cached": cached,
        "text": text,
        "voice": voice,
    }))
}

fn clip(kit: &Kit, name: &str) -> Reply {
    let ok = name.len() == 36
        && name.ends_with(".mp3")
        && name[..32].chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase());
    if !ok {
        return Reply::err(400, "Bad clip name.");
    }
    let path = kit.feature_dir("voicelab").join(name);
    if !path.is_file() {
        return Reply::err(404, "Not found.");
    }
    Reply::ok(json!({"url": kit.file_url("voicelab", name)}))
}

async fn clone_start(kit: &Kit, req: &Request<'_>) -> Reply {
    if !truthy(req.body.get("consent")) {
        return Reply::err(400, "Confirm the recording is your own voice, or that you have permission.");
    }
    let name: String = normalize_ws(&req.str("title")).chars().take(60).collect();
    if name.chars().count() < 2 {
        return Reply::err(400, "Give the voice a name.");
    }
    let Some((filename, data)) = req.files.first() else {
        return Reply::err(415, "Send a webm, ogg, m4a, mp3 or wav recording.");
    };
    let Some(ext) = sample_ext(filename) else {
        return Reply::err(415, "Send a webm, ogg, m4a, mp3 or wav recording.");
    };
    if data.len() > MAX_SAMPLE {
        return Reply::err(413, "That file is larger than 25 MB.");
    }
    if data.len() < 4000 {
        return Reply::err(400, "That recording is too short to use.");
    }
    match self_count(kit).await {
        Ok(n) if n >= FREE_VOICES => return Reply::err(409, format!("All {FREE_VOICES} free voices are used. Remove one first.")),
        Ok(_) => {}
        Err((s, m)) => return Reply::err(s, m),
    }
    // mp3/wav headers are read here; other containers trust the client's own timer.
    let seconds = audio_seconds(&ext, data).or_else(|| req.body.get("seconds").and_then(num));
    let seconds = match seconds {
        Some(s) => match check_duration(s) {
            Ok(s) => Some(s),
            Err((st, m)) => return Reply::err(st, m),
        },
        None => None,
    };
    let transcript = normalize_ws(&req.str("transcript"));
    let texts = if transcript.is_empty() { None } else { Some(transcript.chars().take(600).collect::<String>()) };

    let kit2 = kit.clone();
    let title2 = name.clone();
    let filename2 = format!("sample.{ext}");
    let audio = data.clone();
    let job = kit.start_job("clone", None, move |progress| async move {
        progress.set("Sending the sample to Fish", 0.35);
        let id = fish_clone(&kit2, &title2, &filename2, &ext, &audio, texts.as_deref())
            .await
            .map_err(|(_, m)| m)?;
        progress.set("Training the voice", 0.85);
        Ok(id)
    });
    Reply::ok(json!({"job": job, "title": name, "seconds": seconds.map(round1)}))
}

async fn clone_state(kit: &Kit, job: &str) -> Reply {
    let row = match kit.store().job(job) {
        Ok(Some(r)) if r.kind == "clone" => r,
        Ok(_) => return Reply::err(404, "No such job."),
        Err(e) => return Reply::err(500, format!("Could not read that job ({e}).")),
    };
    let mut out = json!({
        "job": row.id,
        "status": row.status,
        "detail": row.detail,
        "progress": row.progress,
        "voice": Value::Null,
    });
    if row.status == "done" && valid_voice(&row.result) {
        let v = match fish_get(kit, &format!("/model/{}", row.result), &[]).await {
            Ok(v) => voice_dict(&v, true),
            Err(_) => json!({"id": row.result, "title": "", "lang": [], "tags": [], "cover": null, "mine": true}),
        };
        out["voice"] = v;
    }
    Reply::ok(out)
}

/// Remove one of the account's own cloned voices (never a public library voice).
async fn delete_mine(kit: &Kit, voice_id: &str) -> Reply {
    if !valid_voice(voice_id) {
        return Reply::err(400, "Bad voice id.");
    }
    let owned = match fish_get(
        kit,
        "/model",
        &[("page_size".into(), "50".into()), ("page_number".into(), "1".into()), ("self".into(), "true".into())],
    )
    .await
    {
        Ok(v) => v,
        Err((s, m)) => return Reply::err(s, m),
    };
    let ids: HashSet<String> = owned
        .get("items")
        .and_then(|i| i.as_array())
        .map(|a| a.iter().filter_map(|m| m.get("_id").and_then(|v| v.as_str()).map(str::to_string)).collect())
        .unwrap_or_default();
    if !ids.contains(voice_id) {
        return Reply::err(403, "That is not one of your voices.");
    }
    if let Err((s, m)) = fish_delete(kit, &format!("/model/{voice_id}")).await {
        return Reply::err(s, m);
    }
    let _ = kit.with_db(|c| c.execute("delete from voicelab_favs where voice = ?1", [voice_id]).map(|_| ()));
    Reply::ok(json!({"ok": true, "voice": voice_id}))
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
    use serde_json::Value;
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::time::Duration;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const SARAH: &str = "933563129e564b19a115bedd57b7406a";
    const MALE: &str = "11111111111111111111111111111111";
    const JA: &str = "22222222222222222222222222222222";
    const MIXED: &str = "33333333333333333333333333333333";
    const NEW: &str = "44444444444444444444444444444444";
    const MINE: &str = "55555555555555555555555555555555";

    fn fast_retry() -> RetryPolicy {
        RetryPolicy { attempts: 1, backoff_base: 0.001, backoff_jitter: 0.0, transport_base: 0.001, transport_jitter: 0.0, disable_for: 0.0 }
    }

    /// A real app state on a temp dir, its Fish client pointed at `base` (a mock server).
    fn kit_at(base: &str) -> (tempfile::TempDir, Kit) {
        let dir = tempfile::TempDir::new().unwrap();
        std::fs::write(dir.path().join("secrets.json"), r#"{"fish_api_key":"test-key"}"#).unwrap();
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

    async fn call(kit: &Kit, method: &str, path: &str, query: &[(&str, &str)], body: Value) -> (u16, Value) {
        call_files(kit, method, path, query, body, vec![]).await
    }

    async fn call_files(
        kit: &Kit,
        method: &str,
        path: &str,
        query: &[(&str, &str)],
        body: Value,
        files: Vec<(String, Vec<u8>)>,
    ) -> (u16, Value) {
        let parts: Vec<&str> = path.trim_matches('/').split('/').collect();
        let q: HashMap<String, String> = query.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        let req = Request { method, parts: parts[1..].to_vec(), query: &q, body: &body, files };
        let reply = plugins::route(kit, parts[0], req).await.expect("plugin exists");
        (reply.status, reply.json)
    }

    fn item(id: &str, title: &str, tags: &[&str], langs: &[&str]) -> Value {
        json!({"_id": id, "title": title, "tags": tags, "languages": langs, "task_count": 10,
               "description": "", "cover_image": null, "created_at": "2026-01-01T00:00:00Z",
               "author": {"nickname": "Tester"}})
    }

    fn items() -> Vec<Value> {
        vec![
            item(SARAH, "Sarah", &["female", "young", "narration", "calm"], &["en"]),
            item(MALE, "Old Man", &["male", "old", "narration"], &["en"]),
            item(JA, "元気な女性", &["female", "young", "conversational"], &["ja"]),
            item(MIXED, "Near miss", &["female", "middle-aged", "social-media"], &["en"]),
        ]
    }

    fn mine_item() -> Value {
        item(MINE, "My clone", &[], &["en"])
    }

    fn sse() -> String {
        let audio = base64::engine::general_purpose::STANDARD.encode(b"ID3\x04\x00\x00\x00\x00\x00\x00AAA");
        let chunk = json!({
            "audio_base64": audio,
            "chunk_seq": 0,
            "chunk_audio_offset_sec": 0.0,
            "alignment": {"audio_duration": 2.4, "segments": [{"text": "Here", "start": 0.0, "end": 2.4}]}
        });
        format!("data: {chunk}\n\ndata: [DONE]\n\n")
    }

    async fn library(server: &MockServer) {
        Mock::given(method("GET"))
            .and(path("/model"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"total": 90, "items": items(), "has_more": true})))
            .mount(server)
            .await;
    }

    async fn self_list(server: &MockServer, total: i64, list: Vec<Value>) {
        Mock::given(method("GET"))
            .and(path("/model"))
            .and(query_param("self", "true"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"total": total, "items": list, "has_more": false})))
            .mount(server)
            .await;
    }

    fn wav_with_seconds(seconds: f64) -> Vec<u8> {
        let byte_rate: u32 = 88_200; // 44.1 kHz, mono, 16-bit
        let data_size = (byte_rate as f64 * seconds) as u32;
        let mut b: Vec<u8> = Vec::new();
        b.extend_from_slice(b"RIFF");
        b.extend_from_slice(&(36u32.wrapping_add(data_size)).to_le_bytes());
        b.extend_from_slice(b"WAVE");
        b.extend_from_slice(b"fmt ");
        b.extend_from_slice(&16u32.to_le_bytes());
        b.extend_from_slice(&1u16.to_le_bytes());
        b.extend_from_slice(&1u16.to_le_bytes());
        b.extend_from_slice(&44_100u32.to_le_bytes());
        b.extend_from_slice(&byte_rate.to_le_bytes());
        b.extend_from_slice(&2u16.to_le_bytes());
        b.extend_from_slice(&16u16.to_le_bytes());
        b.extend_from_slice(b"data");
        b.extend_from_slice(&data_size.to_le_bytes());
        b.resize(6000, 0);
        b
    }

    // ---------------------------------------------------------------- filters

    #[test]
    fn params_map_filters_to_fish_tags() {
        let p = params_for("ja", "female", "young", "narration", "  Sarah  ", "new", 2, FETCH);
        let d: HashMap<&str, &str> = p.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        assert_eq!(d["language"], "ja");
        assert_eq!(d["sort_by"], "created_at");
        assert_eq!(d["page_number"], "2");
        assert_eq!(d["title"], "Sarah");
        let p = params_for("", "female", "young", "narration", "", "popular", 1, FETCH);
        let tags: Vec<&str> = p.iter().filter(|(k, _)| k == "tag").map(|(_, v)| v.as_str()).collect();
        assert_eq!(tags, vec!["female", "young", "narration"]);
        assert_eq!(
            params_for("", "", "", "", "", "popular", 1, FETCH).iter().find(|(k, _)| k == "sort_by").unwrap().1,
            "task_count"
        );
    }

    #[test]
    fn params_never_forward_unknown_filters() {
        for junk in ["__proto__", "female' or 1=1", "", "MALE"] {
            let p = params_for("", junk, junk, junk, "", "popular", 1, FETCH);
            let tags: Vec<&String> = p.iter().filter(|(k, _)| k == "tag").map(|(_, v)| v).collect();
            assert!(tags.is_empty(), "{junk:?} -> {tags:?}");
        }
    }

    #[test]
    fn matches_rejects_near_misses() {
        let it = items();
        assert!(matches(&it[0], "en", "female", "young", "narration"));
        assert!(!matches(&it[1], "", "female", "", ""));
        assert!(!matches(&it[2], "en", "", "", ""));
        assert!(!matches(&it[3], "", "", "young", ""));
        assert!(!matches(&it[0], "", "", "", "conversational"));
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 60, ..ProptestConfig::default() })]

        /// A voice passes a filter only when it really carries that tag.
        #[test]
        fn property_a_voice_matches_a_filter_only_when_it_carries_the_tag(
            item_tags in prop::collection::vec(prop::sample::select(vec!["female", "male", "young", "old", "narration", "calm"]), 0..=6),
            asked in prop::sample::select(vec!["female", "male", "young", "old", "narration", "calm"]),
        ) {
            let it = json!({"tags": item_tags, "languages": ["en"]});
            let gender = if asked == "female" || asked == "male" { asked } else { "" };
            let age = if asked == "young" || asked == "old" { asked } else { "" };
            let style = if asked == "narration" || asked == "calm" { asked } else { "" };
            let expected = item_tags.iter().any(|t| *t == asked);
            prop_assert_eq!(matches(&it, "", gender, age, style), expected);
        }
    }

    // ---------------------------------------------------------------- browse and facets

    #[tokio::test]
    async fn browse_filters_and_flags_favorites_through_the_router() {
        let server = MockServer::start().await;
        library(&server).await;
        let (_dir, kit) = kit_at(&server.uri());

        let (status, _) = call(&kit, "PUT", &format!("voicelab/favs/{SARAH}"), &[], json!({"voice": {"id": SARAH, "title": "Sarah"}})).await;
        assert_eq!(status, 200);

        let (status, d) = call(&kit, "GET", "voicelab/browse", &[("gender", "female"), ("style", "narration")], json!(null)).await;
        assert_eq!(status, 200, "{d}");
        let ids: Vec<&str> = d["items"].as_array().unwrap().iter().map(|i| i["id"].as_str().unwrap()).collect();
        assert_eq!(ids, vec![SARAH]);
        assert_eq!(d["items"][0]["fav"], true);
        assert_eq!(d["more"], true);

        let (_s, lang) = call(&kit, "GET", "voicelab/browse", &[("lang", "ja")], json!(null)).await;
        let ids: Vec<&str> = lang["items"].as_array().unwrap().iter().map(|i| i["id"].as_str().unwrap()).collect();
        assert_eq!(ids, vec![JA]);
    }

    #[tokio::test]
    async fn browse_mine_lists_owned_voices() {
        let server = MockServer::start().await;
        self_list(&server, 2, vec![mine_item()]).await;
        let (_dir, kit) = kit_at(&server.uri());
        let (status, d) = call(&kit, "GET", "voicelab/browse", &[("mine", "1")], json!(null)).await;
        assert_eq!(status, 200, "{d}");
        assert_eq!(d["mine"], true);
        let ids: Vec<&str> = d["items"].as_array().unwrap().iter().map(|i| i["id"].as_str().unwrap()).collect();
        assert_eq!(ids, vec![MINE]);
        assert_eq!(d["items"][0]["mine"], true);
    }

    #[tokio::test]
    async fn languages_and_facets() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/model/languages"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!(["en", "ja"])))
            .mount(&server)
            .await;
        let (_dir, kit) = kit_at(&server.uri());
        let (status, d) = call(&kit, "GET", "voicelab/languages", &[], json!(null)).await;
        assert_eq!(status, 200, "{d}");
        let codes: Vec<&str> = d["items"].as_array().unwrap().iter().map(|i| i["code"].as_str().unwrap()).collect();
        assert_eq!(codes, vec!["en", "ja"]);
        assert_eq!(d["items"][0]["label"], "English");
        assert_eq!(d["live"], true);
        let genders: Vec<&str> = d["genders"].as_array().unwrap().iter().map(|g| g["code"].as_str().unwrap()).collect();
        assert_eq!(genders, vec!["female", "male"]);
        let ages: Vec<&str> = d["ages"].as_array().unwrap().iter().map(|g| g["code"].as_str().unwrap()).collect();
        assert_eq!(ages, vec!["young", "middle-aged", "old"]);
        assert!(d["styles"].as_array().unwrap().iter().any(|s| s["code"] == "narration"));
    }

    // ---------------------------------------------------------------- duration and consent

    #[test]
    fn duration_rules() {
        assert_eq!(check_duration(8.0).unwrap(), 8.0);
        assert_eq!(check_duration(60.0).unwrap(), 60.0);
        for bad in [7.9, 0.0, 60.1, 300.0] {
            let err = check_duration(bad).unwrap_err();
            assert_eq!(err.0, 422);
            assert!(err.1.to_lowercase().contains("recording"), "{err:?}");
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 40, ..ProptestConfig::default() })]

        #[test]
        fn property_duration_outside_the_window_always_fails(
            short in 0.0f64..7.99,
            long in 60.01f64..400.0,
        ) {
            prop_assert!(check_duration(short).is_err());
            prop_assert!(check_duration(long).is_err());
        }
    }

    #[tokio::test]
    async fn clone_requires_consent() {
        let server = MockServer::start().await;
        let (_dir, kit) = kit_at(&server.uri());
        let (status, out) = call_files(
            &kit,
            "POST",
            "voicelab/clone",
            &[],
            json!({"title": "Mine", "consent": "false"}),
            vec![("take.webm".into(), vec![0u8; 8000])],
        )
        .await;
        assert_eq!(status, 400, "{out}");
        let detail = out["detail"].as_str().unwrap().to_lowercase();
        assert!(detail.contains("permission") || detail.contains("own voice"), "{detail}");
        assert!(server.received_requests().await.unwrap().is_empty(), "touched Fish without consent");
    }

    #[tokio::test]
    async fn clone_rejects_wrong_file_type() {
        let server = MockServer::start().await;
        let (_dir, kit) = kit_at(&server.uri());
        let (status, out) = call_files(
            &kit,
            "POST",
            "voicelab/clone",
            &[],
            json!({"title": "Mine", "consent": "true"}),
            vec![("notes.txt".into(), b"hello".repeat(2000))],
        )
        .await;
        assert_eq!(status, 415, "{out}");
    }

    #[tokio::test]
    async fn clone_rejects_a_short_recording_before_touching_fish() {
        let server = MockServer::start().await;
        self_list(&server, 2, vec![mine_item()]).await;
        let (_dir, kit) = kit_at(&server.uri());
        let (status, out) = call_files(
            &kit,
            "POST",
            "voicelab/clone",
            &[],
            json!({"title": "Mine", "consent": "true"}),
            vec![("take.wav".into(), wav_with_seconds(6.4))],
        )
        .await;
        assert_eq!(status, 422, "{out}");
        assert!(out["detail"].as_str().unwrap().contains("6.4"), "{out}");
        assert!(kit.store().jobs(None).unwrap().is_empty(), "started a clone job anyway");
        let posts = server
            .received_requests()
            .await
            .unwrap()
            .into_iter()
            .filter(|r| r.method.as_str() == "POST")
            .count();
        assert_eq!(posts, 0, "sent the sample to Fish");
    }

    #[tokio::test]
    async fn clone_rejects_a_long_recording() {
        let server = MockServer::start().await;
        self_list(&server, 2, vec![mine_item()]).await;
        let (_dir, kit) = kit_at(&server.uri());
        let (status, out) = call_files(
            &kit,
            "POST",
            "voicelab/clone",
            &[],
            json!({"title": "Mine", "consent": "true"}),
            vec![("take.wav".into(), wav_with_seconds(91.0))],
        )
        .await;
        assert_eq!(status, 422, "{out}");
        assert!(out["detail"].as_str().unwrap().contains("91.0"), "{out}");
        assert!(kit.store().jobs(None).unwrap().is_empty());
    }

    #[tokio::test]
    async fn clone_refuses_when_the_free_voices_are_used() {
        let server = MockServer::start().await;
        self_list(&server, 20, vec![mine_item()]).await;
        let (_dir, kit) = kit_at(&server.uri());
        let (status, out) = call_files(
            &kit,
            "POST",
            "voicelab/clone",
            &[],
            json!({"title": "Mine", "consent": "true"}),
            vec![("take.webm".into(), vec![0u8; 8000])],
        )
        .await;
        assert_eq!(status, 409, "{out}");
        assert!(kit.store().jobs(None).unwrap().is_empty());
    }

    #[tokio::test]
    async fn clone_upload_is_sent_as_is_and_reported_through_the_job() {
        let server = MockServer::start().await;
        self_list(&server, 2, vec![mine_item()]).await;
        Mock::given(method("POST"))
            .and(path("/model"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"_id": NEW, "title": "Lorelei test voice"})))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(format!("/model/{NEW}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"_id": NEW, "title": "Lorelei test voice", "languages": ["en"], "tags": []})))
            .mount(&server)
            .await;
        let (_dir, kit) = kit_at(&server.uri());
        let (status, body) = call_files(
            &kit,
            "POST",
            "voicelab/clone",
            &[],
            json!({"title": "Lorelei test voice", "consent": "true", "transcript": "Hello there, this is my voice."}),
            vec![("take.wav".into(), wav_with_seconds(15.2))],
        )
        .await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["seconds"], 15.2);
        let job = body["job"].as_str().unwrap().to_string();
        let mut row = None;
        for _ in 0..100 {
            if let Some(r) = kit.store().job(&job).unwrap() {
                if r.status == "done" || r.status == "error" {
                    row = Some(r);
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        let row = row.expect("the clone job never finished");
        assert_eq!(row.status, "done", "{}", row.detail);
        assert_eq!(row.result, NEW);
        let state = call(&kit, "GET", &format!("voicelab/clone/{job}"), &[], json!(null)).await;
        assert_eq!(state.0, 200);
        assert_eq!(state.1["status"], "done");
        assert_eq!(state.1["voice"]["id"], NEW);
        assert_eq!(state.1["voice"]["mine"], true);

        // the multipart body carries the documented Fish clone fields and the bytes untouched
        let reqs = server.received_requests().await.unwrap();
        let post = reqs.iter().find(|r| r.method.as_str() == "POST").expect("no clone POST");
        let text = String::from_utf8_lossy(&post.body);
        for needle in ["name=\"title\"", "name=\"type\"", "tts", "name=\"train_mode\"", "fast", "name=\"visibility\"", "private", "name=\"voices\"; filename=\"sample.wav\""] {
            assert!(text.contains(needle), "multipart body is missing {needle}");
        }
        assert!(text.contains("Hello there, this is my voice."), "transcript was dropped");
    }

    // ---------------------------------------------------------------- preview

    #[tokio::test]
    async fn preview_is_cached_by_voice_and_text() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/tts/stream/with-timestamp"))
            .respond_with(ResponseTemplate::new(200).set_body_string(sse()))
            .mount(&server)
            .await;
        let (_dir, kit) = kit_at(&server.uri());
        let a = call(&kit, "POST", "voicelab/preview", &[], json!({"voice": SARAH})).await;
        let b = call(&kit, "POST", "voicelab/preview", &[], json!({"voice": SARAH})).await;
        let c = call(&kit, "POST", "voicelab/preview", &[], json!({"voice": MALE})).await;
        let d = call(&kit, "POST", "voicelab/preview", &[], json!({"voice": SARAH, "text": "Another line entirely."})).await;
        assert_eq!(a.0, 200, "{}", a.1);
        assert_eq!(a.1["cached"], false);
        assert_eq!(b.1["cached"], true);
        assert_eq!(a.1["url"], b.1["url"]);
        assert_ne!(c.1["url"], a.1["url"]);
        assert_ne!(d.1["url"], a.1["url"]);
        assert_eq!(a.1["duration"], 2.4);
        let synth_calls = server
            .received_requests()
            .await
            .unwrap()
            .into_iter()
            .filter(|r| r.url.path() == "/v1/tts/stream/with-timestamp")
            .count();
        assert_eq!(synth_calls, 3);

        let name = a.1["url"].as_str().unwrap().rsplit('/').next().unwrap();
        let file = kit.feature_dir("voicelab").join(name);
        assert!(file.is_file());
        assert!(std::fs::read(&file).unwrap().starts_with(b"ID3"));
        let clip = call(&kit, "GET", &format!("voicelab/clip/{name}"), &[], json!(null)).await;
        assert_eq!(clip.0, 200);
    }

    #[tokio::test]
    async fn preview_rejects_bad_voice_and_missing_clip() {
        let server = MockServer::start().await;
        let (_dir, kit) = kit_at(&server.uri());
        assert_eq!(call(&kit, "POST", "voicelab/preview", &[], json!({"voice": "nope"})).await.0, 400);
        assert_eq!(call(&kit, "GET", &format!("voicelab/clip/{}.mp3", "a".repeat(32)), &[], json!(null)).await.0, 404);
        assert_eq!(call(&kit, "GET", "voicelab/clip/../../etc/passwd", &[], json!(null)).await.0, 404);
    }

    // ---------------------------------------------------------------- presets and favorites

    #[tokio::test]
    async fn presets_are_stored_under_the_key_the_core_reads() {
        let server = MockServer::start().await;
        let (_dir, kit) = kit_at(&server.uri());
        let (status, out) = call(&kit, "PUT", "voicelab/presets", &[], json!({SARAH: {"temperature": 1.0, "top_p": 0.9}})).await;
        assert_eq!(status, 200, "{out}");
        let got = call(&kit, "GET", "voicelab/presets", &[], json!(null)).await;
        assert_eq!(got.1["presets"][SARAH], json!({"temperature": 1.0, "top_p": 0.9}));
        assert_eq!(got.1["levels"]["expressive"], json!({"temperature": 1.0, "top_p": 0.9}));
        // the core's own reader sees the same key
        let from_core = kit.store().presets().unwrap();
        assert_eq!(from_core.get(SARAH).unwrap()["top_p"], 0.9);
        // null clears one voice and leaves the rest
        call(&kit, "PUT", "voicelab/presets", &[], json!({MALE: {"temperature": 0.45, "top_p": 0.55}})).await;
        call(&kit, "PUT", "voicelab/presets", &[], json!({SARAH: null})).await;
        let got = call(&kit, "GET", "voicelab/presets", &[], json!(null)).await;
        assert!(got.1["presets"].get(SARAH).is_none());
        assert_eq!(got.1["presets"][MALE]["top_p"], 0.55);
    }

    #[tokio::test]
    async fn presets_validate_values_and_ids() {
        let server = MockServer::start().await;
        let (_dir, kit) = kit_at(&server.uri());
        assert_eq!(call(&kit, "PUT", "voicelab/presets", &[], json!({SARAH: {"temperature": 3, "top_p": 0.9}})).await.0, 422);
        assert_eq!(call(&kit, "PUT", "voicelab/presets", &[], json!({SARAH: {"temperature": 1, "top_p": 1.4}})).await.0, 422);
        assert_eq!(call(&kit, "PUT", "voicelab/presets", &[], json!({SARAH: {"temperature": "hot"}})).await.0, 422);
        assert_eq!(call(&kit, "PUT", "voicelab/presets", &[], json!({"not-a-voice": {"temperature": 1, "top_p": 0.5}})).await.0, 400);
    }

    #[tokio::test]
    async fn favorites_round_trip_without_the_network() {
        let server = MockServer::start().await;
        library(&server).await;
        let (_dir, kit) = kit_at(&server.uri());
        let (status, out) = call(
            &kit,
            "PUT",
            &format!("voicelab/favs/{SARAH}"),
            &[],
            json!({"voice": {"id": SARAH, "title": "Sarah", "lang": ["en"], "tags": ["female"], "sample": "https://x/y.mp3"}}),
        )
        .await;
        assert_eq!(status, 200, "{out}");
        let got = call(&kit, "GET", "voicelab/favs", &[], json!(null)).await;
        let list = got.1["items"].as_array().unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0]["id"], SARAH);
        assert_eq!(list[0]["title"], "Sarah");
        assert!(list[0].get("sample").is_none(), "a signed sample link was kept");
        let browse = call(&kit, "GET", "voicelab/browse", &[], json!(null)).await;
        assert_eq!(browse.1["items"][0]["fav"], true);
        call(&kit, "DELETE", &format!("voicelab/favs/{SARAH}"), &[], json!(null)).await;
        assert_eq!(call(&kit, "GET", "voicelab/favs", &[], json!(null)).await.1["items"].as_array().unwrap().len(), 0);
        assert_eq!(call(&kit, "PUT", "voicelab/favs/zzz", &[], json!({})).await.0, 400);
    }

    #[tokio::test]
    async fn favorite_falls_back_to_fish_when_no_snapshot() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path(format!("/model/{MALE}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"_id": MALE, "title": "Sarah", "languages": ["en"], "tags": ["female"]})))
            .mount(&server)
            .await;
        let (_dir, kit) = kit_at(&server.uri());
        let (status, out) = call(&kit, "PUT", &format!("voicelab/favs/{MALE}"), &[], json!(null)).await;
        assert_eq!(status, 200, "{out}");
        assert_eq!(out["items"][0]["title"], "Sarah");
    }

    #[tokio::test]
    async fn delete_mine_refuses_public_voices() {
        let server = MockServer::start().await;
        self_list(&server, 1, vec![mine_item()]).await;
        let (_dir, kit) = kit_at(&server.uri());
        let (status, out) = call(&kit, "DELETE", &format!("voicelab/mine/{SARAH}"), &[], json!(null)).await;
        assert_eq!(status, 403, "{out}");
        let deletes = server
            .received_requests()
            .await
            .unwrap()
            .into_iter()
            .filter(|r| r.method.as_str() == "DELETE")
            .count();
        assert_eq!(deletes, 0, "deleted a public voice");
    }

    #[tokio::test]
    async fn delete_mine_removes_an_owned_voice() {
        let server = MockServer::start().await;
        self_list(&server, 1, vec![mine_item()]).await;
        Mock::given(method("DELETE"))
            .and(path(format!("/model/{MINE}")))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;
        let (_dir, kit) = kit_at(&server.uri());
        let (status, out) = call(&kit, "DELETE", &format!("voicelab/mine/{MINE}"), &[], json!(null)).await;
        assert_eq!(status, 200, "{out}");
        assert_eq!(out["ok"], true);
        assert_eq!(out["voice"], MINE);
    }

    #[tokio::test]
    async fn clone_state_rejects_non_clone_jobs() {
        let server = MockServer::start().await;
        let (_dir, kit) = kit_at(&server.uri());
        kit.store().put_job("not-a-clone", None, "export", "done", "done", 1.0, "/exports/a.mp3").unwrap();
        let (status, _) = call(&kit, "GET", "voicelab/clone/not-a-clone", &[], json!(null)).await;
        assert_eq!(status, 404);
    }

    #[test]
    fn mp3_seconds_rejects_vbr_and_reserved_mpeg_version() {
        // MPEG1 Layer3 128kbps 44.1kHz frame header + Xing VBR tag -> must return None
        let mut vbr = vec![0u8; 512];
        vbr[0] = 0xFF;
        vbr[1] = 0xFB;
        vbr[2] = 0x90;
        vbr[3] = 0x00;
        vbr[36..40].copy_from_slice(b"Xing");
        assert_eq!(mp3_seconds(&vbr), None);

        // Reserved version (ver == 1 -> bits 0b01 in header[1] >> 3 & 3) -> must return None
        let mut bad_ver = vec![0u8; 512];
        bad_ver[0] = 0xFF;
        bad_ver[1] = 0xEB;
        bad_ver[2] = 0x90;
        bad_ver[3] = 0x00;
        assert_eq!(mp3_seconds(&bad_ver), None);
    }

    #[tokio::test]
    async fn feature_is_registered_with_its_web_files() {
        let feats = plugins::features();
        let me = feats["features"].as_array().unwrap().iter().find(|f| f["name"] == "voicelab").expect("voicelab registered");
        assert_eq!(me["ok"], true);
        assert_eq!(me["web"], true);
        assert_eq!(me["css"], true);
        assert!(feats["web"].as_array().unwrap().iter().any(|w| w["name"] == "voicelab" && w["css"] == true));
    }

    /// One real Fish preview through the whole router. Ignored by default; needs FISH_API_KEY.
    #[tokio::test]
    #[ignore = "live Fish Audio preview: needs FISH_API_KEY"]
    async fn live_preview_makes_real_audio() {
        let key = std::env::var("FISH_API_KEY").unwrap_or_default();
        assert!(!key.trim().is_empty(), "FISH_API_KEY is not set (source ~/.config/lorelei/env)");
        let dir = tempfile::TempDir::new().unwrap();
        std::fs::write(dir.path().join("secrets.json"), format!("{{\"fish_api_key\":\"{key}\"}}")).unwrap();
        let state = AppState::new(dir.path().to_path_buf()).unwrap().into_shared();
        let kit = Kit::new(state);
        let (status, out) = call(&kit, "POST", "voicelab/preview", &[], json!({"voice": SARAH, "text": "A short live check."})).await;
        assert_eq!(status, 200, "{out}");
        let name = out["url"].as_str().unwrap().rsplit('/').next().unwrap();
        let bytes = std::fs::read(kit.feature_dir("voicelab").join(name)).unwrap();
        assert!(bytes.len() > 4000, "preview is only {} bytes", bytes.len());
        // Fish usually starts the stream with ID3, but a bare MPEG frame sync is valid too.
        assert!(
            bytes.starts_with(b"ID3") || (bytes[0] == 0xFF && (bytes[1] & 0xE0) == 0xE0),
            "not an mp3: {:?}",
            &bytes[..3]
        );
        println!("live preview: {} bytes, {:.2}s", bytes.len(), out["duration"].as_f64().unwrap_or(0.0));
    }
}
