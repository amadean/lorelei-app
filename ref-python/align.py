"""Map Fish word timings back onto the exact characters of the displayed text.

Fish's alignment tokens drop punctuation and split some tokens ("Mr." -> "Mr",
"$3.50" -> "3", "50", "10:30 a.m." -> "10", "30", "a", "m"). We fold the source
text to lower-case letters/digits, keep an index back to the original
characters, and walk forward greedily inside a bounded window so one unmatched
token (a speech filter removed it, a pronunciation rule replaced it) never
drags every later highlight out of place.
"""
from __future__ import annotations

import unicodedata

_TRAILING = set(".,!?;:。！？，、；：…\"'”’)]」』»")
_POSSESSIVE = ("'s", "’s", "'S", "’S")
_LEADING = set("\"'“‘([«「『¿¡$£€#")
_INWORD = set("'’")
WINDOW = 120  # folded characters to look ahead for a token before giving up on it


def _fold(text: str) -> tuple[str, list[int]]:
    chars: list[str] = []
    index: list[int] = []
    for i, ch in enumerate(text):
        if ch.isalnum():
            for folded in ch.lower():
                chars.append(folded)
                index.append(i)
    return "".join(chars), index


def _word_start(text: str, i: int) -> bool:
    """True when ``text[i]`` begins a word (not the "s" of "A’s", not mid-word)."""
    if i == 0:
        return True
    prev = text[i - 1]
    return not prev.isalnum() and prev not in _INWORD


def _locate(text: str, hay: str, index: list[int], needle: str, cursor: int) -> tuple[int, int, int] | None:
    """The next place ``needle`` appears in ``text``, as (folded position, start, end).

    Two rules, because folding drops spaces and punctuation:
    1. a match must be contiguous in the original text: "’s SS" folds to "sss", and a match that
       spans the gap would paint over words the token never said;
    2. among valid matches, one that starts a word wins, so the possessive "s" of "A’s" is never
       glued to the next word, while tokens that legitimately start mid-word ("50" in "$3.50")
       still match when nothing better exists.
    """
    limit = cursor + WINDOW + len(needle)
    first: tuple[int, int, int] | None = None
    pos = hay.find(needle, cursor, limit)
    while pos >= 0:
        s = index[pos]
        e = index[pos + len(needle) - 1] + 1
        if not any(ch.isspace() for ch in text[s:e]):
            if _word_start(text, s):
                return pos, s, e
            if first is None:
                first = (pos, s, e)
        pos = hay.find(needle, pos + 1, limit)
    return first


def map_words(text: str, words: list[dict]) -> list[dict]:
    """Return words with ``s``/``e`` character offsets into ``text`` (``None`` when unmatched).

    Each input word is ``{"text", "start", "end"}`` in seconds, relative to the
    segment audio. Output keeps ``t`` (token), ``a``/``b`` (start/end seconds).
    """
    hay, index = _fold(text)
    cursor = 0  # position in folded haystack
    out: list[dict] = []
    for w in words:
        token = str(w.get("text", ""))
        needle, _ = _fold(token)
        item = {"t": token, "a": round(float(w["start"]), 3), "b": round(float(w["end"]), 3), "s": None, "e": None}
        if needle:
            hit = _locate(text, hay, index, needle, cursor)
            if hit is not None:
                found, s, e = hit
                while s > 0 and text[s - 1] in _LEADING:
                    s -= 1
                while e < len(text) and unicodedata.category(text[e]).startswith("M"):
                    e += 1
                # "A’s": when the token stopped before a possessive, keep the "’s" with this word
                # (Fish usually voices "A’s" as one token; a token "As" already covers it).
                if text[e:e + 2] in _POSSESSIVE and (e + 2 == len(text) or not text[e + 2].isalnum()):
                    e += 2
                while e < len(text) and text[e] in _TRAILING:
                    e += 1
                item["s"], item["e"] = s, e
                cursor = found + len(needle)
        out.append(item)
    # Monotonic end times: Fish sometimes reports zero-length words ("a" 1.6-1.6).
    for i, item in enumerate(out):
        if item["b"] <= item["a"]:
            nxt = out[i + 1]["a"] if i + 1 < len(out) else item["a"] + 0.12
            item["b"] = round(max(item["a"] + 0.04, min(nxt, item["a"] + 0.25)), 3)
    return out


def coverage(mapped: list[dict]) -> float:
    if not mapped:
        return 0.0
    return sum(1 for m in mapped if m["s"] is not None) / len(mapped)
