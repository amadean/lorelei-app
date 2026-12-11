"""Which language is this document in?

Script heuristics, not a model: the reader needs only enough to split sentences well and to
pick a voice that speaks the document's own language. Latin-script languages get a small
stopword vote; everything else is decided by the script itself.
"""
from __future__ import annotations

import re

# script -> language; checked in order, the most letters wins
_SCRIPTS: list[tuple[str, re.Pattern]] = [
    ("ja", re.compile(r"[\u3040-\u30ff]")),          # kana
    ("zh", re.compile(r"[\u3400-\u4dbf\u4e00-\u9fff]")),
    ("ko", re.compile(r"[\uac00-\ud7af\u1100-\u11ff]")),
    ("hi", re.compile(r"[\u0900-\u097f]")),
    ("bn", re.compile(r"[\u0980-\u09ff]")),
    ("pa", re.compile(r"[\u0a00-\u0a7f]")),
    ("gu", re.compile(r"[\u0a80-\u0aff]")),
    ("or", re.compile(r"[\u0b00-\u0b7f]")),
    ("ta", re.compile(r"[\u0b80-\u0bff]")),
    ("te", re.compile(r"[\u0c00-\u0c7f]")),
    ("kn", re.compile(r"[\u0c80-\u0cff]")),
    ("ml", re.compile(r"[\u0d00-\u0d7f]")),
    ("si", re.compile(r"[\u0d80-\u0dff]")),
    ("th", re.compile(r"[\u0e00-\u0e7f]")),
    ("lo", re.compile(r"[\u0e80-\u0eff]")),
    ("my", re.compile(r"[\u1000-\u109f]")),
    ("ka", re.compile(r"[\u10a0-\u10ff]")),
    ("hy", re.compile(r"[\u0530-\u058f]")),
    ("he", re.compile(r"[\u0590-\u05ff]")),
    ("ar", re.compile(r"[\u0600-\u06ff\u0750-\u077f]")),
    ("ru", re.compile(r"[\u0400-\u04ff]")),
    ("el", re.compile(r"[\u0370-\u03ff]")),
    ("am", re.compile(r"[\u1200-\u137f]")),
]

# letters that only Persian uses, and ones that only Urdu uses, inside the Arabic block
_FA_ONLY = re.compile(r"[پچژگ]")
_UR_ONLY = re.compile(r"[ٹڈڑںھےۓ]")

_LATIN_STOP = {
    "en": {"the", "and", "of", "to", "in", "is", "that", "it", "was", "for", "you", "with", "on", "as", "at"},
    "es": {"el", "la", "de", "que", "y", "en", "los", "se", "del", "las", "por", "un", "para", "con", "una"},
    "fr": {"le", "la", "les", "de", "des", "et", "un", "une", "du", "que", "en", "est", "pour", "qui", "dans"},
    "de": {"der", "die", "das", "und", "zu", "den", "von", "nicht", "mit", "ist", "des", "sich", "auf", "für", "ein"},
    "pt": {"que", "não", "uma", "para", "com", "os", "das", "dos", "por", "mais", "como", "mas", "foi", "ele", "ela"},
    "it": {"che", "di", "il", "la", "un", "una", "per", "con", "non", "sono", "gli", "delle", "dei", "come", "anche"},
    "nl": {"de", "het", "een", "van", "en", "dat", "op", "te", "zijn", "voor", "met", "niet", "aan", "ook", "maar"},
    "id": {"yang", "dan", "di", "itu", "dengan", "untuk", "tidak", "dari", "ini", "akan", "pada", "juga", "dalam"},
    "tr": {"bir", "ve", "bu", "da", "de", "için", "ile", "olarak", "çok", "daha", "gibi", "ama", "her", "ne", "var"},
}
_WORD = re.compile(r"[^\W\d_]+", re.UNICODE)


def _latin(sample: str) -> str:
    words = [w.lower() for w in _WORD.findall(sample)]
    if len(words) < 12:
        return "en"
    counts = {code: sum(1 for w in words if w in bag) / len(words) for code, bag in _LATIN_STOP.items()}
    best = max(counts, key=lambda k: counts[k])
    return best if counts[best] >= 0.06 else "en"


def detect(text: str) -> str:
    """A short language code for the main language of ``text`` (``en`` when unsure)."""
    sample = (text or "")[:30000]
    if not sample.strip():
        return "en"
    hits = {code: len(rx.findall(sample)) for code, rx in _SCRIPTS}
    letters = sum(1 for ch in sample if ch.isalpha()) or 1
    code = max(hits, key=lambda k: hits[k])
    n = hits[code]
    if n and n / letters >= 0.2:
        if code == "ar":
            if len(_FA_ONLY.findall(sample)) > len(_UR_ONLY.findall(sample)) and _FA_ONLY.search(sample):
                return "fa"
            if _UR_ONLY.search(sample):
                return "ur"
        return code
    return _latin(sample)


NAMES = {
    "en": "English", "zh": "Chinese", "ja": "Japanese", "ko": "Korean", "hi": "Hindi", "bn": "Bengali",
    "pa": "Punjabi", "gu": "Gujarati", "or": "Odia", "ta": "Tamil", "te": "Telugu", "kn": "Kannada",
    "ml": "Malayalam", "si": "Sinhala", "th": "Thai", "lo": "Lao", "my": "Burmese", "ka": "Georgian",
    "hy": "Armenian", "he": "Hebrew", "ar": "Arabic", "fa": "Persian", "ur": "Urdu", "ru": "Russian",
    "el": "Greek", "am": "Amharic", "es": "Spanish", "fr": "French", "de": "German", "pt": "Portuguese",
    "it": "Italian", "nl": "Dutch", "id": "Indonesian", "tr": "Turkish",
}


def name(code: str) -> str:
    return NAMES.get((code or "").lower(), (code or "").upper())
