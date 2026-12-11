//! Notes: highlights, margin notes, the notebook and Markdown export.
//!
//! Port of `ref-python/features/notes.py`. A highlight is an exact character range inside one
//! paragraph of a document. The server owns the range: it validates it against the paragraph
//! text and stores the quoted text itself, so a stale or hostile client can never point a
//! highlight at text that is not there.
//!
//! Routes (all under `/api/notes`):
//! * `GET    /api/notes`                 every highlight, newest documents first (`?q=` searches)
//! * `GET    /api/notes/export.md`       the whole notebook as Markdown (written to `feature_dir`)
//! * `GET    /api/notes/{doc}`           one document's highlights, in reading order
//! * `GET    /api/notes/{doc}/export.md` one document's highlights as Markdown (written to disk)
//! * `POST   /api/notes`                 create (or re-color) a highlight
//! * `PATCH  /api/notes/{id}`            change its note and/or color
//! * `DELETE /api/notes/{id}`            remove it
//!
//! The two export routes write the file into `kit.feature_dir("notes")` and answer
//! `{url, filename}` instead of streaming a download: the web view fetches that `/files/...`
//! URL through the bridge (the web version answered with an attachment).

use super::kit::{BoxFuture, Kit, Plugin, Reply, Request};
use rusqlite::{params, OptionalExtension, Row};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};

pub const TITLE: &str = "Notes";
pub const COLORS: [&str; 4] = ["yellow", "green", "blue", "pink"];
const MAX_NOTE: usize = 4000;
const MAX_TEXT: usize = 2000;

pub const SCHEMA: &str = r#"
create table if not exists notes_items (
  id text primary key,
  doc text not null,
  para integer not null,
  "start" integer not null,
  "end" integer not null,
  text text not null,
  note text not null default '',
  color text not null default 'yellow',
  created real not null,
  updated real not null
);
create index if not exists notes_doc on notes_items (doc, para, "start");
"#;

pub fn plugin() -> Plugin {
    Plugin { name: "notes", title: TITLE, web: true, css: true, schema: SCHEMA, handle }
}

fn handle<'a>(kit: &'a Kit, req: Request<'a>) -> BoxFuture<'a, Reply> {
    Box::pin(async move {
        match (req.method, req.parts.as_slice()) {
            ("GET", []) => list_all(kit, &req.q("q")),
            ("GET", ["export.md"]) => export_all(kit, &req.q("q")),
            ("GET", [doc]) => list_doc(kit, doc, &req.q("q")),
            ("GET", [doc, "export.md"]) => export_doc(kit, doc),
            ("POST", []) => create(kit, req.body),
            ("PATCH", [id]) => update(kit, id, req.body),
            ("DELETE", [id]) => delete(kit, id),
            _ => Reply::not_found(),
        }
    })
}

// ---------------------------------------------------------------- rows

#[derive(Clone)]
struct Note {
    id: String,
    doc: String,
    para: i64,
    start: i64,
    end: i64,
    text: String,
    note: String,
    color: String,
    created: f64,
    updated: f64,
}

const SELECT: &str = "select id, doc, para, \"start\", \"end\", text, note, color, created, updated from notes_items";

fn row_from(r: &Row<'_>) -> rusqlite::Result<Note> {
    Ok(Note {
        id: r.get(0)?,
        doc: r.get(1)?,
        para: r.get(2)?,
        start: r.get(3)?,
        end: r.get(4)?,
        text: r.get(5)?,
        note: r.get::<_, Option<String>>(6)?.unwrap_or_default(),
        color: r.get(7)?,
        created: r.get(8)?,
        updated: r.get(9)?,
    })
}

/// Every row, one document's or the whole notebook's, in reading order.
fn query_rows(kit: &Kit, doc: Option<&str>) -> Result<Vec<Note>, String> {
    kit.with_db(|c| {
        let mut out = Vec::new();
        if let Some(d) = doc {
            let sql = format!("{SELECT} where doc = ?1 order by para, \"start\"");
            let mut st = c.prepare(&sql)?;
            let mut rows = st.query([d])?;
            while let Some(r) = rows.next()? {
                out.push(row_from(r)?);
            }
        } else {
            let sql = format!("{SELECT} order by doc, para, \"start\"");
            let mut st = c.prepare(&sql)?;
            let mut rows = st.query([])?;
            while let Some(r) = rows.next()? {
                out.push(row_from(r)?);
            }
        }
        Ok(out)
    })
}

fn row_by_id(kit: &Kit, id: &str) -> Result<Option<Note>, String> {
    kit.with_db(|c| {
        let sql = format!("{SELECT} where id = ?1");
        c.query_row(&sql, [id], row_from).optional()
    })
}

fn row_by_range(kit: &Kit, doc: &str, para: i64, start: i64, end: i64) -> Result<Option<Note>, String> {
    kit.with_db(|c| {
        let sql = format!("{SELECT} where doc = ?1 and para = ?2 and \"start\" = ?3 and \"end\" = ?4");
        c.query_row(&sql, params![doc, para, start, end], row_from).optional()
    })
}

/// `_query`: the rows, narrowed by `q` over the quote and the note (case-insensitive).
fn query(kit: &Kit, doc: Option<&str>, q: &str) -> Result<Vec<Note>, String> {
    let needle = q.trim().to_lowercase();
    let mut rows = query_rows(kit, doc)?;
    if !needle.is_empty() {
        rows.retain(|r| contains(&r.text, &needle) || contains(&r.note, &needle));
    }
    Ok(rows)
}

fn contains(hay: &str, needle_lower: &str) -> bool {
    hay.to_lowercase().contains(needle_lower)
}

// ---------------------------------------------------------------- chapters

type Chapters = Vec<(i64, String)>;

/// Chapter titles by paragraph; an empty body reads as one untitled chapter (Python's fallback).
fn chapter_titles(body: &crate::segment::Body) -> Chapters {
    let mut out: Chapters = body.chapters.iter().map(|c| (c.para as i64, c.title.clone())).collect();
    out.sort_by_key(|(p, _)| *p);
    if out.is_empty() {
        out.push((0, String::new()));
    }
    out
}

fn chapter_of(chapters: &Chapters, para: i64) -> String {
    let mut title = String::new();
    for (p, t) in chapters {
        if *p <= para {
            title = t.clone();
        } else {
            break;
        }
    }
    title
}

// ---------------------------------------------------------------- items

fn item(row: &Note, chapters: Option<&Chapters>, meta: Option<&Value>) -> Value {
    let mut out = json!({
        "id": row.id,
        "doc": row.doc,
        "para": row.para,
        "start": row.start,
        "end": row.end,
        "text": row.text,
        "note": row.note,
        "color": row.color,
        "created": row.created,
        "updated": row.updated,
    });
    if let Some(ch) = chapters {
        out["chapter"] = json!(chapter_of(ch, row.para));
    }
    if let Some(m) = meta {
        out["doc_title"] = json!(m.get("title").and_then(|v| v.as_str()).unwrap_or(""));
        out["doc_author"] = json!(m.get("author").and_then(|v| v.as_str()).unwrap_or(""));
    }
    out
}

// ---------------------------------------------------------------- helpers

fn scalar(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Bool(b) => if *b { "True".into() } else { "False".into() },
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// Python's `str(value or "")` for the values a JSON client actually sends.
fn truthy_text(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) | Some(Value::Bool(false)) => String::new(),
        Some(Value::Number(n)) if n.as_f64() == Some(0.0) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => scalar(other),
    }
}

/// Python's `int(...)`: integers, integral or fractional numbers (truncated), numeric strings
/// and booleans convert; everything else is an error.
fn as_int(v: Option<&Value>) -> Option<i64> {
    match v? {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f.trunc() as i64)),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        Value::Bool(b) => Some(if *b { 1 } else { 0 }),
        _ => None,
    }
}

fn slice_chars(s: &str, start: usize, end: usize) -> String {
    s.chars().skip(start).take(end.saturating_sub(start)).collect()
}

fn color_of(v: Option<&Value>) -> Result<String, String> {
    let raw = truthy_text(v);
    let c = if raw.trim().is_empty() { "yellow".to_string() } else { raw.trim().to_lowercase() };
    if COLORS.contains(&c.as_str()) {
        Ok(c)
    } else {
        Err(format!("Unknown color “{c}”. Use one of: {}.", COLORS.join(", ")))
    }
}

fn note_of(v: Option<&Value>) -> Result<String, String> {
    let raw = truthy_text(v).replace("\r\n", "\n");
    let text = raw.trim().to_string();
    if text.chars().count() > MAX_NOTE {
        return Err(format!("A note can be at most {MAX_NOTE} characters."));
    }
    Ok(text)
}

/// `re.sub(r"[^a-z0-9]+", "-", text.lower()).strip("-")[:60]`, or the fallback.
fn slug(text: &str, fallback: &str) -> String {
    let lower = text.to_lowercase();
    let mut out = String::new();
    let mut dash = false;
    for c in lower.chars() {
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            out.push(c);
            dash = false;
        } else if !dash {
            out.push('-');
            dash = true;
        }
    }
    let s: String = out.trim_matches('-').chars().take(60).collect();
    if s.is_empty() {
        fallback.to_string()
    } else {
        s
    }
}

/// `datetime.fromtimestamp(ts).strftime("%d %b %Y")`, in UTC (the app has no timezone crate).
fn day(ts: f64) -> String {
    const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    let secs = if ts.is_finite() { ts as i64 } else { 0 };
    let (y, m, d) = civil_from_days(secs.div_euclid(86_400));
    format!("{d:02} {} {y}", MONTHS[(m - 1) as usize])
}

/// Days since 1970-01-01 to a civil date (Howard Hinnant's algorithm).
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn meta_of(kit: &Kit, doc_id: &str) -> Result<(Value, crate::segment::Body), Reply> {
    kit.doc(doc_id).ok_or_else(|| Reply::err(404, "That document is not in the library."))
}

fn library(kit: &Kit) -> Result<BTreeMap<String, Value>, Reply> {
    let docs = kit.store().list_docs().map_err(|_| Reply::err(500, "The notes could not be read. Try again."))?;
    Ok(docs
        .into_iter()
        .filter_map(|d| {
            let id = d.get("id").and_then(|i| i.as_str()).map(str::to_string);
            id.map(|id| (id, d))
        })
        .collect())
}

fn write_export(kit: &Kit, filename: &str, text: &str) -> Reply {
    let dir = kit.feature_dir("notes");
    if std::fs::write(dir.join(filename), text.as_bytes()).is_err() {
        return Reply::err(500, "The export could not be written. Try again.");
    }
    Reply::ok(json!({ "url": kit.file_url("notes", filename), "filename": filename }))
}

// ---------------------------------------------------------------- routes

fn list_all(kit: &Kit, q: &str) -> Reply {
    let by_id = match library(kit) {
        Ok(m) => m,
        Err(reply) => return reply,
    };
    let needle = q.trim().to_lowercase();
    let rows = match query_rows(kit, None) {
        Ok(r) => r,
        Err(_) => return Reply::err(500, "The notes could not be read. Try again."),
    };
    let mut chapters: HashMap<String, Chapters> = HashMap::new();
    let mut items: Vec<Value> = Vec::new();
    let mut docs: BTreeSet<String> = BTreeSet::new();
    for row in rows {
        let Some(meta) = by_id.get(&row.doc) else { continue }; // the document left the library
        if !needle.is_empty() {
            let title = meta.get("title").and_then(|v| v.as_str()).unwrap_or("");
            let author = meta.get("author").and_then(|v| v.as_str()).unwrap_or("");
            if !contains(title, &needle)
                && !contains(author, &needle)
                && !contains(&row.text, &needle)
                && !contains(&row.note, &needle)
            {
                continue;
            }
        }
        if !chapters.contains_key(&row.doc) {
            match kit.doc(&row.doc) {
                Some((_, body)) => {
                    chapters.insert(row.doc.clone(), chapter_titles(&body));
                }
                None => continue,
            }
        }
        docs.insert(row.doc.clone());
        items.push(item(&row, chapters.get(&row.doc), Some(meta)));
    }
    Reply::ok(json!({
        "items": items,
        "count": items.len(),
        "docs": docs.len(),
        "colors": COLORS,
    }))
}

fn list_doc(kit: &Kit, doc_id: &str, q: &str) -> Reply {
    let (meta, body) = match meta_of(kit, doc_id) {
        Ok(x) => x,
        Err(reply) => return reply,
    };
    let rows = match query(kit, Some(doc_id), q) {
        Ok(r) => r,
        Err(_) => return Reply::err(500, "The notes could not be read. Try again."),
    };
    let chapters = chapter_titles(&body);
    let items: Vec<Value> = rows.iter().map(|r| item(r, Some(&chapters), Some(&meta))).collect();
    Reply::ok(json!({
        "doc": doc_id,
        "title": meta.get("title").and_then(|v| v.as_str()).unwrap_or(""),
        "items": items,
        "count": items.len(),
        "colors": COLORS,
    }))
}

fn markdown_doc(meta: &Value, chapters: &Chapters, rows: &[Note]) -> String {
    let title = meta.get("title").and_then(|v| v.as_str()).unwrap_or("");
    let author = meta.get("author").and_then(|v| v.as_str()).unwrap_or("");
    let mut lines: Vec<String> = vec![format!("# Highlights — {title}"), String::new()];
    if !author.is_empty() {
        lines.push(format!("by {author}"));
    }
    lines.push(format!(
        "{} highlight{} · exported from Lorelei · {}",
        rows.len(),
        if rows.len() == 1 { "" } else { "s" },
        day(crate::store::now())
    ));
    lines.push(String::new());
    let mut current: Option<String> = None;
    for row in rows {
        let t = chapter_of(chapters, row.para);
        if !t.is_empty() && current.as_deref() != Some(t.as_str()) {
            lines.push(String::new());
            lines.push(format!("## {t}"));
            lines.push(String::new());
            current = Some(t);
        } else if current.is_none() {
            lines.push(String::new());
            current = Some(String::new());
        }
        for line in row.text.split('\n') {
            lines.push(format!("> {line}").trim_end().to_string());
        }
        if !row.note.is_empty() {
            lines.push(String::new());
            lines.push(row.note.clone());
        }
        lines.push(String::new());
        lines.push(format!("*{} · {}*", row.color, day(row.created)));
        lines.push(String::new());
    }
    format!("{}\n", lines.join("\n").trim_end())
}

fn export_doc(kit: &Kit, doc_id: &str) -> Reply {
    let (meta, body) = match meta_of(kit, doc_id) {
        Ok(x) => x,
        Err(reply) => return reply,
    };
    let rows = match query(kit, Some(doc_id), "") {
        Ok(r) => r,
        Err(_) => return Reply::err(500, "The notes could not be read. Try again."),
    };
    let title = meta.get("title").and_then(|v| v.as_str()).unwrap_or("");
    if rows.is_empty() {
        return Reply::err(404, format!("“{title}” has no highlights yet."));
    }
    let text = markdown_doc(&meta, &chapter_titles(&body), &rows);
    let filename = format!("{}-highlights.md", slug(title, "highlights"));
    write_export(kit, &filename, &text)
}

fn export_all(kit: &Kit, q: &str) -> Reply {
    let by_id = match library(kit) {
        Ok(m) => m,
        Err(reply) => return reply,
    };
    let rows = match query(kit, None, q) {
        Ok(r) => r,
        Err(_) => return Reply::err(500, "The notes could not be read. Try again."),
    };
    let mut groups: BTreeMap<String, Vec<Note>> = BTreeMap::new();
    for row in rows {
        if by_id.contains_key(&row.doc) {
            groups.entry(row.doc.clone()).or_default().push(row);
        }
    }
    if groups.is_empty() {
        return Reply::err(404, "There are no highlights to export yet.");
    }
    let mut parts: Vec<String> = vec![
        "# Lorelei notebook".to_string(),
        String::new(),
        format!("Exported {}", day(crate::store::now())),
        String::new(),
    ];
    for (doc_id, rows) in &groups {
        let meta = &by_id[doc_id];
        let title = meta.get("title").and_then(|v| v.as_str()).unwrap_or("");
        let author = meta.get("author").and_then(|v| v.as_str()).unwrap_or("");
        parts.push(String::new());
        parts.push("---".to_string());
        parts.push(String::new());
        parts.push(format!("# {title}"));
        parts.push(String::new());
        if !author.is_empty() {
            parts.push(format!("by {author}"));
            parts.push(String::new());
        }
        let Some((_, body)) = kit.doc(doc_id) else { continue };
        let chapters = chapter_titles(&body);
        let mut current: Option<String> = None;
        for row in rows {
            let t = chapter_of(&chapters, row.para);
            if !t.is_empty() && current.as_deref() != Some(t.as_str()) {
                parts.push(String::new());
                parts.push(format!("## {t}"));
                parts.push(String::new());
                current = Some(t);
            }
            for line in row.text.split('\n') {
                parts.push(format!("> {line}").trim_end().to_string());
            }
            if !row.note.is_empty() {
                parts.push(String::new());
                parts.push(row.note.clone());
            }
            parts.push(String::new());
            parts.push(format!("*{} · {}*", row.color, day(row.created)));
            parts.push(String::new());
        }
    }
    let text = format!("{}\n", parts.join("\n").trim_end());
    write_export(kit, "lorelei-notebook.md", &text)
}

fn create(kit: &Kit, body: &Value) -> Reply {
    let Some(payload) = body.as_object() else {
        return Reply::err(422, "Send a JSON object of highlight details.");
    };
    let doc = truthy_text(payload.get("doc"));
    let (meta, body) = match meta_of(kit, &doc) {
        Ok(x) => x,
        Err(reply) => return reply,
    };
    let Some(para) = as_int(payload.get("para")) else {
        return Reply::err(400, "A highlight needs a paragraph number.");
    };
    let paras = &body.paras;
    if para < 0 || para as usize >= paras.len() {
        return Reply::err(400, "That paragraph is not in this document.");
    }
    let p = &paras[para as usize];
    if p.skip {
        return Reply::err(400, "That paragraph is not read aloud, so it cannot be highlighted.");
    }
    let full = &p.text;
    let len = full.chars().count() as i64;
    let (Some(start), Some(end)) = (as_int(payload.get("start")), as_int(payload.get("end"))) else {
        return Reply::err(400, "A highlight needs a start and an end offset.");
    };
    if start < 0 || end > len || start >= end {
        return Reply::err(400, format!("The highlight must sit inside the paragraph (0 to {len} characters)."));
    }
    let text = slice_chars(full, start as usize, end as usize);
    if text.trim().is_empty() {
        return Reply::err(400, "That selection has no text to keep.");
    }
    let color = match color_of(payload.get("color")) {
        Ok(c) => c,
        Err(m) => return Reply::err(400, m),
    };
    let note = match note_of(payload.get("note")) {
        Ok(t) => t,
        Err(m) => return Reply::err(400, m),
    };
    let now = crate::store::now();
    let existing = match row_by_range(kit, &doc, para, start, end) {
        Ok(r) => r,
        Err(_) => return Reply::err(500, "The notes could not be saved. Try again."),
    };
    let (row, created) = if let Some(old) = existing {
        // the same range again: re-color it, or hand back the existing highlight
        let color = if payload.contains_key("color") { color } else { old.color.clone() };
        let note = if note.is_empty() { old.note.clone() } else { note };
        if kit
            .with_db(|c| {
                c.execute(
                    "update notes_items set color = ?1, note = ?2, updated = ?3 where id = ?4",
                    params![color, note, now, old.id],
                )
                .map(|_| ())
            })
            .is_err()
        {
            return Reply::err(500, "The notes could not be saved. Try again.");
        }
        let Some(row) = (match row_by_id(kit, &old.id) {
            Ok(r) => r,
            Err(_) => None,
        }) else {
            return Reply::err(500, "The notes could not be saved. Try again.");
        };
        (row, false)
    } else {
        let mut bytes = [0u8; 8];
        crate::store::getrandom(&mut bytes);
        let id = format!("n{}", hex::encode(bytes));
        let kept: String = text.chars().take(MAX_TEXT).collect();
        if kit
            .with_db(|c| {
                c.execute(
                    "insert into notes_items (id, doc, para, \"start\", \"end\", text, note, color, created, updated) \
                     values (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                    params![id, doc, para, start, end, kept, note, color, now, now],
                )
                .map(|_| ())
            })
            .is_err()
        {
            return Reply::err(500, "The notes could not be saved. Try again.");
        }
        let Some(row) = (match row_by_id(kit, &id) {
            Ok(r) => r,
            Err(_) => None,
        }) else {
            return Reply::err(500, "The notes could not be saved. Try again.");
        };
        (row, true)
    };
    let chapters = chapter_titles(&body);
    let count = query_rows(kit, Some(&doc)).map(|r| r.len()).unwrap_or(0);
    Reply::ok(json!({
        "ok": true,
        "created": created,
        "item": item(&row, Some(&chapters), Some(&meta)),
        "count": count,
    }))
}

fn update(kit: &Kit, nid: &str, body: &Value) -> Reply {
    let Some(payload) = body.as_object() else {
        return Reply::err(422, "Send a JSON object of highlight details.");
    };
    let Some(row) = (match row_by_id(kit, nid) {
        Ok(r) => r,
        Err(_) => return Reply::err(500, "The notes could not be read. Try again."),
    }) else {
        return Reply::err(404, "That highlight is gone.");
    };
    let note = if payload.contains_key("note") {
        match note_of(payload.get("note")) {
            Ok(t) => t,
            Err(m) => return Reply::err(400, m),
        }
    } else {
        row.note.clone()
    };
    let color = if payload.contains_key("color") {
        match color_of(payload.get("color")) {
            Ok(c) => c,
            Err(m) => return Reply::err(400, m),
        }
    } else {
        row.color.clone()
    };
    if kit
        .with_db(|c| {
            c.execute(
                "update notes_items set note = ?1, color = ?2, updated = ?3 where id = ?4",
                params![note, color, crate::store::now(), nid],
            )
            .map(|_| ())
        })
        .is_err()
    {
        return Reply::err(500, "The notes could not be saved. Try again.");
    }
    let Some(row) = (match row_by_id(kit, nid) {
        Ok(r) => r,
        Err(_) => None,
    }) else {
        return Reply::err(404, "That highlight is gone.");
    };
    let (chapters, meta) = match kit.doc(&row.doc) {
        Some((meta, body)) => (chapter_titles(&body), Some(meta)),
        None => (vec![(0, String::new())], None),
    };
    Reply::ok(json!({ "ok": true, "item": item(&row, Some(&chapters), meta.as_ref()) }))
}

fn delete(kit: &Kit, nid: &str) -> Reply {
    let Some(row) = (match row_by_id(kit, nid) {
        Ok(r) => r,
        Err(_) => return Reply::err(500, "The notes could not be read. Try again."),
    }) else {
        return Reply::err(404, "That highlight is gone.");
    };
    if kit
        .with_db(|c| c.execute("delete from notes_items where id = ?1", [nid]).map(|_| ()))
        .is_err()
    {
        return Reply::err(500, "The notes could not be saved. Try again.");
    }
    let count = query_rows(kit, Some(&row.doc)).map(|r| r.len()).unwrap_or(0);
    Reply::ok(json!({ "ok": true, "deleted": nid, "doc": row.doc, "count": count }))
}

#[cfg(test)]
mod tests {
    use crate::commands::AppState;
    use crate::plugins::{
        self,
        kit::{Kit, Request},
    };
    use serde_json::{json, Value};
    use std::collections::{HashMap, HashSet};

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

    pub(crate) async fn call_q(kit: &Kit, method: &str, path: &str, query: &str, body: Value) -> (u16, Value) {
        let parts: Vec<&str> = path.trim_matches('/').split('/').collect();
        let q: HashMap<String, String> = url::form_urlencoded::parse(query.as_bytes()).into_owned().collect();
        let req = Request { method, parts: parts[1..].to_vec(), query: &q, body: &body, files: vec![] };
        let reply = plugins::route(kit, parts[0], req).await.expect("plugin exists");
        (reply.status, reply.json)
    }

    const BODY: &str = "The Time Traveller was expounding a recondite matter to us. His grey eyes shone and twinkled. \
The fire burnt brightly, and the soft radiance of the incandescent lights caught the bubbles in his glass.\n\n\
You must follow me carefully. I shall have to controvert one or two ideas that are almost universally accepted.\n\n\
The geometry of four dimensions had interested him deeply.";

    fn add_doc(kit: &Kit, text: &str, title: &str) -> String {
        let doc = crate::import::from_text(text, title, "paste").unwrap();
        let row = kit.save_new_doc(&doc, None).unwrap();
        row["id"].as_str().unwrap().to_string()
    }

    fn para_text(kit: &Kit, id: &str, i: usize) -> String {
        kit.doc(id).unwrap().1.paras[i].text.clone()
    }

    fn first_para(kit: &Kit, id: &str) -> (usize, String) {
        let body = kit.doc(id).unwrap().1;
        for (i, p) in body.paras.iter().enumerate() {
            if p.kind == "p" && !p.skip {
                return (i, p.text.clone());
            }
        }
        panic!("no readable paragraph");
    }

    #[tokio::test]
    async fn create_list_update_delete_through_the_router() {
        let (_dir, kit) = kit();
        let id = add_doc(&kit, BODY, "The Time Machine");
        let (p, text) = first_para(&kit, &id);
        let start = 4;
        let end = 4 + "Time Traveller".len();
        let (status, made) = call(
            &kit,
            "POST",
            "notes",
            json!({"doc": id, "para": p, "start": start, "end": end, "color": "green", "note": "  the man himself  "}),
        )
        .await;
        assert_eq!(status, 200, "{made}");
        assert_eq!(made["created"], true);
        let item = &made["item"];
        assert_eq!(item["text"], text[start..end]);
        assert_eq!(item["text"], "Time Traveller");
        assert_eq!(item["note"], "the man himself");
        assert_eq!(item["color"], "green");
        assert_eq!(item["chapter"], "The Time Machine");
        assert_eq!(made["count"], 1);
        let nid = item["id"].as_str().unwrap().to_string();

        let (status, one) = call(&kit, "GET", &format!("notes/{id}"), json!(null)).await;
        assert_eq!(status, 200);
        assert_eq!(one["count"], 1);
        assert_eq!(one["items"][0]["id"], nid.as_str());
        assert_eq!(one["title"], "The Time Machine");

        let (status, all) = call(&kit, "GET", "notes", json!(null)).await;
        assert_eq!(status, 200);
        assert_eq!(all["count"], 1);
        assert_eq!(all["docs"], 1);
        assert_eq!(all["items"][0]["doc_title"], "The Time Machine");

        let (status, up) = call(&kit, "PATCH", &format!("notes/{nid}"), json!({"note": "changed", "color": "pink"})).await;
        assert_eq!(status, 200, "{up}");
        assert_eq!(up["item"]["note"], "changed");
        assert_eq!(up["item"]["color"], "pink");
        assert_eq!(up["item"]["text"], "Time Traveller"); // the quote never moves

        let (status, gone) = call(&kit, "DELETE", &format!("notes/{nid}"), json!(null)).await;
        assert_eq!(status, 200);
        assert_eq!(gone["count"], 0);
        assert_eq!(call(&kit, "GET", "notes", json!(null)).await.1["count"], 0);
        assert_eq!(call(&kit, "DELETE", &format!("notes/{nid}"), json!(null)).await.0, 404);
        assert_eq!(call(&kit, "PATCH", &format!("notes/{nid}"), json!({"note": "x"})).await.0, 404);
    }

    #[tokio::test]
    async fn text_comes_from_the_document_not_the_client() {
        let (_dir, kit) = kit();
        let id = add_doc(&kit, BODY, "The Time Machine");
        let (p, text) = first_para(&kit, &id);
        let (status, out) =
            call(&kit, "POST", "notes", json!({"doc": id, "para": p, "start": 0, "end": 3, "text": "LIES", "note": ""})).await;
        assert_eq!(status, 200);
        assert_eq!(out["item"]["text"], &text[0..3]);
    }

    #[tokio::test]
    async fn same_range_twice_is_one_highlight() {
        let (_dir, kit) = kit();
        let id = add_doc(&kit, BODY, "The Time Machine");
        let (p, _) = first_para(&kit, &id);
        let (_, a) = call(&kit, "POST", "notes", json!({"doc": id, "para": p, "start": 0, "end": 10, "color": "yellow"})).await;
        let (_, b) = call(&kit, "POST", "notes", json!({"doc": id, "para": p, "start": 0, "end": 10, "color": "blue"})).await;
        assert_eq!(a["item"]["id"], b["item"]["id"]);
        assert_eq!(b["created"], false);
        assert_eq!(b["item"]["color"], "blue");
        assert_eq!(b["count"], 1);
    }

    #[tokio::test]
    async fn highlight_a_whole_paragraph() {
        let (_dir, kit) = kit();
        let id = add_doc(&kit, BODY, "The Time Machine");
        let (p, text) = first_para(&kit, &id);
        let (status, out) = call(&kit, "POST", "notes", json!({"doc": id, "para": p, "start": 0, "end": text.chars().count()})).await;
        assert_eq!(status, 200);
        assert_eq!(out["item"]["text"], text);
    }

    #[tokio::test]
    async fn offsets_outside_the_paragraph_are_rejected() {
        let (_dir, kit) = kit();
        let id = add_doc(&kit, BODY, "The Time Machine");
        let (p, text) = first_para(&kit, &id);
        let n = text.chars().count();
        let bad = vec![
            json!({"doc": id, "para": p, "start": -1, "end": 5}),
            json!({"doc": id, "para": p, "start": 0, "end": n + 1}),
            json!({"doc": id, "para": p, "start": 20, "end": 20}),
            json!({"doc": id, "para": p, "start": 30, "end": 10}),
            json!({"doc": id, "para": p, "start": n, "end": n + 5}),
            json!({"doc": id, "para": p, "start": "x", "end": 4}),
            json!({"doc": id, "start": 0, "end": 4}),
            json!({"doc": id, "para": 9999, "start": 0, "end": 4}),
            json!({"doc": "nope", "para": 0, "start": 0, "end": 4}),
            json!({"doc": id, "para": p, "start": 0, "end": 4, "color": "chartreuse"}),
        ];
        for payload in bad {
            let (status, out) = call(&kit, "POST", "notes", payload.clone()).await;
            assert!(status == 400 || status == 404, "{payload} -> {status} {out}");
            assert_ne!(status, 500, "{payload} -> {out}");
        }
        assert_eq!(call(&kit, "GET", "notes", json!(null)).await.1["count"], 0);
    }

    #[tokio::test]
    async fn whitespace_only_selection_is_rejected() {
        let (_dir, kit) = kit();
        let id = add_doc(&kit, BODY, "The Time Machine");
        let (p, text) = first_para(&kit, &id);
        let at = text.find(' ').unwrap();
        let (status, _) = call(&kit, "POST", "notes", json!({"doc": id, "para": p, "start": at, "end": at + 1})).await;
        assert_eq!(status, 400);
    }

    #[tokio::test]
    async fn unknown_color_and_overlong_note_are_rejected() {
        let (_dir, kit) = kit();
        let id = add_doc(&kit, BODY, "The Time Machine");
        let (p, _) = first_para(&kit, &id);
        let (status, _) = call(&kit, "POST", "notes", json!({"doc": id, "para": p, "start": 0, "end": 4, "color": "neon"})).await;
        assert_eq!(status, 400);
        let (_, made) = call(&kit, "POST", "notes", json!({"doc": id, "para": p, "start": 0, "end": 4})).await;
        let nid = made["item"]["id"].as_str().unwrap().to_string();
        let long = "x".repeat(4001);
        assert_eq!(call(&kit, "PATCH", &format!("notes/{nid}"), json!({"note": long})).await.0, 400);
        assert_eq!(call(&kit, "PATCH", &format!("notes/{nid}"), json!({"color": "neon"})).await.0, 400);
    }

    #[tokio::test]
    async fn list_all_searches_text_note_and_document() {
        let (_dir, kit) = kit();
        let id = add_doc(&kit, BODY, "The Time Machine");
        let (p, _) = first_para(&kit, &id);
        call(&kit, "POST", "notes", json!({"doc": id, "para": p, "start": 4, "end": 18, "note": "grey eyes"})).await;
        assert_eq!(call_q(&kit, "GET", "notes", "q=traveller", json!(null)).await.1["count"], 1);
        assert_eq!(call_q(&kit, "GET", "notes", "q=grey", json!(null)).await.1["count"], 1);
        assert_eq!(call_q(&kit, "GET", "notes", "q=time%20machine", json!(null)).await.1["count"], 1);
        assert_eq!(call_q(&kit, "GET", "notes", "q=zebra", json!(null)).await.1["count"], 0);
    }

    #[tokio::test]
    async fn markdown_export_of_one_document_writes_a_file_and_returns_its_url() {
        let (_dir, kit) = kit();
        let id = add_doc(&kit, BODY, "The Time Machine");
        let (p, text) = first_para(&kit, &id);
        call(&kit, "POST", "notes", json!({"doc": id, "para": p, "start": 4, "end": 18, "color": "green", "note": "Keep this one"})).await;
        let (status, out) = call(&kit, "GET", &format!("notes/{id}/export.md"), json!(null)).await;
        assert_eq!(status, 200, "{out}");
        let filename = out["filename"].as_str().unwrap();
        assert_eq!(filename, "the-time-machine-highlights.md");
        assert_eq!(out["url"], format!("/files/notes/{filename}"));
        let md = std::fs::read_to_string(kit.feature_dir("notes").join(filename)).unwrap();
        assert!(md.starts_with("# Highlights — The Time Machine"), "{md}");
        assert!(md.contains("## The Time Machine"));
        assert!(md.contains(&format!("> {}", &text[4..18])));
        assert!(md.contains("Keep this one"));
        assert!(md.contains("*green ·"));
        assert!(md.contains("1 highlight"));
    }

    #[tokio::test]
    async fn markdown_export_groups_chapters_and_escapes_blockquotes() {
        let (_dir, kit) = kit();
        let id = add_doc(&kit, BODY, "The Time Machine");
        let body = kit.doc(&id).unwrap().1;
        let readable: Vec<(usize, String)> = body
            .paras
            .iter()
            .enumerate()
            .filter(|(_, p)| p.kind == "p" && !p.skip)
            .map(|(i, p)| (i, p.text.clone()))
            .collect();
        assert!(readable.len() >= 2);
        for (i, text) in readable.iter().take(2) {
            call(&kit, "POST", "notes", json!({"doc": id, "para": i, "start": 0, "end": text.chars().count().min(12)})).await;
        }
        let (_, out) = call(&kit, "GET", &format!("notes/{id}/export.md"), json!(null)).await;
        let filename = out["filename"].as_str().unwrap();
        let md = std::fs::read_to_string(kit.feature_dir("notes").join(filename)).unwrap();
        assert_eq!(md.matches("> ").count(), 2, "{md}");
        assert!(md.contains("2 highlights"));
    }

    #[tokio::test]
    async fn export_without_highlights_is_a_clear_404() {
        let (_dir, kit) = kit();
        let id = add_doc(&kit, BODY, "The Time Machine");
        let (status, out) = call(&kit, "GET", &format!("notes/{id}/export.md"), json!(null)).await;
        assert_eq!(status, 404);
        assert!(out["detail"].as_str().unwrap().to_lowercase().contains("no highlights"));
        assert_eq!(call(&kit, "GET", "notes/export.md", json!(null)).await.0, 404);
        assert_eq!(call(&kit, "GET", "notes/nope", json!(null)).await.0, 404);
    }

    #[tokio::test]
    async fn export_whole_notebook() {
        let (_dir, kit) = kit();
        let a = add_doc(&kit, BODY, "First Book");
        let b = add_doc(&kit, "A single short paragraph with a phrase worth keeping.", "Second Book");
        let (pa, _) = first_para(&kit, &a);
        let (pb, _) = first_para(&kit, &b);
        call(&kit, "POST", "notes", json!({"doc": a, "para": pa, "start": 0, "end": 10, "note": "alpha"})).await;
        call(&kit, "POST", "notes", json!({"doc": b, "para": pb, "start": 0, "end": 10, "note": "beta"})).await;
        let (status, out) = call(&kit, "GET", "notes/export.md", json!(null)).await;
        assert_eq!(status, 200);
        assert_eq!(out["filename"], "lorelei-notebook.md");
        let md = std::fs::read_to_string(kit.feature_dir("notes").join("lorelei-notebook.md")).unwrap();
        assert!(md.starts_with("# Lorelei notebook"), "{md}");
        for needle in ["First Book", "Second Book", "alpha", "beta"] {
            assert!(md.contains(needle), "{needle} missing from {md}");
        }
    }

    #[tokio::test]
    async fn every_notes_route_and_the_registry_are_reachable() {
        let (_dir, kit) = kit();
        let id = add_doc(&kit, BODY, "The Time Machine");
        let (p, _) = first_para(&kit, &id);
        let (_, made) = call(&kit, "POST", "notes", json!({"doc": id, "para": p, "start": 0, "end": 4})).await;
        let nid = made["item"]["id"].as_str().unwrap().to_string();
        for (method, path) in [
            ("GET", "notes".to_string()),
            ("GET", format!("notes/{id}")),
            ("GET", format!("notes/{id}/export.md")),
            ("GET", "notes/export.md".to_string()),
            ("PATCH", format!("notes/{nid}")),
            ("DELETE", format!("notes/{nid}")),
        ] {
            let (status, out) = call(&kit, method, &path, json!({})).await;
            assert!(status < 500, "{method} {path} -> {status} {out}");
        }
        // unknown method and unknown path answer 404, never a panic
        assert_eq!(call(&kit, "PUT", "notes", json!({})).await.0, 404);
        assert_eq!(call(&kit, "GET", "notes/a/b/c", json!(null)).await.0, 404);

        let feats = plugins::features();
        let me = feats["features"].as_array().unwrap().iter().find(|f| f["name"] == "notes").unwrap();
        assert_eq!(me["ok"], true);
        assert_eq!(me["css"], true);
        assert!(feats["web"].as_array().unwrap().iter().any(|w| w["name"] == "notes"));
    }

    /// The server owns the offsets: any random range is either stored exactly as the paragraph
    /// text says, or refused with a 400. Nothing is ever half-saved.
    #[test]
    fn offsets_are_validated_against_the_paragraph_text() {
        use proptest::prelude::*;
        use proptest::test_runner::{Config, TestRunner};

        let (_dir, kit) = kit();
        let id = add_doc(&kit, BODY, "The Time Machine");
        let (p, full) = first_para(&kit, &id);
        let len = full.chars().count();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let accepted: std::cell::RefCell<HashSet<(usize, usize)>> = std::cell::RefCell::new(HashSet::new());
        let mut runner = TestRunner::new(Config { cases: 80, ..Config::default() });
        runner
            .run(&(0usize..=(len + 20), 0usize..=(len + 20)), |(start, end)| {
                let (status, out) = rt.block_on(call(
                    &kit,
                    "POST",
                    "notes",
                    json!({"doc": id, "para": p, "start": start, "end": end}),
                ));
                let want: String = full.chars().skip(start).take(end.saturating_sub(start)).collect();
                let inside = start < end && end <= len && !want.trim().is_empty();
                if inside {
                    prop_assert_eq!(status, 200, "{}-{} -> {}", start, end, out);
                    prop_assert_eq!(out["item"]["text"].as_str().unwrap_or(""), want.as_str());
                    accepted.borrow_mut().insert((start, end));
                    prop_assert_eq!(&out["count"], &json!(accepted.borrow().len()));
                } else {
                    prop_assert_eq!(status, 400, "{}-{} -> {}", start, end, out);
                }
                Ok(())
            })
            .unwrap();
    }
}
