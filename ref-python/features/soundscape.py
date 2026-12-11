"""Soundscape: an ambience bed under the narration, chosen from each chapter's mood.

Every scene is synthesised in the browser with the Web Audio API, so there are no audio files
anywhere; this module only decides which scene belongs to which chapter. A job asks the
language model once per chapter (the first 3000 characters are plenty to set a mood) for a
scene from the fixed list and an intensity, then stores the answer in the document's
``extra.soundscape``. Answers are validated: an unknown scene or a wild intensity is never
stored as-is.
"""
from __future__ import annotations

import time

from fastapi import APIRouter, HTTPException
from pydantic import BaseModel

from .. import kit

TITLE = "Soundscape"
WEB = True
WEB_CSS = True

router = APIRouter(prefix="/api/soundscape")

CHARS = 3000
MAX_CHAPTERS = 40
DEFAULT_INTENSITY = 0.4

# The scene catalogue. ``use`` tells the model what the scene is for; the browser has the
# matching generator in web/assets/features/soundscape-audio.js (same ids, same order).
SCENES: list[dict] = [
    {"id": "rain", "label": "Rain", "hint": "Steady rain on a window",
     "use": "storms, grief, waiting, a grey afternoon"},
    {"id": "fireplace", "label": "Fireplace", "hint": "Low embers and soft crackle",
     "use": "a warm room, comfort, an intimate story being told"},
    {"id": "ocean", "label": "Ocean", "hint": "Slow waves breaking and drawing back",
     "use": "the sea, distance, longing, slow time"},
    {"id": "forest", "label": "Forest", "hint": "Leaves, air and distant birds",
     "use": "daylight outdoors, walking, a green and living world"},
    {"id": "cafe", "label": "Cafe", "hint": "A room of low conversation",
     "use": "company, a public room, ordinary life going on"},
    {"id": "night", "label": "Night", "hint": "Crickets in warm darkness",
     "use": "night outdoors, heat, sleeplessness, being watched"},
    {"id": "library", "label": "Library", "hint": "The quiet of a reading room",
     "use": "calm exposition, study, a neutral bed for plain prose"},
    {"id": "pad-d", "label": "Drone in D", "hint": "A soft score, low and grave",
     "use": "dread, awe, the sublime, a serious turn"},
    {"id": "pad-a", "label": "Drone in A", "hint": "A soft score, open and bright",
     "use": "wonder, tenderness, a hopeful passage"},
    {"id": "pad-f", "label": "Drone in F", "hint": "A soft score, warm and still",
     "use": "memory, elegy, the end of something"},
]
SCENE_BY_ID = {s["id"]: s for s in SCENES}

# Loose names a model may reach for instead of the exact id.
ALIASES = {
    "fire": "fireplace", "fire-place": "fireplace", "hearth": "fireplace", "crackling": "fireplace",
    "sea": "ocean", "waves": "ocean", "beach": "ocean", "surf": "ocean",
    "rainfall": "rain", "rainstorm": "rain", "storm": "rain", "thunder": "rain",
    "birds": "forest", "woods": "forest", "nature": "forest", "jungle": "forest",
    "cafe-murmur": "cafe", "coffee-shop": "cafe", "restaurant": "cafe", "crowd": "cafe",
    "crickets": "night", "nighttime": "night", "dark": "night", "insects": "night",
    "room": "library", "room-tone": "library", "study": "library", "quiet": "library", "silence": "library",
    "drone": "pad-d", "pad": "pad-d", "music": "pad-d", "score": "pad-d", "strings": "pad-d",
    "pad-d-minor": "pad-d", "pad-a-minor": "pad-a", "pad-f-major": "pad-f",
}


class SoundscapeError(RuntimeError):
    """A message the user can act on."""


# ---------------------------------------------------------------- validation


def coerce_scene(value) -> str | None:
    """A scene id from a model answer, or None when it is not one of ours."""
    if not isinstance(value, str):
        return None
    key = value.strip().lower().replace("_", "-").replace(" ", "-")
    key = ALIASES.get(key, key)
    if key in SCENE_BY_ID:
        return key
    # "rain (light)" or "scene: ocean" still name a scene.
    for scene_id in SCENE_BY_ID:
        if scene_id in key.split("-") or key.startswith(scene_id):
            return scene_id
    return None


def clamp_intensity(value, default: float = DEFAULT_INTENSITY) -> float:
    """0..1, rounded to two places; anything unusable becomes the default."""
    try:
        f = float(value)
    except (TypeError, ValueError):
        return default
    if f != f:  # NaN
        return default
    return round(max(0.0, min(1.0, f)), 2)


def coerce_mood(data, title: str, chapter: int) -> dict | None:
    """One stored mood from a model answer, or None when the answer cannot be used."""
    if isinstance(data, list):
        data = data[0] if data else None
    if isinstance(data, dict) and "scene" not in data:
        for key in ("mood", "chapter", "result", "answer"):
            if isinstance(data.get(key), dict):
                data = data[key]
                break
    if not isinstance(data, dict):
        return None
    scene = coerce_scene(data.get("scene"))
    if not scene:
        return None
    why = data.get("why") or data.get("reason") or ""
    return {"chapter": chapter, "title": title[:120], "scene": scene,
            "intensity": clamp_intensity(data.get("intensity")), "why": str(why)[:120]}


# ---------------------------------------------------------------- prompts


def chapter_spans(body: dict) -> list[tuple[int, int]]:
    chs = body["chapters"]
    out = []
    for c, ch in enumerate(chs):
        p1 = chs[c + 1]["para"] if c + 1 < len(chs) else len(body["paras"])
        out.append((int(ch["para"]), int(p1)))
    return out


def chapter_text(body: dict, p0: int, p1: int, limit: int = CHARS) -> str:
    """The readable start of one chapter, at most ``limit`` characters."""
    parts: list[str] = []
    total = 0
    for p in range(p0, p1):
        para = body["paras"][p]
        if para.get("skip"):
            continue
        text = (para.get("text") or "").strip()
        if not text:
            continue
        parts.append(text)
        total += len(text) + 2
        if total >= limit:
            break
    return "\n\n".join(parts)[:limit]


def scene_list_text() -> str:
    return "\n".join(f"- {s['id']}: {s['hint']}. For {s['use']}." for s in SCENES)


def build_messages(doc_title: str, chapter: int, of: int, title: str, text: str) -> list[dict]:
    system = ("You choose the background ambience for one chapter of an audiobook. Pick exactly one "
              "scene from the list and an intensity between 0 and 1. The ambience sits far under a "
              "spoken voice: it sets a mood and never competes with the words. Plain prose usually "
              "wants a quiet bed (library, rain). Answer with JSON only.")
    user = (f'Book: "{doc_title}". Chapter {chapter + 1} of {of}, titled "{title or "untitled"}".\n\n'
            f"Scenes:\n{scene_list_text()}\n\n"
            f"Chapter text (first {CHARS} characters):\n{text}\n\n"
            'Return {"scene": "<one id from the list>", "intensity": <number 0 to 1>, '
            '"why": "<eight words at most>"}.')
    return [{"role": "system", "content": system}, {"role": "user", "content": user}]


# ---------------------------------------------------------------- document plumbing


def _doc(doc_id: str) -> tuple[dict, dict]:
    try:
        return kit.doc(doc_id)
    except KeyError:
        raise HTTPException(404, "That document is not in the library.") from None


def stored(meta: dict) -> dict:
    sc = (meta.get("extra") or {}).get("soundscape")
    return sc if isinstance(sc, dict) else {}


# ---------------------------------------------------------------- the job


def _work(doc_id: str, limit: int):
    async def work(progress) -> str:
        meta, body = kit.doc(doc_id)
        spans = chapter_spans(body)
        if not spans:
            raise SoundscapeError("This document has no chapters to score.")
        spans = spans[:limit]
        moods: list[dict] = []
        skipped = 0
        last = ""
        for idx, (p0, p1) in enumerate(spans):
            title = (body["chapters"][idx].get("title") or "").strip()
            progress(f"Listening to chapter {idx + 1} of {len(spans)}", 0.03 + 0.92 * idx / len(spans))
            text = chapter_text(body, p0, p1)
            if not text.strip():
                skipped += 1
                continue
            try:
                data = await kit.llm_json(build_messages(meta["title"], idx, len(spans), title, text),
                                          max_tokens=160)
            except kit.LLMError as exc:
                last = str(exc)[:200]
                skipped += 1
                continue
            mood = coerce_mood(data, title, idx)
            if not mood:
                skipped += 1
                continue
            moods.append(mood)
        if not moods:
            raise SoundscapeError(last or "The language model did not choose a scene for any chapter.")
        progress("Saving the scenes", 0.97)
        payload = {"created": time.time(), "scenes": moods, "skipped": skipped,
                   "chapters": len(spans), "of": len(chapter_spans(body))}
        kit.set_doc_extra(doc_id, soundscape=payload)
        return doc_id

    return work


class Req(BaseModel):
    chapters: int = 0


@router.get("/scenes")
async def scenes():
    return {"scenes": SCENES}


@router.post("/{doc_id}/moods")
async def start(doc_id: str, req: Req | None = None):
    _doc(doc_id)
    want = int((req.chapters if req else 0) or 0)
    limit = MAX_CHAPTERS if want <= 0 else max(1, min(want, MAX_CHAPTERS))
    job = kit.start_job("soundscape", doc_id, _work(doc_id, limit))
    return {"job": job, "doc": doc_id, "chapters": limit}


@router.get("/{doc_id}/moods")
async def get_moods(doc_id: str):
    meta, _ = _doc(doc_id)
    sc = stored(meta)
    items = sc.get("scenes") if isinstance(sc.get("scenes"), list) else []
    return {"doc": doc_id, "scenes": items, "created": sc.get("created") or 0,
            "chapters": sc.get("chapters") or 0, "of": sc.get("of") or 0,
            "skipped": sc.get("skipped") or 0, "catalog": SCENES}


@router.delete("/{doc_id}/moods")
async def clear_moods(doc_id: str):
    _doc(doc_id)
    kit.set_doc_extra(doc_id, soundscape=None)
    return {"ok": True, "doc": doc_id}
