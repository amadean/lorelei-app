"""Pronunciations: fix a word while listening, keep it per book or everywhere.

The reader's word menu opens a sheet that asks for a respelling ("Filby" -> "Fill-bee").
Preview renders the containing sentence with the replacement through Fish and serves it
from this router, cached by content hash. "Everywhere" merges the pair into the core
lexicon (the same rows ``speech.prepare`` reads), which is what actually changes playback.
"Every book" is stored per document here; the shared engine has no per-document lexicon
yet, so those entries are kept for the core to pick up (see the report).

The "Names" tab lists the words in this book most likely to be mispronounced.
"""
from __future__ import annotations

import asyncio
import hashlib
import re
import time

from fastapi import APIRouter, HTTPException
from fastapi.responses import FileResponse
from pydantic import BaseModel

from .. import kit

TITLE = "Pronunciations"
WEB = True
WEB_CSS = True

SCHEMA = """
create table if not exists pronounce_book (
    doc text not null,
    word text not null,
    say text not null,
    created real not null,
    primary key (doc, word)
);
create table if not exists pronounce_clips (
    key text primary key,
    file text not null,
    duration real not null default 0,
    voice text not null default '',
    created real not null
);
"""

router = APIRouter(prefix="/api/pronounce")

MAX_TEXT = 600
MAX_CANDIDATES = 120

# ---------------------------------------------------------------- words and sentences

_EDGE = re.compile(r"^[^\w]+|[^\w]+$", re.UNICODE)
_TOKEN = re.compile(r"\S+", re.UNICODE)
_DIGITS = re.compile(r"\d")
_NUMBER = re.compile(r"[\d][\d.,:/\u2013\-]*[%\u00b0]?", re.UNICODE)
_ACRONYM = re.compile(r"[A-Z][A-Z0-9&.\-]{1,7}s?")

# A period after one of these does not end a sentence ("Mr. Bennet" is one sentence).
_ABBREV = {
    "mr", "mrs", "ms", "dr", "st", "prof", "sr", "jr", "vs", "etc", "eg", "ie", "no", "fig", "ch",
    "vol", "p", "pp", "mt", "capt", "col", "gen", "lt", "rev", "hon", "messrs", "mme", "mlle",
}

# Capitalized words that are almost never a name worth teaching the voice.
_COMMON = {
    "i", "i'm", "i've", "i'll", "i'd", "a", "an", "the", "and", "but", "or", "if", "it", "he", "she",
    "they", "we", "you", "my", "his", "her", "their", "our", "this", "that", "these", "those", "there",
    "then", "than", "when", "what", "who", "whom", "why", "how", "so", "as", "at", "in", "on", "of",
    "to", "for", "with", "from", "by", "not", "no", "yes", "oh", "well", "now", "just", "one", "two",
    "three", "never", "nothing", "every", "some", "all", "any", "do", "did", "does", "is", "are", "was",
    "were", "be", "been", "has", "have", "had", "will", "would", "can", "could", "should", "may",
    "might", "must", "shall", "yet", "still", "only", "even", "also", "again", "once", "here", "where",
    "while", "after", "before", "because", "though", "although", "however", "perhaps", "maybe",
    "indeed", "course", "anyway", "somehow", "suddenly", "presently", "meanwhile", "besides", "toward",
}

_UNITS = {
    "kg", "km", "cm", "mm", "mi", "mph", "kph", "ft", "lb", "lbs", "oz", "mg", "ml", "years", "year",
    "days", "hours", "minutes", "seconds", "ad", "bc", "am", "pm", "%", "\u00b0c", "\u00b0f",
}

_KIND_WEIGHT = {"diacritic": 1.7, "acronym": 1.4, "number": 1.2, "title": 0.7, "name": 1.0}
_KIND_LABEL = {"diacritic": "accented", "acronym": "acronym", "number": "number", "title": "title",
               "name": "name"}


def clean_word(raw: str) -> str:
    """The word without surrounding punctuation, as the reader should show it."""
    return _EDGE.sub("", str(raw or "")).strip()


def _is_stop(t: str, i: int) -> bool:
    """Does ``t[i]`` end a sentence? A period after a title does not."""
    ch = t[i]
    if ch in "!?\u2026\n":
        return True
    if ch == ".":
        return _prev_word(t, i + 1) not in _ABBREV
    return False


def sentence_at(text: str, start: int, end: int = 0, limit: int = 300) -> str:
    """The sentence around ``text[start:end]``, whitespace collapsed."""
    t = str(text or "")
    if not t:
        return ""
    start = max(0, min(start, len(t) - 1))
    s = start
    while s > 0 and not _is_stop(t, s - 1) and start - s < limit:
        s -= 1
    e = max(end, start)
    while e < len(t) and not _is_stop(t, e) and e - start < limit:
        e += 1
    if e < len(t) and t[e] in ".!?":
        e += 1
    return re.sub(r"\s+", " ", t[s:e]).strip()


def _prev_word(text: str, i: int) -> str:
    j = i - 1
    while j >= 0 and text[j].isspace():
        j -= 1
    while j >= 0 and not text[j].isspace():
        j -= 1
    return clean_word(text[j + 1:i]).lower()


def _at_sentence_start(text: str, i: int) -> bool:
    j = i - 1
    while j >= 0 and text[j].isspace():
        j -= 1
    if j < 0:
        return True
    ch = text[j]
    if ch in "!?\u2026:;\u2014\u2013":
        return True
    if ch == ".":
        return _prev_word(text, i) not in _ABBREV
    if ch in "\"'\u201d\u2019)":
        k = j
        while k >= 0 and text[k] in "\"'\u201d\u2019)":
            k -= 1
        if k >= 0 and text[k] in ".!?":
            return text[k] != "." or _prev_word(text, k) not in _ABBREV
    return False


def _kind(core: str, raw: str, at_start: bool, next_token: str) -> str | None:
    if _DIGITS.search(core) and _NUMBER.fullmatch(core):
        inner = core.strip("%\u00b0")
        if re.search(r"[\d][.,:/]", inner) or next_token.lower() in _UNITS:
            return "number"
        return None
    letters = [c for c in core if c.isalpha()]
    if len(letters) < 2:
        return None
    if any(ord(c) > 127 and c.isalpha() for c in core):
        return "diacritic"
    if _ACRONYM.fullmatch(core) and sum(1 for c in core if c.isupper()) >= 2:
        return "acronym"
    if raw.endswith(".") and core.lower() in _ABBREV and core[:1].isupper():
        return "title"
    if core[0].isupper() and not at_start and core.lower() not in _COMMON:
        return "name"
    return None


def find_candidates(text: str, limit: int = MAX_CANDIDATES) -> list[dict]:
    """Words in ``text`` worth a pronunciation, most likely first.

    Capitalized words that are not at the start of a sentence, all-caps acronyms, words
    with diacritics and numbers with units. Ranked by how often they occur, weighted by kind.
    """
    t = str(text or "")
    tokens = list(_TOKEN.finditer(t))
    found: dict[str, dict] = {}
    for idx, m in enumerate(tokens):
        raw = m.group(0)
        core = clean_word(raw)
        if not core:
            continue
        nxt = tokens[idx + 1].group(0) if idx + 1 < len(tokens) else ""
        kind = _kind(core, raw, _at_sentence_start(t, m.start()), clean_word(nxt))
        if not kind:
            continue
        key = core.casefold()
        hit = found.get(key)
        if hit:
            hit["count"] += 1
            continue
        found[key] = {"word": core, "count": 1, "kind": kind,
                      "sample": sentence_at(t, m.start(), m.end())}
    items = list(found.values())
    for it in items:
        it["score"] = round(it["count"] * _KIND_WEIGHT.get(it["kind"], 1.0), 2)
        it["reason"] = _KIND_LABEL.get(it["kind"], it["kind"])
    items.sort(key=lambda x: (-x["score"], -x["count"], x["word"].casefold()))
    return items[:max(1, limit)]


def merge_lexicon(base: dict, updates: dict) -> dict:
    """``base`` with ``updates`` written over it; nothing already there is lost."""
    out: dict[str, str] = {}
    for k, v in (base or {}).items():
        k, v = str(k).strip(), str(v).strip()
        if k and v:
            out[k] = v
    for k, v in (updates or {}).items():
        k, v = str(k).strip(), str(v).strip()
        if k and v:
            out[k] = v
    return out


# ---------------------------------------------------------------- storage

def _doc(doc_id: str) -> tuple[dict, dict]:
    try:
        return kit.doc(doc_id)
    except KeyError:
        raise HTTPException(404, "No such document.") from None


def _book(doc_id: str) -> dict[str, str]:
    rows = kit.store.q("select word, say from pronounce_book where doc = ? order by word", doc_id)
    return {r["word"]: r["say"] for r in rows}


def _voice_for(meta: dict) -> str:
    return meta.get("voice") or kit.store.get_settings()["voice"]


_cand_cache: dict[str, tuple[str, list[dict]]] = {}
_lex_lock = asyncio.Lock()


def _signature(body: dict) -> str:
    paras = body.get("paras") or []
    head = "".join(p.get("text", "")[:60] for p in paras[:8])
    return f"{body.get('chars') or 0}|{len(body.get('segments') or [])}|{hashlib.sha1(head.encode()).hexdigest()[:12]}"


# ---------------------------------------------------------------- routes

def _prose(body: dict, limit: int = 400000) -> str:
    """The running text of a document, without headings or skipped paragraphs."""
    parts: list[str] = []
    total = 0
    for p in body.get("paras") or []:
        if p.get("skip") or p.get("kind") == "h":
            continue
        t = p.get("text") or ""
        parts.append(t)
        total += len(t)
        if total > limit:
            break
    return "\n".join(parts)


@router.get("/{doc}/candidates")
async def candidates(doc: str):
    """Tricky words in this book, cached until the document text changes."""
    _, body = _doc(doc)
    sig = _signature(body)
    hit = _cand_cache.get(doc)
    if hit and hit[0] == sig:
        return {"doc": doc, "items": hit[1], "cached": True}
    items = find_candidates(_prose(body))
    if len(_cand_cache) > 64:
        _cand_cache.clear()
    _cand_cache[doc] = (sig, items)
    return {"doc": doc, "items": items, "cached": False}


class SayPair(BaseModel):
    word: str
    say: str


@router.put("/global")
async def put_global(e: SayPair):
    """Add one word to the shared lexicon, keeping every entry already in it."""
    word, say = clean_word(e.word), e.say.strip()[:200]
    if not word or not say:
        raise HTTPException(400, "Send the word and how it should sound.")
    async with _lex_lock:  # read-merge-write must not interleave with another save
        merged = merge_lexicon(kit.store.lexicon(), {word: say})
        kit.store.put_lexicon(merged)  # the same write core's PUT /api/lexicon does
    return {"lexicon": kit.store.lexicon(), "word": word, "say": say}


class PreviewReq(BaseModel):
    doc: str
    word: str
    say: str = ""
    text: str = ""


@router.post("/preview")
async def preview(req: PreviewReq):
    """Speak the sentence around the word with the respelling in place. Cached by hash."""
    meta, _ = _doc(req.doc)
    word = clean_word(req.word)
    say = req.say.strip()[:200]
    if not word:
        raise HTTPException(400, "Send the word to fix.")
    shown = re.sub(r"\s+", " ", (req.text or "").strip())[:MAX_TEXT] or word
    sp = kit.speech.prepare(shown, {word: say} if say else {})
    voice = _voice_for(meta)
    key = hashlib.sha256(f"pron|{voice}|{sp.text}".encode()).hexdigest()[:32]
    name = f"{key}.mp3"
    path = kit.feature_dir("pronounce") / name
    row = kit.store.one("select * from pronounce_clips where key = ?", key)
    if not row or not path.is_file():
        try:
            res = await kit.fish.synthesize(sp.text, voice)
        except kit.fish.FishError as exc:
            raise HTTPException(502, str(exc)[:240]) from exc
        path.write_bytes(res.audio)
        with kit.store.tx() as c:
            c.execute("insert or replace into pronounce_clips (key, file, duration, voice, created) "
                      "values (?,?,?,?,?)", (key, name, float(res.duration or 0), voice, time.time()))
        duration = float(res.duration or 0)
    else:
        duration = float(row["duration"] or 0)
    return {"url": f"/api/pronounce/clip/{name}", "duration": round(duration, 3),
            "spoken": sp.text, "changed": sp.text != shown, "word": word, "say": say}


@router.get("/clip/{name}")
async def clip(name: str):
    if not re.fullmatch(r"[0-9a-f]{32}\.mp3", name):
        raise HTTPException(400, "Bad clip name.")
    p = kit.feature_dir("pronounce") / name
    if not p.is_file():
        raise HTTPException(404, "Not found.")
    return FileResponse(p, media_type="audio/mpeg", headers={"Cache-Control": "private, max-age=86400"})


@router.get("/{doc}/lexicon")
async def doc_lexicon(doc: str):
    _doc(doc)
    return {"book": _book(doc), "global": kit.store.lexicon()}


@router.put("/{doc}/book")
async def put_book(doc: str, e: SayPair):
    _doc(doc)
    word, say = clean_word(e.word), e.say.strip()[:200]
    if not word or not say:
        raise HTTPException(400, "Send the word and how it should sound.")
    with kit.store.tx() as c:
        c.execute("insert or replace into pronounce_book (doc, word, say, created) values (?,?,?,?)",
                  (doc, word, say, time.time()))
    return {"book": _book(doc), "word": word, "say": say}


@router.delete("/{doc}/book/{word}")
async def del_book(doc: str, word: str):
    _doc(doc)
    with kit.store.tx() as c:
        c.execute("delete from pronounce_book where doc = ? and word = ?", (doc, clean_word(word)))
    return {"book": _book(doc)}
