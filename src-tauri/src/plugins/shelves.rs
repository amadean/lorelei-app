//! Shelves: collections, archive, finished flags, search/sort/filter, listening stats.
//!
//! The library stays core's; this feature only adds state around it (which shelf a document
//! sits on, whether it is archived or finished) and its own listening clock. The Rust twin of
//! `ref-python/features/shelves.py`.

use super::kit::{BoxFuture, Kit, Plugin, Reply, Request};
use chrono::{Duration, Local, NaiveDate};
use rusqlite::OptionalExtension;
use serde_json::{json, Map, Value};
use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};

pub fn plugin() -> Plugin {
    Plugin { name: "shelves", title: "Shelves", web: true, css: true, schema: SCHEMA, handle }
}

pub const SCHEMA: &str = "
create table if not exists shelves_collections (
  id text primary key, name text not null, created real not null
);
create table if not exists shelves_members (
  collection text not null, doc text not null, primary key (collection, doc)
);
create table if not exists shelves_flags (
  doc text primary key, archived integer not null default 0,
  completed integer not null default 0, completed_at real
);
create table if not exists shelves_sessions (
  doc text not null, day text not null, seconds real not null default 0,
  primary key (doc, day)
);
create index if not exists shelves_members_doc on shelves_members (doc);
create index if not exists shelves_sessions_day on shelves_sessions (day);
";

pub const SORTS: [&str; 6] = ["recent", "title", "author", "length", "progress", "added"];
pub const FILTERS: [&str; 4] = ["all", "progress", "finished", "archived"];
const SEARCH_CHARS: usize = 2000;

fn handle<'a>(kit: &'a Kit, req: Request<'a>) -> BoxFuture<'a, Reply> {
    Box::pin(async move {
        if req.method != "GET" {
            if let Err(e) = prune_orphans(kit) {
                return Reply::err(500, e);
            }
        }
        match (req.method, req.parts.as_slice()) {
            ("GET", ["collections"]) => list_collections(kit),
            ("POST", ["collections"]) => create_collection(kit, req.body),
            ("PATCH", ["collections", cid]) => rename_collection(kit, cid, req.body),
            ("DELETE", ["collections", cid]) => delete_collection(kit, cid),
            ("POST", ["collections", cid, "docs"]) => add_docs(kit, cid, req.body),
            ("DELETE", ["collections", cid, "docs", doc]) => remove_doc(kit, cid, doc),
            ("GET", ["members"]) => members(kit),
            ("GET", ["flags"]) => get_flags(kit),
            ("POST", ["flags"]) => set_flags(kit, req.body),
            ("GET", ["library"]) => library(kit, &req),
            ("POST", ["listen"]) => listen(kit, req.body),
            ("GET", ["stats"]) => stats(kit, req.qn("days", 7)),
            _ => Reply::not_found(),
        }
    })
}

// ---------------------------------------------------------------- time

thread_local! {
    static TODAY: RefCell<Option<NaiveDate>> = const { RefCell::new(None) };
}

/// The server's local date (overridable per thread by tests).
pub fn today() -> NaiveDate {
    TODAY.with(|t| t.borrow().clone()).unwrap_or_else(|| Local::now().date_naive())
}

#[cfg(test)]
fn set_today(d: Option<NaiveDate>) {
    TODAY.with(|t| *t.borrow_mut() = d);
}

fn now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn r1(x: f64) -> f64 {
    (x * 10.0).round() / 10.0
}
fn r2(x: f64) -> f64 {
    (x * 100.0).round() / 100.0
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

// ---------------------------------------------------------------- state readers

#[derive(Clone, Default)]
struct Flag {
    archived: bool,
    completed: bool,
    completed_at: Option<f64>,
}

fn flags_map(kit: &Kit) -> Result<HashMap<String, Flag>, String> {
    kit.with_db(|c| {
        let mut st = c.prepare(
            "select doc, archived, completed, completed_at from shelves_flags where doc in (select id from docs)",
        )?;
        let rows = st.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)? != 0,
                r.get::<_, i64>(2)? != 0,
                r.get::<_, Option<f64>>(3)?,
            ))
        })?;
        let mut out = HashMap::new();
        for row in rows {
            let (doc, archived, completed, completed_at) = row?;
            out.insert(doc, Flag { archived, completed, completed_at });
        }
        Ok(out)
    })
}

fn flag_for(kit: &Kit, doc: &str) -> Result<Flag, String> {
    kit.with_db(|c| {
        let row = c
            .query_row(
                "select archived, completed, completed_at from shelves_flags where doc = ?1",
                [doc],
                |r| {
                    Ok(Flag {
                        archived: r.get::<_, i64>(0)? != 0,
                        completed: r.get::<_, i64>(1)? != 0,
                        completed_at: r.get::<_, Option<f64>>(2)?,
                    })
                },
            )
            .optional()?;
        Ok(row.unwrap_or_default())
    })
}

fn members_map(kit: &Kit) -> Result<HashMap<String, Vec<String>>, String> {
    kit.with_db(|c| {
        let mut st = c.prepare("select collection, doc from shelves_members where doc in (select id from docs)")?;
        let rows = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        let mut out: HashMap<String, Vec<String>> = HashMap::new();
        for row in rows {
            let (collection, doc) = row?;
            out.entry(doc).or_default().push(collection);
        }
        Ok(out)
    })
}

fn listened_map(kit: &Kit) -> Result<HashMap<String, f64>, String> {
    kit.with_db(|c| {
        let mut st = c.prepare(
            "select doc, sum(seconds) s from shelves_sessions where doc in (select id from docs) group by doc",
        )?;
        let rows = st.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, Option<f64>>(1)?.unwrap_or(0.0)))
        })?;
        let mut out = HashMap::new();
        for row in rows {
            let (doc, s) = row?;
            out.insert(doc, s);
        }
        Ok(out)
    })
}

fn prune_orphans(kit: &Kit) -> Result<(), String> {
    kit.with_db(|c| {
        c.execute_batch(
            "delete from shelves_members where doc not in (select id from docs);\
             delete from shelves_flags where doc not in (select id from docs);",
        )
    })
}

/// One library document with its shelf state attached.
#[derive(Clone, Debug)]
pub struct ShelfItem {
    pub meta: Value,
    pub id: String,
    pub title: String,
    pub author: String,
    pub kind: String,
    pub minutes: f64,
    pub progress: f64,
    pub created: f64,
    pub opened: Option<f64>,
    pub position_updated: Option<f64>,
    pub archived: bool,
    pub completed: bool,
    pub completed_at: Option<f64>,
    pub collections: Vec<String>,
    pub text: String,
    pub listened: f64,
}

impl ShelfItem {
    fn recent_key(&self) -> f64 {
        self.opened.unwrap_or(0.0).max(self.position_updated.unwrap_or(0.0)).max(self.created)
    }

    fn to_json(&self) -> Value {
        let mut obj: Map<String, Value> = match &self.meta {
            Value::Object(m) => m.clone(),
            _ => Map::new(),
        };
        obj.insert("archived".into(), json!(self.archived));
        obj.insert("completed".into(), json!(self.completed));
        obj.insert("completed_at".into(), json!(self.completed_at));
        obj.insert("collections".into(), json!(self.collections));
        obj.insert("listened".into(), json!(r1(self.listened)));
        Value::Object(obj)
    }
}

pub fn library_rows(kit: &Kit) -> Result<Vec<ShelfItem>, String> {
    let flags = flags_map(kit)?;
    let members = members_map(kit)?;
    let listened = listened_map(kit)?;
    let docs = kit.store().list_docs().map_err(|e| e.to_string())?;
    let mut out = Vec::with_capacity(docs.len());
    for meta in docs {
        let id = meta.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let f = flags.get(&id).cloned().unwrap_or_default();
        let title = meta.get("title").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let author = meta.get("author").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let kind = meta.get("kind").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let minutes = meta.get("minutes").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let progress = meta.get("progress").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let created = meta.get("created").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let opened = meta.get("opened").and_then(|v| v.as_f64());
        let position_updated =
            meta.get("position").and_then(|p| p.get("updated")).and_then(|v| v.as_f64());
        let collections = members.get(&id).cloned().unwrap_or_default();
        let heard = *listened.get(&id).unwrap_or(&0.0);
        out.push(ShelfItem {
            id: id.clone(),
            title,
            author,
            kind,
            minutes,
            progress,
            created,
            opened,
            position_updated,
            archived: f.archived,
            completed: f.completed,
            completed_at: f.completed_at,
            collections,
            text: String::new(),
            listened: heard,
            meta,
        });
    }
    Ok(out)
}

fn head_text(kit: &Kit, doc_id: &str) -> String {
    match kit.doc(doc_id) {
        Some((_, body)) => kit.doc_text(&body, SEARCH_CHARS, false),
        None => String::new(),
    }
}

// ---------------------------------------------------------------- the query

fn resolve_filter(raw: &str) -> String {
    let s = raw.trim().to_lowercase();
    match s.as_str() {
        "completed" | "done" => "finished".into(),
        "in-progress" | "in_progress" | "inprogress" | "reading" => "progress".into(),
        _ => s,
    }
}

fn desc(a: f64, b: f64) -> Ordering {
    b.partial_cmp(&a).unwrap_or(Ordering::Equal)
}

/// Filter and sort library rows. Pure: every returned row satisfies every active filter.
pub fn select(
    items: &[ShelfItem],
    sort: &str,
    filter: &str,
    kind: &str,
    collection: &str,
    q: &str,
) -> Result<Vec<ShelfItem>, String> {
    if !SORTS.contains(&sort) {
        return Err(format!("unknown sort {sort:?}"));
    }
    if !FILTERS.contains(&filter) {
        return Err(format!("unknown filter {filter:?}"));
    }
    let terms: Vec<String> = q.to_lowercase().split_whitespace().map(str::to_string).collect();
    let mut out: Vec<ShelfItem> = Vec::new();
    for it in items {
        if filter == "archived" {
            if !it.archived {
                continue;
            }
        } else if it.archived {
            continue;
        }
        if filter == "progress" {
            if it.completed || !(it.progress > 0.0 && it.progress < 0.995) {
                continue;
            }
        } else if filter == "finished" {
            if !it.completed {
                continue;
            }
        }
        if !kind.is_empty() && it.kind != kind {
            continue;
        }
        if !collection.is_empty() && !it.collections.iter().any(|c| c == collection) {
            continue;
        }
        if !terms.is_empty() {
            let hay = format!("{}\n{}\n{}", it.title, it.author, it.text).to_lowercase();
            if !terms.iter().all(|t| hay.contains(t)) {
                continue;
            }
        }
        out.push(it.clone());
    }
    let lower = |s: &str| s.to_lowercase();
    match sort {
        "title" => out.sort_by(|a, b| lower(&a.title).cmp(&lower(&b.title)).then_with(|| a.id.cmp(&b.id))),
        "author" => out.sort_by(|a, b| {
            lower(&a.author)
                .cmp(&lower(&b.author))
                .then_with(|| lower(&a.title).cmp(&lower(&b.title)))
                .then_with(|| a.id.cmp(&b.id))
        }),
        "length" => out.sort_by(|a, b| desc(a.minutes, b.minutes).then_with(|| lower(&a.title).cmp(&lower(&b.title)))),
        "progress" => out.sort_by(|a, b| desc(a.progress, b.progress).then_with(|| lower(&a.title).cmp(&lower(&b.title)))),
        "added" => out.sort_by(|a, b| desc(a.created, b.created).then_with(|| lower(&a.title).cmp(&lower(&b.title)))),
        _ => out.sort_by(|a, b| desc(a.recent_key(), b.recent_key()).then_with(|| lower(&a.title).cmp(&lower(&b.title)))),
    }
    Ok(out)
}

/// Consecutive listening days ending today (or yesterday, while today is still open).
pub fn streak(days: &HashSet<String>, end: NaiveDate) -> i64 {
    let end_s = end.format("%Y-%m-%d").to_string();
    let mut cur = if days.contains(&end_s) { end } else { end - Duration::days(1) };
    let mut n = 0;
    while days.contains(&cur.format("%Y-%m-%d").to_string()) {
        n += 1;
        cur -= Duration::days(1);
    }
    n
}

// ---------------------------------------------------------------- collections

fn collection(kit: &Kit, cid: &str) -> Result<Option<Value>, String> {
    kit.with_db(|c| {
        let mut st = c.prepare("select id, name, created from shelves_collections where id = ?1")?;
        st.query_row([cid], |r| {
            Ok(json!({
                "id": r.get::<_, String>(0)?,
                "name": r.get::<_, String>(1)?,
                "created": r.get::<_, f64>(2)?,
            }))
        })
        .optional()
    })
}

fn collection_count(kit: &Kit, cid: &str) -> Result<i64, String> {
    kit.with_db(|c| {
        c.query_row("select count(*) n from shelves_members where collection = ?1", [cid], |r| {
            r.get::<_, i64>(0)
        })
    })
}

fn name_error(name: &str) -> Option<&'static str> {
    if name.is_empty() {
        Some("A collection needs a name.")
    } else if name.chars().count() > 60 {
        Some("That name is too long.")
    } else {
        None
    }
}

fn list_collections(kit: &Kit) -> Reply {
    let rows = kit.with_db(|c| {
        let mut st = c.prepare(
            "select c.id, c.name, c.created, \
             (select count(*) from shelves_members m where m.collection = c.id and m.doc in (select id from docs)) n \
             from shelves_collections c order by c.name collate nocase",
        )?;
        let it = st.query_map([], |r| {
            Ok(json!({
                "id": r.get::<_, String>(0)?,
                "name": r.get::<_, String>(1)?,
                "created": r.get::<_, f64>(2)?,
                "count": r.get::<_, i64>(3)?,
            }))
        })?;
        it.collect::<rusqlite::Result<Vec<Value>>>()
    });
    match rows {
        Ok(v) => Reply::ok(json!({ "collections": v })),
        Err(e) => Reply::err(500, e),
    }
}

fn create_collection(kit: &Kit, body: &Value) -> Reply {
    let name = body.get("name").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
    if let Some(e) = name_error(&name) {
        return Reply::err(400, e);
    }
    let dup = kit.with_db(|c| {
        let mut st = c.prepare("select id from shelves_collections where lower(name) = lower(?1)")?;
        st.query_row(rusqlite::params![name], |_| Ok(())).optional()
    });
    match dup {
        Ok(Some(_)) => return Reply::err(409, "A collection with that name already exists."),
        Ok(None) => {}
        Err(e) => return Reply::err(500, e),
    }
    let mut b = [0u8; 4];
    crate::store::getrandom(&mut b);
    let cid = format!("c-{}", hex::encode(b));
    let created = now();
    let inserted = kit.with_db(|c| {
        c.execute(
            "insert into shelves_collections (id, name, created) values (?1,?2,?3)",
            rusqlite::params![cid, name, created],
        )
        .map(|_| ())
    });
    if let Err(e) = inserted {
        return Reply::err(500, e);
    }
    Reply::ok(json!({ "id": cid, "name": name, "created": created, "count": 0 }))
}

fn rename_collection(kit: &Kit, cid: &str, body: &Value) -> Reply {
    match collection(kit, cid) {
        Ok(Some(_)) => {}
        Ok(None) => return Reply::err(404, "That collection is gone."),
        Err(e) => return Reply::err(500, e),
    }
    let name = body.get("name").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
    if let Some(e) = name_error(&name) {
        return Reply::err(400, e);
    }
    let dup = kit.with_db(|c| {
        let mut st = c.prepare("select id from shelves_collections where lower(name) = lower(?1) and id <> ?2")?;
        st.query_row(rusqlite::params![name, cid], |_| Ok(())).optional()
    });
    match dup {
        Ok(Some(_)) => return Reply::err(409, "A collection with that name already exists."),
        Ok(None) => {}
        Err(e) => return Reply::err(500, e),
    }
    if let Err(e) = kit.with_db(|c| {
        c.execute(
            "update shelves_collections set name = ?1 where id = ?2",
            rusqlite::params![name, cid],
        )
        .map(|_| ())
    }) {
        return Reply::err(500, e);
    }
    match collection(kit, cid) {
        Ok(Some(mut row)) => {
            let n = collection_count(kit, cid).unwrap_or(0);
            row["count"] = json!(n);
            Reply::ok(row)
        }
        Ok(None) => Reply::err(404, "That collection is gone."),
        Err(e) => Reply::err(500, e),
    }
}

fn delete_collection(kit: &Kit, cid: &str) -> Reply {
    match collection(kit, cid) {
        Ok(Some(_)) => {}
        Ok(None) => return Reply::err(404, "That collection is gone."),
        Err(e) => return Reply::err(500, e),
    }
    let done = kit.store().tx(|c| {
        c.execute("delete from shelves_members where collection = ?1", [cid])?;
        c.execute("delete from shelves_collections where id = ?1", [cid])?;
        Ok(())
    });
    match done {
        Ok(()) => Reply::ok(json!({ "ok": true, "id": cid })),
        Err(e) => Reply::err(500, e.to_string()),
    }
}

fn known_doc(kit: &Kit, doc: &str) -> Result<bool, String> {
    if doc.is_empty() {
        return Ok(false);
    }
    kit.store().doc_row(doc).map(|r| r.is_some()).map_err(|e| e.to_string())
}

fn add_docs(kit: &Kit, cid: &str, body: &Value) -> Reply {
    match collection(kit, cid) {
        Ok(Some(_)) => {}
        Ok(None) => return Reply::err(404, "That collection is gone."),
        Err(e) => return Reply::err(500, e),
    }
    let mut docs: Vec<String> = Vec::new();
    match body.get("docs") {
        Some(Value::Array(a)) => {
            for d in a {
                if let Some(s) = d.as_str() {
                    if !s.is_empty() {
                        docs.push(s.to_string());
                    }
                }
            }
        }
        Some(Value::Null) | None => {
            if let Some(s) = body.get("doc").and_then(|v| v.as_str()) {
                if !s.is_empty() {
                    docs.push(s.to_string());
                }
            }
        }
        Some(Value::String(s)) => {
            if !s.is_empty() {
                docs.push(s.clone());
            }
        }
        _ => {}
    }
    if docs.is_empty() {
        return Reply::err(400, "Pick at least one document.");
    }
    for d in &docs {
        match known_doc(kit, d) {
            Ok(true) => {}
            Ok(false) => return Reply::err(404, "That document is not in the library."),
            Err(e) => return Reply::err(500, e),
        }
    }
    let done = kit.store().tx(|c| {
        for d in &docs {
            c.execute(
                "insert or ignore into shelves_members (collection, doc) values (?1,?2)",
                rusqlite::params![cid, d],
            )?;
        }
        Ok(())
    });
    if let Err(e) = done {
        return Reply::err(500, e.to_string());
    }
    let count = collection_count(kit, cid).unwrap_or(0);
    Reply::ok(json!({ "id": cid, "count": count, "docs": docs }))
}

fn remove_doc(kit: &Kit, cid: &str, doc: &str) -> Reply {
    match collection(kit, cid) {
        Ok(Some(_)) => {}
        Ok(None) => return Reply::err(404, "That collection is gone."),
        Err(e) => return Reply::err(500, e),
    }
    if let Err(e) = kit.with_db(|c| {
        c.execute(
            "delete from shelves_members where collection = ?1 and doc = ?2",
            rusqlite::params![cid, doc],
        )
        .map(|_| ())
    }) {
        return Reply::err(500, e);
    }
    let count = collection_count(kit, cid).unwrap_or(0);
    Reply::ok(json!({ "id": cid, "count": count, "doc": doc }))
}

fn members(kit: &Kit) -> Reply {
    match members_map(kit) {
        Ok(m) => Reply::ok(json!({ "members": m })),
        Err(e) => Reply::err(500, e),
    }
}

// ---------------------------------------------------------------- flags

fn get_flags(kit: &Kit) -> Reply {
    match flags_map(kit) {
        Ok(m) => {
            let mut out = Map::new();
            for (doc, f) in m {
                out.insert(
                    doc,
                    json!({ "archived": f.archived, "completed": f.completed, "completed_at": f.completed_at }),
                );
            }
            Reply::ok(json!({ "flags": Value::Object(out) }))
        }
        Err(e) => Reply::err(500, e),
    }
}

fn set_flags(kit: &Kit, body: &Value) -> Reply {
    let doc = body.get("doc").and_then(|v| v.as_str()).unwrap_or("").to_string();
    match known_doc(kit, &doc) {
        Ok(true) => {}
        Ok(false) => return Reply::err(404, "That document is not in the library."),
        Err(e) => return Reply::err(500, e),
    }
    let cur = match flag_for(kit, &doc) {
        Ok(f) => f,
        Err(e) => return Reply::err(500, e),
    };
    let archived = match body.get("archived") {
        Some(v) => truthy(v),
        None => cur.archived,
    };
    let completed = match body.get("completed") {
        Some(v) => truthy(v),
        None => cur.completed,
    };
    let completed_at = if completed && !cur.completed {
        Some(now())
    } else if !completed {
        None
    } else {
        cur.completed_at
    };
    if let Err(e) = kit.with_db(|c| {
        c.execute(
            "insert into shelves_flags (doc, archived, completed, completed_at) values (?1,?2,?3,?4) \
             on conflict(doc) do update set archived=excluded.archived, completed=excluded.completed, \
             completed_at=excluded.completed_at",
            rusqlite::params![doc, archived as i64, completed as i64, completed_at],
        )
        .map(|_| ())
    }) {
        return Reply::err(500, e);
    }
    Reply::ok(json!({
        "doc": doc, "archived": archived, "completed": completed, "completed_at": completed_at
    }))
}

// ---------------------------------------------------------------- the library view

fn library(kit: &Kit, req: &Request) -> Reply {
    let sort = req.query.get("sort").cloned().unwrap_or_else(|| "recent".into());
    let filter = resolve_filter(req.query.get("filter").map(String::as_str).unwrap_or("all"));
    if !SORTS.contains(&sort.as_str()) {
        return Reply::err(400, format!("Unknown sort “{sort}”."));
    }
    if !FILTERS.contains(&filter.as_str()) {
        return Reply::err(400, format!("Unknown filter “{filter}”."));
    }
    let collection_id = req.q("collection");
    if !collection_id.is_empty() {
        match collection(kit, &collection_id) {
            Ok(Some(_)) => {}
            Ok(None) => return Reply::err(404, "That collection is gone."),
            Err(e) => return Reply::err(500, e),
        }
    }
    let kind = req.q("kind");
    let q = req.q("q");
    let mut rows = match library_rows(kit) {
        Ok(r) => r,
        Err(e) => return Reply::err(500, e),
    };
    let terms: Vec<String> = q.to_lowercase().split_whitespace().map(str::to_string).collect();
    if !terms.is_empty() {
        for it in rows.iter_mut() {
            if (filter == "archived") != it.archived {
                continue;
            }
            if filter == "progress" && (it.completed || !(it.progress > 0.0 && it.progress < 0.995)) {
                continue;
            }
            if filter == "finished" && !it.completed {
                continue;
            }
            if !kind.is_empty() && it.kind != kind {
                continue;
            }
            if !collection_id.is_empty() && !it.collections.iter().any(|c| c == &collection_id) {
                continue;
            }
            let meta_hay = format!("{}\n{}", it.title, it.author).to_lowercase();
            if terms.iter().all(|t| meta_hay.contains(t)) {
                continue;
            }
            it.text = head_text(kit, &it.id);
        }
    }
    let out = match select(&rows, &sort, &filter, &kind, &collection_id, &q) {
        Ok(v) => v,
        Err(_) => return Reply::err(400, "Unknown filter."),
    };
    let items: Vec<Value> = out
        .iter()
        .map(|it| {
            let mut v = it.to_json();
            if let Some(o) = v.as_object_mut() {
                o.remove("text");
            }
            v
        })
        .collect();
    let total = rows.iter().filter(|r| !r.archived).count();
    let archived = rows.iter().filter(|r| r.archived).count();
    Reply::ok(json!({
        "items": items, "shown": out.len(), "total": total, "archived": archived,
        "sort": sort, "filter": filter
    }))
}

// ---------------------------------------------------------------- listening

fn seconds_of(v: Option<&Value>) -> Result<f64, ()> {
    match v {
        None | Some(Value::Null) => Ok(0.0),
        Some(Value::Number(n)) => n.as_f64().ok_or(()),
        Some(Value::String(s)) => s.trim().parse::<f64>().map_err(|_| ()),
        Some(Value::Bool(b)) => Ok(if *b { 1.0 } else { 0.0 }),
        _ => Err(()),
    }
}

fn day_shape(s: &str) -> bool {
    if !s.is_ascii() || s.len() != 10 {
        return false;
    }
    let b = s.as_bytes();
    b[4] == b'-'
        && b[7] == b'-'
        && b[..4].iter().all(u8::is_ascii_digit)
        && b[5..7].iter().all(u8::is_ascii_digit)
        && b[8..].iter().all(u8::is_ascii_digit)
}

fn listen(kit: &Kit, body: &Value) -> Reply {
    let doc = body.get("doc").and_then(|v| v.as_str()).unwrap_or("").to_string();
    match known_doc(kit, &doc) {
        Ok(true) => {}
        Ok(false) => return Reply::err(404, "That document is not in the library."),
        Err(e) => return Reply::err(500, e),
    }
    let seconds = match seconds_of(body.get("seconds")) {
        Ok(s) => s,
        Err(()) => return Reply::err(400, "Seconds must be a number."),
    };
    if !(seconds > 0.0 && seconds <= 3600.0) {
        return Reply::err(400, "Listening time must be between 0 and 3600 seconds.");
    }
    let day = {
        let s = body.get("day").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
        if s.is_empty() {
            today().format("%Y-%m-%d").to_string()
        } else {
            s
        }
    };
    if !day_shape(&day) {
        return Reply::err(400, "The day must look like 2026-12-10.");
    }
    let parsed_day = match NaiveDate::parse_from_str(&day, "%Y-%m-%d") {
        Ok(d) => d,
        Err(_) => return Reply::err(400, "That is not a real date."),
    };
    if parsed_day > today() + Duration::days(1) {
        return Reply::err(400, "Listening day cannot be in the future.");
    }
    let res = kit.with_db(|c| {
        c.execute(
            "insert into shelves_sessions (doc, day, seconds) values (?1,?2,?3) \
             on conflict(doc, day) do update set seconds = seconds + excluded.seconds",
            rusqlite::params![doc, day, seconds],
        )?;
        let total: Option<f64> = c
            .query_row(
                "select seconds from shelves_sessions where doc = ?1 and day = ?2",
                rusqlite::params![doc, day],
                |r| r.get(0),
            )
            .optional()?;
        Ok(total.unwrap_or(0.0))
    });
    match res {
        Ok(total) => Reply::ok(json!({ "ok": true, "doc": doc, "day": day, "seconds": r1(total) })),
        Err(e) => Reply::err(500, e),
    }
}

fn stats(kit: &Kit, days: i64) -> Reply {
    let days = days.clamp(1, 31);
    let end = today();
    let start = end - Duration::days(days - 1);
    let start_s = start.format("%Y-%m-%d").to_string();
    let end_s = end.format("%Y-%m-%d").to_string();

    let by_day = match kit.with_db(|c| {
        let mut st = c.prepare(
            "select day, sum(seconds) s from shelves_sessions \
             where doc in (select id from docs) and day >= ?1 and day <= ?2 group by day",
        )?;
        let it = st.query_map(rusqlite::params![start_s, end_s], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, Option<f64>>(1)?.unwrap_or(0.0)))
        })?;
        let mut m = HashMap::new();
        for row in it {
            let (d, s) = row?;
            m.insert(d, s);
        }
        Ok(m)
    }) {
        Ok(m) => m,
        Err(e) => return Reply::err(500, e),
    };

    let mut week = Vec::with_capacity(days as usize);
    let mut week_seconds = 0.0;
    for k in 0..days {
        let d = start + Duration::days(k);
        let key = d.format("%Y-%m-%d").to_string();
        let seconds = r1(*by_day.get(&key).unwrap_or(&0.0));
        week_seconds += seconds;
        week.push(json!({
            "day": key, "label": d.format("%a").to_string(), "seconds": seconds
        }));
    }

    let agg = match kit.with_db(|c| {
        let total: f64 = c.query_row(
            "select coalesce(sum(seconds), 0.0) s from shelves_sessions where doc in (select id from docs) and day <= ?1",
            [&end_s],
            |r| r.get(0),
        )?;
        let mut st = c.prepare(
            "select distinct day from shelves_sessions where doc in (select id from docs) and day <= ?1 and seconds > 0",
        )?;
        let heard = st
            .query_map([&end_s], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<HashSet<String>>>()?;
        let docs: i64 = c.query_row("select count(*) n from docs", [], |r| r.get(0))?;
        let archived: i64 = c.query_row(
            "select count(*) n from shelves_flags where archived = 1 and doc in (select id from docs)",
            [],
            |r| r.get(0),
        )?;
        let finished_count: i64 = c.query_row(
            "select count(*) n from shelves_flags where completed = 1 and doc in (select id from docs)",
            [],
            |r| r.get(0),
        )?;
        Ok((total, heard, docs, archived, finished_count))
    }) {
        Ok(v) => v,
        Err(e) => return Reply::err(500, e),
    };
    let (total, heard, docs, archived, finished_count) = agg;

    let finished_docs = match kit.with_db(|c| {
        let mut st = c.prepare(
            "select f.doc, f.completed_at, d.title from shelves_flags f join docs d on d.id = f.doc \
             where f.completed = 1 order by coalesce(f.completed_at, 0) desc limit 12",
        )?;
        let it = st.query_map([], |r| {
            Ok(json!({
                "id": r.get::<_, String>(0)?,
                "title": r.get::<_, String>(2)?,
                "completed_at": r.get::<_, Option<f64>>(1)?,
            }))
        })?;
        it.collect::<rusqlite::Result<Vec<Value>>>()
    }) {
        Ok(v) => v,
        Err(e) => return Reply::err(500, e),
    };

    let top = match kit.with_db(|c| {
        let mut st = c.prepare(
            "select s.doc, sum(s.seconds) s, d.title, d.author from shelves_sessions s \
             join docs d on d.id = s.doc where s.day <= ?1 group by s.doc order by s desc limit 5",
        )?;
        let it = st.query_map([&end_s], |r| {
            Ok(json!({
                "id": r.get::<_, String>(0)?,
                "title": r.get::<_, String>(2)?,
                "author": r.get::<_, String>(3)?,
                "seconds": r1(r.get::<_, Option<f64>>(1)?.unwrap_or(0.0)),
            }))
        })?;
        it.collect::<rusqlite::Result<Vec<Value>>>()
    }) {
        Ok(v) => v,
        Err(e) => return Reply::err(500, e),
    };

    Reply::ok(json!({
        "total_seconds": r1(total),
        "total_hours": r2(total / 3600.0),
        "week": week,
        "week_seconds": r1(week_seconds),
        "today_seconds": r1(*by_day.get(&end_s).unwrap_or(&0.0)),
        "streak": streak(&heard, end),
        "finished": finished_count,
        "finished_docs": finished_docs,
        "top": top,
        "docs": docs,
        "archived": archived,
    }))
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

    pub(crate) async fn callq(
        kit: &Kit,
        method: &str,
        path: &str,
        query: &[(&str, &str)],
        body: Value,
    ) -> (u16, Value) {
        let parts: Vec<&str> = path.trim_matches('/').split('/').collect();
        let q: HashMap<String, String> =
            query.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        let req = Request { method, parts: parts[1..].to_vec(), query: &q, body: &body, files: vec![] };
        let reply = plugins::route(kit, parts[0], req).await.expect("plugin exists");
        (reply.status, reply.json)
    }

    pub(crate) async fn call(kit: &Kit, method: &str, path: &str, body: Value) -> (u16, Value) {
        callq(kit, method, path, &[], body).await
    }

    fn add_doc(kit: &Kit, text: &str, title: &str) -> String {
        let doc = crate::import::from_text(text, title, "paste").unwrap();
        let row = kit.save_new_doc(&doc, None).unwrap();
        row["id"].as_str().unwrap().to_string()
    }

    fn set_author(kit: &Kit, doc: &str, author: &str) {
        let upd = crate::store::DocUpdate { author: Some(author.to_string()), ..Default::default() };
        kit.store().update_doc(doc, &upd).unwrap();
    }

    fn item(i: i64) -> ShelfItem {
        ShelfItem {
            meta: json!({ "id": format!("d{i}") }),
            id: format!("d{i}"),
            title: format!("Title {i}"),
            author: "Ann".into(),
            kind: "epub".into(),
            minutes: 10.0 * i as f64,
            progress: 0.0,
            created: 1000.0 + i as f64,
            opened: None,
            position_updated: None,
            archived: false,
            completed: false,
            completed_at: None,
            collections: vec![],
            text: String::new(),
            listened: 0.0,
        }
    }

    fn ids(v: &[ShelfItem]) -> Vec<String> {
        v.iter().map(|i| i.id.clone()).collect()
    }

    #[test]
    fn each_sort_puts_the_right_document_first() {
        let mut rows = vec![
            ShelfItem { title: "Zebra".into(), minutes: 30.0, progress: 0.2, created: 10.0, author: "Zoe".into(), ..item(1) },
            ShelfItem { title: "apple".into(), minutes: 5.0, progress: 0.9, created: 30.0, author: "Bob".into(), ..item(2) },
            ShelfItem { title: "Mango".into(), minutes: 90.0, progress: 0.5, created: 20.0, author: "al".into(), ..item(3) },
            ShelfItem { title: "Fig".into(), minutes: 12.0, progress: 0.0, created: 40.0, author: "Cal".into(), ..item(4) },
        ];
        assert_eq!(ids(&select(&rows, "title", "all", "", "", "").unwrap()), ["d2", "d4", "d3", "d1"]);
        assert_eq!(ids(&select(&rows, "author", "all", "", "", "").unwrap()), ["d3", "d2", "d4", "d1"]);
        assert_eq!(ids(&select(&rows, "length", "all", "", "", "").unwrap()), ["d3", "d1", "d4", "d2"]);
        assert_eq!(ids(&select(&rows, "progress", "all", "", "", "").unwrap()), ["d2", "d3", "d1", "d4"]);
        assert_eq!(ids(&select(&rows, "added", "all", "", "", "").unwrap()), ["d4", "d2", "d3", "d1"]);
        rows[2].position_updated = Some(99.0);
        assert_eq!(select(&rows, "recent", "all", "", "", "").unwrap()[0].id, "d3");
        assert!(select(&rows, "sideways", "all", "", "", "").is_err());
    }

    #[test]
    fn archived_documents_are_out_of_every_view_but_their_own() {
        let rows = vec![item(1), ShelfItem { archived: true, ..item(2) }, ShelfItem { completed: true, ..item(3) }];
        assert_eq!(ids(&select(&rows, "recent", "all", "", "", "").unwrap()), ["d3", "d1"]);
        assert_eq!(ids(&select(&rows, "recent", "archived", "", "", "").unwrap()), ["d2"]);
        assert_eq!(ids(&select(&rows, "recent", "finished", "", "", "").unwrap()), ["d3"]);
    }

    fn chars(cs: &'static [char], max: usize) -> impl Strategy<Value = String> {
        proptest::collection::vec(proptest::sample::select(cs.to_vec()), 0..=max)
            .prop_map(|v| v.into_iter().collect())
    }

    fn arb_item() -> impl Strategy<Value = ShelfItem> {
        let head = (
            0i64..=40,
            chars(&['a', 'b', 'c', 'X', 'Y', 'Z', ' ', '0', '9'], 8),
            proptest::option::of(chars(&['a', 'b', 'z', ' ', 'Q'], 6)),
            proptest::sample::select(vec!["epub", "pdf", "paste", "podcast", "url"]),
            0.0f64..=900.0,
            0.0f64..=1.0,
            0.0f64..=10_000.0,
        );
        let tail = (
            proptest::option::of(0.0f64..=10_000.0),
            proptest::option::of(0.0f64..=10_000.0),
            any::<bool>(),
            any::<bool>(),
            proptest::collection::vec(proptest::sample::select(vec!["c1", "c2"]), 0..=2),
            chars(&['a', 'b', 'z', ' ', '0', '1'], 30),
        );
        (head, tail).prop_map(
            |(
                (i, title, author, kind, minutes, progress, created),
                (opened, pos, archived, completed, collections, text),
            )| ShelfItem {
                meta: json!({}),
                id: format!("d{i}"),
                title,
                author: author.unwrap_or_default(),
                kind: kind.to_string(),
                minutes,
                progress,
                created,
                opened,
                position_updated: pos,
                archived,
                completed,
                completed_at: None,
                collections: collections.into_iter().map(str::to_string).collect(),
                text,
                listened: 0.0,
            },
        )
    }

    fn key_cmp(sort: &str, a: &ShelfItem, b: &ShelfItem) -> Ordering {
        let ta = a.title.to_lowercase();
        let tb = b.title.to_lowercase();
        match sort {
            "title" => ta.cmp(&tb).then_with(|| a.id.cmp(&b.id)),
            "author" => a
                .author
                .to_lowercase()
                .cmp(&b.author.to_lowercase())
                .then_with(|| ta.cmp(&tb))
                .then_with(|| a.id.cmp(&b.id)),
            "length" => desc(a.minutes, b.minutes).then_with(|| ta.cmp(&tb)),
            "progress" => desc(a.progress, b.progress).then_with(|| ta.cmp(&tb)),
            "added" => desc(a.created, b.created).then_with(|| ta.cmp(&tb)),
            _ => desc(a.recent_key(), b.recent_key()).then_with(|| ta.cmp(&tb)),
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(220))]

        #[test]
        fn every_result_respects_every_filter_and_the_sort(
            raw in proptest::collection::vec(arb_item(), 0..=14),
            sort in proptest::sample::select(vec!["recent", "title", "author", "length", "progress", "added"]),
            filter in proptest::sample::select(vec!["all", "progress", "finished", "archived"]),
            kind in proptest::sample::select(vec!["", "epub", "pdf", "paste"]),
            collection in proptest::sample::select(vec!["", "c1", "c2"]),
            q in chars(&['a', 'b', 'z', '0', '1', ' '], 6),
        ) {
            let mut seen = HashSet::new();
            let rows: Vec<ShelfItem> = raw.into_iter().filter(|it| seen.insert(it.id.clone())).collect();
            let out = select(&rows, sort, filter, kind, collection, &q).unwrap();
            let input_ids: HashSet<String> = rows.iter().map(|r| r.id.clone()).collect();
            let terms: Vec<String> = q.to_lowercase().split_whitespace().map(str::to_string).collect();
            prop_assert!(out.len() <= rows.len());
            let out_ids: HashSet<String> = out.iter().map(|r| r.id.clone()).collect();
            prop_assert_eq!(out_ids.len(), out.len());
            for r in &out {
                prop_assert!(input_ids.contains(&r.id));
                prop_assert_eq!(r.archived, filter == "archived");
                if filter == "progress" {
                    prop_assert!(!r.completed && r.progress > 0.0 && r.progress < 0.995);
                }
                if filter == "finished" {
                    prop_assert!(r.completed);
                }
                if !kind.is_empty() {
                    prop_assert_eq!(&r.kind, kind);
                }
                if !collection.is_empty() {
                    prop_assert!(r.collections.iter().any(|c| c == collection));
                }
                let hay = format!("{}\n{}\n{}", r.title, r.author, r.text).to_lowercase();
                for t in &terms {
                    prop_assert!(hay.contains(t));
                }
            }
            for pair in out.windows(2) {
                prop_assert_ne!(key_cmp(sort, &pair[0], &pair[1]), Ordering::Greater);
            }
        }
    }

    #[test]
    fn streak_walks_back_over_month_and_year_boundaries() {
        let set = |days: &[&str]| days.iter().map(|d| d.to_string()).collect::<HashSet<_>>();
        let d = |y, m, day| NaiveDate::from_ymd_opt(y, m, day).unwrap();
        assert_eq!(streak(&set(&[]), d(2026, 12, 10)), 0);
        assert_eq!(streak(&set(&["2026-12-10"]), d(2026, 12, 10)), 1);
        assert_eq!(streak(&set(&["2026-12-10", "2026-12-09", "2026-12-08"]), d(2026, 12, 10)), 3);
        assert_eq!(streak(&set(&["2026-12-10", "2026-12-08"]), d(2026, 12, 10)), 1);
        assert_eq!(streak(&set(&["2026-12-09", "2026-12-08"]), d(2026, 12, 10)), 2);
        assert_eq!(streak(&set(&["2026-12-08"]), d(2026, 12, 10)), 0);
        assert_eq!(streak(&set(&["2026-11-30", "2026-12-01"]), d(2026, 12, 1)), 2);
        assert_eq!(streak(&set(&["2025-12-31", "2026-01-01"]), d(2026, 1, 1)), 2);
        assert_eq!(streak(&set(&["2024-02-28", "2024-02-29", "2024-03-01"]), d(2024, 3, 1)), 3);
    }

    #[tokio::test]
    async fn collections_crud() {
        let (_dir, kit) = kit();
        let a = add_doc(&kit, "One two three.", "First");
        let b = add_doc(&kit, "Four five six.", "Second");
        let (status, out) = call(&kit, "POST", "shelves/collections", json!({ "name": "Winter" })).await;
        assert_eq!(status, 200, "{out}");
        let cid = out["id"].as_str().unwrap().to_string();
        assert_eq!(call(&kit, "POST", "shelves/collections", json!({ "name": "winter" })).await.0, 409);
        assert_eq!(call(&kit, "POST", "shelves/collections", json!({ "name": "  " })).await.0, 400);

        let (status, out) = call(&kit, "POST", &format!("shelves/collections/{cid}/docs"), json!({ "docs": [a.as_str(), b.as_str()] })).await;
        assert_eq!(status, 200, "{out}");
        assert_eq!(out["count"], 2);
        let (_, listed) = call(&kit, "GET", "shelves/collections", json!(null)).await;
        assert_eq!(listed["collections"][0]["count"], 2);
        assert_eq!(listed["collections"][0]["name"], "Winter");

        let (_, got) = callq(&kit, "GET", "shelves/library", &[("collection", &cid)], json!(null)).await;
        let got_ids: HashSet<String> =
            got["items"].as_array().unwrap().iter().map(|i| i["id"].as_str().unwrap().to_string()).collect();
        assert_eq!(got_ids, [a.clone(), b.clone()].into_iter().collect());
        assert_eq!(got["items"][0]["collections"], json!([cid.as_str()]));

        let (_, out) = call(&kit, "DELETE", &format!("shelves/collections/{cid}/docs/{a}"), json!(null)).await;
        assert_eq!(out["count"], 1);
        let (_, out) = call(&kit, "PATCH", &format!("shelves/collections/{cid}"), json!({ "name": "Winter reads" })).await;
        assert_eq!(out["name"], "Winter reads");
        assert_eq!(call(&kit, "DELETE", &format!("shelves/collections/{cid}"), json!(null)).await.0, 200);
        assert_eq!(call(&kit, "GET", "shelves/collections", json!(null)).await.1["collections"], json!([]));
        assert_eq!(call(&kit, "POST", &format!("shelves/collections/{cid}/docs"), json!({ "docs": [a.as_str()] })).await.0, 404);
    }

    #[tokio::test]
    async fn archive_leaves_the_default_view_and_finished_records_when() {
        let (_dir, kit) = kit();
        let a = add_doc(&kit, "Alpha text here.", "Alpha");
        let b = add_doc(&kit, "Beta text here.", "Beta");
        let (_, out) = call(&kit, "POST", "shelves/flags", json!({ "doc": a.as_str(), "archived": true })).await;
        assert_eq!(out["archived"], true);
        let (_, out) = call(&kit, "GET", "shelves/library", json!(null)).await;
        assert_eq!(out["items"].as_array().unwrap().len(), 1);
        assert_eq!(out["items"][0]["id"], b);
        let (_, out) = callq(&kit, "GET", "shelves/library", &[("filter", "archived")], json!(null)).await;
        assert_eq!(out["items"][0]["id"], a);

        let (_, out) = call(&kit, "POST", "shelves/flags", json!({ "doc": b.as_str(), "archived": false })).await;
        assert_eq!(out["archived"], false);
        let (_, done) = call(&kit, "POST", "shelves/flags", json!({ "doc": b.as_str(), "completed": true })).await;
        assert_eq!(done["completed"], true);
        assert!(done["completed_at"].is_number());
        let (_, out) = callq(&kit, "GET", "shelves/library", &[("filter", "finished")], json!(null)).await;
        assert_eq!(out["items"][0]["id"], b);
        let (_, out) = callq(&kit, "GET", "shelves/library", &[("filter", "progress")], json!(null)).await;
        assert_eq!(out["items"].as_array().unwrap().len(), 0);
        let (_, undone) = call(&kit, "POST", "shelves/flags", json!({ "doc": b.as_str(), "completed": false })).await;
        assert_eq!(undone["completed"], false);
        assert!(undone["completed_at"].is_null());
        let (_, out) = callq(&kit, "GET", "shelves/library", &[("filter", "finished")], json!(null)).await;
        assert_eq!(out["items"].as_array().unwrap().len(), 0);
        call(&kit, "POST", "shelves/flags", json!({ "doc": a.as_str(), "archived": false })).await;
        let (_, flags) = call(&kit, "GET", "shelves/flags", json!(null)).await;
        assert_eq!(flags["flags"][a.as_str()]["archived"], false);
    }

    #[tokio::test]
    async fn search_reads_titles_authors_and_only_the_first_2000_characters_of_the_body() {
        let (_dir, kit) = kit();
        add_doc(&kit, "A short note about a zanzibarian harbour.", "Harbours");
        let long: String = (0..12)
            .map(|i| format!("paragraph {i} {}", "filler words here ".repeat(12)))
            .collect::<Vec<_>>()
            .join("\n\n")
            + "\n\nzanzibarian";
        let long_id = add_doc(&kit, &long, "Long");
        set_author(&kit, &long_id, "Nobody");
        let (_, out) = callq(&kit, "GET", "shelves/library", &[("q", "zanzibarian")], json!(null)).await;
        let titles: Vec<&str> = out["items"].as_array().unwrap().iter().map(|i| i["title"].as_str().unwrap()).collect();
        assert_eq!(titles, ["Harbours"]);
        let (_, out) = callq(&kit, "GET", "shelves/library", &[("q", "nobody")], json!(null)).await;
        assert_eq!(out["items"][0]["title"], "Long");
        assert!(out["items"][0].get("text").is_none());
    }

    #[tokio::test]
    async fn sorting_and_kind_filter_over_the_real_library() {
        let (_dir, kit) = kit();
        add_doc(&kit, "A.", "Beta");
        add_doc(&kit, "B.", "alpha");
        add_doc(&kit, "C.", "Gamma");
        let (_, out) = callq(&kit, "GET", "shelves/library", &[("sort", "title")], json!(null)).await;
        let titles: Vec<&str> = out["items"].as_array().unwrap().iter().map(|i| i["title"].as_str().unwrap()).collect();
        assert_eq!(titles, ["alpha", "Beta", "Gamma"]);
        let (_, out) = callq(&kit, "GET", "shelves/library", &[("sort", "length")], json!(null)).await;
        assert_eq!(out["items"].as_array().unwrap().len(), 3);
        let (_, out) = callq(&kit, "GET", "shelves/library", &[("kind", "pdf")], json!(null)).await;
        assert_eq!(out["items"].as_array().unwrap().len(), 0);
        let (_, out) = callq(&kit, "GET", "shelves/library", &[("kind", "paste")], json!(null)).await;
        assert_eq!(out["items"].as_array().unwrap().len(), 3);
        let (_, out) = callq(&kit, "GET", "shelves/library", &[("filter", "completed")], json!(null)).await;
        assert_eq!(out["filter"], "finished");
        let (_, out) = callq(&kit, "GET", "shelves/library", &[("filter", "in_progress")], json!(null)).await;
        assert_eq!(out["filter"], "progress");
        assert_eq!(callq(&kit, "GET", "shelves/library", &[("filter", "nonsense")], json!(null)).await.0, 400);
    }

    #[tokio::test]
    async fn listen_accumulates_and_stats_move() {
        let (_dir, kit) = kit();
        set_today(NaiveDate::from_ymd_opt(2026, 12, 10));
        let a = add_doc(&kit, "Listen to me.", "Listened");
        let (_, out) = call(&kit, "POST", "shelves/listen", json!({ "doc": a.as_str(), "seconds": 30 })).await;
        assert_eq!(out["seconds"], 30.0);
        let (_, out) = call(&kit, "POST", "shelves/listen", json!({ "doc": a.as_str(), "seconds": 5 })).await;
        assert_eq!(out["seconds"], 35.0);
        let (_, s) = call(&kit, "GET", "shelves/stats", json!(null)).await;
        assert_eq!(s["total_seconds"], 35.0);
        assert_eq!(s["total_hours"], 0.01);
        assert_eq!(s["today_seconds"], 35.0);
        assert_eq!(s["streak"], 1);
        assert_eq!(s["week"][6], json!({ "day": "2026-12-10", "label": "Thu", "seconds": 35.0 }));
        assert_eq!(s["top"][0]["id"], a);
        assert_eq!(s["top"][0]["seconds"], 35.0);
        let (_, lib) = call(&kit, "GET", "shelves/library", json!(null)).await;
        assert_eq!(lib["items"][0]["listened"], 35.0);

        for bad in [json!(0), json!(-4), json!(4000), json!("soon")] {
            assert_eq!(call(&kit, "POST", "shelves/listen", json!({ "doc": a.as_str(), "seconds": bad })).await.0, 400);
        }
        assert_eq!(call(&kit, "POST", "shelves/listen", json!({ "doc": "nope", "seconds": 10 })).await.0, 404);
        assert_eq!(
            call(&kit, "POST", "shelves/listen", json!({ "doc": a.as_str(), "seconds": 10, "day": "2026-13-40" })).await.0,
            400
        );
    }

    #[tokio::test]
    async fn stats_week_by_day_and_streak_across_midnight() {
        let (_dir, kit) = kit();
        set_today(NaiveDate::from_ymd_opt(2026, 12, 10));
        let a = add_doc(&kit, "Midnight reading.", "Night");
        call(&kit, "POST", "shelves/listen", json!({ "doc": a.as_str(), "seconds": 60, "day": "2026-12-09" })).await;
        call(&kit, "POST", "shelves/listen", json!({ "doc": a.as_str(), "seconds": 120, "day": "2026-12-10" })).await;
        let (_, s) = call(&kit, "GET", "shelves/stats", json!(null)).await;
        assert_eq!(s["streak"], 2);
        assert_eq!(s["week_seconds"], 180.0);
        let by_day: HashMap<String, f64> = s["week"]
            .as_array()
            .unwrap()
            .iter()
            .map(|d| (d["day"].as_str().unwrap().to_string(), d["seconds"].as_f64().unwrap()))
            .collect();
        assert_eq!(by_day.len(), 7);
        assert_eq!(by_day["2026-12-04"], 0.0);
        assert_eq!(by_day["2026-12-09"], 60.0);
        assert_eq!(by_day["2026-12-10"], 120.0);
        let labels: Vec<&str> = s["week"].as_array().unwrap().iter().map(|d| d["label"].as_str().unwrap()).collect();
        assert_eq!(&labels[5..], ["Wed", "Thu"]);

        call(&kit, "POST", "shelves/flags", json!({ "doc": a.as_str(), "completed": true })).await;
        let (_, s) = call(&kit, "GET", "shelves/stats", json!(null)).await;
        assert_eq!(s["finished"], 1);
        assert_eq!(s["finished_docs"][0]["title"], "Night");
        set_today(NaiveDate::from_ymd_opt(2026, 12, 12));
        let (_, s) = call(&kit, "GET", "shelves/stats", json!(null)).await;
        assert_eq!(s["streak"], 0);
        assert_eq!(s["today_seconds"], 0.0);
        assert_eq!(s["week"].as_array().unwrap().len(), 7);
        assert_eq!(s["week"][6]["day"], "2026-12-12");
        assert_eq!(s["total_seconds"], 180.0);
    }

    #[tokio::test]
    async fn stats_finished_counts_past_twelve_and_listen_rejects_future_dates() {
        let (_dir, kit) = kit();
        set_today(NaiveDate::from_ymd_opt(2026, 12, 10));
        let mut last = String::new();
        for i in 0..14 {
            let id = add_doc(&kit, &format!("Book number {i}."), &format!("Book {i}"));
            call(&kit, "POST", "shelves/flags", json!({ "doc": id, "completed": true })).await;
            last = id;
        }
        let (_, s) = call(&kit, "GET", "shelves/stats", json!(null)).await;
        assert_eq!(s["finished"], 14);
        assert_eq!(s["finished_docs"].as_array().unwrap().len(), 12);

        let (st, _) = call(&kit, "POST", "shelves/listen", json!({ "doc": last, "seconds": 30, "day": "2026-12-15" })).await;
        assert_eq!(st, 400);
    }
}
