"""The feature kit: everything a Lorelei feature module may use.

A backend feature is one file ``lorelei/features/<name>.py`` that defines

    router = APIRouter(prefix="/api/<name>")   # its own routes, nobody else's
    WEB = True                                 # it ships web/assets/features/<name>.js
    WEB_CSS = False                            # and optionally <name>.css
    def setup(app): ...                        # optional: runs once at startup
    SCHEMA = "create table if not exists ..."  # optional: its own tables, prefixed with <name>_

Features never edit core files. They import from this module only, so the core can change
underneath them without breaking them.
"""
from __future__ import annotations

import asyncio
import json
import logging
import secrets
import time
from pathlib import Path
from typing import Any, Awaitable, Callable

import httpx

from . import engine, extract, fish, lang, segment, speech, store  # noqa: F401  (re-exported for features)
from .config import settings

log = logging.getLogger("lorelei.kit")

# ---------------------------------------------------------------- documents


def doc(doc_id: str) -> tuple[dict, dict]:
    """(meta, body) for a document, or raise KeyError."""
    meta = store.doc_row(doc_id)
    body = store.load_body(doc_id) if meta else None
    if not meta or not body:
        raise KeyError(doc_id)
    return meta, body


def doc_text(body: dict, limit: int = 60000, *, with_headings: bool = True) -> str:
    """The readable text of a document (skipped paragraphs left out), truncated to ``limit`` chars."""
    parts: list[str] = []
    total = 0
    for p in body["paras"]:
        if p.get("skip"):
            continue
        t = (("\n## " + p["text"]) if with_headings else p["text"]) if p["kind"] == "h" else p["text"]
        parts.append(t)
        total += len(t)
        if total > limit:
            parts.append("\n[document truncated]")
            break
    return "\n\n".join(parts)


def save_new_doc(d: extract.Doc, extra: dict | None = None) -> dict:
    """Segment and store a new document (``extract.Doc``); returns its library row."""
    body = segment.build(d, settings.segment_chars)
    if not body["segments"]:
        raise extract.ImportError_("Nothing to read in that document.")
    doc_id = store.new_id(d.title)
    extra = dict(extra or {})
    if not extra.get("lang"):
        extra["lang"] = lang.detect(" ".join(s["text"] for s in body["segments"][:400]))
    cover = ""
    if d.cover:
        ext = (d.cover_ext or "jpg").lower()
        ext = ext if ext in ("jpg", "jpeg", "png", "webp", "gif") else "jpg"
        cover = f"{doc_id}.{ext}"
        (settings.data_dir / "covers").mkdir(parents=True, exist_ok=True)
        (settings.data_dir / "covers" / cover).write_bytes(d.cover)
    meta = {"title": d.title[:200] or "Untitled", "author": d.author[:200], "kind": d.kind, "source": d.source,
            "cover": cover, "created": time.time(), "extra": extra}
    store.save_doc(doc_id, meta, body)
    row = store.doc_row(doc_id)
    if row is None:
        raise RuntimeError("The document was saved but could not be read back.")
    return row


def update_doc_body(doc_id: str, body: dict) -> None:
    """Replace a document's body (e.g. after assigning speaker roles). Keeps meta, recounts segments."""
    meta = store.doc_row(doc_id)
    if not meta:
        raise KeyError(doc_id)
    for i, s in enumerate(body["segments"]):
        s["i"] = i
    body["chars"] = sum(len(s["text"]) for s in body["segments"])
    body["minutes"] = round(body["chars"] / 15 / 60, 1)
    m = {"title": meta["title"], "author": meta["author"], "kind": meta["kind"], "source": meta["source"],
         "cover": (meta["cover"] or "").rsplit("/", 1)[-1], "created": meta["created"], "voice": meta["voice"] or "",
         "extra": meta["extra"]}
    store.save_doc(doc_id, m, body)


def set_doc_extra(doc_id: str, **values: Any) -> dict:
    """Merge keys into a document's ``extra`` JSON (per-document feature state lives here)."""
    meta = store.doc_row(doc_id)
    if not meta:
        raise KeyError(doc_id)
    extra = dict(meta.get("extra") or {})
    extra.update(values)
    with store.tx() as c:
        c.execute("update docs set extra = ? where id = ?", (json.dumps(extra), doc_id))
    return extra


# ---------------------------------------------------------------- LLM (any OpenAI-compatible endpoint)


class LLMError(RuntimeError):
    pass


async def llm(messages: list[dict] | str, *, json_mode: bool = False, max_tokens: int = 4000,
              temperature: float = 0.4, timeout: float = 240, model: str | None = None) -> str:
    """One chat completion through the configured gateway. Returns the text content."""
    if not settings.llm_key:
        raise LLMError("No LLM key is configured (LORELEI_LLM_KEY).")
    if isinstance(messages, str):
        messages = [{"role": "user", "content": messages}]
    payload: dict = {"model": model or settings.llm_model, "messages": messages, "temperature": temperature,
                     "max_tokens": max_tokens}
    if json_mode:
        payload["response_format"] = {"type": "json_object"}
    last = ""
    async with httpx.AsyncClient(timeout=httpx.Timeout(timeout, connect=15)) as c:
        for attempt in range(3):
            try:
                r = await c.post(f"{settings.llm_base}/chat/completions", json=payload,
                                 headers={"Authorization": f"Bearer {settings.llm_key}"})
            except httpx.TransportError as exc:
                last = f"network: {type(exc).__name__}"
                await asyncio.sleep(1.5 * (attempt + 1))
                continue
            if r.status_code == 200:
                try:
                    return r.json()["choices"][0]["message"].get("content") or ""
                except (KeyError, IndexError, ValueError):
                    last = "malformed response"
                    continue
            last = f"HTTP {r.status_code}: {r.text[:200]}"
            if r.status_code == 400 and "response_format" in payload:
                payload.pop("response_format", None)
                continue
            if r.status_code in (429, 500, 502, 503, 504):
                await asyncio.sleep(2.0 * (attempt + 1))
                continue
            break
    raise LLMError(last or "The language model did not answer.")


async def llm_json(messages: list[dict] | str, **kw) -> Any:
    """Like ``llm`` but parses the first JSON object or array in the answer."""
    text = await llm(messages, json_mode=True, **kw)
    return parse_json(text)


def parse_json(text: str) -> Any:
    text = text.strip()
    if text.startswith("```"):
        text = text.strip("`")
        text = text.split("\n", 1)[1] if "\n" in text else text
    for opener, closer in (("{", "}"), ("[", "]")):
        a, b = text.find(opener), text.rfind(closer)
        if a >= 0 and b > a:
            try:
                return json.loads(text[a:b + 1])
            except json.JSONDecodeError:
                continue
    raise LLMError("The model did not return JSON.")


# ---------------------------------------------------------------- background jobs


def start_job(kind: str, doc_id: str | None, work: Callable[[Callable[..., None]], Awaitable[str]]) -> str:
    """Run ``work(progress)`` in the background; ``progress(detail, fraction)`` updates the job.

    ``work`` returns the job result string (a doc id, a URL...). Poll with ``GET /api/jobs/{id}``.
    """
    job_id = f"{kind[:6]}-{secrets.token_hex(4)}"
    store.put_job(job_id, doc_id, kind, "queued", "Queued", 0.02)

    def progress(detail: str, fraction: float = 0.5, status: str = "working") -> None:
        store.put_job(job_id, doc_id, kind, status, detail[:300], max(0.0, min(0.99, fraction)))

    async def run():
        try:
            result = await work(progress)
            store.put_job(job_id, doc_id, kind, "done", "Ready", 1.0, str(result or ""))
        except Exception as exc:  # the job row carries the error to the UI
            log.exception("%s job failed", kind)
            store.put_job(job_id, doc_id, kind, "error", str(exc)[:300], 1.0)

    t = asyncio.create_task(run())
    _jobs.add(t)
    t.add_done_callback(_jobs.discard)
    return job_id


_jobs: set[asyncio.Task] = set()

# ---------------------------------------------------------------- feature storage


def feature_dir(name: str) -> Path:
    """A private folder under data/ for one feature's files."""
    p = settings.data_dir / "features" / name
    p.mkdir(parents=True, exist_ok=True)
    return p


def kv_get(feature: str, key: str, default: Any = None) -> Any:
    row = store.one("select v from settings where k = ?", f"{feature}:{key}")
    return json.loads(row["v"]) if row else default


def kv_set(feature: str, key: str, value: Any) -> None:
    with store.tx() as c:
        c.execute("insert or replace into settings (k, v) values (?, ?)", (f"{feature}:{key}", json.dumps(value)))


def execute_schema(sql: str) -> None:
    with store._lock:  # noqa: SLF001
        store.conn().executescript(sql)


# ---------------------------------------------------------------- audio helpers


async def segment_entry(doc_id: str, i: int, voice: str | None = None) -> dict:
    """The audio entry for one segment (synthesizes it if needed)."""
    meta, body = doc(doc_id)
    v = voice or meta.get("voice") or store.get_settings()["voice"]
    return await engine.segment_audio(body, i, v, speakers=speakers_for(meta))


def speakers_for(meta: dict) -> list[str] | None:
    """Voices indexed by segment ``role`` for documents with a cast (podcasts, character voices)."""
    extra = meta.get("extra") or {}
    if meta["kind"] == "podcast":
        h = extra.get("hosts")
        return h if isinstance(h, list) and len(h) >= 2 else store.get_settings()["podcast_voices"]
    cast = extra.get("cast")
    if isinstance(cast, dict) and cast.get("enabled") and isinstance(cast.get("voices"), list) and cast["voices"]:
        return cast["voices"]
    return None
