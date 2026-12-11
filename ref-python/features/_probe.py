"""Platform probe (not loaded: names starting with "_" are skipped). Kept as the copy-me example.

Copy to ``features/<name>.py``, rename the prefix, set WEB = True, and add
``web/assets/features/<name>.js`` exporting ``default function init(host)``.
"""
from fastapi import APIRouter

from .. import kit

TITLE = "Probe"
WEB = False
router = APIRouter(prefix="/api/probe")


@router.get("/ping")
async def ping():
    return {"ok": True, "llm": bool(kit.settings.llm_key)}
