"""Voicedesign: describe the narrator you want in words; get the free Fish voices that fit.

The prompt is turned into search hints by the free LLM, the public Fish library is searched
several ways at once (tag filters, language, title terms, Fish's own curated voices, the whole
popularity list), the candidates are merged and scored, and the best fifteen are re-ranked by
the LLM against the prompt. Nothing paid is touched: Fish's voice-design endpoint costs money
and this account has none, so design here means matching the free library.

Storage: ``voicedesign_prompts`` caches one answer per normalized prompt + language for a few
hours, because a design run costs two LLM calls and about a dozen library reads.
"""
from __future__ import annotations

import asyncio
import hashlib
import json
import math
import re
import time
from pathlib import Path

import httpx
from fastapi import APIRouter, HTTPException
from fastapi.responses import FileResponse
from pydantic import BaseModel

from .. import kit

TITLE = "Design a narrator"
WEB = True
WEB_CSS = True

SCHEMA = """
create table if not exists voicedesign_prompts (
    key text primary key,
    prompt text not null default '',
    data text not null default '{}',
    created real not null
);
"""

router = APIRouter(prefix="/api/voicedesign")

OFFICIAL = "d8b0991f96b44e489422ca2ddf0bd31d"   # Fish Official, the curated narrators
COVER_CDN = "https://public-platform.r2.fish.audio/"
CACHE_TTL = 6 * 3600
MAX_PROMPT = 400
PAGE_SIZE = 12
SHORTLIST = 15          # how many candidates the re-rank sees
RESULTS = 6             # what the sheet shows
CONCURRENCY = 5

GENDERS = {"male", "female"}
AGES = {"young", "middle-aged", "old"}
LANGUAGES = {
    "en", "es", "fr", "de", "it", "pt", "ru", "ja", "ko", "zh", "ar", "hi", "nl", "pl", "tr",
    "sv", "da", "fi", "no", "cs", "el", "he", "id", "ms", "th", "vi", "uk", "ro", "hu", "bg",
    "hr", "sk", "ta", "te", "bn", "fa", "ur", "ca", "et", "lt", "lv", "sl", "sr", "mk", "sq",
    "az", "ka", "hy", "kk", "uz", "mn", "ne", "si", "km", "lo", "my", "tl", "sw", "af", "am",
    "eu", "gl", "cy", "is", "ga", "mt", "lb",
}
LANG_LABEL = {"en": "English", "es": "Spanish", "fr": "French", "de": "German", "ja": "Japanese",
              "ko": "Korean", "zh": "Chinese", "ar": "Arabic", "it": "Italian", "pt": "Portuguese",
              "ru": "Russian", "hi": "Hindi"}

# scoring weights; the property test leans on every match term being non-negative
TAG_W = 2.0
STYLE_W = 1.6
GENDER_W = 3.0
AGE_W = 2.2
LANG_W = 2.5
AVOID_W = 3.0
SAMPLE_W = 0.5
POP_W = 1.1
AGE_OPPOSITE = {"young": "old", "old": "young", "middle-aged": ""}
ACCENTS = {"british", "american", "australian", "irish", "scottish", "canadian", "indian", "welsh"}
VERSION = "8"           # bumps the cache whenever the scoring or prompts change

PREVIEW_TEXT = "Here is how this voice reads. A steady pace, soft edges, and a little room to breathe."

HINTS_PROMPT = """You turn one listener's description of a narrator into search hints for a public voice library.

The library tags voices with plain words such as: male, female, young, middle-aged, old, narration, \
conversational, storytelling, calm, serious, warm, deep, soft, bright, authoritative, energetic, \
cheerful, dramatic, british, american.

Answer with JSON only, exactly this shape:
{"gender": "male" or "female" or "", "age": "young" or "middle-aged" or "old" or "", \
"language": an ISO code like "en" or "ja" or "", "tags": [up to 6 single lowercase words], \
"styles": [up to 3 delivery words], "avoid": [up to 3 words the description rules out], \
"search_terms": [up to 3 short phrases likely to appear in a voice title]}

Rules: lowercase words only, never a sentence; pick tags from the vocabulary above when it fits, \
otherwise one plain word; never invent a language the description does not imply; an empty list is fine.

Description: """

RERANK_PROMPT = """A listener described the narrator they want. Below are voice library candidates. \
Keep only the ones that really fit the description, best first, and say in one short clause why each fits.

Answer with JSON only: {"picks": [{"i": 1, "why": "low steady voice, reads like a documentary", "score": 88}]}

Rules: at most 10 picks; "i" is the candidate number; "why" is under 12 words, no quotes, no sentences \
about the candidate's name; "score" is 0 to 100. The tags are the ground truth about a voice; the title \
and description only support them. Gender, age, language and accent are requirements, not preferences: \
skip a candidate whose tags show a different gender or age, or a language the listener did not ask for. \
Skip a candidate that does not fit rather than ranking it low.

Description: """


# ---------------------------------------------------------------- prompt and hints


def normalize(prompt: str) -> str:
    """The cache key form of a prompt: lowercased, single spaces, no wrapping punctuation."""
    text = " ".join(str(prompt or "").split()).lower()[:MAX_PROMPT]
    return text.strip(" .,;:!?\"'")


def _safe_word(value: object) -> str:
    """A library word: lowercase, plain, short. Empty string when it is anything else."""
    w = " ".join(str(value or "").split()).lower().strip(" .,;:!?\"'")
    if not w or len(w) > 24 or not re.fullmatch(r"[a-z0-9][a-z0-9 \-]*", w):
        return ""
    return w


def clean_hints(raw: object) -> dict:
    """A hints object with only known, short, lowercase words; unknown or contradictory ones dropped.

    A word in ``avoid`` is never also a wanted tag, so a matching tag can only ever help a candidate.
    """
    d = raw if isinstance(raw, dict) else {}

    def words(key: str, limit: int) -> list[str]:
        out: list[str] = []
        vals = d.get(key)
        if not isinstance(vals, list):
            return out
        for v in vals:
            w = _safe_word(v)
            if not w:
                continue
            if w not in out:
                out.append(w)
            if len(out) >= limit:
                break
        return out

    gender = str(d.get("gender") or "").strip().lower()
    age = str(d.get("age") or "").strip().lower().replace("_", "-")
    lang = str(d.get("language") or "").strip().lower()
    avoid = words("avoid", 3)
    tags = [t for t in words("tags", 6) if t not in avoid]
    styles = [s for s in words("styles", 3) if s not in avoid]
    return {
        "gender": gender if gender in GENDERS else "",
        "age": age if age in AGES else "",
        "language": lang if lang in LANGUAGES else "",
        "tags": tags,
        "styles": styles,
        "avoid": avoid,
        "search_terms": [t for t in words("search_terms", 3) if t not in avoid],
    }


async def hints_for(prompt: str, language: str = "") -> dict:
    """The LLM's reading of the description, with the caller's language taking precedence."""
    raw = await kit.llm_json(HINTS_PROMPT + prompt, max_tokens=300, temperature=0.2)
    hints = clean_hints(raw)
    if language in LANGUAGES:
        hints["language"] = language
    return hints


# ---------------------------------------------------------------- library search


def query_plans(hints: dict) -> list[list[tuple[str, str]]]:
    """Every way this design reads the library, as Fish query parameter lists."""
    lang = hints.get("language") or ""
    plans: list[list[tuple[str, str]]] = []

    def base(tag: str | None, page: int, size: int = PAGE_SIZE) -> list[tuple[str, str]]:
        p: list[tuple[str, str]] = []
        if tag:
            p.append(("tag", tag))
        p += [("page_size", str(size)), ("page_number", str(page)), ("sort_by", "task_count")]
        if lang:
            p.append(("language", lang))
        return p

    for tag in [t for t in (_safe_word(x) for x in hints.get("tags") or []) if t][:3]:
        plans.append(base(tag, 1))
        plans.append(base(tag, 2))
    for style in [s for s in (_safe_word(x) for x in hints.get("styles") or []) if s][:2]:
        plans.append(base(style, 1))
    if lang:
        plans.append([("language", lang), ("page_size", str(PAGE_SIZE)), ("page_number", "1"),
                      ("sort_by", "task_count")])
    for term in [t for t in (_safe_word(x) for x in hints.get("search_terms") or []) if t][:2]:
        plans.append([("title", term[:40]), ("page_size", "8"), ("page_number", "1"), ("sort_by", "task_count")])
    for page in (1, 2):
        plans.append([("author_id", OFFICIAL), ("page_size", str(PAGE_SIZE)), ("page_number", str(page)),
                      ("sort_by", "task_count")])
    plans.append([("page_size", str(PAGE_SIZE)), ("page_number", "1"), ("sort_by", "task_count")])
    return plans


async def fish_search(params: list[tuple[str, str]]) -> list[dict]:
    """One /model read; an empty list on any failure so one dead query never sinks a design."""
    if not kit.settings.fish_key:
        raise HTTPException(503, "No Fish Audio key is configured.")
    try:
        async with httpx.AsyncClient(base_url=kit.settings.fish_base, timeout=25,
                                     headers={"Authorization": f"Bearer {kit.settings.fish_key}",
                                              "User-Agent": "lorelei/0.1"}) as c:
            r = await c.get("/model", params=params)
    except httpx.TransportError:
        return []
    if r.status_code != 200:
        return []
    try:
        data = r.json()
    except ValueError:
        return []
    items = data.get("items") if isinstance(data, dict) else None
    return [m for m in items or [] if isinstance(m, dict) and m.get("_id")]


async def gather(plans: list[list[tuple[str, str]]]) -> list[dict]:
    """Run every plan at once (a few at a time) and merge the answers by voice id."""
    sem = asyncio.Semaphore(CONCURRENCY)

    async def one(p: list[tuple[str, str]]) -> list[dict]:
        async with sem:
            return await fish_search(p)

    results = await asyncio.gather(*(one(p) for p in plans), return_exceptions=True)
    seen: dict[str, dict] = {}
    for batch in results:
        if isinstance(batch, BaseException):
            continue
        for m in batch:
            vid = str(m.get("_id"))
            if vid not in seen:
                seen[vid] = m
    return list(seen.values())


# ---------------------------------------------------------------- scoring


def _words(text: str) -> set[str]:
    return set(re.findall(r"[a-z0-9]+", str(text or "").lower()))


def score(item: dict, hints: dict) -> float:
    """How well one library voice fits the hints. Every match term is a bonus, so a candidate
    that carries one more wanted tag can never score lower than the same candidate without it."""
    tags = {str(t).lower() for t in item.get("tags") or []}
    langs = {str(x).lower() for x in item.get("languages") or []}
    text = _words(str(item.get("title") or "") + " " + str(item.get("description") or ""))
    s = 0.0
    for t in set(hints.get("tags") or []):
        if t in tags:
            s += TAG_W
        elif t in text:
            s += TAG_W * 0.6
    for t in set(hints.get("styles") or []):
        if t in tags:
            s += STYLE_W
        elif t in text:
            s += STYLE_W * 0.7
    gender = hints.get("gender") or ""
    if gender and gender in tags:
        s += GENDER_W
    age = hints.get("age") or ""
    if age and age in tags:
        s += AGE_W
    lang = hints.get("language") or ""
    if lang and lang in langs:
        s += LANG_W
    if gender == "male" and "female" in tags:
        s -= 2.0
    elif gender == "female" and "male" in tags:
        s -= 2.0
    elif gender and "neutral" in tags:
        s -= 1.0      # a voice that calls itself neutral is a weaker answer to a stated gender
    opposite = AGE_OPPOSITE.get(age, "")
    if opposite and opposite in tags and age not in tags:
        s -= 1.2
    for t in set(hints.get("avoid") or []):
        if t in tags or t in text:
            s -= AVOID_W
    if item.get("samples"):
        s += SAMPLE_W
    try:
        uses = max(0, int(item.get("task_count") or 0))
    except (TypeError, ValueError):
        uses = 0
    s += POP_W * math.log10(1 + uses) / 4.0
    return round(s, 4)


def _uses(m: dict) -> int:
    try:
        return max(0, int(m.get("task_count") or 0))
    except (TypeError, ValueError):
        return 0


def shortlist(items: list[dict], hints: dict, n: int = SHORTLIST) -> list[dict]:
    """The best ``n`` distinct voices for these hints, most fitting first."""
    ranked = sorted(items, key=lambda m: (-score(m, hints), -_uses(m)))
    return ranked[:n]


def tier(m: dict, hints: dict) -> tuple[int, int, int]:
    """Hard-requirement classes for one voice: (language, gender, accent). 0 is a match,
    1 is unknown, 2 contradicts. The re-rank may not lift a 2 above a 0."""
    tags = {str(t).lower() for t in m.get("tags") or []}
    langs = {str(x).lower() for x in m.get("languages") or []}
    text = _words(str(m.get("title") or "") + " " + str(m.get("description") or ""))
    lang = hints.get("language") or ""
    lt = 0 if (not lang or lang in langs) else 2
    gender = hints.get("gender") or ""
    if not gender:
        gt = 0
    elif gender in tags:
        gt = 0
    elif ("female" if gender == "male" else "male") in tags or "neutral" in tags:
        gt = 2
    else:
        gt = 1
    wanted = [a for a in (hints.get("tags") or []) if a in ACCENTS]
    if not wanted:
        at = 0
    elif any(a in tags or a in text for a in wanted):
        at = 0
    elif any(a in tags or a in text for a in ACCENTS - set(wanted)):
        at = 2
    else:
        at = 1
    return (lt, gt, at)


def settle(items: list[dict], hints: dict) -> list[dict]:
    """Stable sort by the hard requirements, so the closest fit leads even if the model waffled."""
    return sorted(items, key=lambda m: tier(m, hints))


def ensure_hard(final: list[dict], short: list[dict], hints: dict) -> list[dict]:
    """If the answer satisfies none of a stated requirement (language, gender, named accent),
    lift the best voice that does, rather than answering a question nobody asked."""
    wanted = []
    if hints.get("language"):
        wanted.append(0)
    if hints.get("gender"):
        wanted.append(1)
    if any(t in ACCENTS for t in hints.get("tags") or []):
        wanted.append(2)
    for slot in wanted:
        if any(tier(m, hints)[slot] == 0 for m in final):
            continue
        have = {m.get("_id") for m in final}
        for m in settle(short, hints):
            t = tier(m, hints)
            if t[slot] == 0 and t[0] < 2 and t[1] < 2 and m.get("_id") not in have:
                final.insert(0, dict(m, why="", fit=None))
                break
    return final[:RESULTS]


def shape(m: dict, *, why: str = "", fit: float | None = None, match: float = 0.0) -> dict:
    cover = m.get("cover_image")
    sample = (m.get("samples") or [{}])[0] if isinstance(m.get("samples"), list) else {}
    return {
        "id": str(m.get("_id") or ""),
        "title": " ".join(str(m.get("title") or "").split())[:80] or "Untitled voice",
        "lang": [str(x) for x in m.get("languages") or []],
        "tags": [str(t) for t in (m.get("tags") or [])][:8],
        "description": " ".join(str(m.get("description") or "").split())[:200],
        "cover": (COVER_CDN + str(cover)) if cover else None,
        "sample": (sample.get("audio") if isinstance(sample, dict) else None) or None,
        "uses": int(m.get("task_count") or 0),
        "author": str((m.get("author") or {}).get("nickname") or ""),
        "why": why,
        "fit": fit,
        "match": round(match, 2),
    }


# ---------------------------------------------------------------- re-rank


def clean_picks(raw: object, n: int) -> list[dict]:
    """The LLM's picks, keeping only real candidate numbers, one per candidate, best first."""
    d = raw if isinstance(raw, dict) else {}
    picks = d.get("picks")
    if not isinstance(picks, list):
        picks = d if isinstance(d, list) else []
    out: list[dict] = []
    seen: set[int] = set()
    for p in picks:
        if not isinstance(p, dict):
            continue
        try:
            i = int(p.get("i"))
        except (TypeError, ValueError):
            continue
        if not (1 <= i <= n) or i in seen:
            continue
        try:
            fit = max(0.0, min(100.0, float(p.get("score"))))
        except (TypeError, ValueError):
            fit = 50.0
        why = " ".join(str(p.get("why") or "").split())[:110].strip(" .,;:")
        seen.add(i)
        out.append({"i": i, "why": why, "fit": round(fit, 1)})
    out.sort(key=lambda p: -p["fit"])
    return out


async def rerank(prompt: str, cands: list[dict], hints: dict | None = None) -> list[dict]:
    """The LLM's order and one-line reason per candidate; heuristic order if it fails."""
    lines = []
    for k, m in enumerate(cands, 1):
        tags = ", ".join(str(t) for t in (m.get("tags") or [])[:8])
        langs = ", ".join(str(x) for x in (m.get("languages") or [])[:3])
        desc = " ".join(str(m.get("description") or "").split())[:140]
        lines.append(f"{k}. {m.get('title')} | tags: {tags} | languages: {langs} | {desc}")
    hh = hints or {}
    wanted = ", ".join([x for x in [hh.get("gender"), hh.get("age"), hh.get("language")] if x] +
                       list(hh.get("tags") or [])[:5])
    ask = (RERANK_PROMPT + prompt + (f"\n\nWanted: {wanted}" if wanted else "") +
           "\n\nCandidates:\n" + "\n".join(lines))
    try:
        picks = clean_picks(await kit.llm_json(ask, max_tokens=700, temperature=0.2), len(cands))
    except Exception:   # a dead model must not lose the heuristic ranking
        picks = []
    if not picks:
        return [dict(m, why="", fit=None) for m in cands]
    out = []
    for p in picks[:10]:
        m = dict(cands[p["i"] - 1])
        m["why"] = p["why"]
        m["fit"] = p["fit"]
        out.append(m)
    return out


# ---------------------------------------------------------------- cache


def cache_key(prompt: str, language: str) -> str:
    return hashlib.sha256(f"voicedesign|{VERSION}|{normalize(prompt)}|{language}".encode()).hexdigest()[:32]


def cached(key: str) -> dict | None:
    row = kit.store.one("select data, created from voicedesign_prompts where key = ?", key)
    if not row:
        return None
    if time.time() - float(row["created"] or 0) > CACHE_TTL:
        return None
    try:
        data = json.loads(row["data"] or "{}")
    except json.JSONDecodeError:
        return None
    return data if isinstance(data, dict) and data.get("items") else None


def remember(key: str, prompt: str, data: dict) -> None:
    with kit.store.tx() as c:
        c.execute("insert or replace into voicedesign_prompts (key, prompt, data, created) values (?,?,?,?)",
                  (key, prompt[:MAX_PROMPT], json.dumps(data), time.time()))


# ---------------------------------------------------------------- one design run


async def design(prompt: str, language: str = "", *, extra_tags: list[str] | None = None,
                 avoid: list[str] | None = None, base_hints: dict | None = None) -> dict:
    """Hints, search, score, re-rank. ``base_hints`` skips the first LLM call when known."""
    started = time.time()
    hints = dict(base_hints) if base_hints else await hints_for(prompt, language)
    if language in LANGUAGES:
        hints["language"] = language
    if extra_tags:
        merged = [w for w in (_safe_word(x) for x in list(extra_tags) + list(hints.get("tags") or [])) if w]
        hints["tags"] = [t for t in dict.fromkeys(merged) if t not in set(avoid or [])][:6]
    if avoid:
        bad = {w for w in (_safe_word(x) for x in avoid) if w}
        hints["avoid"] = [t for t in dict.fromkeys(list(hints.get("avoid") or []) + list(avoid))][:6]
        hints["tags"] = [t for t in hints.get("tags") or [] if t not in bad]
        hints["styles"] = [t for t in hints.get("styles") or [] if t not in bad]

    found = await gather(query_plans(hints))
    if not found:
        raise HTTPException(502, "Fish Audio is not listing any voices right now.")
    short = shortlist(found, hints)
    ranked = settle(await rerank(prompt, short, hints), hints)
    # never show a voice that speaks another language or contradicts the stated gender
    picked = [m for m in ranked if tier(m, hints)[0] < 2 and tier(m, hints)[1] < 2]
    final = picked[:RESULTS]
    if len(final) < RESULTS:
        used = {m.get("_id") for m in final}
        for m in settle(short, hints):
            if len(final) >= RESULTS:
                break
            if m.get("_id") in used or tier(m, hints)[0] == 2 or tier(m, hints)[1] == 2:
                continue
            final.append(dict(m, why="", fit=None))
            used.add(m.get("_id"))
    final = ensure_hard(final, short, hints)
    return {
        "prompt": " ".join(prompt.split())[:MAX_PROMPT],
        "hints": hints,
        "items": [shape(m, why=m.get("why") or "", fit=m.get("fit"), match=score(m, hints)) for m in final],
        "seen": len(found),
        "ms": int((time.time() - started) * 1000),
        "v": VERSION,
    }


# ---------------------------------------------------------------- routes


class MatchIn(BaseModel):
    prompt: str
    language: str = ""


@router.post("/match")
async def match(req: MatchIn):
    prompt = " ".join((req.prompt or "").split())[:MAX_PROMPT]
    if len(prompt) < 3:
        raise HTTPException(422, "Describe the narrator in a few words.")
    language = req.language if req.language in LANGUAGES else ""
    key = cache_key(prompt, language)
    hit = cached(key)
    if hit:
        return {**hit, "cached": True, "ms": 0}
    out = await design(prompt, language)
    remember(key, prompt, out)
    return {**out, "cached": False}


class RefineIn(BaseModel):
    prompt: str
    liked: list[str] = []
    disliked: list[str] = []
    language: str = ""


async def _tags_of(voice_ids: list[str]) -> list[str]:
    out: list[str] = []
    for vid in voice_ids[:6]:
        if not re.fullmatch(r"[0-9a-f]{32}", str(vid)):
            continue
        try:
            v = await kit.fish.voice(str(vid))
        except Exception:
            continue
        for t in (v or {}).get("tags") or []:
            w = str(t).lower().strip()
            if w and len(w) <= 24 and w not in out:
                out.append(w)
    return out


@router.post("/refine")
async def refine(req: RefineIn):
    """Nudge the search toward what the listener liked and away from what they did not."""
    prompt = " ".join((req.prompt or "").split())[:MAX_PROMPT]
    if len(prompt) < 3:
        raise HTTPException(422, "Describe the narrator in a few words.")
    language = req.language if req.language in LANGUAGES else ""
    liked, disliked = await asyncio.gather(_tags_of(req.liked), _tags_of(req.disliked))
    avoid = [t for t in disliked if t not in liked][:3]
    boost = [t for t in liked if t not in avoid][:4]
    base = cached(cache_key(prompt, language)) or {}
    hints = base.get("hints") if isinstance(base.get("hints"), dict) else None
    out = await design(prompt, language, extra_tags=boost, avoid=avoid, base_hints=hints)
    return {**out, "cached": False, "nudged": {"boost": boost, "penalize": avoid}}


# ---------------------------------------------------------------- preview


class PreviewIn(BaseModel):
    voice: str
    text: str = ""


def clip_dir() -> Path:
    p = kit.feature_dir("voicedesign") / "clips"
    p.mkdir(parents=True, exist_ok=True)
    return p


@router.post("/preview")
async def preview(req: PreviewIn):
    """A short line in this voice, synthesized once and served from here."""
    if not re.fullmatch(r"[0-9a-f]{32}", str(req.voice)):
        raise HTTPException(400, "Bad voice id.")
    text = " ".join(req.text.split())[:200] or PREVIEW_TEXT
    key = hashlib.sha256(f"voicedesign|{req.voice}|{text}".encode()).hexdigest()[:32]
    path = clip_dir() / f"{key}.mp3"
    if not path.is_file():
        try:
            res = await kit.fish.synthesize(text, req.voice)
        except kit.fish.FishError as exc:
            raise HTTPException(502, str(exc)[:240]) from exc
        path.write_bytes(res.audio)
    return {"url": f"/api/voicedesign/clip/{key}.mp3", "voice": req.voice, "text": text}


@router.get("/clip/{name}")
async def clip(name: str):
    if not re.fullmatch(r"[0-9a-f]{32}\.mp3", name):
        raise HTTPException(400, "Bad clip name.")
    p = clip_dir() / name
    if not p.is_file():
        raise HTTPException(404, "Not found.")
    return FileResponse(p, media_type="audio/mpeg", headers={"Cache-Control": "private, max-age=86400"})
