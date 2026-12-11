"""Notes: highlights, margin notes and quote sharing.

A highlight is an exact character range inside one paragraph of a document. The server owns the
range: it validates it against the paragraph text and stores the quoted text itself, so a stale or
hostile client can never point a highlight at text that is not there.

Routes (all under ``/api/notes``):
    GET    /api/notes                     every highlight, newest documents first (``?q=`` searches)
    GET    /api/notes/export.md           the whole notebook as Markdown (download)
    GET    /api/notes/{doc}               one document's highlights, in reading order
    GET    /api/notes/{doc}/export.md     one document's highlights as Markdown (download)
    POST   /api/notes                     create (or re-color) a highlight
    PATCH  /api/notes/{id}                change its note and/or color
    DELETE /api/notes/{id}                remove it
"""
from __future__ import annotations

import re
import secrets
import time
from datetime import datetime

from fastapi import APIRouter, HTTPException
from fastapi.responses import Response

from .. import kit

TITLE = "Notes"
WEB = True
WEB_CSS = True

SCHEMA = """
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
"""

router = APIRouter(prefix="/api/notes")

COLORS = ("yellow", "green", "blue", "pink")
MAX_NOTE = 4000
MAX_TEXT = 2000


# ---------------------------------------------------------------- helpers


def _meta(doc_id: str) -> tuple[dict, dict]:
    try:
        return kit.doc(doc_id)
    except KeyError:
        raise HTTPException(404, "That document is not in the library.")


def _chapter_titles(body: dict) -> list[dict]:
    chapters = body.get("chapters") or [{"title": "", "para": 0}]
    return sorted(chapters, key=lambda c: c.get("para", 0))


def _chapter_of(chapters: list[dict], para: int) -> str:
    title = ""
    for c in chapters:
        if c.get("para", 0) <= para:
            title = c.get("title") or ""
        else:
            break
    return title


def _color(value) -> str:
    c = str(value or "yellow").strip().lower()
    if c not in COLORS:
        raise HTTPException(400, f"Unknown color “{c}”. Use one of: {', '.join(COLORS)}.")
    return c


def _note_text(value) -> str:
    text = str(value or "").replace("\r\n", "\n").strip()
    if len(text) > MAX_NOTE:
        raise HTTPException(400, f"A note can be at most {MAX_NOTE} characters.")
    return text


def _item(row, chapters: list[dict] | None, meta: dict | None = None) -> dict:
    out = {"id": row["id"], "doc": row["doc"], "para": int(row["para"]), "start": int(row["start"]),
           "end": int(row["end"]), "text": row["text"], "note": row["note"] or "", "color": row["color"],
           "created": row["created"], "updated": row["updated"]}
    if chapters is not None:
        out["chapter"] = _chapter_of(chapters, out["para"])
    if meta is not None:
        out["doc_title"] = meta["title"]
        out["doc_author"] = meta["author"] or ""
    return out


def _library() -> dict[str, dict]:
    return {d["id"]: d for d in kit.store.list_docs()}


def _query(doc: str | None = None, q: str = "") -> list:
    if doc:
        rows = kit.store.q('select * from notes_items where doc = ? order by para, "start"', doc)
    else:
        rows = kit.store.q('select * from notes_items order by doc, para, "start"')
    if q.strip():
        needle = q.strip().lower()
        rows = [r for r in rows if needle in (r["text"] or "").lower() or needle in (r["note"] or "").lower()]
    return rows


def _slug(text: str, fallback: str = "highlights") -> str:
    s = re.sub(r"[^a-z0-9]+", "-", (text or "").lower()).strip("-")
    return (s[:60] or fallback)


def _day(ts: float) -> str:
    try:
        return datetime.fromtimestamp(float(ts)).strftime("%d %b %Y")
    except (OverflowError, OSError, ValueError):
        return ""


def _markdown(doc_id: str, rows: list) -> tuple[str, str]:
    """(markdown, filename) for one document's highlights."""
    meta, body = _meta(doc_id)
    chapters = _chapter_titles(body)
    lines = [f"# Highlights — {meta['title']}", ""]
    if meta["author"]:
        lines.append(f"by {meta['author']}")
    lines.append(f"{len(rows)} highlight{'s' if len(rows) != 1 else ''} · exported from Lorelei · {_day(time.time())}")
    lines.append("")
    current = None
    for row in rows:
        title = _chapter_of(chapters, int(row["para"]))
        if title and title != current:
            lines += ["", f"## {title}", ""]
            current = title
        elif current is None:
            lines.append("")
            current = ""
        for line in (row["text"] or "").split("\n"):
            lines.append(f"> {line}".rstrip())
        if row["note"]:
            lines += ["", row["note"]]
        lines += ["", f"*{row['color']} · {_day(row['created'])}*", ""]
    text = "\n".join(lines).rstrip() + "\n"
    return text, f"{_slug(meta['title'])}-highlights.md"


def _download(text: str, filename: str) -> Response:
    return Response(text, media_type="text/markdown; charset=utf-8",
                    headers={"Content-Disposition": f'attachment; filename="{filename}"'})


# ---------------------------------------------------------------- routes


@router.get("")
def list_all(q: str = ""):
    library = _library()
    needle = q.strip().lower()
    items = []
    for row in _query(None):
        meta = library.get(row["doc"])
        if not meta:
            continue  # the document was removed from the library; its highlights go with it
        if needle and needle not in (meta["title"] or "").lower() and needle not in (meta["author"] or "").lower() \
                and needle not in (row["text"] or "").lower() and needle not in (row["note"] or "").lower():
            continue
        try:
            _, body = kit.doc(row["doc"])
        except KeyError:
            continue
        items.append(_item(row, _chapter_titles(body), meta))
    docs = {it["doc"] for it in items}
    return {"items": items, "count": len(items), "docs": len(docs), "colors": list(COLORS)}


@router.get("/export.md")
def export_all(q: str = ""):
    library = _library()
    rows_by_doc: dict[str, list] = {}
    for row in _query(None, q):
        if row["doc"] in library:
            rows_by_doc.setdefault(row["doc"], []).append(row)
    if not rows_by_doc:
        raise HTTPException(404, "There are no highlights to export yet.")
    parts = ["# Lorelei notebook", "", f"Exported {_day(time.time())}", ""]
    for doc_id, rows in rows_by_doc.items():
        meta = library[doc_id]
        parts += ["", f"---", "", f"# {meta['title']}", ""]
        if meta["author"]:
            parts += [f"by {meta['author']}", ""]
        try:
            _, body = kit.doc(doc_id)
        except KeyError:
            continue
        chapters = _chapter_titles(body)
        current = None
        for row in rows:
            title = _chapter_of(chapters, int(row["para"]))
            if title and title != current:
                parts += ["", f"## {title}", ""]
                current = title
            for line in (row["text"] or "").split("\n"):
                parts.append(f"> {line}".rstrip())
            if row["note"]:
                parts += ["", row["note"]]
            parts += ["", f"*{row['color']} · {_day(row['created'])}*", ""]
    text = "\n".join(parts).rstrip() + "\n"
    return _download(text, "lorelei-notebook.md")


@router.get("/{doc}")
def list_doc(doc: str, q: str = ""):
    meta, body = _meta(doc)
    rows = _query(doc, q)
    items = [_item(row, _chapter_titles(body), meta) for row in rows]
    return {"doc": doc, "title": meta["title"], "items": items, "count": len(items), "colors": list(COLORS)}


@router.get("/{doc}/export.md")
def export_doc(doc: str):
    meta, _ = _meta(doc)
    rows = _query(doc)
    if not rows:
        raise HTTPException(404, f"“{meta['title']}” has no highlights yet.")
    text, filename = _markdown(doc, rows)
    return _download(text, filename)


@router.post("")
def create(payload: dict):
    doc = str(payload.get("doc") or "")
    meta, body = _meta(doc)
    try:
        para = int(payload.get("para"))
    except (TypeError, ValueError):
        raise HTTPException(400, "A highlight needs a paragraph number.")
    paras = body["paras"]
    if not 0 <= para < len(paras):
        raise HTTPException(400, "That paragraph is not in this document.")
    if paras[para].get("skip"):
        raise HTTPException(400, "That paragraph is not read aloud, so it cannot be highlighted.")
    full = paras[para]["text"] or ""
    try:
        start = int(payload.get("start"))
        end = int(payload.get("end"))
    except (TypeError, ValueError):
        raise HTTPException(400, "A highlight needs a start and an end offset.")
    if start < 0 or end > len(full) or start >= end:
        raise HTTPException(400, f"The highlight must sit inside the paragraph (0 to {len(full)} characters).")
    text = full[start:end]
    if not text.strip():
        raise HTTPException(400, "That selection has no text to keep.")
    color = _color(payload.get("color"))
    note = _note_text(payload.get("note"))
    now = time.time()
    row = kit.store.one('select * from notes_items where doc = ? and para = ? and "start" = ? and "end" = ?',
                        doc, para, start, end)
    if row:
        # the same range again: re-color it, or hand back the existing highlight
        color = color if "color" in payload else row["color"]
        note = note or (row["note"] or "")
        with kit.store.tx() as c:
            c.execute("update notes_items set color = ?, note = ?, updated = ? where id = ?",
                      (color, note, now, row["id"]))
        row = kit.store.one("select * from notes_items where id = ?", row["id"])
        created = False
    else:
        new_id = "n" + secrets.token_hex(8)
        with kit.store.tx() as c:
            c.execute('insert into notes_items (id, doc, para, "start", "end", text, note, color, created, updated)'
                      " values (?,?,?,?,?,?,?,?,?,?)",
                      (new_id, doc, para, start, end, text[:MAX_TEXT], note, color, now, now))
        row = kit.store.one("select * from notes_items where id = ?", new_id)
        created = True
    item = _item(row, _chapter_titles(body), meta)
    return {"ok": True, "created": created, "item": item, "count": len(_query(doc))}


@router.patch("/{nid}")
def update(nid: str, payload: dict):
    row = kit.store.one("select * from notes_items where id = ?", nid)
    if not row:
        raise HTTPException(404, "That highlight is gone.")
    note = _note_text(payload["note"]) if "note" in payload else (row["note"] or "")
    color = _color(payload["color"]) if "color" in payload else row["color"]
    with kit.store.tx() as c:
        c.execute("update notes_items set note = ?, color = ?, updated = ? where id = ?",
                  (note, color, time.time(), nid))
    row = kit.store.one("select * from notes_items where id = ?", nid)
    try:
        meta, body = kit.doc(row["doc"])
    except KeyError:
        meta, body = None, {"chapters": []}
    return {"ok": True, "item": _item(row, _chapter_titles(body), meta)}


@router.delete("/{nid}")
def delete(nid: str):
    row = kit.store.one("select * from notes_items where id = ?", nid)
    if not row:
        raise HTTPException(404, "That highlight is gone.")
    with kit.store.tx() as c:
        c.execute("delete from notes_items where id = ?", (nid,))
    return {"ok": True, "deleted": nid, "doc": row["doc"], "count": len(_query(row["doc"]))}
