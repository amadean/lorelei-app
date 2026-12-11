"""Ask the book: grounded answers with citations, spoken answers and spoiler-free summaries.

Every document gets a small BM25 index built lazily on first use and kept beside the library
(``data/features/ask/<doc>.json``). A question retrieves the strongest paragraphs plus the ones
around the listener's position, and the model answers from those passages alone. Every quote it
returns is checked against the paragraph it claims to come from and snapped to the exact words on
the page, so a citation can only ever point at real text. If the book does not answer the question,
the answer says so instead of guessing.

Summaries run as background jobs: long scopes are summarised chunk by chunk and then folded into one
piece, and ``sofar`` stops at the listener's position so nothing ahead is spoiled. Finished summaries
are cached per document.
"""
from __future__ import annotations

import asyncio
import hashlib
import json
import math
import re
import time
from collections import Counter, defaultdict
from typing import Any

from fastapi import APIRouter, HTTPException
from fastapi.responses import FileResponse
from pydantic import BaseModel

from .. import kit

TITLE = "Ask the book"
WEB = True
WEB_CSS = True

router = APIRouter(prefix="/api/ask")

INDEX_VERSION = 1
TOP_K = 7           # strongest paragraphs for a question
NEAR = 4            # paragraphs around the listener's place, for continuity
MAX_PASSAGES = 12   # what the model may see
MAX_PASSAGE = 900   # chars per passage in the prompt
MIN_QUOTE = 8       # shorter than this is not a citation
MAX_QUOTE = 400     # chars kept from one citation
NOT_IN_TEXT = "That is not in the text."

STOP = {
    "a", "about", "above", "after", "again", "against", "all", "am", "an", "and", "any", "are", "as", "at",
    "be", "because", "been", "before", "being", "below", "between", "both", "but", "by", "can", "could", "did",
    "do", "does", "doing", "down", "during", "each", "few", "for", "from", "further", "had", "has", "have",
    "having", "he", "her", "here", "hers", "herself", "him", "himself", "his", "how", "i", "if", "in", "into",
    "is", "it", "its", "itself", "just", "me", "more", "most", "my", "myself", "no", "nor", "not", "now", "of",
    "off", "on", "once", "only", "or", "other", "our", "ours", "ourselves", "out", "over", "own", "same", "she",
    "should", "so", "some", "such", "than", "that", "the", "their", "theirs", "them", "themselves", "then",
    "there", "these", "they", "this", "those", "through", "to", "too", "under", "until", "up", "very", "was",
    "we", "were", "what", "when", "where", "which", "while", "who", "whom", "why", "will", "with", "would",
    "you", "your", "yours", "yourself", "yourselves", "tell", "say", "says", "said", "book", "text",
}

_WORD = re.compile(r"[a-z0-9]+")
_GOTO = re.compile(r"\b(take me to|go to|goto|jump to|where (?:is|are|does|did|do)|show me (?:the )?part|"
                   r"find (?:the )?(?:part|place|scene)|which chapter)\b", re.I)


# ---------------------------------------------------------------- text and terms

def tokenize(text: str) -> list[str]:
    """Lowercase word tokens with a light plural stem, the same way for documents and questions."""
    return [_stem(w) for w in _WORD.findall((text or "").lower())]


def _stem(w: str) -> str:
    if len(w) > 4 and w.endswith("ies"):
        return w[:-3] + "y"
    if len(w) > 4 and w.endswith(("ches", "shes", "sses", "xes")):
        return w[:-2]
    if len(w) > 3 and w.endswith("s") and not w.endswith(("ss", "us", "is")):
        return w[:-1]
    return w


def terms_for(question: str) -> list[str]:
    return [t for t in tokenize(question) if len(t) > 1 and t not in STOP]


def _squash(text: str) -> tuple[str, list[int]]:
    """Collapse whitespace runs and remember where every kept character came from."""
    out: list[str] = []
    idx: list[int] = []
    space = True  # leading spaces are dropped
    for i, ch in enumerate(text):
        if ch.isspace():
            if space:
                continue
            out.append(" ")
            idx.append(i)
            space = True
        else:
            out.append(ch)
            idx.append(i)
            space = False
    while out and out[-1] == " ":
        out.pop()
        idx.pop()
    return "".join(out), idx


def verify_quote(quote: str, text: str) -> str | None:
    """The exact slice of ``text`` that ``quote`` stands for, or None if it is not in there.

    An exact substring is taken as is. A quote that only differs by line breaks or doubled spaces
    is snapped back to the original characters, so callers always get a true substring.
    """
    q = (quote or "").strip().strip("…").strip()
    if len(q) < MIN_QUOTE or not text:
        return None
    if q in text:
        found = q
    else:
        flat_text, idx = _squash(text)
        flat_q, _ = _squash(q)
        if len(flat_q) < MIN_QUOTE:
            return None
        k = flat_text.find(flat_q)
        if k < 0:
            return None
        found = text[idx[k]: idx[k + len(flat_q) - 1] + 1]
    if len(found) > MAX_QUOTE:
        cut = found[:MAX_QUOTE]
        if " " in cut:
            cut = cut.rsplit(" ", 1)[0]
        found = cut.rstrip()
    return found or None


# ---------------------------------------------------------------- the index

def _sig(body: dict) -> str:
    return f"{len(body['paras'])}:{body.get('chars') or 0}:{len(body['segments'])}"


def build_index(body: dict) -> dict:
    """BM25 over every paragraph that is actually read aloud."""
    texts: list[str] = []
    mapping: list[int] = []
    for p, para in enumerate(body["paras"]):
        if para.get("skip"):
            continue
        text = para.get("text") or ""
        if not text.strip():
            continue
        mapping.append(p)
        texts.append(text)
    post: dict[str, list[list[int]]] = defaultdict(list)
    df: Counter[str] = Counter()
    lens: list[int] = []
    for i, text in enumerate(texts):
        toks = tokenize(text)
        lens.append(len(toks))
        for term, count in Counter(toks).items():
            post[term].append([i, count])
            df[term] += 1
    n = len(texts)
    return {"v": INDEX_VERSION, "sig": _sig(body), "n": n, "avgdl": (sum(lens) / n) if n else 0.0,
            "map": mapping, "len": lens, "df": dict(df), "post": dict(post), "built": time.time()}


_memory: dict[str, tuple[str, dict]] = {}


def index_path(doc_id: str):
    return kit.feature_dir("ask") / f"{doc_id}.json"


def get_index(doc_id: str, body: dict) -> dict:
    """The document's index, from memory, from disk, or freshly built and saved."""
    sig = _sig(body)
    hit = _memory.get(doc_id)
    if hit and hit[0] == sig:
        return hit[1]
    path = index_path(doc_id)
    try:
        if path.exists():
            data = json.loads(path.read_text(encoding="utf-8"))
            if data.get("v") == INDEX_VERSION and data.get("sig") == sig:
                _memory[doc_id] = (sig, data)
                return data
    except (OSError, ValueError):
        pass
    data = build_index(body)
    try:
        tmp = path.with_suffix(".tmp")
        tmp.write_text(json.dumps(data, separators=(",", ":")), encoding="utf-8")
        tmp.replace(path)
    except OSError:
        pass  # an unwritable cache only costs a rebuild next time
    _memory[doc_id] = (sig, data)
    return data


def score(index: dict, question: str, k1: float = 1.2, b: float = 0.75) -> list[tuple[int, float]]:
    """(index position, BM25 score) strongest first."""
    terms = terms_for(question)
    if not terms or not index["n"]:
        return []
    n, avgdl = index["n"], index["avgdl"] or 1.0
    scores: dict[int, float] = defaultdict(float)
    for term in set(terms):
        post = index["post"].get(term)
        if not post:
            continue
        df = index["df"][term]
        idf = math.log(1.0 + (n - df + 0.5) / (df + 0.5))
        for i, tf in post:
            dl = index["len"][i]
            scores[i] += idf * tf * (k1 + 1.0) / (tf + k1 * (1.0 - b + b * dl / avgdl))
    return sorted(scores.items(), key=lambda kv: (-kv[1], kv[0]))


def para_at_seg(body: dict, seg: int | None) -> int | None:
    segs = body["segments"]
    if seg is None or not segs:
        return None
    i = max(0, min(int(seg), len(segs) - 1))
    return segs[i]["para"]


def seg_for_para(body: dict, para: int) -> int:
    """First segment that reads this paragraph (the nearest one after it if it has none)."""
    segs = body["segments"]
    for i, s in enumerate(segs):
        if s["para"] == para:
            return i
    for i, s in enumerate(segs):
        if s["para"] > para:
            return i
    return max(0, len(segs) - 1)


def passages_for(index: dict, body: dict, question: str, pos_seg: int | None) -> list[dict]:
    """Top paragraphs for the question, then the ones around the listener's place."""
    ranked = score(index, question)
    picked = [i for i, _ in ranked[:TOP_K]]
    here = para_at_seg(body, pos_seg)
    if here is not None:
        for i, para in enumerate(index["map"]):
            if len(picked) >= MAX_PASSAGES:
                break
            if here - 1 <= para <= here + NEAR and i not in picked:
                picked.append(i)
    out = []
    for i in picked[:MAX_PASSAGES]:
        para = index["map"][i]
        text = body["paras"][para]["text"]
        if len(text) > MAX_PASSAGE:
            text = text[:MAX_PASSAGE].rsplit(" ", 1)[0] + "…"
        out.append({"idx": i, "para": para, "text": text})
    return out


def chapter_title(body: dict, para: int) -> str:
    title = ""
    for ch in body["chapters"]:
        if ch["para"] <= para:
            title = ch.get("title") or ""
        else:
            break
    return title


# ---------------------------------------------------------------- answers

class AskReq(BaseModel):
    question: str
    history: list[dict] | None = None
    position_seg: int | None = None


def _history_block(history: list[dict] | None) -> str:
    lines: list[str] = []
    for turn in (history or [])[-6:]:
        role = "Reader" if str(turn.get("role")) == "user" else "You"
        text = re.sub(r"\s+", " ", str(turn.get("content") or "")).strip()
        if text:
            lines.append(f"{role}: {text[:400]}")
    return ("EARLIER IN THIS CONVERSATION\n" + "\n".join(lines) + "\n\n") if lines else ""


ASK_SYS = (
    "You answer questions about one book using only the passages you are given. "
    "Never add facts, names or events that are not in the passages. "
    "If the passages do not answer the question, set found to false and say plainly that it is not in the text. "
    "Copy each quote word for word from a single passage, under 25 words, without ellipses. "
    "Answer in at most four sentences of plain prose, no lists, no headings."
)


def _ask_messages(meta: dict, body: dict, question: str, psg: list[dict], history: list[dict] | None) -> list[dict]:
    blocks = []
    for n, p in enumerate(psg, 1):
        ch = chapter_title(body, p["para"])
        head = f"[{n}]" + (f" chapter: {ch}" if ch else "")
        blocks.append(f"{head}\n{p['text']}")
    user = (f"BOOK: {meta['title']}" + (f" by {meta['author']}" if meta.get("author") else "") + "\n\n"
            + _history_block(history)
            + "PASSAGES\n" + "\n\n".join(blocks)
            + f"\n\nQUESTION: {question.strip()[:600]}\n\n"
            'Reply with one JSON object: {"found": true or false, "answer": "your answer", '
            '"quotes": [{"passage": 1, "quote": "exact words from that passage"}]}. '
            "Use two or three quotes. Empty quotes when found is false.")
    return [{"role": "system", "content": ASK_SYS}, {"role": "user", "content": user}]


def _citations(body: dict, index: dict, psg: list[dict], quotes: Any) -> list[dict]:
    """Keep only quotes that really sit in the paragraph they claim, snapped to the exact words."""
    out: list[dict] = []
    seen: set[tuple[int, str]] = set()
    if not isinstance(quotes, list):
        return out
    for q in quotes[:6]:
        if not isinstance(q, dict):
            continue
        try:
            n = int(q.get("passage"))
        except (TypeError, ValueError):
            continue
        if not 1 <= n <= len(psg):
            continue
        para = psg[n - 1]["para"]
        quote = verify_quote(str(q.get("quote") or ""), body["paras"][para]["text"])
        if not quote or (para, quote) in seen:
            continue
        seen.add((para, quote))
        out.append({"para": para, "seg": seg_for_para(body, para), "quote": quote})
    return out


@router.post("/{doc_id}")
async def ask(doc_id: str, req: AskReq):
    meta, body = _doc_or_404(doc_id)
    question = (req.question or "").strip()
    if len(question) < 2:
        raise HTTPException(400, "Ask a question about the book.")
    index = await asyncio.to_thread(get_index, doc_id, body)
    psg = passages_for(index, body, question, req.position_seg)
    if not psg:
        return {"answer": NOT_IN_TEXT, "citations": [], "goto": None, "not_in_text": True}

    try:
        data = await kit.llm_json(_ask_messages(meta, body, question, psg, req.history),
                                  max_tokens=800, temperature=0.2)
    except kit.LLMError as exc:
        raise HTTPException(502, f"The book assistant could not answer ({exc}).") from exc
    if not isinstance(data, dict):
        data = {}

    cites = _citations(body, index, psg, data.get("quotes"))
    answer = re.sub(r"\s+", " ", str(data.get("answer") or "")).strip()
    found = bool(data.get("found")) and bool(cites) and bool(answer)
    if not found:
        return {"answer": NOT_IN_TEXT, "citations": [], "goto": None, "not_in_text": True}

    goto = None
    if _GOTO.search(question):
        para = cites[0]["para"] if cites else psg[0]["para"]
        goto = {"seg": seg_for_para(body, para), "para": para}
    return {"answer": answer, "citations": cites, "goto": goto, "not_in_text": False}


# ---------------------------------------------------------------- spoken answers

class SpeakReq(BaseModel):
    text: str
    voice: str | None = None


@router.post("/{doc_id}/speak")
async def speak(doc_id: str, req: SpeakReq):
    meta, _ = _doc_or_404(doc_id)
    text = re.sub(r"\s+", " ", (req.text or "")).strip()
    if not text:
        raise HTTPException(400, "There is nothing to read out.")
    voice = req.voice or meta.get("voice") or kit.store.get_settings()["voice"]
    name = hashlib.sha256(f"ask|{voice}|{text[:1500]}".encode()).hexdigest()[:24] + ".mp3"
    folder = kit.feature_dir("ask") / "audio"
    folder.mkdir(parents=True, exist_ok=True)
    path = folder / name
    duration = 0.0
    if not path.exists():
        try:
            synth = await kit.fish.synthesize(text[:1500], voice)
        except kit.fish.FishError as exc:
            raise HTTPException(502, f"The voice could not read that ({exc}).") from exc
        path.write_bytes(synth.audio)
        duration = synth.duration
    return {"url": f"/api/ask/audio/{name}", "duration": round(duration, 2), "cached": duration == 0.0}


@router.get("/audio/{name}")
async def audio(name: str):
    if not re.fullmatch(r"[0-9a-f]{24}\.mp3", name):
        raise HTTPException(400, "Bad file name.")
    path = kit.feature_dir("ask") / "audio" / name
    if not path.is_file():
        raise HTTPException(404, "Not found.")
    return FileResponse(path, media_type="audio/mpeg", headers={"Cache-Control": "public, max-age=86400"})


# ---------------------------------------------------------------- summaries

class SummaryReq(BaseModel):
    scope: str = "chapter"          # chapter | book | sofar
    chapter: int | None = None
    position_seg: int | None = None


def _sum_path(doc_id: str):
    return kit.feature_dir("ask") / f"{doc_id}.summaries.json"


def _sum_load(doc_id: str) -> dict:
    try:
        return json.loads(_sum_path(doc_id).read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return {}


def _sum_put(doc_id: str, key: str, summary: str, scope: str) -> None:
    data = _sum_load(doc_id)
    data[key] = {"summary": summary, "scope": scope, "at": time.time()}
    path = _sum_path(doc_id)
    try:
        tmp = path.with_suffix(".tmp")
        tmp.write_text(json.dumps(data), encoding="utf-8")
        tmp.replace(path)
    except OSError:
        pass


def _scope_paras(body: dict, scope: str, chapter: int | None, position_seg: int | None,
                 title: str = "") -> tuple[list[int], str]:
    paras = body["paras"]
    chapters = body["chapters"] or [{"title": body.get("title") or "", "para": 0, "seg": 0}]
    if scope == "book":
        lo, hi = 0, len(paras)
        label = "the whole book"
    elif scope == "sofar":
        here = para_at_seg(body, position_seg)
        if here is None:
            here = max(0, len(paras) - 1)
        lo, hi = 0, min(len(paras), here + 1)
        label = "the story so far"
    else:
        c = chapter if isinstance(chapter, int) and 0 <= chapter < len(chapters) else 0
        lo = int(chapters[c]["para"])
        hi = int(chapters[c + 1]["para"]) if c + 1 < len(chapters) else len(paras)
        label = str(chapters[c].get("title") or f"chapter {c + 1}")
        if title and label.strip().lower() == title.strip().lower():
            label = "The opening"
    return [p for p in range(lo, hi) if not paras[p].get("skip") and (paras[p].get("text") or "").strip()], label


def _chunks(texts: list[str], size: int) -> list[str]:
    out: list[str] = []
    buf: list[str] = []
    n = 0
    for t in texts:
        if buf and n + len(t) > size:
            out.append("\n\n".join(buf))
            buf, n = [], 0
        buf.append(t)
        n += len(t) + 2
    if buf:
        out.append("\n\n".join(buf))
    return out


async def _summarize(meta: dict, texts: list[str], scope: str, progress) -> str:
    total = sum(len(t) for t in texts)
    size = max(6000, total // 20)
    chunks = _chunks(texts, size)
    if not chunks:
        raise RuntimeError("There is no text to summarise yet.")
    title = meta["title"]
    if len(chunks) == 1:
        progress("Reading it", 0.35)
        return (await kit.llm(
            f"Summarise this part of \"{title}\" for a listener in about 130 words. "
            "Use only what is on the page, keep the order of events, no headings, no lists. "
            "Write it in your own words instead of copying sentences.\n\n" + chunks[0],
            max_tokens=500, temperature=0.3)).strip()

    parts: list[str] = []
    for i, chunk in enumerate(chunks):
        progress(f"Reading part {i + 1} of {len(chunks)}", 0.1 + 0.7 * i / len(chunks))
        parts.append((await kit.llm(
            f"Summarise this part of \"{title}\" in two or three sentences of your own words. "
            "Only what is on the page, no copying.\n\n" + chunk,
            max_tokens=260, temperature=0.3)).strip())
    progress("Folding it together", 0.85)
    note = (" The listener has read only this far, so never hint at anything later."
            if scope == "sofar" else "")
    joined = "\n\n".join(f"Part {i + 1}: {p}" for i, p in enumerate(parts))
    return (await kit.llm(
        f"These are summaries of consecutive parts of \"{title}\". Write one continuous summary of about 140 "
        f"words for a listener, in order, plain prose in your own words, no headings and no lists.{note}\n\n" + joined,
        max_tokens=600, temperature=0.3)).strip()


@router.post("/{doc_id}/summary")
async def summary(doc_id: str, req: SummaryReq):
    meta, body = _doc_or_404(doc_id)
    scope = req.scope if req.scope in ("chapter", "book", "sofar") else "chapter"
    paras, label = _scope_paras(body, scope, req.chapter, req.position_seg, meta["title"])
    if len(paras) < 2:
        raise HTTPException(400, "There is nothing to summarise yet.")
    key = f"{scope}|{req.chapter if scope == 'chapter' else ''}|{paras[-1] if scope == 'sofar' else ''}|{len(paras)}"
    cached = _sum_load(doc_id).get(key)
    if cached and cached.get("summary"):
        return {"summary": cached["summary"], "scope": scope, "label": label, "cached": True}

    texts = [body["paras"][p]["text"] for p in paras]

    async def work(progress):
        text = await _summarize(meta, texts, scope, progress)
        if not text:
            raise RuntimeError("The model returned an empty summary.")
        _sum_put(doc_id, key, text, scope)
        return text

    job = kit.start_job("ask", doc_id, work)
    return {"job": job, "scope": scope, "label": label, "cached": False}


@router.get("/{doc_id}/summary")
async def summary_read(doc_id: str, scope: str = "chapter", chapter: int | None = None,
                       position_seg: int | None = None):
    meta, body = _doc_or_404(doc_id)
    scope = scope if scope in ("chapter", "book", "sofar") else "chapter"
    paras, label = _scope_paras(body, scope, chapter, position_seg, meta["title"])
    key = f"{scope}|{chapter if scope == 'chapter' else ''}|{paras[-1] if scope == 'sofar' else ''}|{len(paras)}"
    cached = _sum_load(doc_id).get(key)
    if not cached:
        return {"summary": "", "scope": scope, "label": label, "cached": False}
    return {"summary": cached["summary"], "scope": scope, "label": label, "cached": True}


# ---------------------------------------------------------------- suggested questions

def _sug_path(doc_id: str):
    return kit.feature_dir("ask") / f"{doc_id}.suggest.json"


DEFAULT_QUESTIONS = ["What is happening in this chapter?", "Who is in this scene?",
                     "What does this part mean?", "What happened just before this?"]


@router.get("/{doc_id}/suggest")
async def suggest(doc_id: str, chapter: int | None = None, position_seg: int | None = None):
    meta, body = _doc_or_404(doc_id)
    chapters = body["chapters"] or [{"title": body.get("title") or "", "para": 0, "seg": 0}]
    c = chapter if isinstance(chapter, int) and 0 <= chapter < len(chapters) else 0
    try:
        cache = json.loads(_sug_path(doc_id).read_text(encoding="utf-8"))
    except (OSError, ValueError):
        cache = {}
    hit = cache.get(str(c))
    if hit:
        return {"questions": hit, "cached": True}
    lo = chapters[c]["para"]
    hi = chapters[c + 1]["para"] if c + 1 < len(chapters) else len(body["paras"])
    text = "\n\n".join(body["paras"][p]["text"] for p in range(lo, hi) if not body["paras"][p].get("skip"))[:3500]
    if len(text) < 200:
        return {"questions": DEFAULT_QUESTIONS, "cached": False}
    try:
        data = await kit.llm_json(
            f"From this part of \"{meta['title']}\", write four short questions a curious reader might ask "
            "about it. They must be answerable from the text, under 80 characters each, no numbering.\n\n"
            f'Reply as JSON: {{"questions": ["...", "..."]}}\n\n' + text,
            max_tokens=300, temperature=0.5)
        qs = [str(q).strip() for q in (data.get("questions") if isinstance(data, dict) else []) if str(q).strip()]
        qs = [q if q.endswith("?") else q + "?" for q in qs][:4]
    except (kit.LLMError, AttributeError, TypeError):
        qs = []
    if len(qs) < 2:
        return {"questions": DEFAULT_QUESTIONS, "cached": False}
    cache[str(c)] = qs
    try:
        tmp = _sug_path(doc_id).with_suffix(".tmp")
        tmp.write_text(json.dumps(cache), encoding="utf-8")
        tmp.replace(_sug_path(doc_id))
    except OSError:
        pass
    return {"questions": qs, "cached": False}


# ---------------------------------------------------------------- shared

def _doc_or_404(doc_id: str) -> tuple[dict, dict]:
    try:
        return kit.doc(doc_id)
    except KeyError as exc:
        raise HTTPException(404, "No such document.") from exc
