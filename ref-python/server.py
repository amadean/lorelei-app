"""HTTP API and static app."""
from __future__ import annotations

import asyncio
import hashlib
import hmac
import json
import logging
import mimetypes
import re
import secrets
import shutil
import subprocess
import tempfile
import time
from contextlib import asynccontextmanager
from pathlib import Path

from fastapi import FastAPI, File, Form, HTTPException, Request, UploadFile
from fastapi.responses import FileResponse, HTMLResponse, JSONResponse, RedirectResponse, Response, StreamingResponse
from fastapi.staticfiles import StaticFiles
from pydantic import BaseModel

from . import __version__, engine, extract, fish, lang, podcast, segment, store
from .config import settings

log = logging.getLogger("lorelei")
logging.basicConfig(level=logging.INFO, format="%(asctime)s %(levelname)s %(name)s: %(message)s")

MAX_UPLOAD = 80 * 1024 * 1024
_tasks: set[asyncio.Task] = set()


def _spawn(coro) -> asyncio.Task:
    t = asyncio.create_task(coro)
    _tasks.add(t)
    t.add_done_callback(_tasks.discard)
    return t


@asynccontextmanager
async def lifespan(app: FastAPI):
    settings.ensure()
    (settings.data_dir / "covers").mkdir(exist_ok=True)
    store.conn()
    log.info("Lorelei %s: data=%s web=%s fish_key=%s llm=%s", __version__, settings.data_dir, settings.web_dir,
             "set" if settings.fish_key else "MISSING", "set" if settings.llm_key else "off")
    yield
    await fish.close()


app = FastAPI(title="Lorelei", version=__version__, lifespan=lifespan, docs_url=None, redoc_url=None)

# ---------------------------------------------------------------- optional password gate

_PASSWORD = None


def _secret() -> bytes:
    p = settings.data_dir / ".secret"
    if not p.exists():
        settings.ensure()
        p.write_bytes(secrets.token_bytes(32))
        p.chmod(0o600)
    return p.read_bytes()


def _password() -> str:
    global _PASSWORD
    if _PASSWORD is None:
        import os
        _PASSWORD = os.environ.get("LORELEI_PASSWORD", "").strip()
    return _PASSWORD


def _token() -> str:
    return hmac.new(_secret(), b"lorelei-session|" + _password().encode(), hashlib.sha256).hexdigest()


@app.middleware("http")
async def gate(request: Request, call_next):
    path = request.url.path
    # Public even with a password: the app shell, and what Android needs to verify and install the app.
    if _password() and not (path in ("/api/login", "/api/health", "/manifest.webmanifest", "/sw.js",
                                     "/.well-known/assetlinks.json", "/download/lorelei.apk")
                            or path.startswith(("/assets/", "/icons/")) or path == "/"):
        if not hmac.compare_digest(request.cookies.get("lorelei", ""), _token()):
            return JSONResponse({"error": "login"}, status_code=401)
    resp = await call_next(request)
    resp.headers.setdefault("X-Content-Type-Options", "nosniff")
    resp.headers.setdefault("Referrer-Policy", "no-referrer")
    return resp


class Login(BaseModel):
    password: str


@app.post("/api/login")
async def login(body: Login):
    if not _password():
        return {"ok": True}
    if not hmac.compare_digest(body.password.encode(), _password().encode()):
        await asyncio.sleep(0.8)
        raise HTTPException(401, "Wrong password.")
    resp = JSONResponse({"ok": True})
    resp.set_cookie("lorelei", _token(), max_age=400 * 86400, httponly=True, samesite="lax", secure=True)
    return resp


# ---------------------------------------------------------------- health and settings

@app.get("/api/health")
async def health():
    return {"ok": True, "version": __version__, "fish": bool(settings.fish_key), "conversations": bool(settings.llm_key),
            "models": fish.models_in_order(), "auth": bool(_password())}


@app.get("/api/settings")
async def get_settings():
    return {"settings": store.get_settings(), "lexicon": store.lexicon(), "cache": store.audio_stats(),
            "presets": store.presets(), "models": fish.models_in_order()}


class PresetReq(BaseModel):
    voice: str
    preset: dict | None = None


@app.get("/api/presets")
async def get_presets():
    return {"presets": store.presets()}


@app.put("/api/presets")
async def set_presets(req: PresetReq):
    """One voice's delivery (temperature/top_p); the audio cache is keyed by it."""
    if not _VOICE_ID.fullmatch(req.voice):
        raise HTTPException(400, "Bad voice id.")
    return {"presets": store.put_presets(req.voice, req.preset)}


@app.put("/api/settings")
async def put_settings(values: dict):
    return store.put_settings(values)


@app.put("/api/lexicon")
async def put_lexicon(entries: dict):
    return store.put_lexicon({str(k): str(v) for k, v in entries.items()})


# ---------------------------------------------------------------- library

@app.get("/api/library")
async def library():
    return {"items": store.list_docs()}


def _save_cover(doc_id: str, d: extract.Doc) -> str:
    if not d.cover:
        return ""
    ext = (d.cover_ext or "jpg").lower()
    if ext not in ("jpg", "jpeg", "png", "webp", "gif"):
        ext = "jpg"
    name = f"{doc_id}.{ext}"
    (settings.data_dir / "covers" / name).write_bytes(d.cover)
    return name


def _store_doc(d: extract.Doc, extra: dict | None = None) -> dict:
    body = segment.build(d, settings.segment_chars)
    if not body["segments"]:
        raise extract.ImportError_("Nothing to read in that document.")
    doc_id = store.new_id(d.title)
    extra = dict(extra or {})
    if not extra.get("lang"):
        extra["lang"] = lang.detect(" ".join(s["text"] for s in body["segments"][:400]))
    meta = {"title": d.title[:200] or "Untitled", "author": d.author[:200], "kind": d.kind, "source": d.source,
            "cover": _save_cover(doc_id, d), "created": time.time(), "extra": extra}
    store.save_doc(doc_id, meta, body)
    row = store.doc_row(doc_id)
    if row is None:
        raise RuntimeError("The document was saved but could not be read back.")
    return row


@app.post("/api/import")
async def import_doc(file: UploadFile | None = File(None), url: str = Form(""), text: str = Form(""),
                     title: str = Form("")):
    try:
        if file is not None and file.filename:
            data = await file.read()
            if len(data) > MAX_UPLOAD:
                raise HTTPException(413, "That file is larger than 80 MB.")
            d = await asyncio.to_thread(extract.from_file, data, file.filename)
            if d.kind == "txt":
                extract.guess_gutenberg_meta(d, data[:6000].decode("utf-8", "ignore"))
        elif url.strip():
            d = await asyncio.to_thread(extract.from_url, url.strip())
        elif text.strip():
            d = await asyncio.to_thread(extract.from_text, text, title.strip(), "paste")
            d.kind = "paste"
            if title.strip():
                d.title = title.strip()
        else:
            raise HTTPException(400, "Send a file, a link or some text.")
    except extract.ImportError_ as exc:
        raise HTTPException(422, str(exc)) from exc
    except HTTPException:
        raise
    except Exception as exc:
        log.exception("import failed")
        raise HTTPException(422, f"Could not read that ({type(exc).__name__}).") from exc
    if title.strip() and d.kind != "paste":
        d.title = title.strip()
    try:
        return await asyncio.to_thread(_store_doc, d)
    except extract.ImportError_ as exc:
        raise HTTPException(422, str(exc)) from exc


def _doc_or_404(doc_id: str) -> tuple[dict, dict]:
    meta = store.doc_row(doc_id)
    body = store.load_body(doc_id) if meta else None
    if not meta or not body:
        raise HTTPException(404, "No such document.")
    return meta, body


@app.get("/api/docs/{doc_id}")
async def get_doc(doc_id: str):
    meta, body = _doc_or_404(doc_id)
    store.update_doc(doc_id, opened=time.time())
    return {"doc": meta, "chapters": body["chapters"], "paras": body["paras"],
            "segments": [{k: s[k] for k in ("i", "para", "o", "n", "role")} for s in body["segments"]],
            "bookmarks": store.bookmarks(doc_id),
            # the voice this document will actually be read in (its own, the language's, or the default)
            "voice_default": meta.get("voice") or await _default_voice(meta, body),
            "lang": _doc_lang(meta, body)}


class DocPatch(BaseModel):
    title: str | None = None
    author: str | None = None
    voice: str | None = None


@app.patch("/api/docs/{doc_id}")
async def patch_doc(doc_id: str, body: DocPatch):
    _doc_or_404(doc_id)
    store.update_doc(doc_id, **{k: v for k, v in body.model_dump().items() if v is not None})
    return store.doc_row(doc_id)


@app.delete("/api/docs/{doc_id}")
async def delete_doc(doc_id: str):
    _doc_or_404(doc_id)
    store.delete_doc(doc_id)
    return {"ok": True}


_lang_voice: dict[str, tuple[float, str]] = {}


def _doc_lang(meta: dict, body: dict | None) -> str:
    """The document's language code, detected once and remembered in ``extra.lang``."""
    extra = dict(meta.get("extra") or {})
    code = str(extra.get("lang") or "").strip().lower()
    if code:
        return code
    if not body:
        return "en"
    code = lang.detect(" ".join(s["text"] for s in body["segments"][:400]))
    extra["lang"] = code
    meta["extra"] = extra
    try:
        from . import kit
        kit.set_doc_extra(meta["id"], lang=code)
    except Exception:  # a document that vanished is not worth failing a read over
        log.debug("could not remember the language of %s", meta.get("id"))
    return code


async def _default_voice(meta: dict, body: dict | None) -> str:
    """The most-used Fish voice for the document's language when it has no voice of its own."""
    code = _doc_lang(meta, body)
    fallback = store.get_settings()["voice"]
    if not code or code == "en":
        return fallback
    hit = _lang_voice.get(code)
    if hit and time.time() - hit[0] < 86400:
        return hit[1]
    try:
        found = await fish.voices("", code, False, 1, 24)
    except fish.FishError:
        return fallback
    items = [v for v in (found.get("items") or []) if v.get("id")]
    primary = [v for v in items if (v.get("lang") or [""])[0] == code]
    pick = primary or items
    if not pick:
        return fallback
    _lang_voice[code] = (time.time(), pick[0]["id"])
    return pick[0]["id"]


async def _voice_for_doc(meta: dict, body: dict | None, override: str | None = None) -> str:
    if override:
        return override
    if meta.get("voice"):
        return meta["voice"]
    return await _default_voice(meta, body)


def _speakers(meta: dict) -> list[str] | None:
    """Voices by segment role: podcast hosts, or the character cast when Character Voices is on."""
    from . import kit
    return kit.speakers_for(meta)


_VOICE_ID = re.compile(r"[0-9a-f]{32}")


@app.get("/api/docs/{doc_id}/seg/{i}")
async def get_segment(doc_id: str, i: int, voice: str | None = None, prefetch: int = 3):
    meta, body = _doc_or_404(doc_id)
    if voice is not None and not _VOICE_ID.fullmatch(voice):
        raise HTTPException(400, "Bad voice id.")
    v = await _voice_for_doc(meta, body, voice)
    speakers = _speakers(meta)
    if not 0 <= i < len(body["segments"]):
        raise HTTPException(404, "No such segment.")
    engine.prefetch(body, i + 1, v, n=max(0, min(6, prefetch)), speakers=speakers)
    entry = await engine.segment_audio(body, i, v, speakers=speakers)
    if entry.get("status") == "error":
        return JSONResponse(entry, status_code=502)
    return entry


@app.get("/api/docs/{doc_id}/seg/{i}/live.mp3")
async def live_segment(doc_id: str, i: int, voice: str | None = None):
    """First play of an uncached passage: audio streams while Fish speaks it (~0.5 s to sound)."""
    meta, body = _doc_or_404(doc_id)
    if voice is not None and not _VOICE_ID.fullmatch(voice):
        raise HTTPException(400, "Bad voice id.")
    if not 0 <= i < len(body["segments"]):
        raise HTTPException(404, "No such segment.")
    v = await _voice_for_doc(meta, body, voice)
    speakers = _speakers(meta)
    kind, value = await engine.stream_segment(body, i, v, speakers=speakers)
    engine.prefetch(body, i + 1, v, n=3, speakers=speakers)
    if kind == "file":
        return RedirectResponse(f"/audio/{value}", status_code=307)
    if kind == "wait":
        entry = await engine.segment_audio(body, i, v, speakers=speakers)
        if entry.get("status") != "ready":
            raise HTTPException(502, entry.get("error", "Synthesis failed."))
        return RedirectResponse(entry["url"], status_code=307)
    return StreamingResponse(value, media_type="audio/mpeg", headers={"Cache-Control": "no-store"})


@app.get("/api/docs/{doc_id}/ready")
async def readiness(doc_id: str, start: int = 0, n: int = 40, voice: str | None = None):
    meta, body = _doc_or_404(doc_id)
    v = await _voice_for_doc(meta, body, voice)
    sp = _speakers(meta)
    end = min(len(body["segments"]), start + max(1, min(400, n)))
    return {"start": start, "states": [engine.peek(body, j, v, sp) for j in range(start, end)]}


class Position(BaseModel):
    seg: int
    t: float = 0


@app.put("/api/docs/{doc_id}/progress")
async def put_progress(doc_id: str, pos: Position):
    _, body = _doc_or_404(doc_id)
    store.set_progress(doc_id, max(0, min(pos.seg, len(body["segments"]) - 1)), max(0.0, pos.t))
    return {"ok": True}


class Mark(BaseModel):
    seg: int
    note: str = ""


@app.post("/api/docs/{doc_id}/bookmarks")
async def add_mark(doc_id: str, m: Mark):
    _, body = _doc_or_404(doc_id)
    if not 0 <= m.seg < len(body["segments"]):
        raise HTTPException(400, "No such segment.")
    bid = store.add_bookmark(doc_id, m.seg, body["segments"][m.seg]["para"], m.note)
    return {"id": bid, "bookmarks": store.bookmarks(doc_id)}


@app.delete("/api/docs/{doc_id}/bookmarks/{bid}")
async def del_mark(doc_id: str, bid: int):
    store.delete_bookmark(doc_id, bid)
    return {"bookmarks": store.bookmarks(doc_id)}


# ---------------------------------------------------------------- conversations (podcast)

class PodcastReq(BaseModel):
    minutes: int = 8
    hosts: list[str] | None = None  # two Fish voice ids
    language: str = "English"


async def _podcast_job(job_id: str, doc_id: str, req: PodcastReq):
    try:
        meta, body = _doc_or_404(doc_id)
        hosts = req.hosts if req.hosts and len(req.hosts) >= 2 else store.get_settings()["podcast_voices"]
        names = []
        for h in hosts[:2]:
            try:
                names.append((await fish.voice(h))["title"].split()[0])
            except Exception:
                names.append("Host")
        if names[0] == names[1]:
            names[1] = names[1] + " B"
        store.put_job(job_id, doc_id, "podcast", "writing", "Writing the conversation", 0.15)
        script = await podcast.write_script(body, meta["title"], (names[0], names[1]),
                                            minutes=max(2, min(20, req.minutes)), lang=req.language)
        d = podcast.script_to_doc(script, meta["title"], (names[0], names[1]))
        d.cover = None
        row = await asyncio.to_thread(_store_doc, d, {"hosts": hosts[:2], "source_doc": doc_id})
        new_body = store.load_body(row["id"])
        if new_body is None:
            raise RuntimeError("The conversation was saved but could not be read back.")
        store.put_job(job_id, doc_id, "podcast", "voicing", "Recording the first lines", 0.6, row["id"])
        await engine.segment_audio(new_body, 0, hosts[0], speakers=hosts[:2])
        engine.prefetch(new_body, 1, hosts[0], n=4, speakers=hosts[:2])
        store.put_job(job_id, doc_id, "podcast", "done", "Ready", 1.0, row["id"])
    except Exception as exc:
        log.exception("podcast failed")
        store.put_job(job_id, doc_id, "podcast", "error", str(exc)[:300], 1.0)


@app.post("/api/docs/{doc_id}/podcast")
async def make_podcast(doc_id: str, req: PodcastReq):
    _doc_or_404(doc_id)
    if not settings.llm_key:
        raise HTTPException(503, "Conversations need an LLM key (LORELEI_LLM_KEY).")
    job_id = "pod-" + secrets.token_hex(4)
    store.put_job(job_id, doc_id, "podcast", "queued", "Queued", 0.05)
    _spawn(_podcast_job(job_id, doc_id, req))
    return {"job": job_id}


# ---------------------------------------------------------------- audio export (whole doc or a chapter)

class ExportReq(BaseModel):
    chapter: int | None = None
    voice: str | None = None


async def _export_job(job_id: str, doc_id: str, req: ExportReq):
    try:
        meta, body = _doc_or_404(doc_id)
        v = await _voice_for_doc(meta, body, req.voice)
        sp = _speakers(meta)
        segs = body["segments"]
        chs = body["chapters"]
        lo, hi = 0, len(segs)
        label = meta["title"]
        if req.chapter is not None and 0 <= req.chapter < len(chs):
            lo = chs[req.chapter]["seg"]
            hi = chs[req.chapter + 1]["seg"] if req.chapter + 1 < len(chs) else len(segs)
            label = f"{meta['title']} - {chs[req.chapter]['title']}"
        files: list[Path] = []
        done = 0
        sem = asyncio.Semaphore(3)

        async def one(j):
            nonlocal done
            async with sem:
                e = await engine.segment_audio(body, j, v, speakers=sp)
            done += 1
            store.put_job(job_id, doc_id, "export", "voicing", f"{done} of {hi - lo} passages",
                          0.05 + 0.85 * done / max(1, hi - lo))
            return e

        entries = await asyncio.gather(*(one(j) for j in range(lo, hi)))
        bad = [e for e in entries if e.get("status") != "ready"]
        if bad:
            raise RuntimeError(f"{len(bad)} passages failed: {bad[0].get('error', '')[:120]}")
        for e in entries:
            files.append(settings.audio_dir / Path(e["url"]).name)
        store.put_job(job_id, doc_id, "export", "joining", "Joining audio", 0.93)
        safe = re.sub(r"[^\w\- ]+", "", label)[:80].strip().replace(" ", "_") or "lorelei"
        out = settings.exports_dir / f"{safe}-{job_id[-6:]}.mp3"
        with tempfile.NamedTemporaryFile("w", suffix=".txt", delete=False) as lst:
            for f in files:
                lst.write(f"file '{f}'\n")
            list_path = lst.name
        cmd = ["ffmpeg", "-hide_banner", "-loglevel", "error", "-y", "-f", "concat", "-safe", "0", "-i", list_path,
               "-c", "copy", "-metadata", f"title={label}", "-metadata", f"artist={meta.get('author') or 'Lorelei'}",
               str(out)]
        r = await asyncio.to_thread(subprocess.run, cmd, capture_output=True, text=True, timeout=1800)
        Path(list_path).unlink(missing_ok=True)
        if r.returncode != 0:
            raise RuntimeError(r.stderr[-300:])
        store.put_job(job_id, doc_id, "export", "done", "Ready", 1.0, f"/exports/{out.name}")
    except Exception as exc:
        log.exception("export failed")
        store.put_job(job_id, doc_id, "export", "error", str(exc)[:300], 1.0)


@app.post("/api/docs/{doc_id}/export")
async def export(doc_id: str, req: ExportReq):
    _doc_or_404(doc_id)
    job_id = "exp-" + secrets.token_hex(4)
    store.put_job(job_id, doc_id, "export", "queued", "Queued", 0.02)
    _spawn(_export_job(job_id, doc_id, req))
    return {"job": job_id}


# ---------------------------------------------------------------- offline download (whole document or one chapter)

class DownloadReq(BaseModel):
    chapter: int | None = None


def _manifest_path(doc_id: str) -> Path:
    return settings.downloads_dir / f"{doc_id}.json"


async def _download_job(job_id: str, doc_id: str, req: DownloadReq):
    try:
        meta, body = _doc_or_404(doc_id)
        v = await _voice_for_doc(meta, body, None)
        sp = _speakers(meta)
        segs = body["segments"]
        chs = body["chapters"]
        lo, hi = 0, len(segs)
        if req.chapter is not None and 0 <= req.chapter < len(chs):
            lo = chs[req.chapter]["seg"]
            hi = chs[req.chapter + 1]["seg"] if req.chapter + 1 < len(chs) else len(segs)
        total = max(1, hi - lo)
        store.put_job(job_id, doc_id, "download", "working", f"0 of {total} parts", 0.03)
        sem = asyncio.Semaphore(3)
        lock = asyncio.Lock()
        done = 0

        async def one(j: int) -> dict:
            nonlocal done
            async with sem:
                e = await engine.segment_audio(body, j, v, speakers=sp)
            async with lock:
                done += 1
                store.put_job(job_id, doc_id, "download", "working", f"{done} of {total} parts",
                              0.03 + 0.9 * done / total)
            return e

        entries = await asyncio.gather(*(one(j) for j in range(lo, hi)))
        bad = [e for e in entries if e.get("status") != "ready"]
        if bad:
            raise RuntimeError(f"{len(bad)} parts could not be voiced: {bad[0].get('error', '')[:140]}")
        out: list[dict] = []
        size = 0
        for e in entries:
            f = settings.audio_dir / Path(e["url"]).name
            n = f.stat().st_size if f.exists() else 0
            size += n
            out.append({"i": e["i"], "segUrl": f"/api/docs/{doc_id}/seg/{e['i']}", "audio": e["url"],
                        "duration": e["duration"], "bytes": n, "entry": e})
        man = {"doc": doc_id, "title": meta["title"], "author": meta.get("author") or "", "kind": meta["kind"],
               "voice": v, "chapter": req.chapter, "created": time.time(), "n": len(out),
               "chars": sum(len(segs[j]["text"]) for j in range(lo, hi)), "bytes": size,
               "docUrl": f"/api/docs/{doc_id}", "cover": meta.get("cover") or "", "segments": out}
        p = _manifest_path(doc_id)
        tmp = p.with_suffix(".tmp")
        tmp.write_text(json.dumps(man, ensure_ascii=False), encoding="utf-8")
        tmp.replace(p)
        store.put_job(job_id, doc_id, "download", "done", "Ready", 1.0,
                      f"/api/docs/{doc_id}/download/manifest")
    except Exception as exc:
        log.exception("download failed")
        store.put_job(job_id, doc_id, "download", "error", str(exc)[:300], 1.0)


@app.post("/api/docs/{doc_id}/download")
async def download(doc_id: str, req: DownloadReq):
    _doc_or_404(doc_id)
    job_id = "dl-" + secrets.token_hex(4)
    store.put_job(job_id, doc_id, "download", "queued", "Queued", 0.01)
    _spawn(_download_job(job_id, doc_id, req))
    return {"job": job_id}


@app.get("/api/docs/{doc_id}/download/manifest")
async def download_manifest(doc_id: str):
    _doc_or_404(doc_id)
    p = _manifest_path(doc_id)
    if not p.is_file():
        raise HTTPException(404, "This document is not prepared for offline listening.")
    return JSONResponse(json.loads(p.read_text(encoding="utf-8")), headers={"Cache-Control": "no-store"})


@app.delete("/api/docs/{doc_id}/download")
async def drop_download(doc_id: str):
    _manifest_path(doc_id).unlink(missing_ok=True)
    return {"ok": True}


@app.get("/api/jobs")
async def get_jobs(doc: str | None = None):
    return {"items": store.jobs(doc)}


@app.get("/api/jobs/{job_id}")
async def get_job(job_id: str):
    row = store.one("select * from jobs where id = ?", job_id)
    if not row:
        raise HTTPException(404, "No such job.")
    return dict(row)


# ---------------------------------------------------------------- discover (public-domain books, keyless)

_disc_cache: dict[str, tuple[float, dict]] = {}


@app.get("/api/discover")
async def discover(q: str = "", page: int = 1):
    """Project Gutenberg's own OPDS catalogue (keyless, ~1 s): the public-domain shelf."""
    import xml.etree.ElementTree as ET

    import httpx
    key = f"{q}|{page}"
    hit = _disc_cache.get(key)
    if hit and time.time() - hit[0] < 3600:
        return hit[1]
    params: dict = {"start_index": 1 + 25 * (max(1, page) - 1)}
    if q.strip():
        params["query"] = q.strip()[:80]
    else:
        params["sort_order"] = "downloads"
    try:
        async with httpx.AsyncClient(timeout=20, headers={"User-Agent": extract.BOT_UA}, follow_redirects=True) as c:
            r = await c.get("https://www.gutenberg.org/ebooks/search.opds/", params=params)
        root = ET.fromstring(r.content)
    except Exception as exc:
        raise HTTPException(502, f"The book catalogue is not answering ({type(exc).__name__}).") from exc
    ns = {"a": "http://www.w3.org/2005/Atom"}
    items = []
    for e in root.findall("a:entry", ns):
        ident = e.findtext("a:id", default="", namespaces=ns)
        m = re.search(r"/ebooks/(\d+)\.opds$", ident)
        if not m:
            continue  # "sort by" and navigation entries
        gid = int(m.group(1))
        items.append({"gid": gid, "title": (e.findtext("a:title", default="", namespaces=ns) or "").strip(),
                      "author": (e.findtext("a:content", default="", namespaces=ns) or "").strip(),
                      "cover": f"https://www.gutenberg.org/cache/epub/{gid}/pg{gid}.cover.medium.jpg"})
    more = any(l.get("rel") == "next" for l in root.findall("a:link", ns))
    out = {"items": items, "next": more}
    _disc_cache[key] = (time.time(), out)
    return out


class GutenbergReq(BaseModel):
    gid: int


@app.post("/api/discover/add")
async def discover_add(req: GutenbergReq):
    import httpx
    url = f"https://www.gutenberg.org/ebooks/{int(req.gid)}.epub3.images"
    existing = [d for d in store.list_docs() if d["source"] == f"https://www.gutenberg.org/ebooks/{int(req.gid)}"]
    if existing:
        return existing[0]
    try:
        async with httpx.AsyncClient(timeout=60, headers={"User-Agent": extract.BOT_UA}, follow_redirects=True) as c:
            r = await c.get(url)
        if r.status_code != 200:
            raise HTTPException(502, f"Project Gutenberg answered HTTP {r.status_code}.")
        d = await asyncio.to_thread(extract.from_epub, r.content, f"pg{req.gid}.epub")
    except extract.ImportError_ as exc:
        raise HTTPException(422, str(exc)) from exc
    d.source = f"https://www.gutenberg.org/ebooks/{int(req.gid)}"
    return await asyncio.to_thread(_store_doc, d)


# ---------------------------------------------------------------- voices

@app.get("/api/voices")
async def list_voices(q: str = "", lang: str = "", mine: bool = False, page: int = 1):
    try:
        return await fish.voices(q.strip()[:60], lang.strip()[:8], mine, max(1, page), 24)
    except fish.FishError as exc:
        raise HTTPException(502, str(exc)) from exc


@app.get("/api/voices/{voice_id}")
async def get_voice(voice_id: str):
    if not re.fullmatch(r"[0-9a-f]{32}", voice_id):
        raise HTTPException(400, "Bad voice id.")
    try:
        return await fish.voice(voice_id)
    except fish.FishError as exc:
        raise HTTPException(502, str(exc)) from exc


@app.post("/api/voices/clone")
async def clone_voice(title: str = Form(...), consent: bool = Form(False), sample: UploadFile = File(...)):
    if not consent:
        raise HTTPException(400, "Confirm the recording is your own voice or that you have permission to clone it.")
    data = await sample.read()
    if not 20_000 < len(data) < 25 * 1024 * 1024:
        raise HTTPException(400, "Use a clean 10 to 30 second recording.")
    mime = sample.content_type or mimetypes.guess_type(sample.filename or "")[0] or "audio/mpeg"
    try:
        v = await fish.clone(title.strip()[:60] or "My voice", [(sample.filename or "sample.mp3", data, mime)])
    except fish.FishError as exc:
        raise HTTPException(502, str(exc)) from exc
    fish._voice_cache.clear()
    return v


# ---------------------------------------------------------------- files

def _file(base: Path, name: str, cache: str) -> FileResponse:
    if not re.fullmatch(r"[\w.\-]+", name):
        raise HTTPException(400, "Bad file name.")
    p = base / name
    if not p.is_file():
        raise HTTPException(404, "Not found.")
    return FileResponse(p, headers={"Cache-Control": cache})


@app.get("/audio/{name}")
async def audio_file(name: str):
    return _file(settings.audio_dir, name, "public, max-age=31536000, immutable")


@app.get("/covers/{name}")
async def cover_file(name: str):
    return _file(settings.data_dir / "covers", name, "public, max-age=86400")


@app.get("/exports/{name}")
async def export_file(name: str):
    r = _file(settings.exports_dir, name, "no-store")
    r.headers["Content-Disposition"] = f'attachment; filename="{name}"'
    return r


# ---------------------------------------------------------------- share target (PWA)
# Registered before the SPA catch-all: a link, some text or a file shared from the phone lands in
# the library and opens in the reader.

async def _share_doc(*, url: str = "", text: str = "", title: str = "", file: UploadFile | None = None) -> dict:
    if file is not None and file.filename:
        data = await file.read()
        if len(data) > MAX_UPLOAD:
            raise HTTPException(413, "That file is larger than 80 MB.")
        d = await asyncio.to_thread(extract.from_file, data, file.filename)
    elif url.strip():
        d = await asyncio.to_thread(extract.from_url, url.strip())
    elif text.strip():
        d = await asyncio.to_thread(extract.from_text, text, title.strip(), "paste")
        d.kind = "paste"
    else:
        raise HTTPException(400, "Nothing to add.")
    if title.strip() and d.kind != "paste":
        d.title = title.strip()
    return await asyncio.to_thread(_store_doc, d)


def _share_error(msg: str) -> HTMLResponse:
    from html import escape
    return HTMLResponse(
        "<!doctype html><meta charset=utf-8><title>Lorelei</title>"
        '<body style="margin:0;min-height:100vh;display:grid;place-items:center;background:#E3EAE6;color:#0F3329;'
        'font:16px/1.5 system-ui,sans-serif"><main style="max-width:34rem;padding:2rem">'
        '<h1 style="font:500 1.6rem/1.2 Georgia,serif">Could not add that</h1>'
        f'<p style="color:#47605A">{escape(msg)}</p>'
        '<p><a style="color:#1D5C4B" href="/#/library">Open Lorelei</a></p></main></body>',
        status_code=422)


@app.get("/share")
async def share_link(title: str = "", text: str = "", url: str = ""):
    """The GET form of the share target: /share?title=&text=&url=."""
    try:
        doc = await _share_doc(url=url, text=text, title=title)
    except extract.ImportError_ as exc:
        return _share_error(str(exc))
    except HTTPException as exc:
        return _share_error(str(exc.detail))
    except Exception as exc:
        log.exception("share failed")
        return _share_error(f"Lorelei could not read that ({type(exc).__name__}).")
    return RedirectResponse(f"/#/read/{doc['id']}", status_code=303)


@app.post("/share")
async def share_files(files: list[UploadFile] | None = File(None), title: str = Form(""), text: str = Form(""),
                      url: str = Form("")):
    """The POST form of the share target: shared files (and any text) become library items."""
    picked = [f for f in (files or []) if f and f.filename]
    if not picked:
        return await share_link(title=title, text=text, url=url)
    first = None
    for f in picked:
        try:
            doc = await _share_doc(file=f, title=title if len(picked) == 1 else "")
        except extract.ImportError_ as exc:
            if first is None and len(picked) == 1:
                return _share_error(str(exc))
            continue
        except Exception as exc:
            log.exception("share file failed")
            if first is None and len(picked) == 1:
                return _share_error(f"Lorelei could not read that ({type(exc).__name__}).")
            continue
        first = first or doc["id"]
    if first is None:
        return _share_error("None of those files could be read.")
    return RedirectResponse(f"/#/read/{first}", status_code=303)


# ---------------------------------------------------------------- feature modules
# Each lorelei/features/<name>.py brings its own router (and optional web/assets/features/<name>.js).
# A feature that fails to import is logged and skipped; the rest of the app keeps working.

FEATURES: list[dict] = []


def _load_features() -> None:
    import importlib
    import pkgutil

    import os

    from . import features as _pkg
    # LORELEI_FEATURES=a,b loads only those (a private test server for one feature); empty loads all.
    only = {x.strip() for x in os.environ.get("LORELEI_FEATURES", "").split(",") if x.strip()}
    for info in sorted(pkgutil.iter_modules(_pkg.__path__), key=lambda m: m.name):
        if info.name.startswith("_") or (only and info.name not in only):
            continue
        entry = {"name": info.name, "ok": False, "web": False, "css": False, "error": ""}
        try:
            mod = importlib.import_module(f"{_pkg.__name__}.{info.name}")
            if getattr(mod, "SCHEMA", ""):
                from . import kit
                kit.execute_schema(mod.SCHEMA)
            if getattr(mod, "router", None) is not None:
                app.include_router(mod.router)
            if callable(getattr(mod, "setup", None)):
                mod.setup(app)
            entry.update(ok=True, web=bool(getattr(mod, "WEB", False)), css=bool(getattr(mod, "WEB_CSS", False)),
                         title=getattr(mod, "TITLE", info.name))
        except Exception as exc:  # one broken feature must not take the app down
            log.exception("feature %s failed to load", info.name)
            entry["error"] = f"{type(exc).__name__}: {exc}"[:300]
        FEATURES.append(entry)


_load_features()


@app.get("/api/features")
async def features_index():
    return {"features": FEATURES,
            "web": [{"name": f["name"], "css": f["css"]} for f in FEATURES if f["ok"] and f["web"]]}


# ---------------------------------------------------------------- app shell

@app.get("/sw.js")
async def sw():
    return FileResponse(settings.web_dir / "sw.js", media_type="text/javascript", headers={"Cache-Control": "no-cache"})


@app.get("/manifest.webmanifest")
async def manifest():
    return FileResponse(settings.web_dir / "manifest.webmanifest", media_type="application/manifest+json")


# The web build may land after the service starts; make the folders so the mounts exist (404, not 500).
for _sub in ("assets", "icons"):
    try:
        (settings.web_dir / _sub).mkdir(parents=True, exist_ok=True)
    except OSError:
        pass
app.mount("/assets", StaticFiles(directory=settings.web_dir / "assets", check_dir=False), name="assets")
app.mount("/icons", StaticFiles(directory=settings.web_dir / "icons", check_dir=False), name="icons")


@app.get("/{path:path}")
async def spa(path: str):
    if path.startswith("api/"):
        raise HTTPException(404, "Not found.")
    index = settings.web_dir / "index.html"
    if not index.exists():
        return Response("Lorelei web app is not built yet.", media_type="text/plain")
    return FileResponse(index, headers={"Cache-Control": "no-cache"})
