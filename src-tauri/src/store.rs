//! SQLite library: documents, audio cache, progress, bookmarks, settings, lexicon.
//!
//! Port of `ref-python/store.py`: same `SCHEMA`, same on-disk layout under one data dir
//! (`lorelei.db`, `docs/<id>.json`, `audio/`, `covers/`, `exports/`), same audio key.

use crate::segment::Body;
use anyhow::{Context, Result};
use rusqlite::{params, Connection, OptionalExtension, Row};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

pub const SCHEMA: &str = r#"
create table if not exists docs (
  id text primary key, title text not null, author text default '', kind text not null,
  source text default '', cover text default '', created real not null, opened real,
  voice text default '', chars integer default 0, minutes real default 0,
  seg_count integer default 0, extra text default '{}'
);
create table if not exists progress (
  doc text primary key references docs(id) on delete cascade,
  seg integer not null default 0, t real not null default 0, updated real not null
);
create table if not exists bookmarks (
  id integer primary key autoincrement, doc text references docs(id) on delete cascade,
  seg integer not null, para integer not null, note text default '', created real not null
);
create table if not exists audio (
  key text primary key, file text not null, words text not null, duration real not null,
  model text not null, voice text not null, chars integer not null, created real not null
);
create table if not exists settings (k text primary key, v text not null);
create table if not exists lexicon (word text primary key, say text not null);
create table if not exists jobs (
  id text primary key, doc text, kind text not null, status text not null, detail text default '',
  progress real default 0, result text default '', created real not null, updated real not null
);
"#;

/// Fish "Sarah", the narrator a fresh library starts with.
pub const DEFAULT_VOICE: &str = "933563129e564b19a115bedd57b7406a";
pub const PRESET_KEY: &str = "voicelab:presets";

pub fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

fn round4(x: f64) -> f64 {
    (x * 10_000.0).round() / 10_000.0
}
fn round2(x: f64) -> f64 {
    (x * 100.0).round() / 100.0
}
fn round1(x: f64) -> f64 {
    (x * 10.0).round() / 10.0
}

/// Everything the caller knows about a document before its body is written.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DocMeta {
    pub title: String,
    #[serde(default)]
    pub author: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub cover: String,
    #[serde(default)]
    pub created: Option<f64>,
    #[serde(default)]
    pub voice: String,
    #[serde(default)]
    pub extra: Value,
}

/// An audio cache row plus its word timings.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CachedAudio {
    pub key: String,
    pub file: String,
    pub words: Vec<crate::align::Word>,
    pub duration: f64,
    pub model: String,
    pub voice: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Bookmark {
    pub id: i64,
    pub seg: i64,
    pub para: i64,
    pub note: String,
    pub created: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobRow {
    pub id: String,
    pub doc: Option<String>,
    pub kind: String,
    pub status: String,
    pub detail: String,
    pub progress: f64,
    pub result: String,
    pub created: f64,
    pub updated: f64,
}

/// Fields `update_doc` may change.
#[derive(Debug, Clone, Default)]
pub struct DocUpdate {
    pub title: Option<String>,
    pub author: Option<String>,
    pub voice: Option<String>,
    pub opened: Option<f64>,
}

pub struct Store {
    dir: PathBuf,
    conn: Mutex<Connection>,
}

impl Store {
    /// Open (or create) the library in `dir`, making `docs/`, `audio/`, `covers/`, `exports/`.
    pub fn open(dir: impl AsRef<Path>) -> Result<Store> {
        let dir = dir.as_ref().to_path_buf();
        for sub in ["", "docs", "audio", "covers", "exports", "downloads"] {
            fs::create_dir_all(dir.join(sub)).with_context(|| format!("create {}", dir.join(sub).display()))?;
        }
        let conn = Connection::open(dir.join("lorelei.db"))?;
        conn.busy_timeout(std::time::Duration::from_millis(15_000))?;
        let _: String = conn.query_row("pragma journal_mode=wal", [], |r| r.get(0))?;
        conn.execute_batch(
            "pragma synchronous=normal;\
             pragma temp_store=memory;\
             pragma cache_size=-16000;\
             pragma foreign_keys=on;",
        )?;
        conn.execute_batch(SCHEMA)?;
        Ok(Store { dir, conn: Mutex::new(conn) })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }
    pub fn db_path(&self) -> PathBuf {
        self.dir.join("lorelei.db")
    }
    pub fn docs_dir(&self) -> PathBuf {
        self.dir.join("docs")
    }
    pub fn audio_dir(&self) -> PathBuf {
        self.dir.join("audio")
    }
    pub fn covers_dir(&self) -> PathBuf {
        self.dir.join("covers")
    }
    pub fn exports_dir(&self) -> PathBuf {
        self.dir.join("exports")
    }
    pub fn downloads_dir(&self) -> PathBuf {
        self.dir.join("downloads")
    }

    /// The connection, for callers that need their own statement (jobs, features).
    pub fn lock(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Run `f` inside `begin immediate` / `commit`.
    pub fn tx<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        let conn = self.lock();
        conn.execute_batch("begin immediate")?;
        match f(&conn) {
            Ok(v) => {
                conn.execute_batch("commit")?;
                Ok(v)
            }
            Err(e) => {
                let _ = conn.execute_batch("rollback");
                Err(e)
            }
        }
    }

    // ------------------------------------------------------------ documents

    pub fn body_path(&self, doc_id: &str) -> PathBuf {
        self.docs_dir().join(format!("{doc_id}.json"))
    }

    pub fn save_doc(&self, doc_id: &str, meta: &DocMeta, body: &Body) -> Result<()> {
        let p = self.body_path(doc_id);
        let tmp = self.docs_dir().join(format!("{doc_id}.tmp"));
        let mut body = body.clone();
        body.doc = None; // runtime-only tag added by load_body
        fs::write(&tmp, serde_json::to_string(&body)?)?;
        fs::rename(&tmp, &p)?;
        let extra = if meta.extra.is_null() { json!({}) } else { meta.extra.clone() };
        self.tx(|c| {
            c.execute(
                "insert or replace into docs (id,title,author,kind,source,cover,created,voice,chars,minutes,seg_count,extra) \
                 values (?,?,?,?,?,?,?,?,?,?,?,?)",
                params![
                    doc_id,
                    meta.title,
                    meta.author,
                    meta.kind,
                    meta.source,
                    meta.cover,
                    meta.created.unwrap_or_else(now),
                    meta.voice,
                    body.chars as i64,
                    body.minutes,
                    body.segments.len() as i64,
                    serde_json::to_string(&extra)?,
                ],
            )?;
            Ok(())
        })
    }

    pub fn load_body(&self, doc_id: &str) -> Result<Option<Body>> {
        let p = self.body_path(doc_id);
        if !p.exists() {
            return Ok(None);
        }
        let raw = fs::read_to_string(&p)?;
        let mut body: Body = serde_json::from_str(&raw)?;
        body.doc = Some(doc_id.to_string()); // lets the engine apply this book's own pronunciations
        Ok(Some(body))
    }

    /// Replace an existing document's body without touching `docs` metadata or firing
    /// `ON DELETE CASCADE` on `progress` and `bookmarks` (unlike `INSERT OR REPLACE`).
    pub fn update_doc_body(&self, doc_id: &str, body: &Body) -> Result<()> {
        let p = self.body_path(doc_id);
        let tmp = self.docs_dir().join(format!("{doc_id}.tmp"));
        let mut clean = body.clone();
        clean.doc = None;
        fs::write(&tmp, serde_json::to_string(&clean)?)?;
        fs::rename(&tmp, &p)?;
        let updated = self.tx(|c| {
            let n = c.execute(
                "update docs set chars = ?, minutes = ?, seg_count = ? where id = ?",
                params![clean.chars as i64, clean.minutes, clean.segments.len() as i64, doc_id],
            )?;
            Ok(n)
        })?;
        if updated == 0 {
            anyhow::bail!("No such document.");
        }
        Ok(())
    }

    fn doc_dict(r: &Row<'_>) -> rusqlite::Result<Value> {
        let seg_count: i64 = r.get::<_, Option<i64>>("seg_count")?.unwrap_or(0);
        let seg: i64 = r.get::<_, Option<i64>>("p_seg")?.unwrap_or(0);
        let progress = if seg_count != 0 { seg as f64 / seg_count as f64 } else { 0.0 };
        let cover: Option<String> = r.get::<_, Option<String>>("cover")?;
        let cover = cover.filter(|c| !c.is_empty()).map(|c| format!("/covers/{c}"));
        let voice: Option<String> = r.get::<_, Option<String>>("voice")?;
        let minutes: f64 = r.get::<_, Option<f64>>("minutes")?.unwrap_or(0.0);
        let extra_raw: Option<String> = r.get::<_, Option<String>>("extra")?;
        let extra: Value = extra_raw
            .filter(|s| !s.is_empty())
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_else(|| json!({}));
        let p = progress.min(1.0);
        Ok(json!({
            "id": r.get::<_, String>("id")?,
            "title": r.get::<_, String>("title")?,
            "author": r.get::<_, Option<String>>("author")?.unwrap_or_default(),
            "kind": r.get::<_, String>("kind")?,
            "source": r.get::<_, Option<String>>("source")?.unwrap_or_default(),
            "cover": cover,
            "created": r.get::<_, Option<f64>>("created")?,
            "opened": r.get::<_, Option<f64>>("opened")?,
            "voice": voice.filter(|v| !v.is_empty()),
            "chars": r.get::<_, Option<i64>>("chars")?.unwrap_or(0),
            "minutes": minutes,
            "segments": seg_count,
            "position": {"seg": seg, "t": r.get::<_, Option<f64>>("p_t")?.unwrap_or(0.0), "updated": r.get::<_, Option<f64>>("p_updated")?},
            "progress": round4(p),
            "minutes_left": round1(minutes * (1.0 - p)),
            "extra": extra,
        }))
    }

    const DOC_SELECT: &'static str = "select d.*, p.seg as p_seg, p.t as p_t, p.updated as p_updated from docs d \
                                      left join progress p on p.doc = d.id";

    pub fn doc_row(&self, doc_id: &str) -> Result<Option<Value>> {
        let conn = self.lock();
        let sql = format!("{} where d.id = ?", Self::DOC_SELECT);
        let mut stmt = conn.prepare(&sql)?;
        let row = stmt.query_row(params![doc_id], Self::doc_dict).optional()?;
        Ok(row)
    }

    pub fn list_docs(&self) -> Result<Vec<Value>> {
        let conn = self.lock();
        let sql = format!("{} order by coalesce(p.updated, d.opened, d.created) desc", Self::DOC_SELECT);
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map([], Self::doc_dict)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn update_doc(&self, doc_id: &str, upd: &DocUpdate) -> Result<()> {
        let mut sets: Vec<&str> = Vec::new();
        let mut vals: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
        if let Some(v) = &upd.title {
            sets.push("title = ?");
            vals.push(Box::new(v.clone()));
        }
        if let Some(v) = &upd.author {
            sets.push("author = ?");
            vals.push(Box::new(v.clone()));
        }
        if let Some(v) = &upd.voice {
            sets.push("voice = ?");
            vals.push(Box::new(v.clone()));
        }
        if let Some(v) = upd.opened {
            sets.push("opened = ?");
            vals.push(Box::new(v));
        }
        if sets.is_empty() {
            return Ok(());
        }
        let sql = format!("update docs set {} where id = ?", sets.join(", "));
        vals.push(Box::new(doc_id.to_string()));
        self.tx(|c| {
            let refs: Vec<&dyn rusqlite::ToSql> = vals.iter().map(|b| b.as_ref()).collect();
            c.execute(&sql, refs.as_slice())?;
            Ok(())
        })
    }

    pub fn delete_doc(&self, doc_id: &str) -> Result<()> {
        let cover: Option<String> = {
            let conn = self.lock();
            conn.query_row("select cover from docs where id = ?", params![doc_id], |r| r.get::<_, Option<String>>(0))
                .optional()?
                .flatten()
        };
        self.tx(|c| {
            c.execute("delete from docs where id = ?", params![doc_id])?;
            Ok(())
        })?;
        let _ = fs::remove_file(self.body_path(doc_id));
        if let Some(cover) = cover.filter(|c| !c.is_empty()) {
            let _ = fs::remove_file(self.covers_dir().join(cover));
        }
        Ok(())
    }

    pub fn set_progress(&self, doc_id: &str, seg: i64, t: f64) -> Result<()> {
        let t_now = now();
        self.tx(|c| {
            c.execute(
                "insert into progress (doc, seg, t, updated) values (?,?,?,?) \
                 on conflict(doc) do update set seg=excluded.seg, t=excluded.t, updated=excluded.updated",
                params![doc_id, seg, t, t_now],
            )?;
            c.execute("update docs set opened = ? where id = ?", params![t_now, doc_id])?;
            Ok(())
        })
    }

    // ------------------------------------------------------------ bookmarks

    pub fn bookmarks(&self, doc_id: &str) -> Result<Vec<Bookmark>> {
        let conn = self.lock();
        let mut stmt = conn.prepare("select id, seg, para, note, created from bookmarks where doc = ? order by seg")?;
        let rows = stmt.query_map(params![doc_id], |r| {
            Ok(Bookmark {
                id: r.get(0)?,
                seg: r.get(1)?,
                para: r.get(2)?,
                note: r.get::<_, Option<String>>(3)?.unwrap_or_default(),
                created: r.get(4)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn add_bookmark(&self, doc_id: &str, seg: i64, para: i64, note: &str) -> Result<i64> {
        let note: String = note.chars().take(500).collect();
        let t = now();
        self.tx(|c| {
            c.execute(
                "insert into bookmarks (doc, seg, para, note, created) values (?,?,?,?,?)",
                params![doc_id, seg, para, note, t],
            )?;
            Ok(c.last_insert_rowid())
        })
    }

    pub fn delete_bookmark(&self, doc_id: &str, bid: i64) -> Result<()> {
        self.tx(|c| {
            c.execute("delete from bookmarks where doc = ? and id = ?", params![doc_id, bid])?;
            Ok(())
        })
    }

    // ------------------------------------------------------------ audio cache

    pub fn get_audio(&self, key: &str) -> Result<Option<CachedAudio>> {
        let row: Option<(String, String, String, f64, String, String)> = {
            let conn = self.lock();
            conn.query_row(
                "select key, file, words, duration, model, voice from audio where key = ?",
                params![key],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
            )
            .optional()?
        };
        let Some((key, file, words, duration, model, voice)) = row else { return Ok(None) };
        if !self.audio_dir().join(&file).exists() {
            self.tx(|c| {
                c.execute("delete from audio where key = ?", params![key])?;
                Ok(())
            })?;
            return Ok(None);
        }
        let words: Vec<crate::align::Word> = serde_json::from_str(&words).unwrap_or_default();
        Ok(Some(CachedAudio { key, file, words, duration, model, voice }))
    }

    pub fn put_audio(
        &self,
        key: &str,
        audio: &[u8],
        words: &[crate::align::Word],
        duration: f64,
        model: &str,
        voice: &str,
        chars: usize,
    ) -> Result<CachedAudio> {
        let name = format!("{key}.mp3");
        let p = self.audio_dir().join(&name);
        let tmp = self.audio_dir().join(format!("{key}.part"));
        fs::write(&tmp, audio)?;
        fs::rename(&tmp, &p)?;
        let words_json = serde_json::to_string(words)?;
        let t = now();
        self.tx(|c| {
            c.execute(
                "insert or replace into audio (key,file,words,duration,model,voice,chars,created) values (?,?,?,?,?,?,?,?)",
                params![key, name, words_json, duration, model, voice, chars as i64, t],
            )?;
            Ok(())
        })?;
        Ok(CachedAudio { key: key.to_string(), file: name, words: words.to_vec(), duration, model: model.to_string(), voice: voice.to_string() })
    }

    /// Batch-check which cache keys exist in SQLite and still have their MP3 file on disk.
    pub fn existing_audio_keys(&self, keys: &[String]) -> Result<std::collections::HashSet<String>> {
        let mut found = std::collections::HashSet::new();
        if keys.is_empty() {
            return Ok(found);
        }
        let mut vanished: Vec<String> = Vec::new();
        let audio_dir = self.audio_dir();
        {
            let conn = self.lock();
            for chunk in keys.chunks(400) {
                let placeholders = vec!["?"; chunk.len()].join(",");
                let sql = format!("select key, file from audio where key in ({placeholders})");
                let mut stmt = conn.prepare(&sql)?;
                let params: Vec<&dyn rusqlite::ToSql> = chunk.iter().map(|k| k as &dyn rusqlite::ToSql).collect();
                let rows = stmt.query_map(params.as_slice(), |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
                for row in rows {
                    let (k, file) = row?;
                    if audio_dir.join(&file).exists() {
                        found.insert(k);
                    } else {
                        vanished.push(k);
                    }
                }
            }
        }
        if !vanished.is_empty() {
            let _ = self.tx(|c| {
                for k in &vanished {
                    c.execute("delete from audio where key = ?", params![k])?;
                }
                Ok(())
            });
        }
        Ok(found)
    }

    pub fn audio_stats(&self) -> Result<Value> {
        let conn = self.lock();
        let (n, chars, secs): (i64, i64, f64) = conn.query_row(
            "select count(*) n, coalesce(sum(chars),0) chars, coalesce(sum(duration),0) secs from audio",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        Ok(json!({"segments": n, "chars": chars, "hours": round2(secs / 3600.0)}))
    }

    // ------------------------------------------------------------ settings / lexicon

    fn defaults(&self) -> serde_json::Map<String, Value> {
        let mut m = serde_json::Map::new();
        m.insert("voice".into(), json!(DEFAULT_VOICE));
        m.insert("speed".into(), json!(1.0));
        m.insert("theme".into(), json!("auto"));
        m.insert("skip_refs".into(), json!(true));
        m.insert("podcast_voices".into(), json!(["933563129e564b19a115bedd57b7406a", "bf322df2096a46f18c579d0baa36f41d"]));
        m
    }

    pub fn settings(&self) -> Result<serde_json::Map<String, Value>> {
        let mut out = self.defaults();
        let conn = self.lock();
        let mut stmt = conn.prepare("select k, v from settings")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        for row in rows {
            let (k, v) = row?;
            if let Ok(val) = serde_json::from_str::<Value>(&v) {
                out.insert(k, val);
            }
        }
        Ok(out)
    }

    pub fn put_settings(&self, values: &serde_json::Map<String, Value>) -> Result<serde_json::Map<String, Value>> {
        let defaults = self.defaults();
        let pairs: Vec<(String, String)> = values
            .iter()
            .filter(|(k, _)| defaults.contains_key(k.as_str()))
            .map(|(k, v)| Ok((k.clone(), serde_json::to_string(v)?)))
            .collect::<Result<Vec<_>>>()?;
        self.tx(|c| {
            for (k, v) in &pairs {
                c.execute("insert or replace into settings (k, v) values (?, ?)", params![k, v])?;
            }
            Ok(())
        })?;
        self.settings()
    }

    pub fn lexicon(&self) -> Result<BTreeMap<String, String>> {
        let conn = self.lock();
        let mut stmt = conn.prepare("select word, say from lexicon order by word")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        let mut out = BTreeMap::new();
        for row in rows {
            let (w, s) = row?;
            out.insert(w, s);
        }
        Ok(out)
    }

    /// The global pronunciations plus this book's own (book entries win). The per-book table
    /// belongs to the pronounce feature; when it is not installed the global map is returned
    /// unchanged.
    pub fn doc_lexicon(&self, doc_id: Option<&str>) -> Result<BTreeMap<String, String>> {
        let mut lex = self.lexicon()?;
        let Some(doc_id) = doc_id else { return Ok(lex) };
        let conn = self.lock();
        let rows = match conn.prepare("select word, say from pronounce_book where doc = ?") {
            Ok(mut stmt) => {
                let mapped = stmt.query_map(params![doc_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)));
                match mapped {
                    Ok(rows) => {
                        let mut out = Vec::new();
                        for row in rows {
                            out.push(row?);
                        }
                        out
                    }
                    Err(_) => return Ok(lex),
                }
            }
            // feature not loaded: no such table
            Err(_) => return Ok(lex),
        };
        for (w, s) in rows {
            lex.insert(w, s);
        }
        Ok(lex)
    }

    /// Per-voice sampling for Fish, under the key the voice lab writes: voice id -> {temperature, top_p}.
    pub fn presets(&self) -> Result<BTreeMap<String, Value>> {
        let raw: Option<String> = {
            let conn = self.lock();
            conn.query_row("select v from settings where k = ?", params![PRESET_KEY], |r| r.get(0)).optional()?
        };
        let Some(raw) = raw else { return Ok(BTreeMap::new()) };
        let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&raw) else { return Ok(BTreeMap::new()) };
        Ok(map.into_iter().filter(|(_, v)| v.is_object() && v.as_object().map(|o| !o.is_empty()).unwrap_or(false)).collect())
    }

    /// Set (or clear) one voice's delivery; values are clamped to what Fish accepts.
    pub fn put_presets(&self, voice: &str, preset: Option<&Value>) -> Result<BTreeMap<String, Value>> {
        let mut clean = self.presets()?;
        let key: String = voice.chars().take(64).collect();
        let mut out = serde_json::Map::new();
        if let Some(Value::Object(p)) = preset {
            if let Some(t) = p.get("temperature").and_then(|v| v.as_f64()) {
                out.insert("temperature".into(), json!(round2(t.clamp(0.0, 2.0))));
            }
            if let Some(tp) = p.get("top_p").and_then(|v| v.as_f64()) {
                out.insert("top_p".into(), json!(round2(tp.clamp(0.05, 1.0))));
            }
        }
        if out.is_empty() {
            clean.remove(&key);
        } else {
            clean.insert(key, Value::Object(out));
        }
        let raw = serde_json::to_string(&clean)?;
        self.tx(|c| {
            c.execute("insert or replace into settings (k, v) values (?, ?)", params![PRESET_KEY, raw])?;
            Ok(())
        })?;
        Ok(clean)
    }

    pub fn put_lexicon(&self, entries: &BTreeMap<String, String>) -> Result<BTreeMap<String, String>> {
        let items: Vec<(String, String)> = entries
            .iter()
            .take(500)
            .map(|(w, s)| (w.trim().chars().take(80).collect::<String>(), s.trim().chars().take(200).collect::<String>()))
            .filter(|(w, s)| !w.is_empty() && !s.is_empty())
            .collect();
        self.tx(|c| {
            c.execute("delete from lexicon", [])?;
            for (w, s) in &items {
                c.execute("insert into lexicon (word, say) values (?, ?)", params![w, s])?;
            }
            Ok(())
        })?;
        self.lexicon()
    }

    // ------------------------------------------------------------ jobs

    pub fn put_job(&self, job_id: &str, doc: Option<&str>, kind: &str, status: &str, detail: &str, progress: f64, result: &str) -> Result<()> {
        let t = now();
        self.tx(|c| {
            c.execute(
                "insert into jobs (id, doc, kind, status, detail, progress, result, created, updated) \
                 values (?,?,?,?,?,?,?,?,?) on conflict(id) do update set status=excluded.status, \
                 detail=excluded.detail, progress=excluded.progress, result=excluded.result, updated=excluded.updated",
                params![job_id, doc, kind, status, detail, progress, result, t, t],
            )?;
            Ok(())
        })
    }

    pub fn jobs(&self, doc: Option<&str>) -> Result<Vec<JobRow>> {
        let conn = self.lock();
        let mut stmt = conn.prepare("select * from jobs where (?1 is null or doc = ?1) order by created desc limit 50")?;
        let rows = stmt.query_map(params![doc], |r| {
            Ok(JobRow {
                id: r.get("id")?,
                doc: r.get("doc")?,
                kind: r.get("kind")?,
                status: r.get("status")?,
                detail: r.get::<_, Option<String>>("detail")?.unwrap_or_default(),
                progress: r.get::<_, Option<f64>>("progress")?.unwrap_or(0.0),
                result: r.get::<_, Option<String>>("result")?.unwrap_or_default(),
                created: r.get("created")?,
                updated: r.get("updated")?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn job(&self, job_id: &str) -> Result<Option<JobRow>> {
        let conn = self.lock();
        let row = conn
            .query_row("select * from jobs where id = ?1", params![job_id], |r| {
                Ok(JobRow {
                    id: r.get("id")?,
                    doc: r.get("doc")?,
                    kind: r.get("kind")?,
                    status: r.get("status")?,
                    detail: r.get::<_, Option<String>>("detail")?.unwrap_or_default(),
                    progress: r.get::<_, Option<f64>>("progress")?.unwrap_or(0.0),
                    result: r.get::<_, Option<String>>("result")?.unwrap_or_default(),
                    created: r.get("created")?,
                    updated: r.get("updated")?,
                })
            })
            .optional()?;
        Ok(row)
    }
}

/// The cache key of one spoken passage: `sha256("v2|voice|spoken" + "|k=v" sorted)[..32]`.
pub fn audio_key(voice: &str, spoken: &str, params: Option<&serde_json::Map<String, Value>>) -> String {
    let mut base = format!("v2|{voice}|{spoken}");
    if let Some(p) = params {
        if !p.is_empty() {
            let mut parts: Vec<String> = p.iter().map(|(k, v)| format!("{k}={}", scalar(v))).collect();
            parts.sort();
            base.push('|');
            base.push_str(&parts.join("|"));
        }
    }
    let digest = Sha256::digest(base.as_bytes());
    hex::encode(digest)[..32].to_string()
}

/// Python's `str()` of a JSON scalar: `0.7` stays `0.7`, `1.0` stays `1.0`, `2` stays `2`.
fn scalar(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Bool(b) => if *b { "True".into() } else { "False".into() },
        Value::Null => "None".into(),
        other => other.to_string(),
    }
}

/// A document id from a title: `slug-token`.
pub fn new_id(title: &str) -> String {
    let lower = title.to_lowercase();
    let mut slug = String::new();
    let mut last_dash = false;
    for c in lower.chars() {
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            slug.push(c);
            last_dash = false;
        } else if !last_dash {
            slug.push('-');
            last_dash = true;
        }
    }
    let slug = slug.trim_matches('-');
    let slug: String = slug.chars().take(40).collect();
    let slug = if slug.is_empty() { "doc".to_string() } else { slug };
    let mut bytes = [0u8; 3];
    getrandom(&mut bytes);
    format!("{slug}-{}", hex::encode(bytes))
}

/// OS randomness on every platform (Windows has no /dev/urandom); panics only if the OS has none.
pub fn getrandom(buf: &mut [u8]) {
    ::getrandom::fill(buf).expect("the operating system did not provide random bytes");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::segment::{build, Block, Chapter, Doc};
    use tempfile::TempDir;

    fn store() -> (TempDir, Store) {
        let dir = TempDir::new().unwrap();
        let s = Store::open(dir.path()).unwrap();
        (dir, s)
    }

    fn body(text: &str) -> Body {
        let doc = Doc {
            title: "T".into(),
            author: String::new(),
            kind: "txt".into(),
            source: String::new(),
            chapters: vec![Chapter::new("One", vec![Block::new("p", text)])],
        };
        build(&doc, 420)
    }

    #[test]
    fn doc_round_trip_and_progress() {
        let (_d, s) = store();
        let b = body("Hello there. General Kenobi.");
        let meta = DocMeta { title: "Hello".into(), kind: "txt".into(), ..Default::default() };
        s.save_doc("hello-abc123", &meta, &b).unwrap();
        let loaded = s.load_body("hello-abc123").unwrap().unwrap();
        assert_eq!(loaded.doc.as_deref(), Some("hello-abc123"));
        assert_eq!(loaded.segments, b.segments);
        let row = s.doc_row("hello-abc123").unwrap().unwrap();
        assert_eq!(row["title"], "Hello");
        assert_eq!(row["segments"], b.segments.len() as i64);
        assert_eq!(row["progress"], 0.0);
        s.set_progress("hello-abc123", 1, 2.5).unwrap();
        let row = s.doc_row("hello-abc123").unwrap().unwrap();
        assert!(row["progress"].as_f64().unwrap() > 0.0);
        assert_eq!(row["position"]["seg"], 1);
        assert_eq!(s.list_docs().unwrap().len(), 1);
        s.delete_doc("hello-abc123").unwrap();
        assert!(s.doc_row("hello-abc123").unwrap().is_none());
        assert!(!s.body_path("hello-abc123").exists());
    }

    #[test]
    fn audio_cache_round_trip_and_stats() {
        let (_d, s) = store();
        let words = vec![crate::align::Word::new("Hi", 0.0, 0.3)];
        s.put_audio("k1", b"ID3fake", &words, 1.5, "s3-pro-free", "v1", 5).unwrap();
        let hit = s.get_audio("k1").unwrap().unwrap();
        assert_eq!(hit.words, words);
        assert_eq!(hit.file, "k1.mp3");
        assert!(s.audio_dir().join("k1.mp3").exists());
        let stats = s.audio_stats().unwrap();
        assert_eq!(stats["segments"], 1);
        // a row whose file vanished is dropped
        std::fs::remove_file(s.audio_dir().join("k1.mp3")).unwrap();
        assert!(s.get_audio("k1").unwrap().is_none());
        assert_eq!(s.audio_stats().unwrap()["segments"], 0);
    }

    #[test]
    fn settings_presets_and_lexicon() {
        let (_d, s) = store();
        assert_eq!(s.settings().unwrap()["speed"], 1.0);
        let mut vals = serde_json::Map::new();
        vals.insert("speed".into(), json!(1.4));
        vals.insert("nope".into(), json!("ignored"));
        let out = s.put_settings(&vals).unwrap();
        assert_eq!(out["speed"], 1.4);
        assert!(!out.contains_key("nope"));

        let p = s.put_presets("voice-1", Some(&json!({"temperature": 3.0, "top_p": 0.0}))).unwrap();
        assert_eq!(p["voice-1"]["temperature"], 2.0);
        assert_eq!(p["voice-1"]["top_p"], 0.05);
        assert!(s.put_presets("voice-1", None).unwrap().is_empty());

        let mut lex = BTreeMap::new();
        lex.insert("Kurisu".to_string(), "Koo-ree-soo".to_string());
        let got = s.put_lexicon(&lex).unwrap();
        assert_eq!(got["Kurisu"], "Koo-ree-soo");
        assert_eq!(s.doc_lexicon(None).unwrap().len(), 1);
        // no pronounce_book table: the global map comes back unchanged
        assert_eq!(s.doc_lexicon(Some("book-a")).unwrap()["Kurisu"], "Koo-ree-soo");
    }

    #[test]
    fn jobs_and_bookmarks() {
        let (_d, s) = store();
        s.put_job("j1", Some("doc"), "export", "queued", "Queued", 0.02, "").unwrap();
        s.put_job("j1", Some("doc"), "export", "done", "Ready", 1.0, "/exports/x.mp3").unwrap();
        let all = s.jobs(None).unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].status, "done");
        assert_eq!(all[0].result, "/exports/x.mp3");
        assert!(s.jobs(Some("other")).unwrap().is_empty());

        let b = body("Hello.");
        s.save_doc("d1", &DocMeta { title: "D".into(), kind: "txt".into(), ..Default::default() }, &b).unwrap();
        let id = s.add_bookmark("d1", 0, 0, "note").unwrap();
        assert_eq!(s.bookmarks("d1").unwrap().len(), 1);
        s.delete_bookmark("d1", id).unwrap();
        assert!(s.bookmarks("d1").unwrap().is_empty());
    }

    #[test]
    fn new_id_is_a_slug_with_a_token() {
        let id = new_id("The Time Machine!");
        assert!(id.starts_with("the-time-machine-"), "{id}");
        assert_eq!(id.len(), "the-time-machine-".len() + 6);
        assert!(new_id("!!!").starts_with("doc-"));
        assert_ne!(new_id("A"), new_id("A"));
    }

    /// Keys computed with `python3` from the reference function; the Rust port must agree.
    #[test]
    fn audio_key_matches_python() {
        let mut p = serde_json::Map::new();
        p.insert("temperature".into(), json!(0.7));
        p.insert("top_p".into(), json!(0.9));
        let mut p2 = serde_json::Map::new();
        p2.insert("temperature".into(), json!(1.0));
        p2.insert("top_p".into(), json!(0.05));
        let v32 = "v".repeat(32);
        let cases: [(&str, &str, Option<&serde_json::Map<String, Value>>, &str); 4] = [
            ("933563129e564b19a115bedd57b7406a", "In 1984, Dr. Smith paid $3.50.", None, "f38339689bbe1fc471964e9c21600eb4"),
            (v32.as_str(), "Filby smiled.", None, "cba047000ffc630da24027bff31a0e17"),
            ("933563129e564b19a115bedd57b7406a", "Hello there.", Some(&p), "caccb38d4cc01442462fac2d153f6293"),
            (v32.as_str(), "Hello there.", Some(&p2), "fdb89b25478641a03079017d33f91f3f"),
        ];
        for (voice, spoken, params, want) in cases {
            assert_eq!(audio_key(voice, spoken, params), want, "{spoken}");
        }
    }

    #[test]
    fn update_doc_body_preserves_progress_bookmarks_and_cover() {
        let (_d, s) = store();
        let b1 = body("Hello there.");
        let meta = DocMeta {
            title: "Book".into(),
            kind: "epub".into(),
            cover: "book-1.jpg".into(),
            ..Default::default()
        };
        s.save_doc("book-1", &meta, &b1).unwrap();
        s.set_progress("book-1", 0, 1.25).unwrap();
        let bid = s.add_bookmark("book-1", 0, 0, "keep me").unwrap();

        let b2 = body("Hello there. A brand new second sentence.");
        s.update_doc_body("book-1", &b2).unwrap();

        let row = s.doc_row("book-1").unwrap().unwrap();
        assert_eq!(row["cover"], "/covers/book-1.jpg");
        assert_eq!(row["position"]["t"], 1.25);
        assert!(row["opened"].as_f64().is_some());
        let marks = s.bookmarks("book-1").unwrap();
        assert_eq!(marks.len(), 1);
        assert_eq!(marks[0].id, bid);
        assert_eq!(row["chars"], b2.chars as i64);
    }

    #[test]
    fn job_lookup_finds_jobs_older_than_fifty() {
        let (_d, s) = store();
        s.put_job("j-oldest", None, "export", "done", "Ready", 1.0, "/exports/old.mp3").unwrap();
        for i in 0..60 {
            s.put_job(&format!("j-{i}"), None, "export", "done", "Ready", 1.0, "").unwrap();
        }
        let hit = s.job("j-oldest").unwrap().expect("older job must still be reachable");
        assert_eq!(hit.result, "/exports/old.mp3");
    }
}
