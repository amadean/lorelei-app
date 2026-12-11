"""Character voices: who speaks each quoted line, and a Fish voice of their own.

The analysis finds quoted speech in the paragraphs of the first chapters, asks the free
LLM to attribute every quote to a character (with a deterministic fallback for explicit
tags such as "said Elizabeth"), gives every speaking character a distinct Fish voice
beside the narrator, and rewrites the document body so each quoted span is its own
segment with ``role = character index + 1``. ``kit.speakers_for`` maps that role to a
voice, so playback, highlighting, caching and prefetching all keep working.
"""
from __future__ import annotations

import json
import re
import time
from collections import Counter
from string import Template

from fastapi import APIRouter, HTTPException
from pydantic import BaseModel

from .. import kit

TITLE = "Character voices"
WEB = True
WEB_CSS = True

router = APIRouter(prefix="/api/cast")

BATCH = 40           # paragraphs of dialogue per LLM request
MAX_CHARS = 14       # speaking characters kept; the rest fall back to the narrator
DEFAULT_CHAPTERS = 3
VOICE_TTL = 86400

# ---------------------------------------------------------------- quotes


OPENERS = {"\u201c": "\u201d", "\u2018": "\u2019"}   # curly double, curly single
_STRAIGHT = '"'
_OPEN_BEFORE = set(" \t\n([{\u2014\u2013-*\u201c\u2018\u2019'")


def _looks_open(text: str, i: int) -> bool:
    """A straight double quote opens speech when it follows a break and another one follows it."""
    if i > 0 and text[i - 1] not in _OPEN_BEFORE:
        return False
    return text.find('"', i + 1) >= 0


def quote_spans(text: str, carry: bool = False) -> tuple[list[tuple[int, int]], bool]:
    """Quoted spans in one paragraph, and whether a quote runs past its end.

    ``carry`` is true when the previous paragraph left a double quote open, which is how
    a speech that runs over several paragraphs is printed: every paragraph opens with a
    quote mark and only the last one closes it.
    """
    n = len(text)
    spans: list[tuple[int, int]] = []
    i = 0
    if carry:
        end = max(text.find("\u201d"), text.find('"'))
        if end < 0:
            return ([(0, n)] if text.strip() else []), True
        spans.append((0, end + 1))
        i = end + 1
    while i < n:
        ch = text[i]
        closer = OPENERS.get(ch)
        if closer is None and ch == _STRAIGHT and _looks_open(text, i):
            closer = _STRAIGHT
        if closer is None:
            i += 1
            continue
        end = text.find(closer, i + 1)
        if end < 0:                      # runs past this paragraph
            if text[i:].strip():
                spans.append((i, n))
            return spans, ch != "\u2018"  # a lone curly single quote does not carry over
        spans.append((i, end + 1))
        i = end + 1
    return spans, False


def find_dialogue(paras: list[dict], p0: int, p1: int) -> list[dict]:
    """Every quoted span between paragraphs ``p0`` and ``p1``: {p, o, n, text}."""
    out: list[dict] = []
    carry = False
    for p in range(max(0, p0), min(p1, len(paras))):
        para = paras[p]
        if para.get("skip") or para.get("kind") == "h":
            carry = False
            continue
        spans, carry = quote_spans(para["text"], carry)
        for s, e in spans:
            out.append({"p": p, "o": s, "n": e - s, "text": para["text"][s:e]})
    return out


def plan_segments(text: str, spans: list[tuple[int, int]], limit: int = 420) -> list[tuple[int, int, int | None]]:
    """Cut a paragraph into segments that tile it exactly; a quoted piece keeps its span index."""
    raw: list[tuple[int, int, int | None]] = []
    cur = 0
    for k, (s, e) in enumerate(spans):
        if s > cur:
            raw.append((cur, s, None))
        raw.append((s, e, k))
        cur = e
    if cur < len(text):
        raw.append((cur, len(text), None))
    pieces: list[tuple[int, int, int | None]] = []
    for s, e, k in raw:
        if e - s <= limit:
            pieces.append((s, e, k))
            continue
        for a, b in kit.segment.split_paragraph(text[s:e], limit):
            pieces.append((s + a, s + b, k))
    out: list[list] = []
    for s, e, k in pieces:
        s = 0 if not out else out[-1][1]
        if e <= s:
            continue
        out.append([s, e, k])
    if not out:
        return [(0, len(text), None)]
    out[-1][1] = len(text)
    return [(s, e - s, k) for s, e, k in out]


def rewrite(body: dict, p0: int, p1: int, spans_by_para: dict[int, list], roles: dict[tuple[int, int], int]) -> dict:
    """A body whose paragraphs in [p0, p1) are cut at their quotes and carry their roles."""
    paras = body["paras"]
    old: dict[int, list] = {}
    for s in body["segments"]:
        old.setdefault(s["para"], []).append(s)
    segs: list[dict] = []
    for p, para in enumerate(paras):
        if not (p0 <= p < p1):
            segs.extend(old.get(p, []))
            continue
        if para.get("skip"):
            continue
        for o, n, k in plan_segments(para["text"], spans_by_para.get(p, [])):
            segs.append({"i": len(segs), "para": p, "o": o, "n": n, "text": para["text"][o:o + n],
                         "kind": para["kind"], "role": roles.get((p, k)) if k is not None else None, "cue": ""})
    chapters = body["chapters"]
    for ch in chapters:                       # keep chapter jumps right after the renumbering
        ch["seg"] = next((i for i, s in enumerate(segs) if s["para"] >= ch["para"]), len(segs))
    return {"chapters": chapters, "paras": paras, "segments": segs,
            "chars": sum(len(s["text"]) for s in segs),
            "minutes": round(sum(len(s["text"]) for s in segs) / 15 / 60, 1)}

# ---------------------------------------------------------------- naming


_SPEECH_VERBS = ("said|cried|replied|answered|asked|exclaimed|added|continued|observed|returned|remarked|"
                 "whispered|shouted|repeated|interrupted|protested|persisted|resumed|murmured|laughed|began")
_TITLE = r"(?:Mr\.|Mrs\.|Miss|Lady|Sir|Colonel|Captain|Dr\.|Aunt|Uncle)"
_TAIL_TAG = re.compile(rf"\b(?:{_SPEECH_VERBS})\b[, ]{{0,2}}(?:(?:the|his|her)\s+)?((?:{_TITLE})\s)?([A-Z][a-z]+)")
_HEAD_TAG = re.compile(rf"((?:{_TITLE})\s)?([A-Z][a-z]+)\s+(?:{_SPEECH_VERBS})\b[^.!?\u201c\u201d]{{0,24}}$")
_NOT_A_NAME = {"narrator", "unknown", "someone", "somebody", "he", "she", "they", "it", "i", "you", "we",
               "the", "a", "an", "his", "her", "their", "man", "woman", "voice", "everyone", "nobody"}


def clean_name(raw) -> str:
    """A usable character name, or "" for the things a model says when it does not know."""
    name = re.sub(r"\s+", " ", str(raw or "")).strip().strip("\"'.,;:!?\u201c\u201d\u2018\u2019*_ ")
    name = re.sub(r"^(?:the|a|an)\s+", "", name, flags=re.I)
    if not name or name.lower() in _NOT_A_NAME or len(name) > 60 or not re.search(r"[A-Za-z]", name):
        return ""
    return name


def tag_name(text: str, o: int, n: int) -> str:
    """The speaker named by an explicit tag ("said Elizabeth", "Mr. Bennet replied"), or ""."""
    tail = text[o + n:o + n + 80]
    m = _TAIL_TAG.search(tail)
    if m:
        name = clean_name(f"{m.group(1) or ''}{m.group(2)}")
        if name:
            return name
    head = text[max(0, o - 60):o]
    m = _HEAD_TAG.search(head)
    if m:
        return clean_name(f"{m.group(1) or ''}{m.group(2)}")
    return ""


def canonical_map(counts: dict[str, int]) -> dict[str, str]:
    """Fold "Elizabeth" into "Elizabeth Bennet" (and other short forms into their full name)."""
    toks = {n: frozenset(re.findall(r"[a-z]+", n.lower())) for n in counts}
    out: dict[str, str] = {}
    for n in counts:
        best = n
        for m in counts:
            if toks[n] < toks[m] or (m != n and toks[n] == toks[m] and counts[m] > counts[n]):
                if len(toks[m]) > len(toks[best]) or (len(toks[m]) == len(toks[best]) and counts.get(m, 0) > counts.get(best, 0)):
                    best = m
        out[n] = best
    return out

# ---------------------------------------------------------------- LLM attribution

PROMPT = Template("""You are casting the voices for an audiobook. Say which character speaks each quoted line.

Book: $title
$context$known
PARAGRAPHS AND THEIR QUOTED LINES ("p" is the paragraph number, "line" counts inside the paragraph):
$lines

Rules:
- Use the name the book uses for the character ("Elizabeth", "Mr. Bennet", "Lady Catherine").
- Only real speaking characters. Never answer "narrator", "unknown" or "someone". A line may be spoken by a
  person the narration only implies ("said his lady", "replied she"): pick the most likely person from the
  paragraphs around it. The narration's pronouns are evidence: "said he" or "replied he" is a man, "said she",
  "returned she" or "cried his wife" is a woman.
- Follow the conversation: a question is usually answered by the other person, and a speaker rarely answers
  themselves twice in a row without a break in the text.
- Several lines in one paragraph usually belong to the same speaker unless the paragraph says otherwise.
- For each character give gender (male, female or unknown), age (young, middle-aged, old or unknown) and a
  one line voice description of ten words or less that fits how they sound and behave.
- Output ONLY JSON:
  {"characters": [{"name": "Elizabeth", "gender": "female", "age": "young", "description": "quick, amused, warm"}],
   "lines": [{"p": 22, "q": 0, "name": "Mrs. Bennet"}]}
  Every quoted line you were given must appear once in "lines".
""")


def _context(paras: list[dict], p: int) -> str:
    parts = [paras[i]["text"][:400] for i in range(max(0, p - 2), p) if not paras[i].get("skip")]
    if not parts:
        return ""
    return "What comes just before, to show who is present:\n" + "\n\n".join(parts) + "\n\n"


def _known(meta: dict[str, dict]) -> str:
    if not meta:
        return ""
    rows = [f"- {m['name']} ({m.get('gender', 'unknown')}, {m.get('age', 'unknown')}): {m.get('description', '')}"
            for m in meta.values()]
    return "Characters already named earlier in the book (keep these names):\n" + "\n".join(rows) + "\n\n"


def _lines_block(paras: list[dict], group: list[int], by_para: dict[int, list[dict]]) -> str:
    out: list[str] = []
    for p in group:
        text = paras[p]["text"]
        out.append(f"PARAGRAPH {p}: {text if len(text) <= 600 else text[:600] + '\u2026'}")
        for q, line in enumerate(by_para[p]):
            t = line["text"]
            out.append(f"  line {q}: {t if len(t) <= 300 else t[:300] + '\u2026'}")
    return "\n".join(out)


async def attribute(title: str, paras: list[dict], dialogue: list[dict], progress) -> tuple[dict, dict]:
    """{(p, q): name} for every quoted line, plus {name: {gender, age, description}}."""
    by_para: dict[int, list[dict]] = {}
    for line in dialogue:
        by_para.setdefault(line["p"], []).append(line)
    order = sorted(by_para)
    groups = [order[i:i + BATCH] for i in range(0, len(order), BATCH)]
    names: dict[tuple[int, int], str] = {}
    meta: dict[str, dict] = {}
    for gi, group in enumerate(groups):
        progress(f"Reading who speaks, part {gi + 1} of {len(groups)}", 0.15 + 0.6 * gi / max(1, len(groups)))
        wanted = {(p, q): line for p in group for q, line in enumerate(by_para[p])}
        prompt = PROMPT.substitute(title=title, context=_context(paras, group[0]), known=_known(meta),
                                   lines=_lines_block(paras, group, by_para))
        data = None
        try:
            data = await kit.llm_json([{"role": "user", "content": prompt}], max_tokens=3000, temperature=0.2)
        except Exception:            # the deterministic tags still cover the explicit ones
            data = None
        if isinstance(data, dict):
            for c in data.get("characters") or []:
                if not isinstance(c, dict):
                    continue
                name = clean_name(c.get("name"))
                if not name:
                    continue
                prev = meta.get(name) or {}
                meta[name] = {"name": name,
                              "gender": str(c.get("gender") or prev.get("gender") or "unknown").lower()[:12],
                              "age": str(c.get("age") or prev.get("age") or "unknown").lower()[:12],
                              "description": str(c.get("description") or prev.get("description") or "").strip()[:120]}
            for ln in data.get("lines") or []:
                if not isinstance(ln, dict):
                    continue
                try:
                    key = (int(ln.get("p")), int(ln.get("q")))
                except (TypeError, ValueError):
                    continue
                name = clean_name(ln.get("name"))
                if name and key in wanted:
                    names[key] = name
        for key, line in wanted.items():
            if key in names:
                continue
            tagged = tag_name(paras[line["p"]]["text"], line["o"], line["n"])
            if tagged:
                names[key] = tagged
    for name in names.values():
        meta.setdefault(name, {"name": name, "gender": "unknown", "age": "unknown", "description": ""})
    return names, meta

# ---------------------------------------------------------------- voices


def _lang_ok(v: dict) -> bool:
    return any(str(x).lower().startswith("en") for x in (v.get("lang") or []))


def pick_voices(characters: list[dict], pool: list[dict], narrator: str,
                keep: dict[str, str] | None = None) -> list[str]:
    """One distinct English voice per character, matched on gender and age, never the narrator."""
    keep = keep or {}
    used = {narrator} | {v for v in keep.values() if v}
    out: list[str] = []
    for c in characters:
        held = keep.get(c["name"])
        if held and held != narrator:
            out.append(held)
            continue
        want_g = (c.get("gender") or "").lower()
        want_a = (c.get("age") or "").lower()
        best, best_score = None, None
        for v in pool:
            if not v.get("id") or v["id"] in used or not _lang_ok(v):
                continue
            tags = {str(t).lower() for t in (v.get("tags") or [])}
            score = 0
            if want_g in ("male", "female"):
                if want_g in tags:
                    score += 5
                elif "neutral" in tags:
                    score += 1
                else:
                    continue                     # a wrong gender is worse than no voice at all
            if want_a in ("young", "middle-aged", "old"):
                if want_a in tags:
                    score += 3
                elif want_a == "young" and tags & {"teen", "child"}:
                    score += 2
                elif want_a == "old" and tags & {"elderly", "aged"}:
                    score += 2
            if "character-voice" in tags:
                score -= 3                       # a creature voice is wrong for a person
            if tags & {"narration", "narrative", "storytelling"}:
                score += 2
            if tags & {"conversational", "warm", "clear"}:
                score += 1
            score += min(2, (v.get("uses") or 0) / 25000)
            if best_score is None or score > best_score:
                best, best_score = v, score
        if best is None:                          # nothing matched: any unused English voice
            best = next((v for v in pool if v.get("id") and v["id"] not in used and _lang_ok(v)), None)
        if best is None:
            out.append("")
            continue
        used.add(best["id"])
        out.append(best["id"])
    return out


async def voice_pool() -> list[dict]:
    """English voices from Fish, cached for a day so a re-analysis does not re-fetch."""
    cache = kit.feature_dir("cast") / "voices-en.json"
    try:
        if cache.exists() and time.time() - cache.stat().st_mtime < VOICE_TTL:
            data = json.loads(cache.read_text())
            if isinstance(data, list) and data:
                return data
    except (OSError, ValueError):
        pass
    items: list[dict] = []
    for page in (1, 2):
        d = await kit.fish.voices(language="en", size=100, page=page)
        batch = d.get("items") or []
        items.extend(batch)
        if not batch or len(items) >= (d.get("total") or 0):
            break
    slim = [{"id": v.get("id"), "title": v.get("title"), "lang": v.get("lang"), "tags": v.get("tags"),
             "uses": v.get("uses"), "cover": v.get("cover"), "sample": v.get("sample")} for v in items if v.get("id")]
    if slim:
        try:
            cache.write_text(json.dumps(slim))
        except OSError:
            pass
    return slim

# ---------------------------------------------------------------- the document


def _norm(s: str) -> str:
    return re.sub(r"[^a-z0-9]+", " ", str(s or "").lower()).strip()


def chapter_range(body: dict, title: str, chapters: int) -> tuple[int, int, int]:
    """Paragraph bounds for the first ``chapters`` chapters, skipping a front-matter title page."""
    chs = body.get("chapters") or []
    if not chs:
        return 0, len(body["paras"]), 0
    idx = list(range(len(chs)))
    if len(idx) > 1 and _norm(chs[0].get("title")) == _norm(title):
        idx = idx[1:]
    take = idx[:max(1, int(chapters or 1))]
    first, last = take[0], take[-1]
    p0 = chs[first]["para"]
    p1 = chs[last + 1]["para"] if last + 1 < len(chs) else len(body["paras"])
    return p0, p1, len(take)


def _narrator(meta: dict) -> str:
    return meta.get("voice") or kit.store.get_settings()["voice"]


def build_cast(names: dict, meta_chars: dict, dialogue: list[dict], title: str,
               narrator: str, pool: list[dict], keep: dict[str, str]) -> dict:
    """The cast list: characters by line count, each with a voice, plus the role per line."""
    canon = canonical_map(Counter(names.values()))
    by_para: dict[int, list[dict]] = {}
    for line in dialogue:
        by_para.setdefault(line["p"], []).append(line)
    chars: dict[str, dict] = {}
    for (p, q), raw in names.items():
        name = canon.get(raw, raw)
        c = chars.setdefault(name, {"name": name, "description": "", "gender": "unknown", "age": "unknown",
                                    "voice": "", "lines": []})
        line = by_para[p][q]
        c["lines"].append({"p": p, "o": line["o"], "n": line["n"]})
    for raw, m in meta_chars.items():
        name = canon.get(raw, raw)
        c = chars.get(name)
        if not c:
            continue
        for key in ("description", "gender", "age"):
            val = m.get(key)
            if val and (not c[key] or c[key] == "unknown"):
                c[key] = val
    ordered = sorted(chars.values(), key=lambda c: (-len(c["lines"]), c["name"]))
    ordered = ordered[:MAX_CHARS]
    kept = {c["name"] for c in ordered}
    voices = pick_voices(ordered, pool, narrator, keep)
    for c, v in zip(ordered, voices):
        c["voice"] = v
    roles: dict[tuple[int, int], int] = {}
    for ci, c in enumerate(ordered):
        for line in c["lines"]:
            q = next(k for k, d in enumerate(by_para[line["p"]]) if d["o"] == line["o"])
            roles[(line["p"], q)] = ci + 1
    return {"enabled": True, "voices": [narrator] + [c["voice"] for c in ordered],
            "characters": ordered, "lines": len(dialogue), "kept": len(kept), "roles": roles}


def _view(doc_id: str) -> dict:
    try:
        meta, body = kit.doc(doc_id)
    except KeyError:
        raise HTTPException(404, "No such document.") from None
    cast = (meta.get("extra") or {}).get("cast") or {}
    paras = body["paras"]
    characters = []
    for c in cast.get("characters") or []:
        c = dict(c)
        c["count"] = len(c.get("lines") or [])
        first = (c.get("lines") or [{}])[0]
        p = first.get("p")
        c["says"] = paras[p]["text"][first.get("o", 0):first.get("o", 0) + first.get("n", 0)] if isinstance(p, int) and p < len(paras) else ""
        characters.append(c)
    return {"doc": doc_id, "cast": {**cast, "characters": characters},
            "enabled": bool(cast.get("enabled")), "narrator": _narrator(meta),
            "chapters": {"analyzed": int(cast.get("chapters") or 0), "total": len(body.get("chapters") or [])},
            "lines": int(cast.get("lines") or 0), "title": meta.get("title") or ""}

# ---------------------------------------------------------------- the job


def _analyze_job(doc_id: str, chapters: int):
    async def work(progress) -> str:
        try:
            meta, body = kit.doc(doc_id)
        except KeyError:
            raise RuntimeError("That document is gone.") from None
        paras = body["paras"]
        p0, p1, count = chapter_range(body, meta.get("title") or "", chapters)
        progress("Finding the spoken lines", 0.04)
        dialogue = find_dialogue(paras, p0, p1)
        if not dialogue:
            raise RuntimeError("No quoted speech in those chapters.")
        names, meta_chars = await attribute(meta.get("title") or "", paras, dialogue, progress)
        if not names:
            raise RuntimeError("Could not tell who speaks in those chapters.")
        progress("Choosing a voice for each character", 0.8)
        try:
            pool = await voice_pool()
        except Exception:
            pool = []
        old = (meta.get("extra") or {}).get("cast") or {}
        keep = {c["name"]: c.get("voice", "") for c in old.get("characters") or [] if c.get("voice")}
        cast = build_cast(names, meta_chars, dialogue, meta.get("title") or "", _narrator(meta), pool, keep)
        roles = cast.pop("roles")
        cast.pop("kept", None)
        cast.update({"chapters": count, "total_chapters": len(body.get("chapters") or []), "updated": time.time()})
        progress("Cutting each line into its own passage", 0.9)
        spans_by_para: dict[int, list[tuple[int, int]]] = {}
        for p in range(p0, p1):
            para = paras[p]
            if para.get("skip") or para.get("kind") == "h":
                continue
            spans, _ = quote_spans(para["text"])
            spans_by_para[p] = spans
        new_body = rewrite(body, p0, p1, spans_by_para, roles)
        kit.update_doc_body(doc_id, new_body)
        kit.set_doc_extra(doc_id, cast=cast)
        progress("Ready", 0.99, "done")
        return doc_id
    return work


@router.post("/{doc_id}/analyze")
async def analyze(doc_id: str, chapters: int = DEFAULT_CHAPTERS):
    try:
        kit.doc(doc_id)
    except KeyError:
        raise HTTPException(404, "No such document.") from None
    job = kit.start_job("cast", doc_id, _analyze_job(doc_id, max(1, min(40, int(chapters)))))
    return {"job": job}


@router.get("/{doc_id}")
async def get_cast(doc_id: str):
    return _view(doc_id)


class LineRef(BaseModel):
    p: int
    o: int
    n: int = 0


class CastPatch(BaseModel):
    enabled: bool | None = None
    character: int | None = None
    voice: str | None = None
    line: LineRef | None = None
    to: int | None = None


@router.put("/{doc_id}")
async def put_cast(doc_id: str, patch: CastPatch):
    try:
        meta, body = kit.doc(doc_id)
    except KeyError:
        raise HTTPException(404, "No such document.") from None
    cast = dict((meta.get("extra") or {}).get("cast") or {})
    if not cast:
        raise HTTPException(409, "This document has no cast yet. Analyze it first.")
    chars = [dict(c) for c in cast.get("characters") or []]
    voices = list(cast.get("voices") or [])
    changed_body = False

    if patch.character is not None and patch.voice:
        if not 0 <= patch.character < len(chars):
            raise HTTPException(400, "No such character.")
        if not re.fullmatch(r"[0-9a-f]{32}", patch.voice):
            raise HTTPException(400, "Bad voice id.")
        chars[patch.character]["voice"] = patch.voice
        while len(voices) <= patch.character + 1:
            voices.append("")
        voices[patch.character + 1] = patch.voice

    if patch.line is not None and patch.to is not None:
        if not -1 <= patch.to < len(chars):
            raise HTTPException(400, "No such character.")
        moved = {"p": patch.line.p, "o": patch.line.o, "n": patch.line.n}
        hit = [i for i, s in enumerate(body["segments"])
               if s["para"] == moved["p"] and s["o"] == moved["o"]]
        if not hit:
            raise HTTPException(404, "No such line.")
        for i in hit:
            body["segments"][i]["role"] = None if patch.to < 0 else patch.to + 1
        for c in chars:
            c["lines"] = [ln for ln in c.get("lines") or [] if not (ln["p"] == moved["p"] and ln["o"] == moved["o"])]
        if patch.to >= 0:
            chars[patch.to]["lines"] = sorted((chars[patch.to].get("lines") or []) + [moved],
                                              key=lambda ln: (ln["p"], ln["o"]))
        kit.update_doc_body(doc_id, body)
        changed_body = True

    if patch.enabled is not None:
        cast["enabled"] = bool(patch.enabled)
    cast["characters"] = chars
    cast["voices"] = voices
    cast["updated"] = time.time()
    kit.set_doc_extra(doc_id, cast=cast)
    view = _view(doc_id)
    view["changed"] = changed_body or patch.enabled is not None
    return view


class ToggleReq(BaseModel):
    enabled: bool | None = None


@router.post("/{doc_id}/toggle")
async def toggle(doc_id: str, req: ToggleReq | None = None):
    try:
        meta, _ = kit.doc(doc_id)
    except KeyError:
        raise HTTPException(404, "No such document.") from None
    cast = dict((meta.get("extra") or {}).get("cast") or {})
    if not cast:
        raise HTTPException(409, "This document has no cast yet. Analyze it first.")
    want = req.enabled if req is not None and req.enabled is not None else not cast.get("enabled")
    cast["enabled"] = bool(want)
    cast["updated"] = time.time()
    kit.set_doc_extra(doc_id, cast=cast)
    return _view(doc_id)


@router.get("/{doc_id}/preview/{k}")
async def preview(doc_id: str, k: int):
    """One short line in character ``k``'s own voice, for the play button in the sheet."""
    try:
        meta, body = kit.doc(doc_id)
    except KeyError:
        raise HTTPException(404, "No such document.") from None
    cast = (meta.get("extra") or {}).get("cast") or {}
    chars = cast.get("characters") or []
    if not 0 <= k < len(chars):
        raise HTTPException(404, "No such character.")
    c = chars[k]
    lines = c.get("lines") or []
    if not lines:
        raise HTTPException(409, "That character has no lines yet.")
    line = lines[0]
    i = next((i for i, s in enumerate(body["segments"]) if s["para"] == line["p"] and s["o"] == line["o"]), None)
    if i is None:
        raise HTTPException(404, "That line is not in the document any more.")
    entry = await kit.segment_entry(doc_id, i, voice=c.get("voice") or None)
    if entry.get("status") != "ready":
        raise HTTPException(502, entry.get("error") or "That line could not be voiced.")
    text = body["paras"][line["p"]]["text"][line["o"]:line["o"] + line["n"]]
    return {"url": entry["url"], "duration": entry.get("duration"), "voice": entry.get("voice"),
            "name": c["name"], "text": text[:200]}
