//! Reading display: text size, spacing, measure, font, highlight, focus and listen-only.
//!
//! Port of `ref-python/features/display.py`. Everything here is a small, validated set of
//! reading preferences kept in the app's own key/value store (`kit.kv_get`/`kv_set`). The web
//! module (`ui/assets/features/display.js`) applies them as classes and custom properties on
//! `document.documentElement`, and its CSS scopes them to `.view--reader`.
//!
//! Why indices instead of raw pixels: a reader thinks in five steps, not in 17.4px. The
//! server owns the step tables so the sheet, the CSS and the tests cannot drift apart.
//!
//! Routes (all under `/api/display`):
//! * `GET /api/display/prefs` — current preferences, the defaults and the option tables
//! * `PUT /api/display/prefs` — merge a validated partial patch

use super::kit::{BoxFuture, Kit, Plugin, Reply, Request};
use serde_json::{json, Map, Value};

pub const TITLE: &str = "Reading display";
const KEY: &str = "prefs";

// (label, value) tables, one per stepper. Values are px for size/para/measure and a unitless
// multiplier for line height.
const SIZES: [(&str, i64); 5] = [("Small", 17), ("Compact", 18), ("Normal", 19), ("Large", 21), ("Largest", 23)];
const LINES: [(&str, f64); 5] = [("Tight", 1.45), ("Snug", 1.55), ("Normal", 1.66), ("Loose", 1.85), ("Loosest", 2.05)];
const PARAS: [(&str, i64); 4] = [("Tight", 6), ("Normal", 12), ("Wide", 20), ("Widest", 30)];
const MEASURES: [(&str, i64); 4] = [("Narrow", 560), ("Normal", 640), ("Wide", 720), ("Full", 880)];

const ALIGN: [&str; 2] = ["left", "justify"];
const FONTS: [&str; 2] = ["ui", "book"]; // Switzer (UI) or Gambetta (book)
const HIGHLIGHTS: [&str; 4] = ["mark", "underline", "sentence", "none"];
const COLORS: [&str; 3] = ["mark", "accent", "ink"]; // tokens from the app's theme palette
const FLAGS: [&str; 2] = ["focus", "listen"];

pub fn plugin() -> Plugin {
    Plugin { name: "display", title: TITLE, web: true, css: true, schema: "", handle }
}

fn handle<'a>(kit: &'a Kit, req: Request<'a>) -> BoxFuture<'a, Reply> {
    Box::pin(async move {
        match (req.method, req.parts.as_slice()) {
            ("GET", ["prefs"]) => Reply::ok(json!({
                "prefs": prefs(kit),
                "defaults": defaults(),
                "options": options(),
            })),
            ("PUT", ["prefs"]) => put_prefs(kit, req.body),
            _ => Reply::not_found(),
        }
    })
}

// ---------------------------------------------------------------- the tables

fn steps(key: &str) -> Option<usize> {
    match key {
        "size" => Some(SIZES.len()),
        "line" => Some(LINES.len()),
        "para" => Some(PARAS.len()),
        "measure" => Some(MEASURES.len()),
        _ => None,
    }
}

fn choices(key: &str) -> Option<&'static [&'static str]> {
    match key {
        "align" => Some(&ALIGN),
        "font" => Some(&FONTS),
        "hl" => Some(&HIGHLIGHTS),
        "color" => Some(&COLORS),
        _ => None,
    }
}

fn defaults() -> Map<String, Value> {
    let mut out = Map::new();
    out.insert("size".into(), json!(3));
    out.insert("line".into(), json!(3));
    out.insert("para".into(), json!(1));
    out.insert("measure".into(), json!(3));
    out.insert("align".into(), json!("left"));
    out.insert("font".into(), json!("ui"));
    out.insert("hl".into(), json!("mark"));
    out.insert("color".into(), json!("mark"));
    out.insert("focus".into(), json!(false));
    out.insert("listen".into(), json!(false));
    out
}

fn options() -> Map<String, Value> {
    let mut out = Map::new();
    out.insert(
        "size".into(),
        Value::Array(SIZES.iter().enumerate().map(|(i, (label, value))| json!({"v": i + 1, "label": label, "value": value})).collect()),
    );
    out.insert(
        "line".into(),
        Value::Array(LINES.iter().enumerate().map(|(i, (label, value))| json!({"v": i + 1, "label": label, "value": value})).collect()),
    );
    out.insert(
        "para".into(),
        Value::Array(PARAS.iter().enumerate().map(|(i, (label, value))| json!({"v": i + 1, "label": label, "value": value})).collect()),
    );
    out.insert(
        "measure".into(),
        Value::Array(MEASURES.iter().enumerate().map(|(i, (label, value))| json!({"v": i + 1, "label": label, "value": value})).collect()),
    );
    let tables: [(&str, &[&str]); 4] = [("align", &ALIGN), ("font", &FONTS), ("hl", &HIGHLIGHTS), ("color", &COLORS)];
    for (key, list) in tables {
        out.insert(key.into(), json!(list));
    }
    out.insert("focus".into(), json!([false, true]));
    out.insert("listen".into(), json!([false, true]));
    out
}

// ---------------------------------------------------------------- preferences

fn stored(kit: &Kit) -> Map<String, Value> {
    match kit.kv_get("display", KEY) {
        Some(Value::Object(m)) => m,
        _ => Map::new(),
    }
}

/// Current preferences: defaults, overlaid with whatever is stored and still valid.
fn prefs(kit: &Kit) -> Map<String, Value> {
    let mut out = defaults();
    for (k, v) in stored(kit) {
        if !out.contains_key(&k) {
            continue;
        }
        let mut one = Map::new();
        one.insert(k, v);
        if let Ok(clean) = validate(&Value::Object(one)) {
            for (ck, cv) in clean {
                out.insert(ck, cv); // a stale or hand-edited value falls back to the default
            }
        }
    }
    out
}

/// Check a partial patch. `Err` is a plain message (the route answers 422 with it).
fn validate(patch: &Value) -> Result<Map<String, Value>, String> {
    let Some(patch) = patch.as_object() else {
        return Err("Send a JSON object of display settings.".into());
    };
    let mut clean = Map::new();
    for (k, v) in patch {
        if let Some(len) = steps(k) {
            match v.as_i64() {
                Some(n) if (1..=len as i64).contains(&n) => {}
                _ => return Err(format!("{k} must be a step number from 1 to {len}.")),
            }
        } else if let Some(allowed) = choices(k) {
            match v.as_str() {
                Some(s) if allowed.contains(&s) => {}
                _ => return Err(format!("{k} must be one of: {}.", allowed.join(", "))),
            }
        } else if FLAGS.contains(&k.as_str()) {
            if !v.is_boolean() {
                return Err(format!("{k} must be true or false."));
            }
        } else {
            let short: String = k.chars().take(40).collect();
            return Err(format!("Unknown display setting: {short}."));
        }
        clean.insert(k.clone(), v.clone());
    }
    Ok(clean)
}

fn put_prefs(kit: &Kit, body: &Value) -> Reply {
    let clean = match validate(body) {
        Ok(c) => c,
        Err(message) => return Reply::err(422, message),
    };
    let saved = kit.store().tx(|c| {
        use rusqlite::OptionalExtension;
        let full_key = format!("display:{KEY}");
        let raw: Option<String> = c
            .query_row("select v from settings where k = ?1", [&full_key], |r| r.get(0))
            .optional()?;
        let stored_map = match raw.and_then(|s| serde_json::from_str::<Value>(&s).ok()) {
            Some(Value::Object(m)) => m,
            _ => Map::new(),
        };
        let mut cur = defaults();
        for (k, v) in stored_map {
            if !cur.contains_key(&k) {
                continue;
            }
            let mut one = Map::new();
            one.insert(k, v);
            if let Ok(ok_one) = validate(&Value::Object(one)) {
                for (ck, cv) in ok_one {
                    cur.insert(ck, cv);
                }
            }
        }
        for (k, v) in clean {
            cur.insert(k, v);
        }
        let encoded = serde_json::to_string(&Value::Object(cur.clone())).unwrap_or_else(|_| "{}".into());
        c.execute(
            "insert or replace into settings (k, v) values (?1, ?2)",
            rusqlite::params![full_key, encoded],
        )?;
        Ok(cur)
    });
    match saved {
        Ok(cur) => Reply::ok(json!({ "prefs": cur })),
        Err(_) => Reply::err(500, "The display settings could not be saved. Try again."),
    }
}

#[cfg(test)]
mod tests {
    use crate::commands::AppState;
    use crate::plugins::{
        self,
        kit::{Kit, Request},
    };
    use serde_json::{json, Map, Value};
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

    async fn get(kit: &Kit) -> Value {
        let (status, body) = call(kit, "GET", "display/prefs", json!(null)).await;
        assert_eq!(status, 200, "{body}");
        body
    }

    async fn put(kit: &Kit, patch: Value) -> (u16, Value) {
        call(kit, "PUT", "display/prefs", patch).await
    }

    #[tokio::test]
    async fn defaults_are_the_documented_table() {
        let (_dir, kit) = kit();
        let body = get(&kit).await;
        assert_eq!(body["prefs"], body["defaults"]);
        let opts = &body["options"];
        let vals = |key: &str| -> Vec<Value> { opts[key].as_array().unwrap().iter().map(|o| o["value"].clone()).collect() };
        let steps = |key: &str| -> Vec<Value> { opts[key].as_array().unwrap().iter().map(|o| o["v"].clone()).collect() };
        assert_eq!(steps("size"), vec![json!(1), json!(2), json!(3), json!(4), json!(5)]);
        assert_eq!(vals("size"), vec![json!(17), json!(18), json!(19), json!(21), json!(23)]);
        assert_eq!(vals("line"), vec![json!(1.45), json!(1.55), json!(1.66), json!(1.85), json!(2.05)]);
        assert_eq!(vals("para"), vec![json!(6), json!(12), json!(20), json!(30)]);
        assert_eq!(vals("measure"), vec![json!(560), json!(640), json!(720), json!(880)]);
        assert_eq!(opts["align"], json!(["left", "justify"]));
        assert_eq!(opts["font"], json!(["ui", "book"]));
        assert_eq!(opts["hl"], json!(["mark", "underline", "sentence", "none"]));
        assert_eq!(opts["color"], json!(["mark", "accent", "ink"]));
    }

    #[tokio::test]
    async fn every_default_is_a_valid_option() {
        let (_dir, kit) = kit();
        let body = get(&kit).await;
        let defaults = body["defaults"].as_object().unwrap();
        let options = body["options"].as_object().unwrap();
        for (key, value) in defaults {
            let allowed = &options[key];
            if value.is_boolean() {
                assert!(allowed.as_array().unwrap().contains(value), "{key}");
            } else if value.is_number() && ["size", "line", "para", "measure"].contains(&key.as_str()) {
                assert!(
                    allowed.as_array().unwrap().iter().any(|o| &o["v"] == value),
                    "{key}"
                );
            } else {
                assert!(allowed.as_array().unwrap().contains(value), "{key}");
            }
        }
    }

    #[tokio::test]
    async fn put_full_roundtrip() {
        let (_dir, kit) = kit();
        let want = json!({"size": 5, "line": 4, "para": 3, "measure": 4, "align": "justify",
                          "font": "book", "hl": "sentence", "color": "ink", "focus": true, "listen": true});
        let (status, out) = put(&kit, want.clone()).await;
        assert_eq!(status, 200, "{out}");
        assert_eq!(out["prefs"], want);
        assert_eq!(get(&kit).await["prefs"], want);
    }

    #[tokio::test]
    async fn partial_patch_merges() {
        let (_dir, kit) = kit();
        assert_eq!(put(&kit, json!({"size": 5})).await.1["prefs"]["size"], 5);
        let (status, out) = put(&kit, json!({"align": "justify"})).await;
        assert_eq!(status, 200);
        assert_eq!(out["prefs"]["size"], 5);
        assert_eq!(out["prefs"]["align"], "justify");
        assert_eq!(out["prefs"]["line"], 3);
        assert_eq!(out["prefs"]["focus"], false);
    }

    #[tokio::test]
    async fn empty_patch_is_a_no_op() {
        let (_dir, kit) = kit();
        let before = get(&kit).await["prefs"].clone();
        assert_eq!(put(&kit, json!({})).await.1["prefs"], before);
    }

    #[tokio::test]
    async fn bad_values_are_rejected_and_nothing_is_stored() {
        let (_dir, kit) = kit();
        let bad = vec![
            json!({"size": 0}), json!({"size": 6}), json!({"size": "3"}), json!({"size": 3.0}), json!({"size": true}),
            json!({"line": 9}), json!({"para": -1}), json!({"measure": 2.5}),
            json!({"align": "center"}), json!({"align": ""}), json!({"font": "comic"}), json!({"font": 1}),
            json!({"hl": "bionic"}), json!({"hl": null}), json!({"color": "purple"}),
            json!({"focus": "yes"}), json!({"focus": 1}), json!({"listen": null}),
            json!({"nope": 1}), json!({"size ": 2}),
        ];
        for patch in bad {
            let before = get(&kit).await["prefs"].clone();
            let (status, out) = put(&kit, patch.clone()).await;
            assert_eq!(status, 422, "{patch} -> {out}");
            assert_eq!(get(&kit).await["prefs"], before, "{patch} was half-saved");
        }
    }

    #[tokio::test]
    async fn error_message_names_the_setting() {
        let (_dir, kit) = kit();
        let (status, out) = put(&kit, json!({"hl": "bionic"})).await;
        assert_eq!(status, 422);
        let detail = out["detail"].as_str().unwrap();
        assert!(detail.contains("hl") && detail.contains("mark"), "{detail}");
    }

    #[tokio::test]
    async fn non_object_body_is_rejected() {
        let (_dir, kit) = kit();
        assert_eq!(put(&kit, json!([1, 2])).await.0, 422);
    }

    /// Any random patch is either stored as a valid preference set or refused with a 422.
    #[test]
    fn random_patches_never_500() {
        use proptest::prelude::*;
        use proptest::test_runner::{Config, TestRunner};

        let (_dir, kit) = kit();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let key = prop::sample::select(vec![
            "size", "line", "para", "measure", "align", "font", "hl", "color", "focus", "listen", "nope", "size ",
        ]);
        let val = prop_oneof![
            Just(Value::Null),
            any::<i64>().prop_map(|n| json!(n)),
            any::<bool>().prop_map(Value::Bool),
            "[a-zA-Z ]{0,10}".prop_map(Value::String),
        ];
        let patch = prop::collection::vec((key, val), 0..4).prop_map(|pairs| {
            let mut m = Map::new();
            for (k, v) in pairs {
                m.insert(k.to_string(), v);
            }
            Value::Object(m)
        });
        let mut runner = TestRunner::new(Config { cases: 60, ..Config::default() });
        runner
            .run(&patch, |patch| {
                let (status, out) = rt.block_on(put(&kit, patch.clone()));
                prop_assert!(status == 200 || status == 422, "{} -> {} {}", patch, status, out);
                if status == 200 {
                    let p = &out["prefs"];
                    prop_assert!([1, 2, 3, 4, 5].contains(&p["size"].as_i64().unwrap_or(-1)));
                    prop_assert!(["mark", "underline", "sentence", "none"].contains(&p["hl"].as_str().unwrap_or("")));
                }
                Ok(())
            })
            .unwrap();
    }

    #[tokio::test]
    async fn prefs_survive_a_reload() {
        let (dir, kit) = kit();
        put(&kit, json!({"size": 4, "font": "book", "listen": true})).await;
        drop(kit);
        let state = AppState::new(dir.path().to_path_buf()).unwrap().into_shared();
        let kit = Kit::new(state);
        let p = get(&kit).await["prefs"].clone();
        assert_eq!(p["size"], 4);
        assert_eq!(p["font"], "book");
        assert_eq!(p["listen"], true);
    }

    #[tokio::test]
    async fn only_one_namespaced_row_is_written() {
        let (_dir, kit) = kit();
        put(&kit, json!({"size": 2})).await;
        let rows: Vec<(String, String)> = kit
            .with_db(|c| {
                let mut st = c.prepare("select k, v from settings where k like 'display:%'")?;
                let mut rows = st.query([])?;
                let mut out = Vec::new();
                while let Some(r) = rows.next()? {
                    out.push((r.get::<_, String>(0)?, r.get::<_, String>(1)?));
                }
                Ok(out)
            })
            .unwrap();
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].0, "display:prefs");
        assert!(rows[0].1.starts_with('{'));
    }

    #[tokio::test]
    async fn a_stale_stored_value_falls_back_to_the_default() {
        let (_dir, kit) = kit();
        kit.with_db(|c| {
            c.execute(
                "insert or replace into settings (k, v) values ('display:prefs', ?1)",
                [r#"{"size": 99, "align": "sideways", "focus": true, "hl": "underline"}"#],
            )
            .map(|_| ())
        })
        .unwrap();
        let p = get(&kit).await["prefs"].clone();
        assert_eq!(p["size"], 3);
        assert_eq!(p["align"], "left");
        assert_eq!(p["focus"], true);
        assert_eq!(p["hl"], "underline");
    }

    #[tokio::test]
    async fn every_display_route_is_reachable_through_the_router() {
        let (_dir, kit) = kit();
        assert_eq!(call(&kit, "GET", "display/prefs", json!(null)).await.0, 200);
        assert_eq!(call(&kit, "PUT", "display/prefs", json!({})).await.0, 200);
        assert_eq!(call(&kit, "POST", "display/prefs", json!({})).await.0, 404);
        assert_eq!(call(&kit, "GET", "display", json!(null)).await.0, 404);
        let feats = plugins::features();
        let me = feats["features"].as_array().unwrap().iter().find(|f| f["name"] == "display").unwrap();
        assert_eq!(me["ok"], true);
        assert_eq!(me["css"], true);
        assert!(feats["web"].as_array().unwrap().iter().any(|w| w["name"] == "display"));
    }
}
