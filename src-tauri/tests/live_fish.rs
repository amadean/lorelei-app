//! One real Fish Audio request through the whole engine: store -> segment -> fish -> align.
//!
//! Ignored by default. Run it when `FISH_API_KEY` is in the environment:
//! `set -a; . ~/.config/lorelei/env; set +a; cargo test -- --ignored live_`
//!
//! It never prints the key.

use lorelei_lib::core::align::coverage;
use lorelei_lib::core::engine::{Engine, SegmentEntry};
use lorelei_lib::core::fish::FishClient;
use lorelei_lib::core::segment::{build, Block, Chapter, Doc};
use lorelei_lib::core::store::{DocMeta, Store};
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use tempfile::TempDir;

fn duration(path: &Path) -> f64 {
    let out = Command::new("ffprobe")
        .args(["-v", "error", "-show_entries", "format=duration", "-of", "default=nw=1:nk=1"])
        .arg(path)
        .output()
        .expect("ffprobe");
    String::from_utf8_lossy(&out.stdout).trim().parse().unwrap_or(0.0)
}

#[tokio::test]
#[ignore = "live Fish Audio request: needs FISH_API_KEY"]
async fn live_two_sentences_through_the_engine() {
    let key = std::env::var("FISH_API_KEY").unwrap_or_default();
    assert!(!key.trim().is_empty(), "FISH_API_KEY is not set (source ~/.config/lorelei/env)");

    let dir = TempDir::new().unwrap();
    let store = Arc::new(Store::open(dir.path()).unwrap());
    let fish = Arc::new(FishClient::new(key));
    let engine = Engine::new(store.clone(), fish);

    let doc = Doc {
        title: "Live Check".into(),
        author: String::new(),
        kind: "txt".into(),
        source: String::new(),
        chapters: vec![Chapter::new(
            "One",
            vec![
                Block::new("p", "The lantern was still burning."),
                Block::new("p", "She read one more page."),
            ],
        )],
    };
    let body = build(&doc, 420);
    assert_eq!(body.segments.len(), 2, "want two short sentences");
    store
        .save_doc("live-check", &DocMeta { title: doc.title.clone(), kind: "txt".into(), ..Default::default() }, &body)
        .unwrap();

    let mut lines = Vec::new();
    for i in 0..body.segments.len() {
        let entry = engine.segment_audio(&body, i, "933563129e564b19a115bedd57b7406a", None).await.expect("synthesis");
        match entry {
            SegmentEntry::Ready { words, duration: d, model, url, .. } => {
                let cov = coverage(&words);
                assert!(cov >= 0.9, "segment {i}: coverage {cov} ({words:?})");
                let file = store.audio_dir().join(Path::new(&url).file_name().unwrap());
                let played = duration(&file);
                assert!(played > 1.0, "segment {i}: mp3 is only {played}s");
                lines.push(format!("seg {i}: {model} {d:.2}s, ffprobe {played:.2}s, {} words, coverage {cov:.2}", words.len()));
            }
            SegmentEntry::Error { error, http, .. } => panic!("segment {i} failed: {error} (http {http:?})"),
        }
    }
    // the second pass is a pure cache hit: no network, same entry
    let again = engine.segment_audio(&body, 0, "933563129e564b19a115bedd57b7406a", None).await.unwrap();
    assert!(again.is_ready());
    assert_eq!(engine.peek(&body, 1, "933563129e564b19a115bedd57b7406a", None), "ready");
    for line in lines {
        println!("{line}");
    }
}
