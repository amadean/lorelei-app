"""Two-host audio conversations about a document (Lorelei's answer to GenFM).

An LLM (any OpenAI-compatible endpoint, set by LORELEI_LLM_*) writes
a grounded dialogue as JSON; each line becomes a segment spoken by its host's
voice with an optional Fish emotion cue. The result is stored as a normal
document of kind ``podcast`` so it plays, highlights and resumes like a book.
"""
from __future__ import annotations

import json
import logging
import re

import httpx

from .config import settings
from .extract import Block, Chapter, Doc

log = logging.getLogger("lorelei.podcast")

_CUES = {"curious", "excited", "calm", "confident", "surprised", "delighted", "amused", "thoughtful", "skeptical",
         "warm", "serious", "laughing", "chuckling", "sighing", "emphasis", "relaxed", "hopeful", "doubtful"}

PROMPT = """You write the script for a short two-host audio conversation that explains a document to a listener.

Hosts:
- {a} (host 0): leads, frames the big picture, asks the questions a smart newcomer would ask.
- {b} (host 1): has read the document closely, explains with concrete specifics from it.

Rules:
- Ground every claim in the DOCUMENT below. Quote short phrases from it when useful. Never invent facts,
  numbers, names or results that are not in it. If the document does not say, the hosts say so.
- Sound like two people talking: short turns (1 to 3 sentences), natural reactions, one or two moments of
  disagreement or surprise, no lists, no headings, no stage directions in the text.
- Target length: about {words} spoken words in {turns} turns. Open with a hook, close with the one idea to keep.
- Language: {lang}.
- Output ONLY JSON: {{"title": "...", "turns": [{{"host": 0, "cue": "curious", "text": "..."}}, ...]}}
  "cue" is optional, one word from: {cues}.

DOCUMENT TITLE: {title}
DOCUMENT:
{body}
"""


def _doc_text(body: dict, limit: int = 60000) -> str:
    parts: list[str] = []
    total = 0
    for p in body["paras"]:
        if p.get("skip"):
            continue
        t = ("\n## " + p["text"]) if p["kind"] == "h" else p["text"]
        parts.append(t)
        total += len(t)
        if total > limit:
            parts.append("\n[document truncated]")
            break
    return "\n\n".join(parts)


def _parse(content: str) -> dict:
    m = re.search(r"\{.*\}", content, re.S)
    if not m:
        raise ValueError("The model did not return a script.")
    data = json.loads(m.group(0))
    turns = [t for t in data.get("turns", []) if isinstance(t, dict) and str(t.get("text", "")).strip()]
    if len(turns) < 4:
        raise ValueError("The script was too short.")
    return {"title": str(data.get("title") or "").strip(), "turns": turns}


async def write_script(body: dict, title: str, hosts: tuple[str, str], minutes: int = 8, lang: str = "English") -> dict:
    if not settings.llm_key:
        raise RuntimeError("No LLM key is configured (LORELEI_LLM_KEY), so conversations are off.")
    words = max(300, min(2600, minutes * 150))
    prompt = PROMPT.format(a=hosts[0], b=hosts[1], words=words, turns=max(8, words // 45), lang=lang,
                           cues=", ".join(sorted(_CUES)), title=title, body=_doc_text(body))
    payload = {"model": settings.llm_model, "messages": [{"role": "user", "content": prompt}],
               "temperature": 0.7, "max_tokens": 6000, "response_format": {"type": "json_object"}}
    async with httpx.AsyncClient(timeout=httpx.Timeout(300, connect=15)) as c:
        last_err = None
        for _ in range(2):
            r = await c.post(f"{settings.llm_base}/chat/completions", json=payload,
                             headers={"Authorization": f"Bearer {settings.llm_key}"})
            if r.status_code != 200:
                last_err = f"LLM HTTP {r.status_code}: {r.text[:200]}"
                payload.pop("response_format", None)
                continue
            content = r.json()["choices"][0]["message"].get("content") or ""
            try:
                return _parse(content)
            except (ValueError, json.JSONDecodeError) as exc:
                last_err = str(exc)
                payload.pop("response_format", None)
    raise RuntimeError(last_err or "Could not write the conversation.")


def script_to_doc(script: dict, source_title: str, hosts: tuple[str, str]) -> Doc:
    blocks: list[Block] = []
    for t in script["turns"]:
        host = 1 if int(t.get("host", 0) or 0) == 1 else 0
        cue = str(t.get("cue") or "").strip().lower()
        text = re.sub(r"\s+", " ", str(t["text"])).strip()
        text = re.sub(r"\[[^\]]*\]", "", text).strip()  # no stray directions in shown text
        if text:
            blocks.append(Block("p", text, role=host, cue=cue if cue in _CUES else ""))
    title = script.get("title") or f"{source_title}: a conversation"
    return Doc(title=title, author=f"{hosts[0]} and {hosts[1]}", kind="podcast",
               chapters=[Chapter(title, blocks)])
