"""Split chapters into speakable segments.

A segment is the unit of synthesis and of caching: one Fish request, one mp3,
one word-timing list. Segments never cross a paragraph, never split a sentence
unless the sentence alone is too long, and stay under ``limit`` characters so
the first audio of any paragraph arrives in a few seconds.
"""
from __future__ import annotations

import re

from .extract import Doc

_ABBREV = {
    "mr", "mrs", "ms", "dr", "st", "sr", "jr", "prof", "rev", "gen", "col", "capt", "lt", "sgt", "mt", "ft",
    "vs", "etc", "e.g", "i.e", "cf", "al", "fig", "no", "vol", "pp", "ch", "inc", "ltd", "co", "corp", "jan",
    "feb", "mar", "apr", "jun", "jul", "aug", "sep", "sept", "oct", "nov", "dec", "a.m", "p.m", "u.s", "u.k",
}
_SENT_END = re.compile(r"([.!?…]+[\"'”’)\]]*)(?=\s|$)|([。！？｡…‼⁇⁈⁉।॥؟۔]+[」』）】\"'”’]*)")

# punctuation a long sentence may be broken at when there is no space to break at (CJK, Indic)
_SOFT_BREAK = ("; ", ", ", ": ", " — ", "，", "、", "；", "：", "。", "，")


def sentences(text: str) -> list[tuple[int, int]]:
    """Character spans of sentences in ``text``.

    Handles the scripts Lorelei actually reads: Latin punctuation needs a following space
    (so "3.14" and "H. G." stay whole), while CJK, Devanagari and Arabic marks end a
    sentence on their own, with no space needed.
    """
    spans: list[tuple[int, int]] = []
    start = 0
    for m in _SENT_END.finditer(text):
        term = m.group(1)
        end = m.end()
        if term:
            before = text[start:m.start(1) + 1]
            word = re.search(r"([A-Za-z][A-Za-z.]{0,5})\.?$", before)
            if term == "." and word and word.group(1).lower().rstrip(".") in _ABBREV:
                continue
            if term == "." and re.search(r"\b[A-Z]$", text[start:m.start(1)]):  # initials: "H. G. Wells"
                continue
        if end > start:
            spans.append((start, end))
        start = m.end()
        while start < len(text) and text[start].isspace():
            start += 1
    if start < len(text) and text[start:].strip():
        spans.append((start, len(text)))
    return spans


def _split_long(text: str, o: int, s: int, e: int, limit: int) -> list[tuple[int, int]]:
    out = []
    while e - s > limit:
        window = text[s:s + limit]
        cut = max(window.rfind(p) for p in _SOFT_BREAK)
        if cut < limit * 0.4:
            cut = window.rfind(" ")
        if cut <= 0:
            cut = limit
        out.append((s, s + cut + 1))
        s = s + cut + 1
        while s < e and text[s] == " ":
            s += 1
    if e > s:
        out.append((s, e))
    return out


def split_paragraph(text: str, limit: int = 420) -> list[tuple[int, int]]:
    """Greedy grouping of sentence spans into segments of at most ``limit`` characters."""
    if len(text) <= limit:
        return [(0, len(text))]
    pieces: list[tuple[int, int]] = []
    for s, e in sentences(text):
        pieces.extend(_split_long(text, 0, s, e, limit) if e - s > limit else [(s, e)])
    groups: list[tuple[int, int]] = []
    for s, e in pieces:
        if groups and e - groups[-1][0] <= limit:
            groups[-1] = (groups[-1][0], e)
        else:
            groups.append((s, e))
    # Trim whitespace at edges; keep offsets valid.
    out = []
    for s, e in groups:
        while s < e and text[s].isspace():
            s += 1
        while e > s and text[e - 1].isspace():
            e -= 1
        if e > s:
            out.append((s, e))
    return out


def build(doc: Doc, limit: int = 420) -> dict:
    """The document body the API serves: chapters, paragraphs and segments.

    ``paras[p] = {kind, text, skip}``; ``segments[i] = {i, para, o, n, text, kind, role}``
    where ``o``/``n`` are the offset and length of the segment inside its paragraph.
    """
    paras: list[dict] = []
    segments: list[dict] = []
    chapters: list[dict] = []
    for ch in doc.chapters:
        if not ch.blocks:
            continue
        chapters.append({"title": ch.title, "para": len(paras), "seg": len(segments)})
        for b in ch.blocks:
            p = len(paras)
            paras.append({"kind": b.kind, "text": b.text, "skip": b.skip})
            if b.skip:
                continue
            if b.role is not None:
                paras[-1]["role"] = b.role
            for k, (s, e) in enumerate(split_paragraph(b.text, limit)):
                segments.append({"i": len(segments), "para": p, "o": s, "n": e - s, "text": b.text[s:e],
                                 "kind": b.kind, "role": b.role, "cue": b.cue if k == 0 else ""})
    chars = sum(len(s["text"]) for s in segments)
    return {"chapters": chapters, "paras": paras, "segments": segments, "chars": chars,
            "minutes": round(chars / 15 / 60, 1)}  # ~15 characters per second of narration
