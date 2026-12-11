"""Up next: a server-side play queue with continuous listening and next-part detection.

The queue lives in ``kit.kv_set('queue', 'items', [...])`` so every device sees the same
list. Each item is ``{doc, added}``; the head of the list is the next thing to play.
Sibling detection answers "what continues this document" from the library alone: the same
source URL with a later chapter number, or titles that differ only by their part number.
"""
from __future__ import annotations

import re
import time

from fastapi import APIRouter, HTTPException

from .. import kit

TITLE = "Up next"
WEB = True
WEB_CSS = True

router = APIRouter(prefix="/api/queue")

# ---------------------------------------------------------------- storage


def _items() -> list[dict]:
    raw = kit.kv_get("queue", "items", [])
    if not isinstance(raw, list):
        return []
    out: list[dict] = []
    for it in raw:
        if isinstance(it, dict) and isinstance(it.get("doc"), str) and it["doc"]:
            out.append({"doc": it["doc"], "added": float(it.get("added") or 0)})
    return out


def _save(items: list[dict]) -> None:
    kit.kv_set("queue", "items", items)


def autoplay() -> bool:
    value = kit.kv_get("queue", "autoplay", True)
    return True if value is None else bool(value)


def set_autoplay(on: bool) -> None:
    kit.kv_set("queue", "autoplay", bool(on))


def _known(doc_id: str) -> dict:
    meta = kit.store.doc_row(doc_id)
    if not meta:
        raise HTTPException(404, "That document is not in the library.")
    return meta


def _row(item: dict, meta: dict | None) -> dict:
    if not meta:
        return {"doc": item["doc"], "added": item["added"], "missing": True, "title": "Missing document"}
    return {"doc": meta["id"], "added": item["added"], "title": meta["title"], "author": meta["author"],
            "kind": meta["kind"], "minutes": meta["minutes"], "cover": meta["cover"],
            "progress": meta["progress"], "position": meta["position"], "missing": False}


def queue_state() -> dict:
    """The queue with live document details; documents deleted from the library drop out."""
    items = _items()
    rows: list[dict] = []
    keep: list[dict] = []
    for it in items:
        meta = kit.store.doc_row(it["doc"])
        if not meta:
            continue
        keep.append(it)
        rows.append(_row(it, meta))
    if len(keep) != len(items):
        _save(keep)
    return {"items": rows, "count": len(rows), "autoplay": autoplay()}


def _index(items: list[dict], doc_id: str) -> int:
    for i, it in enumerate(items):
        if it["doc"] == doc_id:
            return i
    return -1


def apply_order(items: list[dict], docs: list) -> list[dict]:
    """Reorder ``items`` to ``docs``; the request must be a permutation of the same documents."""
    if not isinstance(docs, list) or not all(isinstance(d, str) for d in docs):
        raise ValueError("Send the queue order as a list of document ids.")
    known = {it["doc"]: it for it in items}
    if len(docs) != len(items) or set(docs) != set(known) or len(set(docs)) != len(docs):
        raise ValueError("That order does not match the queue.")
    return [{"doc": d, "added": known[d]["added"]} for d in docs]


# ---------------------------------------------------------------- queue routes


@router.get("")
def get_queue():
    return queue_state()


@router.post("")
def add_item(payload: dict):
    doc = str(payload.get("doc") or "").strip()
    _known(doc)
    position = str(payload.get("position") or "end").strip().lower()
    if position not in ("next", "end"):
        raise HTTPException(400, "Position must be “next” or “end”.")
    items = _items()
    at = _index(items, doc)
    if at >= 0:
        items.pop(at)
    entry = {"doc": doc, "added": time.time()}
    if position == "next":
        items.insert(0, entry)
    else:
        items.append(entry)
    _save(items)
    return {**queue_state(), "doc": doc, "position": position}


@router.delete("")
def clear_queue():
    _save([])
    return {**queue_state(), "cleared": True}


@router.delete("/{doc}")
def remove_item(doc: str):
    items = _items()
    at = _index(items, doc)
    if at < 0:
        raise HTTPException(404, "That document is not in the queue.")
    items.pop(at)
    _save(items)
    return {**queue_state(), "doc": doc}


@router.put("")
def update_queue(payload: dict):
    """Reorder (``docs``) and/or flip ``autoplay``. A reorder must keep the same documents."""
    if "autoplay" in payload:
        set_autoplay(bool(payload["autoplay"]))
    if "docs" in payload:
        try:
            ordered = apply_order(_items(), payload.get("docs"))
        except ValueError as exc:
            raise HTTPException(400, str(exc)) from exc
        _save(ordered)
    return queue_state()


@router.post("/advance")
def advance():
    """Take the head item off the queue and return it (the caller starts playing it)."""
    items = _items()
    if not items:
        return {**queue_state(), "item": None}
    head = items.pop(0)
    _save(items)
    meta = kit.store.doc_row(head["doc"])
    return {**queue_state(), "item": _row(head, meta) if meta else None}


# ---------------------------------------------------------------- next part

_MARK = re.compile(r"\b(part|chapter|chap|book|volume|vol|episode|ep|section|pt)\s*[.:#-]?\s*"
                   r"(\d{1,4}|[ivxlcdm]{1,7})\b", re.I)
_ALIAS = {"chap": "chapter", "vol": "volume", "ep": "episode", "pt": "part"}
_ROMAN = {"i": 1, "v": 5, "x": 10, "l": 50, "c": 100, "d": 500, "m": 1000}
_SKIP = ("translation", "translated", "translator", "conversation", "podcast", "interview",
         "discussion", "audiobook summary", "book summary", "recap")


def roman(text: str) -> int | None:
    """Value of a roman numeral, or None when the letters do not form one."""
    text = text.lower()
    if not text or any(ch not in _ROMAN for ch in text):
        return None
    total = 0
    for i, ch in enumerate(text):
        v = _ROMAN[ch]
        if i + 1 < len(text) and _ROMAN[text[i + 1]] > v:
            total -= v
        else:
            total += v
    return total if 0 < total < 4000 else None


def number(text: str) -> int | None:
    if text.isdigit():
        return int(text)
    return roman(text)


def _clean(text: str) -> str:
    return re.sub(r"[^a-z0-9]+", " ", text.lower()).strip()


def title_parts(title: str) -> tuple[str, int, str] | None:
    """(series base, number, marker) for a numbered title, or None."""
    matches = list(_MARK.finditer(title or ""))
    if not matches:
        return None
    m = matches[-1]
    n = number(m.group(2))
    if n is None:
        return None
    marker = _ALIAS.get(m.group(1).lower(), m.group(1).lower())
    pre, post = title[:m.start()], title[m.end():]
    if re.match(r"^\s*[:–—-]", post):  # a subtitle belongs to the part, not the series
        post = ""
    base = _clean(pre + " " + post)
    return base, n, marker


def source_parts(source: str) -> tuple[str, int] | None:
    """(url series root, number) when a source URL ends in a chapter/page number."""
    src = (source or "").strip()
    if not src.lower().startswith(("http://", "https://")):
        return None
    m = re.search(r"[?&#](?:chapter|chap|part|page|ch)=(\d{1,4})\s*$", src, re.I)
    if m:
        return src[:m.start()], int(m.group(1))
    m = re.search(r"^(.*?)(\d{1,4})/?$", src)
    if m and m.group(1).rstrip("/"):
        return m.group(1).rstrip("/"), int(m.group(2))
    return None


def _excluded(meta: dict) -> bool:
    title = (meta.get("title") or "").lower()
    if meta.get("kind") == "podcast" or any(word in title for word in _SKIP):
        return True
    extra = meta.get("extra") or {}
    if extra.get("translation") or extra.get("conversation") or extra.get("podcast"):
        return True
    return str(extra.get("relation") or "").lower() in ("translation", "conversation")


def next_part(rows: list[dict], doc_id: str) -> dict | None:
    """The library document that continues ``doc_id``, or None. Pure over library rows."""
    by_id = {r["id"]: r for r in rows if r.get("id")}
    cur = by_id.get(doc_id)
    if not cur:
        return None
    cur_title = title_parts(cur.get("title") or "")
    cur_src = source_parts(cur.get("source") or "")
    if not cur_title and not cur_src:
        return None

    best: tuple[tuple, dict] | None = None
    for cand in rows:
        if cand.get("id") == doc_id or _excluded(cand):
            continue
        if (cand.get("title") or "").strip().lower() == (cur.get("title") or "").strip().lower():
            continue
        score: tuple | None = None
        cand_title = title_parts(cand.get("title") or "")
        cand_src = source_parts(cand.get("source") or "")
        same_source = bool(cur.get("source")) and (cand.get("source") or "").strip() == (cur.get("source") or "").strip()
        if cur_title and cand_title:
            cbase, cnum, cmark = cand_title
            tbase, tnum, tmark = cur_title
            if cmark == tmark and cbase == tbase and cnum == tnum + 1:
                score = (0 if same_source else 1, cnum)
        if score is None and cur_src and cand_src:
            croot, cnum = cand_src
            troot, tnum = cur_src
            if croot == troot and cnum == tnum + 1:
                score = (2, cnum)
        if score is None:
            continue
        key = (score[0], score[1], -(cand.get("created") or 0))
        if best is None or key < best[0]:
            best = (key, cand)
    return best[1] if best else None


@router.get("/next-part/{doc}")
def next_part_route(doc: str):
    _known(doc)
    found = next_part(kit.store.list_docs(), doc)
    if not found:
        return {"next": None}
    return {"next": {k: found.get(k) for k in ("id", "title", "author", "kind", "minutes", "cover",
                                               "progress", "position")}}
