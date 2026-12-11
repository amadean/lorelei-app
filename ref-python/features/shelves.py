"""Shelves: collections, archive, finished flags, search/sort/filter, listening stats.

The library stays core's; this feature only adds state around it (which shelf a document sits
on, whether it is archived or finished) and its own listening clock.
"""
from __future__ import annotations

import re
import secrets
import time
from datetime import date, datetime, timedelta

from fastapi import APIRouter, HTTPException

from .. import kit

TITLE = "Shelves"
WEB = True
WEB_CSS = True

SCHEMA = """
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
"""

router = APIRouter(prefix="/api/shelves")

SORTS = ("recent", "title", "author", "length", "progress", "added")
FILTERS = ("all", "progress", "finished", "archived")
# What a caller may type; the canonical names above are what the UI and select() use.
FILTER_ALIASES = {"completed": "finished", "in-progress": "progress", "in_progress": "progress",
                  "inprogress": "progress", "reading": "progress", "done": "finished"}
SEARCH_CHARS = 2000
_DAY = re.compile(r"^\d{4}-\d{2}-\d{2}$")


def today() -> date:
    """The server's local date (monkeypatched by tests)."""
    return datetime.now().astimezone().date()


# ---------------------------------------------------------------- state readers


def _flags() -> dict[str, dict]:
    rows = kit.store.q("select doc, archived, completed, completed_at from shelves_flags")
    return {r["doc"]: {"archived": bool(r["archived"]), "completed": bool(r["completed"]),
                       "completed_at": r["completed_at"]} for r in rows}


def _members() -> dict[str, list[str]]:
    out: dict[str, list[str]] = {}
    for r in kit.store.q("select collection, doc from shelves_members"):
        out.setdefault(r["doc"], []).append(r["collection"])
    return out


def _listened() -> dict[str, float]:
    rows = kit.store.q("select doc, sum(seconds) s from shelves_sessions group by doc")
    return {r["doc"]: float(r["s"] or 0) for r in rows}


def library_rows() -> list[dict]:
    """Every document with its shelf state attached."""
    flags, members, listened = _flags(), _members(), _listened()
    out = []
    for meta in kit.store.list_docs():
        f = flags.get(meta["id"]) or {}
        out.append({**meta,
                    "archived": bool(f.get("archived")),
                    "completed": bool(f.get("completed")),
                    "completed_at": f.get("completed_at"),
                    "collections": members.get(meta["id"], []),
                    "listened": round(listened.get(meta["id"], 0.0), 1)})
    return out


_text_cache: dict[str, tuple[float, str]] = {}


def head_text(doc_id: str) -> str:
    """The first SEARCH_CHARS readable characters of a document (cached per revision)."""
    row = kit.store.one("select created from docs where id = ?", doc_id)
    stamp = float(row["created"]) if row else 0.0
    hit = _text_cache.get(doc_id)
    if hit and hit[0] == stamp:
        return hit[1]
    try:
        _, body = kit.doc(doc_id)
        text = kit.doc_text(body, SEARCH_CHARS, with_headings=False)
    except KeyError:
        text = ""
    if len(_text_cache) > 400:
        _text_cache.clear()
    _text_cache[doc_id] = (stamp, text)
    return text


# ---------------------------------------------------------------- the query


def _recent_key(it: dict) -> float:
    pos = it.get("position") or {}
    return max(it.get("opened") or 0, pos.get("updated") or 0, it.get("created") or 0)


def select(items: list[dict], *, sort: str = "recent", filter: str = "all", kind: str = "",
           collection: str = "", q: str = "") -> list[dict]:
    """Filter and sort library rows. Pure: every returned row satisfies every active filter."""
    if sort not in SORTS:
        raise ValueError(f"unknown sort {sort!r}")
    if filter not in FILTERS:
        raise ValueError(f"unknown filter {filter!r}")
    terms = [t for t in (q or "").lower().split() if t]
    out: list[dict] = []
    for it in items:
        if filter == "archived":
            if not it["archived"]:
                continue
        elif it["archived"]:
            continue
        if filter == "progress":
            if it["completed"] or not (0 < (it["progress"] or 0) < 0.995):
                continue
        elif filter == "finished":
            if not it["completed"]:
                continue
        if kind and it["kind"] != kind:
            continue
        if collection and collection not in it["collections"]:
            continue
        if terms:
            hay = f"{it['title']}\n{it['author']}\n{it.get('text', '')}".lower()
            if not all(t in hay for t in terms):
                continue
        out.append(it)
    if sort == "title":
        out.sort(key=lambda it: (it["title"].lower(), it["id"]))
    elif sort == "author":
        out.sort(key=lambda it: ((it["author"] or "").lower(), it["title"].lower(), it["id"]))
    elif sort == "length":
        out.sort(key=lambda it: (-(it["minutes"] or 0), it["title"].lower()))
    elif sort == "progress":
        out.sort(key=lambda it: (-(it["progress"] or 0), it["title"].lower()))
    elif sort == "added":
        out.sort(key=lambda it: (-(it["created"] or 0), it["title"].lower()))
    else:
        out.sort(key=lambda it: (-_recent_key(it), it["title"].lower()))
    return out


def streak(days: set[str] | list[str], end: date) -> int:
    """Consecutive listening days ending today (or yesterday, while today is still open)."""
    have = {d for d in days}
    cur = end if end.isoformat() in have else end - timedelta(days=1)
    n = 0
    while cur.isoformat() in have:
        n += 1
        cur -= timedelta(days=1)
    return n


# ---------------------------------------------------------------- collections


def _collection(cid: str) -> dict:
    row = kit.store.one("select id, name, created from shelves_collections where id = ?", cid)
    if not row:
        raise HTTPException(404, "That collection is gone.")
    return {"id": row["id"], "name": row["name"], "created": row["created"]}


def _count(cid: str) -> int:
    row = kit.store.one("select count(*) n from shelves_members where collection = ?", cid)
    return int(row["n"]) if row else 0


@router.get("/collections")
def list_collections():
    rows = kit.store.q("select c.id, c.name, c.created, "
                       "(select count(*) from shelves_members m where m.collection = c.id) n "
                       "from shelves_collections c order by c.name collate nocase")
    return {"collections": [{"id": r["id"], "name": r["name"], "created": r["created"], "count": r["n"]}
                            for r in rows]}


@router.post("/collections")
def create_collection(payload: dict):
    name = str(payload.get("name") or "").strip()
    if not name:
        raise HTTPException(400, "A collection needs a name.")
    if len(name) > 60:
        raise HTTPException(400, "That name is too long.")
    if kit.store.one("select id from shelves_collections where lower(name) = lower(?)", name):
        raise HTTPException(409, "A collection with that name already exists.")
    cid = f"c-{secrets.token_hex(4)}"
    with kit.store.tx() as c:
        c.execute("insert into shelves_collections (id, name, created) values (?,?,?)", (cid, name, time.time()))
    return {"id": cid, "name": name, "created": time.time(), "count": 0}


@router.patch("/collections/{cid}")
def rename_collection(cid: str, payload: dict):
    _collection(cid)
    name = str(payload.get("name") or "").strip()
    if not name:
        raise HTTPException(400, "A collection needs a name.")
    if len(name) > 60:
        raise HTTPException(400, "That name is too long.")
    dup = kit.store.one("select id from shelves_collections where lower(name) = lower(?) and id <> ?", name, cid)
    if dup:
        raise HTTPException(409, "A collection with that name already exists.")
    with kit.store.tx() as c:
        c.execute("update shelves_collections set name = ? where id = ?", (name, cid))
    return {**_collection(cid), "count": _count(cid)}


@router.delete("/collections/{cid}")
def delete_collection(cid: str):
    _collection(cid)
    with kit.store.tx() as c:
        c.execute("delete from shelves_members where collection = ?", (cid,))
        c.execute("delete from shelves_collections where id = ?", (cid,))
    return {"ok": True, "id": cid}


def _known_doc(doc: str) -> None:
    if not doc or not kit.store.one("select 1 from docs where id = ?", doc):
        raise HTTPException(404, "That document is not in the library.")


@router.post("/collections/{cid}/docs")
def add_docs(cid: str, payload: dict):
    _collection(cid)
    docs = payload.get("docs")
    if docs is None:
        docs = [payload.get("doc")] if payload.get("doc") else []
    docs = [str(d) for d in docs if d]
    if not docs:
        raise HTTPException(400, "Pick at least one document.")
    for d in docs:
        _known_doc(d)
    with kit.store.tx() as c:
        for d in docs:
            c.execute("insert or ignore into shelves_members (collection, doc) values (?,?)", (cid, d))
    return {"id": cid, "count": _count(cid), "docs": docs}


@router.delete("/collections/{cid}/docs/{doc}")
def remove_doc(cid: str, doc: str):
    _collection(cid)
    with kit.store.tx() as c:
        c.execute("delete from shelves_members where collection = ? and doc = ?", (cid, doc))
    return {"id": cid, "count": _count(cid), "doc": doc}


@router.get("/members")
def members():
    """Which collections each document sits in (one map for the whole page)."""
    return {"members": _members()}


# ---------------------------------------------------------------- flags


@router.get("/flags")
def get_flags():
    return {"flags": _flags()}


@router.post("/flags")
def set_flags(payload: dict):
    doc = str(payload.get("doc") or "")
    _known_doc(doc)
    cur = _flags().get(doc) or {"archived": False, "completed": False, "completed_at": None}
    archived = bool(payload["archived"]) if "archived" in payload else cur["archived"]
    completed = bool(payload["completed"]) if "completed" in payload else cur["completed"]
    completed_at = cur["completed_at"]
    if completed and not cur["completed"]:
        completed_at = time.time()
    elif not completed:
        completed_at = None
    with kit.store.tx() as c:
        c.execute("insert into shelves_flags (doc, archived, completed, completed_at) values (?,?,?,?) "
                  "on conflict(doc) do update set archived=excluded.archived, completed=excluded.completed, "
                  "completed_at=excluded.completed_at", (doc, int(archived), int(completed), completed_at))
    return {"doc": doc, "archived": archived, "completed": completed, "completed_at": completed_at}


# ---------------------------------------------------------------- the library view


@router.get("/library")
def library(sort: str = "recent", filter: str = "all", kind: str = "", collection: str = "", q: str = ""):
    filter = FILTER_ALIASES.get(filter.strip().lower(), filter.strip().lower())
    if sort not in SORTS:
        raise HTTPException(400, f"Unknown sort “{sort}”.")
    if filter not in FILTERS:
        raise HTTPException(400, f"Unknown filter “{filter}”.")
    if collection:
        _collection(collection)
    rows = library_rows()
    if q.strip():
        for it in rows:
            it["text"] = head_text(it["id"])
    out = select(rows, sort=sort, filter=filter, kind=kind, collection=collection, q=q)
    for it in out:
        it.pop("text", None)  # the body head is for matching only; never ship it to the page
    return {"items": out, "shown": len(out), "total": sum(1 for it in rows if not it["archived"]),
            "archived": sum(1 for it in rows if it["archived"]), "sort": sort, "filter": filter}


# ---------------------------------------------------------------- listening


@router.post("/listen")
def listen(payload: dict):
    doc = str(payload.get("doc") or "")
    _known_doc(doc)
    try:
        seconds = float(payload.get("seconds") or 0)
    except (TypeError, ValueError):
        raise HTTPException(400, "Seconds must be a number.")
    if not 0 < seconds <= 3600:
        raise HTTPException(400, "Listening time must be between 0 and 3600 seconds.")
    day = str(payload.get("day") or "").strip() or today().isoformat()
    if not _DAY.match(day):
        raise HTTPException(400, "The day must look like 2026-12-10.")
    try:
        date.fromisoformat(day)
    except ValueError:
        raise HTTPException(400, "That is not a real date.")
    with kit.store.tx() as c:
        c.execute("insert into shelves_sessions (doc, day, seconds) values (?,?,?) "
                  "on conflict(doc, day) do update set seconds = seconds + excluded.seconds", (doc, day, seconds))
    row = kit.store.one("select seconds from shelves_sessions where doc = ? and day = ?", doc, day)
    return {"ok": True, "doc": doc, "day": day, "seconds": round(float(row["seconds"]), 1)}


@router.get("/stats")
def stats(days: int = 7):
    days = max(1, min(31, int(days)))
    end = today()
    start = end - timedelta(days=days - 1)
    alive = "doc in (select id from docs)"
    by_day = {r["day"]: float(r["s"] or 0) for r in kit.store.q(
        f"select day, sum(seconds) s from shelves_sessions where {alive} and day >= ? group by day",
        start.isoformat())}
    week = []
    for k in range(days):
        d = start + timedelta(days=k)
        week.append({"day": d.isoformat(), "label": d.strftime("%a"),
                     "seconds": round(by_day.get(d.isoformat(), 0.0), 1)})
    total = kit.store.one(f"select coalesce(sum(seconds),0) s from shelves_sessions where {alive}")["s"] or 0
    heard = [r["day"] for r in kit.store.q(
        f"select distinct day from shelves_sessions where {alive} and seconds > 0")]
    finished = [{"id": r["doc"], "title": r["title"], "completed_at": r["completed_at"]} for r in kit.store.q(
        "select f.doc, f.completed_at, d.title from shelves_flags f join docs d on d.id = f.doc "
        "where f.completed = 1 order by coalesce(f.completed_at, 0) desc limit 12")]
    top = [{"id": r["doc"], "title": r["title"], "author": r["author"], "seconds": round(float(r["s"]), 1)}
           for r in kit.store.q(
               "select s.doc, sum(s.seconds) s, d.title, d.author from shelves_sessions s "
               "join docs d on d.id = s.doc group by s.doc order by s desc limit 5")]
    return {"total_seconds": round(float(total), 1), "total_hours": round(float(total) / 3600, 2),
            "week": week, "week_seconds": round(sum(d["seconds"] for d in week), 1),
            "today_seconds": round(by_day.get(end.isoformat(), 0.0), 1),
            "streak": streak(heard, end), "finished": len(finished), "finished_docs": finished,
            "top": top, "docs": kit.store.one("select count(*) n from docs")["n"],
            "archived": kit.store.one("select count(*) n from shelves_flags where archived = 1 "
                                      "and doc in (select id from docs)")["n"]}


def setup(app):
    """Drop shelf state whose document is gone (a deleted book must not keep a flag or a session)."""
    with kit.store.tx() as c:
        for table in ("shelves_members", "shelves_flags", "shelves_sessions"):
            c.execute(f"delete from {table} where doc not in (select id from docs)")
