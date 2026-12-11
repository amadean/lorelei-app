//! End-to-end export: a document is voiced through the real engine against a mock Fish server,
//! then joined byte-wise. The result is played through `ffprobe` to prove the duration is the
//! sum of the segments.

use lorelei_lib::core::engine::Engine;
use lorelei_lib::core::fish::{FishClient, RetryPolicy};
use lorelei_lib::core::jobs::Jobs;
use lorelei_lib::core::segment::{build, Block, Chapter, Doc};
use lorelei_lib::core::store::{DocMeta, Store};
use serde_json::json;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use tempfile::TempDir;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

const SEG_SECONDS: f64 = 1.2;

fn tone(seconds: f64, path: &Path) {
    let status = Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi", "-i"])
        .arg(format!("sine=frequency=440:duration={seconds}"))
        .args(["-c:a", "libmp3lame", "-b:a", "64k"])
        .arg(path)
        .status()
        .expect("ffmpeg");
    assert!(status.success(), "ffmpeg failed");
}

fn duration(path: &Path) -> f64 {
    let out = Command::new("ffprobe")
        .args(["-v", "error", "-show_entries", "format=duration", "-of", "default=nw=1:nk=1"])
        .arg(path)
        .output()
        .expect("ffprobe");
    String::from_utf8_lossy(&out.stdout).trim().parse().expect("duration")
}

/// Answers like Fish: one SSE chunk carrying the mp3 and an alignment for the request's text.
struct FishResponder {
    mp3: Vec<u8>,
}

impl Respond for FishResponder {
    fn respond(&self, req: &Request) -> ResponseTemplate {
        let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap_or_default();
        let text = body.get("text").and_then(|t| t.as_str()).unwrap_or("");
        let words: Vec<serde_json::Value> = text
            .split_whitespace()
            .enumerate()
            .map(|(i, w)| json!({"text": w, "start": i as f64 * 0.1, "end": i as f64 * 0.1 + 0.09}))
            .collect();
        let chunk = json!({
            "audio_base64": base64_encode(&self.mp3),
            "chunk_seq": 0,
            "chunk_audio_offset_sec": 0.0,
            "alignment": {"audio_duration": SEG_SECONDS, "segments": words},
        });
        ResponseTemplate::new(200)
            .insert_header("content-type", "text/event-stream")
            .set_body_string(format!("data: {chunk}\n\ndata: [DONE]\n\n"))
    }
}

fn base64_encode(bytes: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

#[tokio::test]
async fn export_writes_one_playable_mp3_whose_duration_is_the_sum() {
    let dir = TempDir::new().unwrap();
    let mp3_path = dir.path().join("one.mp3");
    tone(SEG_SECONDS, &mp3_path);
    let mp3 = std::fs::read(&mp3_path).unwrap();

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/tts/stream/with-timestamp"))
        .respond_with(FishResponder { mp3 })
        .mount(&server)
        .await;

    let store = Arc::new(Store::open(dir.path().join("data")).unwrap());
    let fish = Arc::new(FishClient::with_options("k", server.uri(), vec!["s3-pro-free".into()], 3, RetryPolicy::default()));
    let engine = Arc::new(Engine::new(store.clone(), fish));
    let jobs = Jobs::new(store.clone(), engine);

    let doc = Doc {
        title: "Export Test".into(),
        author: "Nobody".into(),
        kind: "txt".into(),
        source: String::new(),
        chapters: vec![Chapter::new(
            "One",
            vec![
                Block::new("p", "The first passage is here."),
                Block::new("p", "The second passage follows it."),
                Block::new("p", "The third one ends the chapter."),
            ],
        )],
    };
    let body = build(&doc, 420);
    assert_eq!(body.segments.len(), 3);
    store
        .save_doc("export-test", &DocMeta { title: doc.title.clone(), author: doc.author.clone(), kind: doc.kind.clone(), ..Default::default() }, &body)
        .unwrap();

    let result = jobs.run_export("exp-abc123", "export-test", None, None).await.expect("export");
    assert_eq!(result, "/exports/Export_Test-abc123.mp3");
    let job = jobs.job("exp-abc123").expect("job row");
    assert_eq!(job.status, "done");
    assert_eq!(job.result, result);
    assert_eq!(job.progress, 1.0);

    let out = store.exports_dir().join(Path::new(&result).file_name().unwrap());
    assert!(out.exists());
    let d = duration(&out);
    let want = 3.0 * SEG_SECONDS;
    assert!((d - want).abs() < 0.3, "export duration {d}, expected about {want}");
}

#[tokio::test]
async fn a_chapter_export_covers_only_that_chapter() {
    let dir = TempDir::new().unwrap();
    let mp3_path = dir.path().join("one.mp3");
    tone(SEG_SECONDS, &mp3_path);
    let mp3 = std::fs::read(&mp3_path).unwrap();
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/tts/stream/with-timestamp"))
        .respond_with(FishResponder { mp3 })
        .mount(&server)
        .await;

    let store = Arc::new(Store::open(dir.path().join("data")).unwrap());
    let fish = Arc::new(FishClient::with_options("k", server.uri(), vec!["s3-pro-free".into()], 3, RetryPolicy::default()));
    let engine = Arc::new(Engine::new(store.clone(), fish));
    let jobs = Jobs::new(store.clone(), engine);

    let doc = Doc {
        title: "Two Chapters".into(),
        author: String::new(),
        kind: "txt".into(),
        source: String::new(),
        chapters: vec![
            Chapter::new("One", vec![Block::new("p", "First chapter only.")]),
            Chapter::new("Two", vec![Block::new("p", "Second chapter only."), Block::new("p", "And its second page.")]),
        ],
    };
    let body = build(&doc, 420);
    store.save_doc("two-chapters", &DocMeta { title: doc.title.clone(), kind: "txt".into(), ..Default::default() }, &body).unwrap();

    let result = jobs.run_export("exp-def456", "two-chapters", Some(1), None).await.expect("export");
    let out = store.exports_dir().join(Path::new(&result).file_name().unwrap());
    let d = duration(&out);
    assert!((d - 2.0 * SEG_SECONDS).abs() < 0.3, "chapter export duration {d}");
}
