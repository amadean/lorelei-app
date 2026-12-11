"""Prepare displayed text for the voice, keeping a map back to the displayed characters.

The voice should not read citation markers, raw URLs or editorial brackets, and
Fish's S2/S3 models treat any ``[...]`` as a performance direction, so square
brackets that are part of the text must never reach the model unescaped. Every
rewrite is recorded so word timings computed on the spoken text can be mapped
back onto the text the reader sees.
"""
from __future__ import annotations

import re
from dataclasses import dataclass

from . import align

_CITE = re.compile(r"\s?\[(\d+(?:[\u2013\-,]\s?\d+)*)\]")             # [12], [3, 4], [5-7]
_URL = re.compile(r"\bhttps?://[^\s)\]>\"']+|\bwww\.[^\s)\]>\"']+")
_BRACKET = re.compile(r"\[([^\]]{1,80})\]")                              # [sic], [laughs] in source text


@dataclass
class Spoken:
    text: str
    # (spoken_start, spoken_end, shown_start, shown_end) for every rewritten span, in order
    spans: list[tuple[int, int, int, int]]


def prepare(shown: str, lexicon: dict[str, str] | None = None, cue: str = "") -> Spoken:
    """Rewrite ``shown`` into the string sent to Fish.

    ``cue`` is an optional Fish performance direction such as ``[curious]`` that is
    spoken-side only: it is prefixed to the request and maps to nothing on screen.
    """
    sp = _prepare(shown, lexicon)
    cue = re.sub(r"[^\w\s\-',]", "", cue or "").strip()[:40]
    if not cue:
        return sp
    prefix = f"[{cue}] "
    shifted = [(ss + len(prefix), se + len(prefix), hs, he) for ss, se, hs, he in sp.spans]
    return Spoken(text=prefix + sp.text, spans=[(0, len(prefix), 0, 0)] + shifted)


def _prepare(shown: str, lexicon: dict[str, str] | None = None) -> Spoken:
    edits: list[tuple[int, int, str]] = []  # (shown_start, shown_end, replacement)

    for m in _CITE.finditer(shown):
        edits.append((m.start(), m.end(), ""))
    for m in _URL.finditer(shown):
        host = re.sub(r"^(https?://)?(www\.)?", "", m.group(0)).split("/")[0]
        edits.append((m.start(), m.end(), f"a link to {host}" if host else "a link"))
    for m in _BRACKET.finditer(shown):
        edits.append((m.start(), m.end(), f"({m.group(1)})"))
    for word, say in (lexicon or {}).items():
        if not word.strip():
            continue
        pattern = re.compile(r"(?<!\w)" + re.escape(word) + r"(?!\w)", re.I if word.isascii() else 0)
        for m in pattern.finditer(shown):
            edits.append((m.start(), m.end(), say))

    # Keep the earliest, longest non-overlapping edits.
    edits.sort(key=lambda e: (e[0], -(e[1] - e[0])))
    chosen: list[tuple[int, int, str]] = []
    last_end = -1
    for e in edits:
        if e[0] >= last_end:
            chosen.append(e)
            last_end = e[1]

    out: list[str] = []
    spans: list[tuple[int, int, int, int]] = []
    pos = 0
    spoken_len = 0
    for s, e, rep in chosen:
        out.append(shown[pos:s])
        spoken_len += s - pos
        out.append(rep)
        spans.append((spoken_len, spoken_len + len(rep), s, e))
        spoken_len += len(rep)
        pos = e
    out.append(shown[pos:])
    text = "".join(out)
    text = text.replace("<|", "<").replace("|>", ">")  # never let text look like a speaker marker
    return Spoken(text=text, spans=spans)


def to_shown(sp: Spoken, i: int, end: bool = False) -> int:
    """Map a spoken-text offset to a shown-text offset."""
    delta = 0
    for ss, se, hs, he in sp.spans:
        if i < ss:
            break
        if ss <= i < se or (end and i == se and se > ss):
            return he if end else hs
        delta = he - se
    return i + delta


def map_words(shown: str, sp: Spoken, words: list[dict]) -> list[dict]:
    """Word timings from Fish (on spoken text) with offsets into the shown text."""
    mapped = align.map_words(sp.text, words)
    deleted = [(ss, se) for ss, se, hs, he in sp.spans if he == hs]  # spoken-only text (cues)
    for m in mapped:
        if m["s"] is None:
            continue
        if any(ss <= m["s"] < se for ss, se in deleted):
            m["s"] = m["e"] = None  # a cue word or similar: nothing on screen to light up
            continue
        m["s"] = to_shown(sp, m["s"])
        m["e"] = max(m["s"] + 1, to_shown(sp, m["e"], end=True))
        m["e"] = min(m["e"], len(shown))
    return mapped
