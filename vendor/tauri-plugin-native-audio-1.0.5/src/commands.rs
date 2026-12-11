//! Desktop implementations of the queue commands.
//!
//! The queue lives in the Android plugin (Kotlin: ExoPlayer + MediaSessionService) and on iOS
//! in the Swift plugin. Desktop has no native queue: Lorelei plays audio in the web view there,
//! which keeps working with the screen on, so every command here fails loudly instead of
//! pretending to play. They are registered only on desktop — on Android/iOS the call falls
//! through to the native plugin, which implements it.

use serde::{Deserialize, Serialize};

pub const UNSUPPORTED: &str = "native audio queue is unsupported on desktop; the desktop build plays audio in the web view";

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
// Fields mirror the guest-JS payload; desktop only validates that it parses.
#[allow(dead_code)]
pub struct QueueItemInput {
    pub id: String,
    pub src: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub artist: Option<String>,
    #[serde(default)]
    pub artwork_url: Option<String>,
    #[serde(default)]
    pub duration: Option<f64>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QueueState {
    pub index: i64,
    pub id: Option<String>,
    pub position: f64,
    pub duration: f64,
    pub is_playing: bool,
    pub speed: f64,
    pub queue_length: i64,
}

fn unsupported<T>() -> Result<T, String> {
    Err(UNSUPPORTED.to_string())
}

#[tauri::command]
pub fn set_queue(
    items: Vec<QueueItemInput>,
    start_index: Option<i64>,
    start_position: Option<f64>,
    title: Option<String>,
    artist: Option<String>,
    artwork_url: Option<String>,
) -> Result<QueueState, String> {
    let _ = (items, start_index, start_position, title, artist, artwork_url);
    unsupported()
}

#[tauri::command]
pub fn append_to_queue(items: Vec<QueueItemInput>) -> Result<QueueState, String> {
    let _ = items;
    unsupported()
}

#[tauri::command]
pub fn skip_to(index: i64, position: Option<f64>) -> Result<QueueState, String> {
    let _ = (index, position);
    unsupported()
}

#[tauri::command]
pub fn get_queue_state() -> Result<QueueState, String> {
    unsupported()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_queue_command_reports_unsupported_on_desktop() {
        let item = QueueItemInput {
            id: "seg-0".into(),
            src: "/tmp/0.mp3".into(),
            title: None,
            artist: None,
            artwork_url: None,
            duration: Some(3.5),
        };
        let err = set_queue(
            vec![item.clone()],
            Some(0),
            Some(1.0),
            Some("Book".into()),
            Some("Chapter 1".into()),
            None,
        )
        .unwrap_err();
        assert!(err.contains("unsupported on desktop"), "unexpected: {err}");
        assert!(append_to_queue(vec![item]).unwrap_err().contains("unsupported on desktop"));
        assert!(skip_to(2, Some(0.0)).unwrap_err().contains("unsupported on desktop"));
        assert!(get_queue_state().unwrap_err().contains("unsupported on desktop"));
    }

    #[test]
    fn queue_item_input_accepts_camel_case_from_the_guest_js() {
        let parsed: QueueItemInput = serde_json::from_str(
            r#"{"id":"seg-3","src":"file:///data/audio/3.mp3","title":"P3","artist":null,"artworkUrl":"https://x/cover.jpg","duration":4.2}"#,
        )
        .expect("camelCase payload should parse");
        assert_eq!(parsed.id, "seg-3");
        assert_eq!(parsed.artwork_url.as_deref(), Some("https://x/cover.jpg"));
        assert_eq!(parsed.duration, Some(4.2));
    }

    #[test]
    fn queue_item_input_tolerates_missing_optional_fields() {
        let parsed: QueueItemInput =
            serde_json::from_str(r#"{"id":"a","src":"/data/a.mp3"}"#).expect("minimal item should parse");
        assert!(parsed.title.is_none());
        assert!(parsed.duration.is_none());
    }
}
