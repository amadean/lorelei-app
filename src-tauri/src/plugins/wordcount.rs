//! The smallest complete plugin, and the template for every other one: one route,
//! `GET /api/wordcount/{doc}`, plus `ui/assets/features/wordcount.js` (a row in the reader's
//! "This document" sheet). No web UI is needed for a plugin to work; it is here as the example.

use super::kit::{BoxFuture, Kit, Plugin, Reply, Request};
use serde_json::json;

pub fn plugin() -> Plugin {
    Plugin { name: "wordcount", title: "Word count", web: true, css: false, schema: "", handle }
}

fn handle<'a>(kit: &'a Kit, req: Request<'a>) -> BoxFuture<'a, Reply> {
    Box::pin(async move {
        match (req.method, req.parts.as_slice()) {
            ("GET", [doc_id]) => count(kit, doc_id),
            _ => Reply::not_found(),
        }
    })
}

fn count(kit: &Kit, doc_id: &str) -> Reply {
    let Some((meta, body)) = kit.doc(doc_id) else { return Reply::err(404, "No such document.") };
    let words = kit.doc_text(&body, usize::MAX, false).split_whitespace().count();
    Reply::ok(json!({
        "title": meta.get("title"),
        "words": words,
        "minutes": ((words as f64 / 155.0) * 10.0).round() / 10.0,
    }))
}

#[cfg(test)]
mod tests {
    use crate::commands::AppState;
    use crate::plugins::{self, kit::{Kit, Request}};
    use serde_json::{json, Value};
    use std::collections::HashMap;

    /// A real app state on a temp dir, and the same router the app uses.
    pub(crate) fn kit() -> (tempfile::TempDir, Kit) {
        let dir = tempfile::TempDir::new().unwrap();
        let state = AppState::new(dir.path().to_path_buf()).unwrap().into_shared();
        (dir, Kit::new(state))
    }

    pub(crate) async fn call(kit: &Kit, method: &str, path: &str, body: Value) -> (u16, Value) {
        let parts: Vec<&str> = path.trim_matches('/').split('/').collect();
        let q = HashMap::new();
        let req = Request { method, parts: parts[1..].to_vec(), query: &q, body: &body, files: vec![] };
        let reply = plugins::route(kit, parts[0], req).await.expect("plugin exists");
        (reply.status, reply.json)
    }

    #[tokio::test]
    async fn counts_the_words_of_a_real_document_through_the_router() {
        let (_dir, kit) = kit();
        let doc = crate::import::from_text("One two three. Four five six seven.", "Tiny", "paste").unwrap();
        let row = kit.save_new_doc(&doc, None).unwrap();
        let id = row["id"].as_str().unwrap();
        let (status, out) = call(&kit, "GET", &format!("wordcount/{id}"), json!(null)).await;
        assert_eq!(status, 200, "{out}");
        assert_eq!(out["words"], 7);
        assert_eq!(call(&kit, "GET", "wordcount/nope", json!(null)).await.0, 404);
        assert_eq!(call(&kit, "POST", &format!("wordcount/{id}"), json!(null)).await.0, 404);
        let feats = plugins::features();
        let me = feats["features"].as_array().unwrap().iter().find(|f| f["name"] == "wordcount").unwrap();
        assert_eq!(me["ok"], true);
        assert!(feats["web"].as_array().unwrap().iter().any(|w| w["name"] == "wordcount"));
    }
}
