//! Up next: a server-side play queue with continuous listening and next-part detection.
//!
//! The queue lives in `kit.kv_set("queue", "items", [...])` so every device sees the same
//! list. Each item is `{doc, added}`; the head of the list is the next thing to play.
//! Sibling detection answers "what continues this document" from the library alone: the same
//! source URL with a later chapter number, or titles that differ only by their part number.
//! The Rust twin of `ref-python/features/queue.py`.

use super::kit::{BoxFuture, Kit, Plugin, Reply, Request};
use regex::Regex;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

pub fn plugin() -> Plugin {
    Plugin { name: "queue", title: "Up next", web: true, css: true, schema: "", handle }
}

fn handle<'a>(kit: &'a Kit, req: Request<'a>) -> BoxFuture<'a, Reply> {
    Box::pin(async move {
        match (req.method, req.parts.as_slice()) {
            ("GET", []) => state_reply(kit, None),
            ("POST", []) => add_item(kit, req.body),
            ("DELETE", []) => clear_queue(kit),
            ("DELETE", [doc]) => remove_item(kit, doc),
            ("PUT", []) => update_queue(kit, req.body),
            ("POST", ["advance"]) => advance(kit),
            ("GET", ["next-part", doc]) => next_part_route(kit, doc),
            _ => Reply::not_found(),
        }
    })
}

// ---------------------------------------------------------------- storage

#[derive(Clone, Debug, PartialEq)]
pub struct QueueItem {
    pub doc: String,
    pub added: f64,
}

fn now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().unwrap_or(0.0) != 0.0,
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

fn items(kit: &Kit) -> Vec<QueueItem> {
    let raw = kit.kv_get("queue", "items").unwrap_or(Value::Null);
    let mut out = Vec::new();
    if let Value::Array(arr) = raw {
        for it in arr {
            if let Some(doc) = it.get("doc").and_then(|d| d.as_str()) {
                if !doc.is_empty() {
                    out.push(QueueItem {
                        doc: doc.to_string(),
                        added: it.get("added").and_then(|a| a.as_f64()).unwrap_or(0.0),
                    });
                }
            }
        }
    }
    out
}

fn save(kit: &Kit, items: &[QueueItem]) -> Result<(), String> {
    let raw: Vec<Value> = items.iter().map(|i| json!({ "doc": i.doc, "added": i.added })).collect();
    kit.kv_set("queue", "items", &Value::Array(raw))
}

fn autoplay(kit: &Kit) -> bool {
    match kit.kv_get("queue", "autoplay") {
        None => true,
        Some(v) => truthy(&v),
    }
}

fn set_autoplay(kit: &Kit, on: bool) -> Result<(), String> {
    kit.kv_set("queue", "autoplay", &json!(on))
}

fn known(kit: &Kit, doc: &str) -> Result<Option<Value>, String> {
    kit.store().doc_row(doc).map_err(|e| e.to_string())
}

fn row(item: &QueueItem, meta: Option<&Value>) -> Value {
    let Some(meta) = meta else {
        return json!({
            "doc": item.doc, "added": item.added, "missing": true, "title": "Missing document"
        });
    };
    let get = |k: &str| meta.get(k).cloned().unwrap_or(Value::Null);
    json!({
        "doc": get("id"),
        "added": item.added,
        "title": get("title"),
        "author": get("author"),
        "kind": get("kind"),
        "minutes": get("minutes"),
        "cover": get("cover"),
        "progress": get("progress"),
        "position": get("position"),
        "missing": false,
    })
}

fn queue_state(kit: &Kit) -> Result<Value, String> {
    let all = items(kit);
    let mut rows: Vec<Value> = Vec::new();
    let mut keep: Vec<QueueItem> = Vec::new();
    for it in &all {
        let meta = known(kit, &it.doc)?;
        let Some(meta) = meta else { continue };
        keep.push(it.clone());
        rows.push(row(it, Some(&meta)));
    }
    if keep.len() != all.len() {
        save(kit, &keep)?;
    }
    Ok(json!({ "items": rows, "count": rows.len(), "autoplay": autoplay(kit) }))
}

fn index_of(items: &[QueueItem], doc: &str) -> Option<usize> {
    items.iter().position(|it| it.doc == doc)
}

/// Reorder `items` to `docs`; the request must be a permutation of the same documents.
pub fn apply_order(items: &[QueueItem], docs: &Value) -> Result<Vec<QueueItem>, String> {
    let arr = docs
        .as_array()
        .ok_or_else(|| "Send the queue order as a list of document ids.".to_string())?;
    let mut want: Vec<String> = Vec::with_capacity(arr.len());
    for d in arr {
        let s = d
            .as_str()
            .ok_or_else(|| "Send the queue order as a list of document ids.".to_string())?;
        want.push(s.to_string());
    }
    let known_map: HashMap<&str, &QueueItem> =
        items.iter().map(|it| (it.doc.as_str(), it)).collect();
    let known_keys: HashSet<&str> = known_map.keys().copied().collect();
    let want_set: HashSet<&str> = want.iter().map(String::as_str).collect();
    if want.len() != items.len() || want_set.len() != want.len() || want_set != known_keys {
        return Err("That order does not match the queue.".into());
    }
    Ok(want
        .iter()
        .map(|d| QueueItem { doc: d.clone(), added: known_map[d.as_str()].added })
        .collect())
}

// ---------------------------------------------------------------- queue routes

fn state_reply(kit: &Kit, extra: Option<(&str, Value)>) -> Reply {
    match queue_state(kit) {
        Ok(mut state) => {
            if let (Some((k, v)), Some(o)) = (extra, state.as_object_mut()) {
                o.insert(k.to_string(), v);
            }
            Reply::ok(state)
        }
        Err(e) => Reply::err(500, e),
    }
}

fn add_item(kit: &Kit, body: &Value) -> Reply {
    let doc = body.get("doc").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
    match known(kit, &doc) {
        Ok(Some(_)) => {}
        Ok(None) => return Reply::err(404, "That document is not in the library."),
        Err(e) => return Reply::err(500, e),
    }
    let position = match body.get("position") {
        None | Some(Value::Null) => "end".to_string(),
        Some(Value::String(s)) if s.is_empty() => "end".to_string(),
        Some(v) => v.as_str().unwrap_or("").trim().to_lowercase(),
    };
    if position != "next" && position != "end" {
        return Reply::err(400, "Position must be “next” or “end”.");
    }
    let mut list = items(kit);
    if let Some(at) = index_of(&list, &doc) {
        list.remove(at);
    }
    let entry = QueueItem { doc: doc.clone(), added: now() };
    if position == "next" {
        list.insert(0, entry);
    } else {
        list.push(entry);
    }
    if let Err(e) = save(kit, &list) {
        return Reply::err(500, e);
    }
    match queue_state(kit) {
        Ok(mut state) => {
            if let Some(o) = state.as_object_mut() {
                o.insert("doc".into(), json!(doc));
                o.insert("position".into(), json!(position));
            }
            Reply::ok(state)
        }
        Err(e) => Reply::err(500, e),
    }
}

fn clear_queue(kit: &Kit) -> Reply {
    if let Err(e) = save(kit, &[]) {
        return Reply::err(500, e);
    }
    state_reply(kit, Some(("cleared", json!(true))))
}

fn remove_item(kit: &Kit, doc: &str) -> Reply {
    let mut list = items(kit);
    match index_of(&list, doc) {
        Some(at) => {
            list.remove(at);
        }
        None => return Reply::err(404, "That document is not in the queue."),
    }
    if let Err(e) = save(kit, &list) {
        return Reply::err(500, e);
    }
    state_reply(kit, Some(("doc", json!(doc))))
}

fn update_queue(kit: &Kit, body: &Value) -> Reply {
    let ordered = if let Some(docs) = body.get("docs") {
        let mut live = Vec::new();
        for it in items(kit) {
            match known(kit, &it.doc) {
                Ok(Some(_)) => live.push(it),
                Ok(None) => {}
                Err(e) => return Reply::err(500, e),
            }
        }
        match apply_order(&live, docs) {
            Ok(o) => Some(o),
            Err(e) => return Reply::err(400, e),
        }
    } else {
        None
    };
    if let Some(ordered) = ordered {
        if let Err(e) = save(kit, &ordered) {
            return Reply::err(500, e);
        }
    }
    if let Some(v) = body.get("autoplay") {
        if let Err(e) = set_autoplay(kit, truthy(v)) {
            return Reply::err(500, e);
        }
    }
    state_reply(kit, None)
}

fn advance(kit: &Kit) -> Reply {
    let mut list = items(kit);
    let mut popped: Option<(QueueItem, Value)> = None;
    while !list.is_empty() {
        let head = list.remove(0);
        match known(kit, &head.doc) {
            Ok(Some(meta)) => {
                popped = Some((head, meta));
                break;
            }
            Ok(None) => continue,
            Err(e) => return Reply::err(500, e),
        }
    }
    if let Err(e) = save(kit, &list) {
        return Reply::err(500, e);
    }
    let item = popped.map(|(head, meta)| row(&head, Some(&meta))).unwrap_or(Value::Null);
    state_reply(kit, Some(("item", item)))
}

// ---------------------------------------------------------------- next part

fn mark_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(
            r"(?i)\b(part|chapter|chap|book|volume|vol|episode|ep|section|pt)\s*[.:#-]?\s*(\d{1,4}|[ivxlcdm]{1,7})\b",
        )
        .unwrap()
    })
}

fn subtitle_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new("^\\s*[:\u{2013}\u{2014}-]").unwrap())
}

fn clean_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"[^\p{L}\p{N}]+").unwrap())
}

fn query_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"(?i)[?&#](?:chapter|chap|part|page|ch)=(\d{1,4})\s*$").unwrap())
}

fn tail_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"^(.*?)(\d{1,4})/?$").unwrap())
}

const SKIP: [&str; 10] = [
    "translation",
    "translated",
    "translator",
    "conversation",
    "podcast",
    "interview",
    "discussion",
    "audiobook summary",
    "book summary",
    "recap",
];

fn alias(marker: &str) -> String {
    match marker {
        "chap" => "chapter",
        "vol" => "volume",
        "ep" => "episode",
        "pt" => "part",
        _ => marker,
    }
    .to_string()
}

fn roman_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"^m{0,3}(cm|cd|d?c{0,3})(xc|xl|l?x{0,3})(ix|iv|v?i{0,3})$").unwrap()
    })
}

fn roman(text: &str) -> Option<i64> {
    let t = text.to_lowercase();
    if t.is_empty() || !roman_re().is_match(&t) {
        return None;
    }
    let value = |ch: char| -> Option<i64> {
        match ch {
            'i' => Some(1),
            'v' => Some(5),
            'x' => Some(10),
            'l' => Some(50),
            'c' => Some(100),
            'd' => Some(500),
            'm' => Some(1000),
            _ => None,
        }
    };
    let vals: Vec<i64> = t.chars().map(value).collect::<Option<Vec<_>>>()?;
    let mut total = 0i64;
    for i in 0..vals.len() {
        if i + 1 < vals.len() && vals[i + 1] > vals[i] {
            total -= vals[i];
        } else {
            total += vals[i];
        }
    }
    if total > 0 && total < 4000 {
        Some(total)
    } else {
        None
    }
}

fn number(text: &str) -> Option<i64> {
    if !text.is_empty() && text.chars().all(|c| c.is_ascii_digit()) {
        return text.parse::<i64>().ok();
    }
    roman(text)
}

fn clean(text: &str) -> String {
    clean_re().replace_all(&text.to_lowercase(), " ").trim().to_string()
}

/// (series base, number, marker) for a numbered title, or None.
pub fn title_parts(title: &str) -> Option<(String, i64, String)> {
    let caps = mark_re().captures_iter(title).last()?;
    let whole = caps.get(0)?;
    let n = number(caps.get(2)?.as_str())?;
    let marker = alias(&caps.get(1)?.as_str().to_lowercase());
    let mut post = &title[whole.end()..];
    if subtitle_re().is_match(post) {
        post = "";
    }
    let base = clean(&format!("{} {}", &title[..whole.start()], post));
    Some((base, n, marker))
}

/// (url series root, number) when a source URL ends in a chapter/page number.
pub fn source_parts(source: &str) -> Option<(String, i64)> {
    let src = source.trim();
    let low = src.to_lowercase();
    if !(low.starts_with("http://") || low.starts_with("https://")) {
        return None;
    }
    if let Some(c) = query_re().captures(src) {
        let whole = c.get(0)?;
        let n = c.get(1)?.as_str().parse::<i64>().ok()?;
        return Some((src[..whole.start()].to_string(), n));
    }
    if let Some(c) = tail_re().captures(src) {
        let root = c.get(1)?.as_str().trim_end_matches('/').to_string();
        if !root.is_empty() {
            let n = c.get(2)?.as_str().parse::<i64>().ok()?;
            return Some((root, n));
        }
    }
    None
}

fn excluded(meta: &Value) -> bool {
    let title = meta.get("title").and_then(|v| v.as_str()).unwrap_or("").to_lowercase();
    if meta.get("kind").and_then(|v| v.as_str()) == Some("podcast") {
        return true;
    }
    if SKIP.iter().any(|w| title.contains(w)) {
        return true;
    }
    let null = Value::Null;
    let extra = meta.get("extra").unwrap_or(&null);
    let flag = |k: &str| extra.get(k).map(truthy).unwrap_or(false);
    if flag("translation") || flag("conversation") || flag("podcast") {
        return true;
    }
    let relation = extra.get("relation").and_then(|v| v.as_str()).unwrap_or("").to_lowercase();
    relation == "translation" || relation == "conversation"
}

/// The library document that continues `doc_id`, or None. Pure over library rows.
pub fn next_part(rows: &[Value], doc_id: &str) -> Option<Value> {
    let by_id: HashMap<&str, &Value> = rows
        .iter()
        .filter_map(|r| r.get("id").and_then(|v| v.as_str()).map(|id| (id, r)))
        .collect();
    let cur = *by_id.get(doc_id)?;
    let text = |v: &Value, k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
    let cur_title = title_parts(&text(cur, "title"));
    let cur_src = source_parts(&text(cur, "source"));
    if cur_title.is_none() && cur_src.is_none() {
        return None;
    }
    let cur_title_raw = text(cur, "title").trim().to_lowercase();
    let cur_source = text(cur, "source");
    let cur_source_trim = cur_source.trim();

    let mut best: Option<((i64, i64, f64), &Value)> = None;
    for cand in rows {
        if cand.get("id").and_then(|v| v.as_str()) == Some(doc_id) {
            continue;
        }
        if excluded(cand) {
            continue;
        }
        if text(cand, "title").trim().to_lowercase() == cur_title_raw {
            continue;
        }
        let mut score: Option<(i64, i64)> = None;
        let cand_title = title_parts(&text(cand, "title"));
        let cand_src = source_parts(&text(cand, "source"));
        let same_source =
            !cur_source_trim.is_empty() && text(cand, "source").trim() == cur_source_trim;
        if let (Some((tbase, tnum, tmark)), Some((cbase, cnum, cmark))) = (&cur_title, &cand_title) {
            if cmark == tmark && cbase == tbase && *cnum == tnum + 1 {
                score = Some((if same_source { 0 } else { 1 }, *cnum));
            }
        }
        if score.is_none() {
            if let (Some((troot, tnum)), Some((croot, cnum))) = (&cur_src, &cand_src) {
                if croot == troot && *cnum == tnum + 1 {
                    score = Some((2, *cnum));
                }
            }
        }
        let Some((a, b)) = score else { continue };
        let created = cand.get("created").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let key = (a, b, -created);
        if best.as_ref().map(|(k, _)| key < *k).unwrap_or(true) {
            best = Some((key, cand));
        }
    }
    best.map(|(_, v)| v.clone())
}

fn next_part_route(kit: &Kit, doc: &str) -> Reply {
    match known(kit, doc) {
        Ok(Some(_)) => {}
        Ok(None) => return Reply::err(404, "That document is not in the library."),
        Err(e) => return Reply::err(500, e),
    }
    let rows = match kit.store().list_docs() {
        Ok(r) => r,
        Err(e) => return Reply::err(500, e.to_string()),
    };
    match next_part(&rows, doc) {
        None => Reply::ok(json!({ "next": Value::Null })),
        Some(found) => {
            let mut next = serde_json::Map::new();
            for k in ["id", "title", "author", "kind", "minutes", "cover", "progress", "position"] {
                next.insert(k.to_string(), found.get(k).cloned().unwrap_or(Value::Null));
            }
            Reply::ok(json!({ "next": Value::Object(next) }))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::AppState;
    use crate::plugins::{self, kit::{Kit, Request}};
    use proptest::prelude::*;
    use std::collections::HashMap;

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

    fn add_doc(kit: &Kit, title: &str) -> String {
        let doc = crate::import::from_text("A short test document for the queue.", title, "paste").unwrap();
        let row = kit.save_new_doc(&doc, None).unwrap();
        row["id"].as_str().unwrap().to_string()
    }

    fn docs_of(v: &Value) -> Vec<String> {
        v["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["doc"].as_str().unwrap().to_string())
            .collect()
    }

    #[tokio::test]
    async fn add_next_and_end() {
        let (_dir, kit) = kit();
        let a = add_doc(&kit, "Alpha");
        let b = add_doc(&kit, "Beta");
        assert_eq!(call(&kit, "GET", "queue", json!(null)).await.1["count"], 0);
        let (_, r) = call(&kit, "POST", "queue", json!({ "doc": a.as_str(), "position": "end" })).await;
        assert_eq!(docs_of(&r), [a.clone()]);
        let (_, r) = call(&kit, "POST", "queue", json!({ "doc": b.as_str(), "position": "next" })).await;
        assert_eq!(docs_of(&r), [b.clone(), a.clone()]);
        assert_eq!(r["items"][0]["title"], "Beta");
        assert_eq!(r["items"][0]["position"]["seg"], 0);
    }

    #[tokio::test]
    async fn add_twice_moves_instead_of_duplicating() {
        let (_dir, kit) = kit();
        let a = add_doc(&kit, "Alpha");
        let b = add_doc(&kit, "Beta");
        call(&kit, "POST", "queue", json!({ "doc": a.as_str() })).await;
        call(&kit, "POST", "queue", json!({ "doc": b.as_str() })).await;
        let (_, r) = call(&kit, "POST", "queue", json!({ "doc": a.as_str(), "position": "next" })).await;
        assert_eq!(docs_of(&r), [a.clone(), b.clone()]);
    }

    #[tokio::test]
    async fn unknown_document_and_bad_position() {
        let (_dir, kit) = kit();
        assert_eq!(call(&kit, "POST", "queue", json!({ "doc": "nope" })).await.0, 404);
        let a = add_doc(&kit, "Alpha");
        assert_eq!(
            call(&kit, "POST", "queue", json!({ "doc": a.as_str(), "position": "middle" })).await.0,
            400
        );
        assert_eq!(call(&kit, "DELETE", "queue/nope", json!(null)).await.0, 404);
    }

    #[tokio::test]
    async fn remove_clear_and_advance() {
        let (_dir, kit) = kit();
        let a = add_doc(&kit, "Alpha");
        let b = add_doc(&kit, "Beta");
        let c = add_doc(&kit, "Gamma");
        for d in [&a, &b, &c] {
            call(&kit, "POST", "queue", json!({ "doc": d.as_str() })).await;
        }
        let (_, r) = call(&kit, "DELETE", &format!("queue/{b}"), json!(null)).await;
        assert_eq!(docs_of(&r), [a.clone(), c.clone()]);
        let (_, r) = call(&kit, "POST", "queue/advance", json!(null)).await;
        assert_eq!(r["item"]["doc"], a);
        assert_eq!(docs_of(&r), [c.clone()]);
        let (_, r) = call(&kit, "DELETE", "queue", json!(null)).await;
        assert_eq!(r["count"], 0);
        assert_eq!(r["items"], json!([]));
        assert!(call(&kit, "POST", "queue/advance", json!(null)).await.1["item"].is_null());
    }

    #[tokio::test]
    async fn autoplay_setting_persists() {
        let (_dir, kit) = kit();
        assert_eq!(call(&kit, "GET", "queue", json!(null)).await.1["autoplay"], true);
        assert_eq!(call(&kit, "PUT", "queue", json!({ "autoplay": false })).await.1["autoplay"], false);
        assert_eq!(call(&kit, "GET", "queue", json!(null)).await.1["autoplay"], false);
    }

    #[tokio::test]
    async fn deleted_document_drops_out() {
        let (_dir, kit) = kit();
        let a = add_doc(&kit, "Alpha");
        call(&kit, "POST", "queue", json!({ "doc": a.as_str() })).await;
        kit.store().delete_doc(&a).unwrap();
        let (_, r) = call(&kit, "GET", "queue", json!(null)).await;
        assert_eq!(r["items"], json!([]));
        assert_eq!(r["count"], 0);
    }

    #[tokio::test]
    async fn reorder_route_rejects_a_different_set() {
        let (_dir, kit) = kit();
        let a = add_doc(&kit, "Alpha");
        let b = add_doc(&kit, "Beta");
        call(&kit, "POST", "queue", json!({ "doc": a.as_str() })).await;
        call(&kit, "POST", "queue", json!({ "doc": b.as_str() })).await;
        assert_eq!(call(&kit, "PUT", "queue", json!({ "docs": [b.as_str()] })).await.0, 400);
        assert_eq!(call(&kit, "PUT", "queue", json!({ "docs": [b.as_str(), b.as_str()] })).await.0, 400);
        let (_, r) = call(&kit, "PUT", "queue", json!({ "docs": [b.as_str(), a.as_str()] })).await;
        assert_eq!(docs_of(&r), [b.clone(), a.clone()]);
    }

    fn shuffled(mut v: Vec<String>, seed: u64) -> Vec<String> {
        let mut s = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        for i in (1..v.len()).rev() {
            s = s.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            let j = ((s >> 33) as usize) % (i + 1);
            v.swap(i, j);
        }
        v
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(60))]

        #[test]
        fn reorder_keeps_the_same_multiset(
            order in proptest::collection::vec(0u8..8, 1..=8).prop_map(|v| {
                let mut seen = HashSet::new();
                v.into_iter().filter(|i| seen.insert(*i)).collect::<Vec<u8>>()
            }),
            seed in 0u64..=10_000,
        ) {
            let docs: Vec<String> = order.iter().map(|i| format!("doc-{i}")).collect();
            let items: Vec<QueueItem> = docs
                .iter()
                .enumerate()
                .map(|(i, d)| QueueItem { doc: d.clone(), added: i as f64 })
                .collect();
            let perm = shuffled(docs.clone(), seed);
            let out = apply_order(&items, &json!(perm)).unwrap();
            prop_assert_eq!(out.iter().map(|i| i.doc.clone()).collect::<Vec<_>>(), perm.clone());
            let mut got: Vec<String> = out.iter().map(|i| i.doc.clone()).collect();
            got.sort();
            let mut want = docs.clone();
            want.sort();
            prop_assert_eq!(got, want);
            let before: HashMap<String, f64> = items.iter().map(|i| (i.doc.clone(), i.added)).collect();
            let after: HashMap<String, f64> = out.iter().map(|i| (i.doc.clone(), i.added)).collect();
            prop_assert_eq!(before, after);
            prop_assert!(apply_order(&items, &json!(perm[..perm.len() - 1])).is_err());
            let mut longer = perm.clone();
            longer.push("doc-extra".into());
            prop_assert!(apply_order(&items, &json!(longer)).is_err());
            if perm.len() > 1 {
                let mut dup = perm[..perm.len() - 1].to_vec();
                dup.push(perm[0].clone());
                prop_assert!(apply_order(&items, &json!(dup)).is_err());
            }
        }
    }

    fn row(id: &str, title: &str, source: &str, kind: &str, extra: Value) -> Value {
        json!({
            "id": id, "title": title, "source": source, "kind": kind, "extra": extra,
            "author": "", "minutes": 1.0, "cover": null, "progress": 0, "position": {}, "created": 0
        })
    }

    fn plain(id: &str, title: &str) -> Value {
        row(id, title, "paste", "paste", json!({}))
    }

    fn next_id(rows: &[Value], cur: &str) -> Option<String> {
        next_part(rows, cur).and_then(|v| v["id"].as_str().map(str::to_string))
    }

    #[test]
    fn next_part_table() {
        // plain numbered titles, pasted text (source "paste")
        assert_eq!(next_id(&[plain("p1", "Part 1"), plain("p2", "Part 2")], "p1"), Some("p2".into()));
        assert_eq!(next_id(&[plain("p1", "Part 1"), plain("p2", "Part 2")], "p2"), None);
        assert_eq!(next_id(&[plain("c11", "Chapter 11"), plain("c12", "Chapter 12")], "c11"), Some("c12".into()));
        assert_eq!(next_id(&[plain("c9", "Chapter 9"), plain("c10", "Chapter 10")], "c9"), Some("c10".into()));
        assert_eq!(next_id(&[plain("b1", "Book I"), plain("b2", "Book II")], "b1"), Some("b2".into()));
        // subtitles belong to the part, not the series
        assert_eq!(next_id(&[plain("a1", "Dune: Part 1"), plain("a2", "Dune: Part 2")], "a1"), Some("a2".into()));
        assert_eq!(
            next_id(&[plain("s1", "Part 1: The Land"), plain("s2", "Part 2: The Sea")], "s1"),
            Some("s2".into())
        );
        // different series never continue each other
        assert_eq!(next_id(&[plain("d1", "Dune: Part 1"), plain("e2", "Emma: Part 2")], "d1"), None);
        // no skipping: Part 1 does not jump to Part 3
        assert_eq!(next_id(&[plain("p1", "Part 1"), plain("p3", "Part 3")], "p1"), None);
        // a gap is fine when the exact next part is there
        assert_eq!(
            next_id(&[plain("p1", "Part 1"), plain("p2", "Part 2"), plain("p3", "Part 3")], "p1"),
            Some("p2".into())
        );
        // no skipping: a missing Part 3 is not filled by Part 4
        assert_eq!(
            next_id(&[plain("p1", "Part 1"), plain("p2", "Part 2"), plain("p4", "Part 4")], "p2"),
            None
        );
        // markers must agree
        assert_eq!(next_id(&[plain("p1", "Part 1"), plain("c2", "Chapter 2")], "p1"), None);
        // translation and conversation siblings are not continuations
        assert_eq!(next_id(&[plain("p1", "Part 1"), plain("p2", "Part 2 (German translation)")], "p1"), None);
        assert_eq!(next_id(&[plain("p1", "Part 1"), plain("p2", "Part 2: a conversation")], "p1"), None);
        assert_eq!(
            next_id(&[plain("p1", "Part 1"), row("p2", "Part 2", "paste", "podcast", json!({}))], "p1"),
            None
        );
        assert_eq!(
            next_id(&[plain("p1", "Part 1"), row("p2", "Part 2", "paste", "paste", json!({ "translation": "de" }))], "p1"),
            None
        );
        // same source URL with a later chapter number, titles unrelated
        assert_eq!(
            next_id(
                &[
                    row("u1", "One", "https://example.com/book/chapter-1", "url", json!({})),
                    row("u2", "Two", "https://example.com/book/chapter-2", "url", json!({})),
                ],
                "u1"
            ),
            Some("u2".into())
        );
        assert_eq!(
            next_id(
                &[
                    row("u1", "One", "https://example.com/book/chapter-1", "url", json!({})),
                    row("u2", "Two", "https://example.com/other/chapter-2", "url", json!({})),
                ],
                "u1"
            ),
            None
        );
        // same source URL and same number is not a continuation
        assert_eq!(
            next_id(
                &[
                    row("u1", "One", "https://example.com/book/1", "url", json!({})),
                    row("u2", "One again", "https://example.com/book/1", "url", json!({})),
                ],
                "u1"
            ),
            None
        );
        // no numbering anywhere
        assert_eq!(next_id(&[plain("t1", "Walden"), plain("t2", "Walden")], "t1"), None);
    }

    #[tokio::test]
    async fn next_part_route() {
        let (_dir, kit) = kit();
        let p1 = add_doc(&kit, "Part 1");
        let p2 = add_doc(&kit, "Part 2");
        let (_, r) = call(&kit, "GET", &format!("queue/next-part/{p1}"), json!(null)).await;
        assert_eq!(r["next"]["id"], p2);
        let (_, r) = call(&kit, "GET", &format!("queue/next-part/{p2}"), json!(null)).await;
        assert!(r["next"].is_null());
        assert_eq!(call(&kit, "GET", "queue/next-part/nope", json!(null)).await.0, 404);
    }

    #[tokio::test]
    async fn advance_skips_deleted_head_and_roman_rejects_malformed() {
        let (_dir, kit) = kit();
        let a = add_doc(&kit, "First");
        let b = add_doc(&kit, "Second");
        call(&kit, "POST", "queue", json!({ "doc": a, "position": "end" })).await;
        call(&kit, "POST", "queue", json!({ "doc": b, "position": "end" })).await;
        kit.store().delete_doc(&a).unwrap();
        let (st, r) = call(&kit, "POST", "queue/advance", json!(null)).await;
        assert_eq!(st, 200);
        assert_eq!(r["item"]["doc"], b);

        assert_eq!(roman("IV"), Some(4));
        assert_eq!(roman("XIV"), Some(14));
        for bad in ["IC", "IM", "VX", "IIX", "XXXX", "VV"] {
            assert_eq!(roman(bad), None, "malformed roman numeral accepted: {bad}");
        }
    }
}
