"""SQLite library: documents, audio cache, progress, bookmarks, settings, lexicon."""
from __future__ import annotations

import hashlib
import json
import secrets
import sqlite3
import threading
import time
from contextlib import contextmanager
from pathlib import Path

from .config import settings

SCHEMA = """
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
"""

_lock = threading.RLock()
_conn: sqlite3.Connection | None = None


def conn() -> sqlite3.Connection:
    global _conn
    if _conn is None:
        settings.ensure()
        _conn = sqlite3.connect(settings.db_path, check_same_thread=False, isolation_level=None, timeout=15)
        _conn.row_factory = sqlite3.Row
        _conn.execute("pragma busy_timeout=15000")  # several Lorelei processes may share the library
        _conn.execute("pragma journal_mode=wal")
        _conn.execute("pragma foreign_keys=on")
        _conn.executescript(SCHEMA)
    return _conn


@contextmanager
def tx():
    with _lock:
        c = conn()
        c.execute("begin immediate")
        try:
            yield c
            c.execute("commit")
        except BaseException:
            c.execute("rollback")
            raise


def q(sql: str, *args) -> list[sqlite3.Row]:
    with _lock:
        return conn().execute(sql, args).fetchall()


def one(sql: str, *args) -> sqlite3.Row | None:
    rows = q(sql, *args)
    return rows[0] if rows else None


def new_id(title: str) -> str:
    import re
    slug = re.sub(r"[^a-z0-9]+", "-", title.lower()).strip("-")[:40] or "doc"
    return f"{slug}-{secrets.token_hex(3)}"


# ---------------------------------------------------------------- documents

def body_path(doc_id: str) -> Path:
    return settings.docs_dir / f"{doc_id}.json"


def save_doc(doc_id: str, meta: dict, body: dict) -> None:
    p = body_path(doc_id)
    tmp = p.with_suffix(".tmp")
    body = {k: v for k, v in body.items() if k != "_doc"}  # runtime-only tag added by load_body
    tmp.write_text(json.dumps(body, ensure_ascii=False), encoding="utf-8")
    tmp.replace(p)
    with tx() as c:
        c.execute(
            "insert or replace into docs (id,title,author,kind,source,cover,created,voice,chars,minutes,seg_count,extra)"
            " values (?,?,?,?,?,?,?,?,?,?,?,?)",
            (doc_id, meta["title"], meta.get("author", ""), meta["kind"], meta.get("source", ""), meta.get("cover", ""),
             meta.get("created", time.time()), meta.get("voice", ""), body["chars"], body["minutes"],
             len(body["segments"]), json.dumps(meta.get("extra", {}))))


def load_body(doc_id: str) -> dict | None:
    p = body_path(doc_id)
    if not p.exists():
        return None
    body = json.loads(p.read_text(encoding="utf-8"))
    body["_doc"] = doc_id  # lets the engine apply this book's own pronunciations
    return body


def doc_row(doc_id: str) -> dict | None:
    r = one("select d.*, p.seg as p_seg, p.t as p_t, p.updated as p_updated from docs d "
            "left join progress p on p.doc = d.id where d.id = ?", doc_id)
    return _doc_dict(r) if r else None


def _doc_dict(r: sqlite3.Row) -> dict:
    seg_count = r["seg_count"] or 0
    seg = r["p_seg"] or 0
    progress = (seg / seg_count) if seg_count else 0
    return {
        "id": r["id"], "title": r["title"], "author": r["author"], "kind": r["kind"], "source": r["source"],
        "cover": f"/covers/{r['cover']}" if r["cover"] else None, "created": r["created"], "opened": r["opened"],
        "voice": r["voice"] or None, "chars": r["chars"], "minutes": r["minutes"], "segments": seg_count,
        "position": {"seg": seg, "t": r["p_t"] or 0, "updated": r["p_updated"]},
        "progress": round(min(1.0, progress), 4),
        "minutes_left": round((r["minutes"] or 0) * (1 - min(1.0, progress)), 1),
        "extra": json.loads(r["extra"] or "{}"),
    }


def list_docs() -> list[dict]:
    rows = q("select d.*, p.seg as p_seg, p.t as p_t, p.updated as p_updated from docs d "
             "left join progress p on p.doc = d.id order by coalesce(p.updated, d.opened, d.created) desc")
    return [_doc_dict(r) for r in rows]


def update_doc(doc_id: str, **fields) -> None:
    allowed = {k: v for k, v in fields.items() if k in ("title", "author", "voice", "opened")}
    if not allowed:
        return
    sets = ", ".join(f"{k} = ?" for k in allowed)
    with tx() as c:
        c.execute(f"update docs set {sets} where id = ?", (*allowed.values(), doc_id))


def delete_doc(doc_id: str) -> None:
    row = one("select cover from docs where id = ?", doc_id)
    with tx() as c:
        c.execute("delete from docs where id = ?", (doc_id,))
    body_path(doc_id).unlink(missing_ok=True)
    if row and row["cover"]:
        (settings.data_dir / "covers" / row["cover"]).unlink(missing_ok=True)


def set_progress(doc_id: str, seg: int, t: float) -> None:
    with tx() as c:
        c.execute("insert into progress (doc, seg, t, updated) values (?,?,?,?) "
                  "on conflict(doc) do update set seg=excluded.seg, t=excluded.t, updated=excluded.updated",
                  (doc_id, int(seg), float(t), time.time()))
        c.execute("update docs set opened = ? where id = ?", (time.time(), doc_id))


# ---------------------------------------------------------------- bookmarks

def bookmarks(doc_id: str) -> list[dict]:
    return [dict(r) for r in q("select id, seg, para, note, created from bookmarks where doc = ? order by seg", doc_id)]


def add_bookmark(doc_id: str, seg: int, para: int, note: str = "") -> int:
    with tx() as c:
        cur = c.execute("insert into bookmarks (doc, seg, para, note, created) values (?,?,?,?,?)",
                        (doc_id, seg, para, note[:500], time.time()))
        return int(cur.lastrowid)


def delete_bookmark(doc_id: str, bid: int) -> None:
    with tx() as c:
        c.execute("delete from bookmarks where doc = ? and id = ?", (doc_id, bid))


# ---------------------------------------------------------------- audio cache

def audio_key(voice: str, spoken: str, params: dict | None = None) -> str:
    base = f"v2|{voice}|{spoken}"
    if params:
        base += "|" + "|".join(f"{k}={params[k]}" for k in sorted(params))
    return hashlib.sha256(base.encode()).hexdigest()[:32]


def get_audio(key: str) -> dict | None:
    r = one("select * from audio where key = ?", key)
    if not r:
        return None
    if not (settings.audio_dir / r["file"]).exists():
        with tx() as c:
            c.execute("delete from audio where key = ?", (key,))
        return None
    return {"key": r["key"], "file": r["file"], "words": json.loads(r["words"]), "duration": r["duration"],
            "model": r["model"], "voice": r["voice"]}


def put_audio(key: str, audio: bytes, words: list, duration: float, model: str, voice: str, chars: int) -> dict:
    name = f"{key}.mp3"
    p = settings.audio_dir / name
    tmp = p.with_suffix(".part")
    tmp.write_bytes(audio)
    tmp.replace(p)
    with tx() as c:
        c.execute("insert or replace into audio (key,file,words,duration,model,voice,chars,created) values (?,?,?,?,?,?,?,?)",
                  (key, name, json.dumps(words), duration, model, voice, chars, time.time()))
    return {"key": key, "file": name, "words": words, "duration": duration, "model": model, "voice": voice}


def audio_stats() -> dict:
    r = one("select count(*) n, coalesce(sum(chars),0) chars, coalesce(sum(duration),0) secs from audio")
    if r is None:
        return {"segments": 0, "chars": 0, "hours": 0.0}
    return {"segments": r["n"], "chars": r["chars"], "hours": round(r["secs"] / 3600, 2)}


# ---------------------------------------------------------------- settings / lexicon

DEFAULTS = {"voice": settings.default_voice, "speed": 1.0, "theme": "auto", "skip_refs": True,
            "podcast_voices": ["933563129e564b19a115bedd57b7406a", "bf322df2096a46f18c579d0baa36f41d"]}


def get_settings() -> dict:
    out = dict(DEFAULTS)
    for r in q("select k, v from settings"):
        out[r["k"]] = json.loads(r["v"])
    return out


def put_settings(values: dict) -> dict:
    with tx() as c:
        for k, v in values.items():
            if k in DEFAULTS:
                c.execute("insert or replace into settings (k, v) values (?, ?)", (k, json.dumps(v)))
    return get_settings()


def lexicon() -> dict[str, str]:
    return {r["word"]: r["say"] for r in q("select word, say from lexicon order by word")}


def doc_lexicon(doc_id: str | None) -> dict[str, str]:
    """The global pronunciations plus this book's own (book entries win). The per-book table belongs to
    the pronounce feature; when it is not installed the global map is returned unchanged."""
    lex = lexicon()
    if not doc_id:
        return lex
    try:
        rows = q("select word, say from pronounce_book where doc = ?", doc_id)
    except sqlite3.OperationalError:  # feature not loaded: no such table
        return lex
    lex.update({r["word"]: r["say"] for r in rows})
    return lex


# ---------------------------------------------------------------- delivery presets
# Per-voice sampling for Fish, under the key the voice lab writes: voice id -> {temperature, top_p}.

PRESET_KEY = "voicelab:presets"


def presets() -> dict[str, dict]:
    row = one("select v from settings where k = ?", PRESET_KEY)
    if not row:
        return {}
    try:
        data = json.loads(row["v"])
    except (TypeError, ValueError):
        return {}
    if not isinstance(data, dict):
        return {}
    return {str(k): v for k, v in data.items() if isinstance(v, dict) and v}


def put_presets(voice: str, preset: dict | None) -> dict[str, dict]:
    """Set (or clear) one voice's delivery; values are clamped to what Fish accepts."""
    clean = presets()
    if preset:
        out: dict = {}
        t, p = preset.get("temperature"), preset.get("top_p")
        if isinstance(t, (int, float)):
            out["temperature"] = round(max(0.0, min(2.0, float(t))), 2)
        if isinstance(p, (int, float)):
            out["top_p"] = round(max(0.05, min(1.0, float(p))), 2)
        if out:
            clean[str(voice)[:64]] = out
        else:
            clean.pop(str(voice)[:64], None)
    else:
        clean.pop(str(voice)[:64], None)
    with tx() as c:
        c.execute("insert or replace into settings (k, v) values (?, ?)", (PRESET_KEY, json.dumps(clean)))
    return clean


def put_lexicon(entries: dict[str, str]) -> dict[str, str]:
    with tx() as c:
        c.execute("delete from lexicon")
        for w, s in list(entries.items())[:500]:
            w, s = str(w).strip(), str(s).strip()
            if w and s:
                c.execute("insert into lexicon (word, say) values (?, ?)", (w[:80], s[:200]))
    return lexicon()


# ---------------------------------------------------------------- jobs

def put_job(job_id: str, doc: str | None, kind: str, status: str, detail: str = "", progress: float = 0,
            result: str = "") -> None:
    now = time.time()
    with tx() as c:
        c.execute("insert into jobs (id, doc, kind, status, detail, progress, result, created, updated) "
                  "values (?,?,?,?,?,?,?,?,?) on conflict(id) do update set status=excluded.status, "
                  "detail=excluded.detail, progress=excluded.progress, result=excluded.result, updated=excluded.updated",
                  (job_id, doc, kind, status, detail, progress, result, now, now))


def jobs(doc: str | None = None) -> list[dict]:
    rows = q("select * from jobs where (? is null or doc = ?) order by created desc limit 50", doc, doc)
    return [dict(r) for r in rows]
