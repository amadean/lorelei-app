"""Voicelab: the voice library, cloning, previews and per-voice delivery presets.

Browse Fish Audio's public voices with real filters (language, gender, age, style), keep
favorites, preview any voice with a short synthesized line, clone the owner's own voice from
a recording, and store a delivery preset per voice.

Storage:
  voicelab_favs   favorites, with the voice snapshot so the list survives a Fish outage
  voicelab_clips  preview audio, cached by voice + text

Settings key ``voicelab:presets`` is ``{voice_id: {temperature, top_p}}``; the core synthesis
path reads exactly that key, so this module is the only writer.
"""
from __future__ import annotations

import asyncio
import hashlib
import json
import re
import secrets
import subprocess
import time
from pathlib import Path
from typing import Any

import httpx
from fastapi import APIRouter, File, Form, HTTPException, UploadFile
from fastapi.responses import FileResponse
from pydantic import BaseModel

from .. import kit

TITLE = "Voices"
WEB = True
WEB_CSS = True

SCHEMA = """
create table if not exists voicelab_favs (
    voice text primary key,
    title text not null default '',
    data text not null default '{}',
    created real not null
);
create table if not exists voicelab_clips (
    key text primary key,
    file text not null,
    voice text not null,
    text text not null default '',
    duration real not null default 0,
    created real not null
);
"""

router = APIRouter(prefix="/api/voicelab")

VOICE_ID = re.compile(r"[0-9a-f]{32}")
COVER_CDN = "https://public-platform.r2.fish.audio/"

# Fish's own language codes (GET /model/languages) with readable names, plus the codes the
# wider library uses so a row can name its language even when it is not a filter chip.
LANG_LABEL = {"en": "English", "es": "Spanish", "fr": "French", "de": "German", "ja": "Japanese",
              "ko": "Korean", "zh": "Chinese", "ar": "Arabic",
              "it": "Italian", "ru": "Russian", "pt": "Portuguese", "nl": "Dutch", "pl": "Polish",
              "tr": "Turkish", "hi": "Hindi", "id": "Indonesian", "vi": "Vietnamese", "uk": "Ukrainian",
              "sv": "Swedish", "da": "Danish", "no": "Norwegian", "fi": "Finnish", "cs": "Czech",
              "el": "Greek", "he": "Hebrew", "hu": "Hungarian", "ro": "Romanian", "sk": "Slovak",
              "bg": "Bulgarian", "hr": "Croatian", "ms": "Malay", "tl": "Filipino", "fa": "Persian",
              "bn": "Bengali", "ta": "Tamil", "te": "Telugu", "ur": "Urdu", "sr": "Serbian",
              "ca": "Catalan", "et": "Estonian", "lv": "Latvian", "lt": "Lithuanian", "sl": "Slovenian",
              "az": "Azerbaijani", "kk": "Kazakh", "sw": "Swahili", "af": "Afrikaans", "sq": "Albanian",
              "hy": "Armenian", "ka": "Georgian", "uz": "Uzbek"}
# The codes Fish documents as its language filter (GET /model/languages).
FILTER_LANGS = ["en", "zh", "de", "ja", "fr", "es", "ko", "ar"]
GENDERS = [("female", "Female"), ("male", "Male")]
AGES = [("young", "Young"), ("middle-aged", "Middle aged"), ("old", "Older")]
STYLES = [("narration", "Narration"), ("conversational", "Conversational"), ("calm", "Calm"),
          ("storytelling", "Storytelling"), ("character-voice", "Character"), ("social-media", "Social media")]

_GENDER = {k for k, _ in GENDERS}
_AGE = {k for k, _ in AGES}
_STYLE = {k for k, _ in STYLES}

PAGE = 24          # rows per browse page
FETCH = 48         # what we ask Fish for, so a strict filter still fills the page
FREE_VOICES = 20   # Fish clones the first 20 voices free

PREVIEW_TEXT = "Here is how this voice reads. A steady pace, soft edges, and a little room to breathe."

LEVELS = {
    "subtle": {"temperature": 0.45, "top_p": 0.55},
    "balanced": {"temperature": 0.7, "top_p": 0.7},
    "expressive": {"temperature": 1.0, "top_p": 0.9},
}

MIN_SECONDS = 8.0
MAX_SECONDS = 60.0
MAX_SAMPLE = 25 * 1024 * 1024
AUDIO_EXT = {"webm", "ogg", "oga", "opus", "m4a", "mp4", "mp3", "wav", "aac", "flac"}
MIME_EXT = {"audio/webm": "webm", "video/webm": "webm", "audio/ogg": "ogg", "audio/mp4": "m4a",
            "audio/x-m4a": "m4a", "audio/mpeg": "mp3", "audio/mp3": "mp3", "audio/wav": "wav",
            "audio/x-wav": "wav", "audio/wave": "wav", "audio/aac": "aac", "audio/flac": "flac"}


# ---------------------------------------------------------------- Fish requests


async def fish_get(path: str, params: Any = None) -> Any:
    """One GET against the Fish API with the app's own key. Raises HTTPException on failure."""
    if not kit.settings.fish_key:
        raise HTTPException(503, "No Fish Audio key is configured.")
    try:
        async with httpx.AsyncClient(base_url=kit.settings.fish_base, timeout=30,
                                     headers={"Authorization": f"Bearer {kit.settings.fish_key}",
                                              "User-Agent": "lorelei/0.1"}) as c:
            r = await c.get(path, params=params)
    except httpx.TransportError as exc:
        raise HTTPException(502, f"Fish Audio is not reachable ({type(exc).__name__}).") from exc
    if r.status_code != 200:
        raise HTTPException(502, f"Fish Audio answered HTTP {r.status_code}.")
    try:
        return r.json()
    except ValueError as exc:
        raise HTTPException(502, "Fish Audio sent something unreadable.") from exc


def params_for(*, lang: str = "", gender: str = "", age: str = "", style: str = "", q: str = "",
               sort: str = "popular", page: int = 1, size: int = FETCH) -> list[tuple[str, str]]:
    """The Fish /model query for these filters. Unknown filter values are dropped, never forwarded."""
    out: list[tuple[str, str]] = [("page_size", str(max(1, min(50, size)))),
                                  ("page_number", str(max(1, page))),
                                  ("sort_by", "created_at" if sort == "new" else "task_count")]
    if q.strip():
        out.append(("title", " ".join(q.split())[:60]))
    if lang in LANG_LABEL:
        out.append(("language", lang))
    for tag, allowed in ((gender, _GENDER), (age, _AGE), (style, _STYLE)):
        if tag in allowed:
            out.append(("tag", tag))
    return out


def matches(item: dict, *, lang: str = "", gender: str = "", age: str = "", style: str = "") -> bool:
    """Does this Fish model carry every requested tag and the requested language?

    Fish's own tag filter is fuzzy (it returns near misses), so this is the strict pass the
    library actually shows.
    """
    tags = {str(t).lower() for t in item.get("tags") or []}
    if gender and gender not in tags:
        return False
    if age and age not in tags:
        return False
    if style and style not in tags:
        return False
    if lang and lang not in [str(x).lower() for x in item.get("languages") or []]:
        return False
    return True


def shape(m: dict, *, mine: bool = False, lead: tuple[str, ...] = ()) -> dict:
    cover = m.get("cover_image")
    title = " ".join(str(m.get("title") or "").split())[:80]
    tags = [str(t) for t in (m.get("tags") or [])]
    # The tags the current filter asked for come first, so a row always shows why it matched,
    # then the other filter tags (gender, age, style), then the rest.
    asked = [t for t in dict.fromkeys(lead) if t in tags]
    facets = [t for t in tags if (t in _GENDER or t in _AGE or t in _STYLE) and t not in asked]
    rest = [t for t in tags if t not in asked and t not in facets]
    return {
        "id": m.get("_id"),
        "title": title or "Untitled voice",
        "lang": [str(x) for x in m.get("languages") or []],
        "tags": (asked + facets + rest)[:8],
        "description": " ".join(str(m.get("description") or "").split())[:160],
        "cover": (COVER_CDN + str(cover)) if cover else None,
        "uses": int(m.get("task_count") or 0),
        "author": ((m.get("author") or {}).get("nickname") or ""),
        "created": m.get("created_at") or "",
        "mine": mine,
    }


# ---------------------------------------------------------------- favorites


def fav_ids() -> set[str]:
    return {r["voice"] for r in kit.store.q("select voice from voicelab_favs")}


def fav_items() -> list[dict]:
    rows = kit.store.q("select voice, title, data, created from voicelab_favs order by created desc")
    out: list[dict] = []
    for r in rows:
        try:
            data = json.loads(r["data"] or "{}")
        except json.JSONDecodeError:
            data = {}
        if not isinstance(data, dict) or not data.get("id"):
            data = {"id": r["voice"], "title": r["title"], "lang": [], "tags": [], "cover": None}
        data["fav"] = True
        out.append(data)
    return out


def save_fav(voice: str, data: dict) -> None:
    with kit.store.tx() as c:
        c.execute("insert or replace into voicelab_favs (voice, title, data, created) values (?,?,?,?)",
                  (voice, str(data.get("title") or "")[:80], json.dumps(data), time.time()))


# ---------------------------------------------------------------- presets


def presets() -> dict:
    raw = kit.kv_get("voicelab", "presets", {})
    return raw if isinstance(raw, dict) else {}


def _preset(v: Any) -> dict:
    """A preset with both numbers in range, or ValueError."""
    if not isinstance(v, dict):
        raise ValueError("A preset needs temperature and top_p.")
    try:
        t = float(v.get("temperature"))
        p = float(v.get("top_p"))
    except (TypeError, ValueError):
        raise ValueError("A preset needs numeric temperature and top_p.") from None
    if not (0.0 <= t <= 2.0):
        raise ValueError("temperature must be between 0 and 2.")
    if not (0.0 <= p <= 1.0):
        raise ValueError("top_p must be between 0 and 1.")
    return {"temperature": round(t, 3), "top_p": round(p, 3)}


# ---------------------------------------------------------------- audio helpers


def sample_ext(filename: str | None, ctype: str | None) -> str:
    """The file extension to convert from, or HTTP 415."""
    ext = (Path(filename or "").suffix or "").lower().lstrip(".")
    if ext in AUDIO_EXT:
        return ext
    ext = MIME_EXT.get((ctype or "").split(";")[0].strip().lower(), "")
    if ext:
        return ext
    raise HTTPException(415, "Send a webm, ogg, m4a, mp3 or wav recording.")


def check_duration(seconds: float) -> float:
    """Reject a sample that is too short to clone from or too long to be one clean take."""
    try:
        s = float(seconds)
    except (TypeError, ValueError):
        raise HTTPException(422, "That recording has no readable audio.") from None
    if s < MIN_SECONDS:
        raise HTTPException(422, f"That recording is {s:.1f} s. Use at least {MIN_SECONDS:.0f} seconds.")
    if s > MAX_SECONDS:
        raise HTTPException(422, f"That recording is {s:.1f} s. Keep it under {MAX_SECONDS:.0f} seconds.")
    return s


def sample_paths(folder: Path, token: str, ext: str) -> tuple[Path, Path]:
    """Where the upload lands and where the cleaned mp3 goes. Always two different files,
    even for an mp3 upload (ffmpeg refuses to write its own input)."""
    raw = folder / f"{token}.{ext}"
    return raw, raw.with_name(f"{token}-clean.mp3")


def convert(src: Path, dst: Path) -> None:
    """Any browser/phone audio to a clean mono mp3, with silence trimmed at both ends."""
    trim = ("silenceremove=start_periods=1:start_duration=0.08:start_threshold=-48dB:detection=peak,"
            "areverse,"
            "silenceremove=start_periods=1:start_duration=0.12:start_threshold=-48dB:detection=peak,"
            "areverse")
    cmd = ["ffmpeg", "-hide_banner", "-loglevel", "error", "-y", "-i", str(src), "-af", trim,
           "-ac", "1", "-ar", "44100", "-b:a", "128k", str(dst)]
    try:
        r = subprocess.run(cmd, capture_output=True, text=True, timeout=180)
    except (OSError, subprocess.TimeoutExpired) as exc:
        raise HTTPException(422, f"That recording could not be read ({type(exc).__name__}).") from exc
    if r.returncode != 0 or not dst.is_file() or dst.stat().st_size < 1024:
        raise HTTPException(422, "That recording could not be read. Try a WAV or MP3 file.")


def probe(path: Path) -> float:
    """Length of an audio file in seconds, from ffprobe."""
    try:
        r = subprocess.run(["ffprobe", "-v", "error", "-show_entries", "format=duration",
                            "-of", "default=nw=1:nk=1", str(path)],
                           capture_output=True, text=True, timeout=60)
    except (OSError, subprocess.TimeoutExpired) as exc:
        raise HTTPException(422, f"That recording could not be measured ({type(exc).__name__}).") from exc
    try:
        return float(r.stdout.strip())
    except ValueError:
        raise HTTPException(422, "That recording has no readable audio.") from None


async def self_count() -> int:
    """How many voices this account owns (the first 20 clones are free)."""
    d = await fish_get("/model", [("page_size", "1"), ("page_number", "1"), ("self", "true")])
    return int(d.get("total") or 0) if isinstance(d, dict) else 0


# ---------------------------------------------------------------- routes: library


@router.get("/languages")
async def languages():
    """The languages Fish offers for filtering, plus the filter vocabularies the UI uses."""
    live = True
    try:
        codes = await fish_get("/model/languages")
        if not isinstance(codes, list):
            raise ValueError("not a list")
        codes = [str(c) for c in codes if str(c)]
        if not codes:
            raise ValueError("empty")
    except (HTTPException, ValueError):
        live = False
        codes = list(FILTER_LANGS)
    return {"items": [{"code": c, "label": LANG_LABEL.get(c, c.upper())} for c in codes],
            "names": LANG_LABEL,
            "genders": [{"code": c, "label": l} for c, l in GENDERS],
            "ages": [{"code": c, "label": l} for c, l in AGES],
            "styles": [{"code": c, "label": l} for c, l in STYLES],
            "live": live}


@router.get("/browse")
async def browse(lang: str = "", gender: str = "", age: str = "", style: str = "", q: str = "",
                 sort: str = "popular", page: int = 1, mine: int = 0):
    page = max(1, min(60, int(page)))
    if mine:
        d = await fish_get("/model", [("page_size", str(FETCH)), ("page_number", str(page)),
                                      ("self", "true")])
        raw = d.get("items") if isinstance(d, dict) else []
        items = [shape(m, mine=True) for m in raw or []]
        favs = fav_ids()
        for it in items:
            it["fav"] = it["id"] in favs
        return {"items": items[:PAGE], "total": int((d or {}).get("total") or 0), "page": page,
                "more": len(items) > PAGE, "mine": True}

    filters = {"lang": lang, "gender": gender, "age": age, "style": style}
    d = await fish_get("/model", params_for(q=q, sort=sort, page=page, size=FETCH, **filters))
    raw = (d.get("items") if isinstance(d, dict) else None) or []
    asked = tuple(f for f in (gender, age, style) if f)
    items = [shape(m, lead=asked) for m in raw if matches(m, **filters)]
    more = bool((d or {}).get("has_more")) or len(items) > PAGE
    items = items[:PAGE]
    favs = fav_ids()
    for it in items:
        it["fav"] = it["id"] in favs
    return {"items": items, "total": int((d or {}).get("total") or 0), "page": page, "more": more,
            "mine": False, "filters": {k: v for k, v in filters.items() if v}}


class FavIn(BaseModel):
    voice: dict | None = None


@router.get("/favs")
async def get_favs():
    return {"items": fav_items()}


@router.put("/favs/{voice_id}")
async def put_fav(voice_id: str, body: FavIn | None = None):
    if not VOICE_ID.fullmatch(voice_id):
        raise HTTPException(400, "Bad voice id.")
    snapshot = (body.voice if body else None) or None
    if not isinstance(snapshot, dict) or snapshot.get("id") != voice_id:
        try:
            snapshot = await kit.fish.voice(voice_id)
        except kit.fish.FishError as exc:
            raise HTTPException(502, str(exc)[:200]) from exc
    data = dict(snapshot)
    data["id"] = voice_id
    data["fav"] = True
    data.pop("sample", None)   # Fish sample links are signed and expire; previews are synthesized
    save_fav(voice_id, data)
    return {"items": fav_items(), "voice": voice_id}


@router.delete("/favs/{voice_id}")
async def del_fav(voice_id: str):
    if not VOICE_ID.fullmatch(voice_id):
        raise HTTPException(400, "Bad voice id.")
    with kit.store.tx() as c:
        c.execute("delete from voicelab_favs where voice = ?", (voice_id,))
    return {"items": fav_items()}


# ---------------------------------------------------------------- routes: presets


@router.get("/presets")
async def get_presets():
    return {"presets": presets(), "levels": LEVELS}


@router.put("/presets")
async def put_presets(body: dict[str, dict | None]):
    """Merge presets: a level per voice, null removes the override. Unknown keys are refused."""
    merged = dict(presets())
    for voice, value in (body or {}).items():
        if not VOICE_ID.fullmatch(str(voice)):
            raise HTTPException(400, "Bad voice id in the presets.")
        if value is None:
            merged.pop(str(voice), None)
            continue
        try:
            merged[str(voice)] = _preset(value)
        except ValueError as exc:
            raise HTTPException(422, str(exc)) from None
    if len(merged) > 500:
        raise HTTPException(413, "Too many voice presets.")
    kit.kv_set("voicelab", "presets", merged)   # the key core synthesis reads
    return {"presets": merged, "levels": LEVELS}


# ---------------------------------------------------------------- routes: preview


class PreviewIn(BaseModel):
    voice: str
    text: str = ""


def clip_dir() -> Path:
    p = kit.feature_dir("voicelab") / "clips"
    p.mkdir(parents=True, exist_ok=True)
    return p


@router.post("/preview")
async def preview(req: PreviewIn):
    """A short line in this voice, synthesized once and served from this router."""
    if not VOICE_ID.fullmatch(req.voice):
        raise HTTPException(400, "Bad voice id.")
    text = " ".join(req.text.split())[:240] or PREVIEW_TEXT
    key = hashlib.sha256(f"voicelab|{req.voice}|{text}".encode()).hexdigest()[:32]
    name = f"{key}.mp3"
    path = clip_dir() / name
    row = kit.store.one("select * from voicelab_clips where key = ?", key)
    cached = bool(row and path.is_file())
    if not cached:
        try:
            res = await kit.fish.synthesize(text, req.voice)
        except kit.fish.FishError as exc:
            raise HTTPException(502, str(exc)[:240]) from exc
        path.write_bytes(res.audio)
        duration = float(res.duration or 0)
        with kit.store.tx() as c:
            c.execute("insert or replace into voicelab_clips (key, file, voice, text, duration, created) "
                      "values (?,?,?,?,?,?)", (key, name, req.voice, text, duration, time.time()))
    else:
        duration = float(row["duration"] or 0)
    return {"url": f"/api/voicelab/clip/{name}", "duration": round(duration, 2), "cached": cached,
            "text": text, "voice": req.voice}


@router.get("/clip/{name}")
async def clip(name: str):
    if not re.fullmatch(r"[0-9a-f]{32}\.mp3", name):
        raise HTTPException(400, "Bad clip name.")
    p = clip_dir() / name
    if not p.is_file():
        raise HTTPException(404, "Not found.")
    # no-store: a preview is cheap to serve again, and a stale media-cache entry must never
    # leave a play button silent.
    return FileResponse(p, media_type="audio/mpeg", headers={"Cache-Control": "no-store"})


# ---------------------------------------------------------------- routes: clone


@router.post("/clone")
async def clone(title: str = Form(...), consent: bool = Form(False), transcript: str = Form(""),
                sample: UploadFile = File(...)):
    """Clone a voice from the owner's own recording. Returns a job to poll at /clone/{job}."""
    if not consent:
        raise HTTPException(400, "Confirm the recording is your own voice, or that you have permission.")
    name = " ".join((title or "").split())[:60]
    if len(name) < 2:
        raise HTTPException(400, "Give the voice a name.")
    ext = sample_ext(sample.filename, sample.content_type)
    data = await sample.read()
    if len(data) > MAX_SAMPLE:
        raise HTTPException(413, "That file is larger than 25 MB.")
    if len(data) < 4000:
        raise HTTPException(400, "That recording is too short to use.")
    if await self_count() >= FREE_VOICES:
        raise HTTPException(409, f"All {FREE_VOICES} free voices are used. Remove one first.")

    folder = kit.feature_dir("voicelab") / "samples"
    folder.mkdir(parents=True, exist_ok=True)
    raw, out = sample_paths(folder, secrets.token_hex(8), ext)
    raw.write_bytes(data)
    try:
        await asyncio.to_thread(convert, raw, out)
        seconds = check_duration(await asyncio.to_thread(probe, out))
        audio = out.read_bytes()
    finally:
        raw.unlink(missing_ok=True)

    texts = [" ".join(transcript.split())[:600]] if transcript.strip() else None

    async def work(progress):
        progress("Sending the sample to Fish", 0.35)
        try:
            v = await kit.fish.clone(name, [(out.name, audio, "audio/mpeg")], texts=texts)
        finally:
            out.unlink(missing_ok=True)
        progress("Training the voice", 0.85)
        cache = getattr(kit.fish, "_voice_cache", None)
        if isinstance(cache, dict):
            cache.clear()   # so Mine shows the new voice at once (core's own clone route does this)
        return str((v or {}).get("id") or "")

    job = kit.start_job("clone", None, work)
    return {"job": job, "title": name, "seconds": round(seconds, 1)}


@router.get("/clone/{job}")
async def clone_state(job: str):
    row = kit.store.one("select * from jobs where id = ?", job)
    if not row:
        raise HTTPException(404, "No such job.")
    out = {"job": job, "status": row["status"], "detail": row["detail"], "progress": row["progress"],
           "voice": None}
    if row["status"] == "done" and row["result"]:
        try:
            v = await kit.fish.voice(row["result"])
        except kit.fish.FishError:
            v = {"id": row["result"], "title": "", "lang": [], "tags": [], "cover": None}
        v = dict(v or {})
        v["mine"] = True
        out["voice"] = v
    return out


@router.delete("/mine/{voice_id}")
async def delete_mine(voice_id: str):
    """Remove one of the account's own cloned voices (never a public library voice)."""
    if not VOICE_ID.fullmatch(voice_id):
        raise HTTPException(400, "Bad voice id.")
    owned = await fish_get("/model", [("page_size", "50"), ("page_number", "1"), ("self", "true")])
    ids = {str(m.get("_id")) for m in (owned.get("items") if isinstance(owned, dict) else []) or []}
    if voice_id not in ids:
        raise HTTPException(403, "That is not one of your voices.")
    if not kit.settings.fish_key:
        raise HTTPException(503, "No Fish Audio key is configured.")
    try:
        async with httpx.AsyncClient(base_url=kit.settings.fish_base, timeout=60,
                                     headers={"Authorization": f"Bearer {kit.settings.fish_key}",
                                              "User-Agent": "lorelei/0.1"}) as c:
            r = await c.delete(f"/model/{voice_id}")
    except httpx.TransportError as exc:
        raise HTTPException(502, f"Fish Audio is not reachable ({type(exc).__name__}).") from exc
    if r.status_code not in (200, 202, 204):
        raise HTTPException(502, f"Fish Audio answered HTTP {r.status_code}.")
    with kit.store.tx() as c:
        c.execute("delete from voicelab_favs where voice = ?", (voice_id,))
    cache = getattr(kit.fish, "_voice_cache", None)
    if isinstance(cache, dict):
        cache.clear()
    return {"ok": True, "voice": voice_id}
