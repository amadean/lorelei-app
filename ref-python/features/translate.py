"""Translate: listen to any document in another language, or read it bilingually.

Two results from one job:

* ``new`` builds a second library document, "Title (Spanish)", with the same chapters, the
  headings translated, skip flags kept and the most popular Fish voice for that language.
* ``bilingual`` keeps the translation beside the original, one translated paragraph per
  original paragraph, in ``data/features/translate/<doc>-<lang>.json``.

Paragraphs are translated in batches of 25. Every batch must come back with exactly one
translation per input paragraph, in order; a bad answer is retried once with a stricter
prompt and, if it is still wrong, the batch is split in half and each half is translated
again. A gateway failure fails the job instead of being mistaken for a bad translation.
"""
from __future__ import annotations

import asyncio
import json
import time
from pathlib import Path

from fastapi import APIRouter, HTTPException
from pydantic import BaseModel

from .. import extract, kit

TITLE = "Translate"
WEB = True
WEB_CSS = True

router = APIRouter(prefix="/api/translate")

BATCH = 25
MAX_CHAPTERS = 60
LANG_TTL = 6 * 3600

# Fish voice languages this app offers, most used first. Only codes Fish actually answers for
# are listed by /languages (each is probed live and carries a sample voice).
LANGUAGES: dict[str, str] = {
    "en": "English", "es": "Spanish", "fr": "French", "de": "German", "it": "Italian",
    "pt": "Portuguese", "hi": "Hindi", "ja": "Japanese", "ko": "Korean", "zh": "Chinese",
    "ar": "Arabic", "ru": "Russian", "nl": "Dutch", "pl": "Polish", "tr": "Turkish",
    "id": "Indonesian", "vi": "Vietnamese", "th": "Thai", "sv": "Swedish", "uk": "Ukrainian",
    "cs": "Czech", "el": "Greek", "he": "Hebrew", "fa": "Persian", "ms": "Malay",
    "tl": "Filipino", "bn": "Bengali", "ur": "Urdu", "ta": "Tamil",
}


class TranslateError(RuntimeError):
    """A message the user can act on."""


# ---------------------------------------------------------------- languages


def resolve_lang(value: str) -> tuple[str, str]:
    """(code, English name) for a code or a name the user typed; 400 when Fish cannot voice it."""
    raw = (value or "").strip().lower()
    if not raw:
        raise HTTPException(400, "Pick a language.")
    if raw in LANGUAGES:
        return raw, LANGUAGES[raw]
    for code, name in LANGUAGES.items():
        if name.lower() == raw:
            return code, name
    raise HTTPException(400, f"“{value}” is not a language this app has a voice for.")


_LANG_CACHE: dict = {"at": 0.0, "items": []}


async def language_list(fresh: bool = False) -> list[dict]:
    """Every language Fish has a voice for, each with a sample voice (cached for a few hours)."""
    now = time.time()
    if not fresh and _LANG_CACHE["items"] and now - float(_LANG_CACHE["at"]) < LANG_TTL:
        return _LANG_CACHE["items"]
    stored = kit.kv_get("translate", "languages")
    if not fresh and isinstance(stored, dict) and stored.get("items") and now - float(stored.get("at") or 0) < LANG_TTL:
        _LANG_CACHE.update(at=float(stored["at"]), items=stored["items"])
        return stored["items"]
    sem = asyncio.Semaphore(6)

    async def one(code: str, name: str):
        async with sem:
            try:
                d = await asyncio.wait_for(kit.fish.voices(language=code, size=1), 25)
            except Exception:
                return None
        items = d.get("items") or []
        if not items:
            return None
        v = items[0]
        return {"code": code, "name": name, "voices": int(d.get("total") or 0),
                "voice": {"id": v.get("id"), "title": v.get("title"), "lang": v.get("lang") or [code],
                          "sample": v.get("sample"), "cover": v.get("cover")}}

    got = await asyncio.gather(*(one(c, n) for c, n in LANGUAGES.items()))
    items = [g for g in got if g]
    if items:
        _LANG_CACHE.update(at=now, items=items)
        kit.kv_set("translate", "languages", {"at": now, "items": items})
    return items


async def top_voice(code: str, name: str) -> dict:
    """The most used Fish voice for a language (Fish sorts by task count)."""
    try:
        d = await kit.fish.voices(language=code, size=1)
    except Exception as exc:
        raise TranslateError(f"Fish voices are not answering ({type(exc).__name__}).") from exc
    items = d.get("items") or []
    if not items:
        raise TranslateError(f"Fish has no voice for {name}.")
    return items[0]


@router.get("/languages")
async def languages():
    items = await language_list()
    return {"languages": items}


# ---------------------------------------------------------------- prompts and one batch

SYSTEM = ("You are a careful literary translator. Translate the document's text into {lang}. "
          "Keep the meaning, tone and punctuation of every paragraph. Keep names, numbers and "
          "quoted speech unchanged. Translate headings as headings. Never add, drop, merge or "
          "split paragraphs. Answer with JSON only.")


def build_messages(texts: list[str], lang_name: str, *, strict: bool = False) -> list[dict]:
    """The chat messages for one batch: the paragraphs as a JSON array, one answer each."""
    body = json.dumps(texts, ensure_ascii=False)
    user = (f"Translate these {len(texts)} paragraphs into {lang_name}.\n{body}\n"
            f'Return a JSON object {{"translations": [...]}} with exactly {len(texts)} strings, '
            "one per paragraph, in the same order.")
    if strict:
        user += ("\nYour previous answer did not have exactly the right number of translations. "
                 "Return one translated string for every paragraph above, in the same order, "
                 "and nothing else.")
    return [{"role": "system", "content": SYSTEM.format(lang=lang_name)},
            {"role": "user", "content": user}]


def coerce(data, n: int) -> list[str] | None:
    """Exactly ``n`` non-empty strings from a model answer, or None (wrong count/order/shape)."""
    if isinstance(data, dict):
        for key in ("translations", "translation", "items", "paragraphs", "result"):
            if isinstance(data.get(key), list):
                data = data[key]
                break
        else:
            return None
    if not isinstance(data, list) or len(data) != n:
        return None
    out: list[str] = []
    for item in data:
        if isinstance(item, dict):
            item = item.get("text") or item.get("translation") or ""
        if not isinstance(item, str):
            return None
        item = item.strip()
        if not item:
            return None
        out.append(item)
    return out


def _budget(texts: list[str]) -> int:
    return min(8000, max(1200, int(sum(len(t) for t in texts) * 1.1) + 400))


async def translate_batch(texts: list[str], lang_name: str, *, strict: bool = False) -> list[str]:
    """One batch translated: retry once with a stricter prompt, then split the batch in half."""
    if not texts:
        return []
    data = None
    try:
        data = await kit.llm_json(build_messages(texts, lang_name, strict=strict), max_tokens=_budget(texts))
    except kit.LLMError as exc:
        msg = str(exc)
        # A wrong/absent JSON answer is worth another try; a dead gateway is not worth 100 calls.
        if not any(s in msg for s in ("JSON", "malformed", "did not return")):
            raise TranslateError(msg[:200]) from exc
    out = coerce(data, len(texts))
    if out:
        return out
    if not strict:
        return await translate_batch(texts, lang_name, strict=True)
    if len(texts) > 1:
        mid = len(texts) // 2
        return (await translate_batch(texts[:mid], lang_name)) + (await translate_batch(texts[mid:], lang_name))
    raise TranslateError(f"The model would not translate a paragraph into {lang_name}. Try again.")


# ---------------------------------------------------------------- document plumbing


def _doc(doc_id: str) -> tuple[dict, dict]:
    try:
        return kit.doc(doc_id)
    except KeyError:
        raise HTTPException(404, "That document is not in the library.") from None


def chapter_spans(body: dict) -> list[tuple[int, int]]:
    """(first para, one past last para) for every chapter, in order."""
    chs = body["chapters"]
    out = []
    for c, ch in enumerate(chs):
        p1 = chs[c + 1]["para"] if c + 1 < len(chs) else len(body["paras"])
        out.append((int(ch["para"]), int(p1)))
    return out


def collect_items(body: dict, spans: list[tuple[int, int]]) -> list[tuple[str, str]]:
    """(key, text) for the chapter titles and every readable paragraph in those chapters."""
    items: list[tuple[str, str]] = []
    for c, (p0, p1) in enumerate(spans):
        title = (body["chapters"][c].get("title") or "").strip()
        if title:
            items.append((f"t{c}", title))
        for p in range(p0, p1):
            para = body["paras"][p]
            if para.get("skip"):
                continue  # shown dimmed and never read, so it is left in its own language
            text = (para.get("text") or "").strip()
            if text:
                items.append((f"p{p}", text))
    return items


def _data_dir() -> Path:
    return kit.feature_dir("translate").parent.parent


def _cover(meta: dict) -> tuple[bytes | None, str]:
    name = (meta.get("cover") or "").rsplit("/", 1)[-1]
    if not name or any(ch not in "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789.-_" for ch in name):
        return None, "jpg"
    p = _data_dir() / "covers" / name
    try:
        return p.read_bytes(), (p.suffix.lstrip(".").lower() or "jpg")
    except OSError:
        return None, "jpg"


def build_doc(meta: dict, body: dict, spans: list[tuple[int, int]], out: dict[str, str],
              lang_name: str) -> extract.Doc:
    """A translated copy of the document: same chapters and paragraphs, headings translated."""
    chapters: list[extract.Chapter] = []
    for c, ch in enumerate(body["chapters"]):
        p0, p1 = spans[c]
        blocks = []
        for p in range(p0, p1):
            para = body["paras"][p]
            text = out.get(f"p{p}") or para.get("text") or ""
            blocks.append(extract.Block(para.get("kind") or "p", text, skip=bool(para.get("skip")),
                                        role=para.get("role")))
        if blocks:
            chapters.append(extract.Chapter(out.get(f"t{c}") or ch.get("title") or "", blocks))
    cover, ext = _cover(meta)
    return extract.Doc(title=f"{meta['title']} ({lang_name})"[:200], author=meta.get("author") or "",
                       kind=meta.get("kind") or "text", source=meta.get("source") or "",
                       cover=cover, cover_ext=ext, chapters=chapters)


def bilingual_path(doc_id: str, code: str) -> Path:
    return kit.feature_dir("translate") / f"{doc_id}-{code}.json"


def _available(doc_id: str) -> list[dict]:
    out = []
    for p in sorted(kit.feature_dir("translate").glob(f"{doc_id}-*.json")):
        try:
            d = json.loads(p.read_text(encoding="utf-8"))
        except (OSError, ValueError):
            continue
        out.append({"lang": d.get("lang") or p.stem.rsplit("-", 1)[-1],
                    "language": d.get("language") or "", "created": d.get("created") or 0,
                    "count": len(d.get("paras") or {})})
    out.sort(key=lambda it: -(it.get("created") or 0))
    return out


# ---------------------------------------------------------------- the job


def _work(doc_id: str, code: str, name: str, mode: str, chapters: int):
    async def work(progress) -> str:
        meta, body = kit.doc(doc_id)
        all_spans = chapter_spans(body)
        spans = all_spans[:chapters]
        items = collect_items(body, spans)
        if not items:
            raise TranslateError("There is no text to translate in those chapters.")
        progress(f"Translating {len(items)} paragraphs into {name}", 0.04)
        out: dict[str, str] = {}
        done = 0
        for i in range(0, len(items), BATCH):
            batch = items[i:i + BATCH]
            progress(f"Translating paragraphs {done + 1} to {done + len(batch)} of {len(items)}",
                     0.04 + 0.86 * done / len(items))
            translated = await translate_batch([t for _, t in batch], name)
            for (key, _), text in zip(batch, translated):
                out[key] = text
            done += len(batch)
        if mode == "bilingual":
            progress("Saving the bilingual text", 0.95)
            payload = {"doc": doc_id, "lang": code, "language": name, "title": meta["title"],
                       "created": time.time(), "chapters": len(spans),
                       "titles": {k[1:]: v for k, v in out.items() if k.startswith("t")},
                       "paras": {k[1:]: v for k, v in out.items() if k.startswith("p")}}
            path = bilingual_path(doc_id, code)
            tmp = path.with_suffix(".tmp")
            tmp.write_text(json.dumps(payload, ensure_ascii=False), encoding="utf-8")
            tmp.replace(path)
            return doc_id
        progress("Choosing the voice and building the new document", 0.93)
        voice = await top_voice(code, name)
        doc = build_doc(meta, body, all_spans, out, name)
        row = await asyncio.to_thread(kit.save_new_doc, doc, {"lang": code, "source_doc": doc_id,
                                                              "language": name})
        await asyncio.to_thread(kit.store.update_doc, row["id"], voice=voice["id"])
        await asyncio.to_thread(kit.set_doc_extra, row["id"], voice_title=voice.get("title") or "")
        return row["id"]

    return work


class Req(BaseModel):
    lang: str = ""
    mode: str = "new"
    chapters: int = 3


@router.post("/{doc_id}")
async def start(doc_id: str, req: Req):
    meta, body = _doc(doc_id)
    code, name = resolve_lang(req.lang)
    mode = (req.mode or "new").strip().lower()
    if mode not in ("new", "bilingual"):
        raise HTTPException(400, "Choose a new document or a bilingual copy.")
    total = len(body["chapters"])
    if not total or not body["paras"]:
        raise HTTPException(422, "This document has no chapters to translate.")
    chapters = max(1, min(int(req.chapters or 1), min(total, MAX_CHAPTERS)))
    job = kit.start_job("translate", doc_id, _work(doc_id, code, name, mode, chapters))
    return {"job": job, "lang": code, "language": name, "mode": mode, "chapters": chapters, "of": total}


@router.get("/{doc_id}/bilingual")
async def get_bilingual(doc_id: str, lang: str = ""):
    _doc(doc_id)
    if not lang.strip():
        return {"doc": doc_id, "available": _available(doc_id)}
    code, name = resolve_lang(lang)
    path = bilingual_path(doc_id, code)
    if not path.exists():
        raise HTTPException(404, f"There is no {name} translation of this document yet.")
    try:
        return json.loads(path.read_text(encoding="utf-8"))
    except (OSError, ValueError) as exc:
        raise HTTPException(500, "That translation file could not be read.") from exc


@router.delete("/{doc_id}/bilingual")
async def delete_bilingual(doc_id: str, lang: str = ""):
    _doc(doc_id)
    code, _ = resolve_lang(lang)
    path = bilingual_path(doc_id, code)
    removed = path.exists()
    path.unlink(missing_ok=True)
    return {"ok": True, "doc": doc_id, "lang": code, "removed": removed}
