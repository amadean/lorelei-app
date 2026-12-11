"""Reading display: text size, spacing, measure, font, highlight, focus and listen-only.

Everything here is a small, validated set of reading preferences kept in the app's own
key/value store (``kit.kv``). The web module (``web/assets/features/display.js``) applies
them as classes and custom properties on ``document.documentElement`` and its CSS scopes
them to ``.view--reader``, so the rest of the app is untouched.

Why indices instead of raw pixels: a reader thinks in five steps, not in 17.4px. The
server owns the step tables so the sheet, the CSS and the tests cannot drift apart.
"""
from __future__ import annotations

from fastapi import APIRouter, Body, HTTPException

from .. import kit

TITLE = "Reading display"
WEB = True
WEB_CSS = True

# (label, value) tables, one per stepper. Values are px for size/para/measure and a
# unitless multiplier for line height.
SIZES: list[tuple[str, int]] = [("Small", 17), ("Compact", 18), ("Normal", 19), ("Large", 21), ("Largest", 23)]
LINES: list[tuple[str, float]] = [("Tight", 1.45), ("Snug", 1.55), ("Normal", 1.66), ("Loose", 1.85), ("Loosest", 2.05)]
PARAS: list[tuple[str, int]] = [("Tight", 6), ("Normal", 12), ("Wide", 20), ("Widest", 30)]
MEASURES: list[tuple[str, int]] = [("Narrow", 560), ("Normal", 640), ("Wide", 720), ("Full", 880)]

ALIGN = ["left", "justify"]
FONTS = ["ui", "book"]                     # Switzer (UI) or Gambetta (book)
HIGHLIGHTS = ["mark", "underline", "sentence", "none"]
COLORS = ["mark", "accent", "ink"]         # tokens from the app's theme palette
FLAGS = ("focus", "listen")

STEPS = {"size": SIZES, "line": LINES, "para": PARAS, "measure": MEASURES}
CHOICES = {"align": ALIGN, "font": FONTS, "hl": HIGHLIGHTS, "color": COLORS}

DEFAULTS: dict = {
    "size": 3, "line": 3, "para": 1, "measure": 3,
    "align": "left", "font": "ui", "hl": "mark", "color": "mark",
    "focus": False, "listen": False,
}

OPTIONS: dict = {
    **{k: [{"v": i + 1, "label": label, "value": value} for i, (label, value) in enumerate(table)]
       for k, table in STEPS.items()},
    **{k: list(vals) for k, vals in CHOICES.items()},
    "focus": [False, True],
    "listen": [False, True],
}

router = APIRouter(prefix="/api/display")
KEY = "prefs"


def _stored() -> dict:
    raw = kit.kv_get("display", KEY, {}) or {}
    if not isinstance(raw, dict):
        return {}
    return raw


def prefs() -> dict:
    """Current preferences: defaults, overlaid with whatever is stored and still valid."""
    out = dict(DEFAULTS)
    for k, v in _stored().items():
        if k not in DEFAULTS:
            continue
        try:
            out.update(validate({k: v}))
        except HTTPException:
            continue          # a stale or hand-edited value falls back to the default
    return out


def validate(patch: object) -> dict:
    """Check a partial patch. Raises 422 with a plain message on anything unknown."""
    if not isinstance(patch, dict):
        raise HTTPException(422, "Send a JSON object of display settings.")
    clean: dict = {}
    for k, v in patch.items():
        if k in STEPS:
            if isinstance(v, bool) or not isinstance(v, int):
                raise HTTPException(422, f"{k} must be a step number from 1 to {len(STEPS[k])}.")
            if not 1 <= v <= len(STEPS[k]):
                raise HTTPException(422, f"{k} must be a step number from 1 to {len(STEPS[k])}.")
        elif k in CHOICES:
            if not isinstance(v, str) or v not in CHOICES[k]:
                raise HTTPException(422, f"{k} must be one of: {', '.join(CHOICES[k])}.")
        elif k in FLAGS:
            if not isinstance(v, bool):
                raise HTTPException(422, f"{k} must be true or false.")
        else:
            raise HTTPException(422, f"Unknown display setting: {str(k)[:40]}.")
        clean[k] = v
    return clean


@router.get("/prefs")
async def get_prefs() -> dict:
    return {"prefs": prefs(), "defaults": DEFAULTS, "options": OPTIONS}


@router.put("/prefs")
async def put_prefs(patch: dict = Body(...)) -> dict:
    cur = prefs()
    cur.update(validate(patch))
    kit.kv_set("display", KEY, cur)
    return {"prefs": cur}
