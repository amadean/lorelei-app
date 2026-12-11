"""Fish Audio client: free models only, word timings, voice catalog.

Lorelei never sends a paid model id. Each request tries the free models in
order; a 402 (no credit) or 404 (model withdrawn) disables that model for the
process and moves to the next, so when Fish ends one free period the app keeps
working on the other without a restart.
"""
from __future__ import annotations

import asyncio
import base64
import json
import logging
import random
import time
from dataclasses import dataclass

import httpx

from .config import settings

log = logging.getLogger("lorelei.fish")


class FishError(RuntimeError):
    def __init__(self, status: int | None, message: str, *, retry: bool = False):
        super().__init__(message)
        self.status = status
        self.retry = retry


@dataclass
class Synth:
    audio: bytes
    words: list[dict]   # [{"text","start","end"}] in seconds, relative to this audio
    model: str
    duration: float


_disabled: dict[str, float] = {}  # model -> time it was disabled
_DISABLE_FOR = 6 * 3600
_client: httpx.AsyncClient | None = None
_sem: asyncio.Semaphore | None = None


def _http() -> httpx.AsyncClient:
    global _client
    if _client is None:
        _client = httpx.AsyncClient(base_url=settings.fish_base, timeout=httpx.Timeout(180, connect=15),
                                    headers={"Authorization": f"Bearer {settings.fish_key}",
                                             "User-Agent": "lorelei/0.1"})
    return _client


def _limit() -> asyncio.Semaphore:
    global _sem
    if _sem is None:
        _sem = asyncio.Semaphore(max(1, min(5, settings.workers)))
    return _sem


def models_in_order() -> list[str]:
    now = time.time()
    live = [m for m in settings.free_models if now - _disabled.get(m, 0) > _DISABLE_FOR]
    return live or list(settings.free_models)


def _parse_sse(raw: bytes) -> tuple[bytes, list[dict], float]:
    audio = bytearray()
    latest: dict[int, dict] = {}
    for line in raw.decode("utf-8", "replace").splitlines():
        if not line.startswith("data:"):
            continue
        payload = line[5:].strip()
        if not payload or payload == "[DONE]":
            continue
        try:
            event = json.loads(payload)
        except json.JSONDecodeError:
            continue
        chunk = event.pop("audio_base64", None)
        if chunk:
            audio += base64.b64decode(chunk)
        if isinstance(event.get("alignment"), dict):
            latest[int(event.get("chunk_seq") or 0)] = event
    words: list[dict] = []
    duration = 0.0
    for seq in sorted(latest):
        ev = latest[seq]
        off = float(ev.get("chunk_audio_offset_sec") or 0)
        al = ev["alignment"]
        duration = max(duration, off + float(al.get("audio_duration") or 0))
        for w in al.get("segments") or []:
            words.append({"text": str(w.get("text", "")), "start": float(w["start"]) + off, "end": float(w["end"]) + off})
    return bytes(audio), words, duration


async def synthesize(text: str, voice: str | None, *, speakers: list[str] | None = None,
                     prosody_speed: float | None = None, temperature: float | None = None,
                     top_p: float | None = None) -> Synth:
    """One segment of speech with word timings. Raises FishError on failure."""
    if not settings.fish_key:
        raise FishError(None, "No Fish Audio key is configured (FISH_API_KEY).")
    body: dict = {"text": text, "format": "mp3", "mp3_bitrate": 128, "latency": "balanced",
                  "normalize": True, "chunk_length": 300}
    if temperature is not None:
        body["temperature"] = float(temperature)
    if top_p is not None:
        body["top_p"] = float(top_p)
    if speakers:
        body["reference_id"] = speakers
    elif voice:
        body["reference_id"] = voice
    if prosody_speed and abs(prosody_speed - 1) > 0.01:
        body["prosody"] = {"speed": prosody_speed, "volume": 0}
    last: FishError | None = None
    async with _limit():
        for model in models_in_order():
            for attempt in range(3):
                try:
                    r = await _http().post("/v1/tts/stream/with-timestamp", json=body,
                                           headers={"model": model, "Accept": "text/event-stream"})
                except httpx.TransportError as exc:
                    last = FishError(None, f"Network error talking to Fish ({type(exc).__name__}).", retry=True)
                    await asyncio.sleep(0.6 * (2 ** attempt) + random.random() * 0.2)
                    continue
                if r.status_code == 200:
                    audio, words, duration = _parse_sse(r.content)
                    if not audio:
                        last = FishError(200, "Fish returned no audio.", retry=True)
                        await asyncio.sleep(0.5)
                        continue
                    return Synth(audio=audio, words=words, model=model, duration=duration)
                msg = r.text[:300]
                if r.status_code in (402, 404):
                    log.warning("free model %s unavailable (%s); trying the next", model, r.status_code)
                    _disabled[model] = time.time()
                    last = FishError(r.status_code, msg)
                    break  # next model
                if r.status_code == 429 or r.status_code >= 500:
                    last = FishError(r.status_code, msg, retry=True)
                    await asyncio.sleep(1.0 * (2 ** attempt) + random.random() * 0.3)
                    continue
                raise FishError(r.status_code, msg)
    raise last or FishError(None, "Fish Audio could not synthesize this text.")


async def synthesize_stream(text: str, voice: str | None, queue: asyncio.Queue, *,
                            temperature: float | None = None, top_p: float | None = None) -> Synth:
    """Like ``synthesize`` but pushes each audio chunk into ``queue`` as it arrives (``None`` ends it).

    Used for the first play of an uncached passage so sound starts in about half a second; the
    word timings are complete only at the end, when the result is cached like any other segment.
    """
    if not settings.fish_key:
        raise FishError(None, "No Fish Audio key is configured (FISH_API_KEY).")
    body: dict = {"text": text, "format": "mp3", "mp3_bitrate": 128, "latency": "balanced",
                  "normalize": True, "chunk_length": 300}
    if temperature is not None:
        body["temperature"] = float(temperature)
    if top_p is not None:
        body["top_p"] = float(top_p)
    if voice:
        body["reference_id"] = voice
    last: FishError | None = None
    try:
        async with _limit():
            for model in models_in_order():
                sent = False
                try:
                    async with _http().stream("POST", "/v1/tts/stream/with-timestamp", json=body,
                                              headers={"model": model, "Accept": "text/event-stream"}) as r:
                        if r.status_code in (402, 404):
                            _disabled[model] = time.time()
                            last = FishError(r.status_code, (await r.aread())[:300].decode("utf-8", "replace"))
                            continue
                        if r.status_code != 200:
                            raise FishError(r.status_code, (await r.aread())[:300].decode("utf-8", "replace"),
                                            retry=r.status_code == 429 or r.status_code >= 500)
                        audio = bytearray()
                        raw = bytearray()
                        async for line in r.aiter_lines():
                            raw += line.encode() + b"\n"
                            if not line.startswith("data:"):
                                continue
                            payload = line[5:].strip()
                            if not payload or payload == "[DONE]":
                                continue
                            try:
                                chunk = json.loads(payload).get("audio_base64")
                            except json.JSONDecodeError:
                                continue
                            if chunk:
                                data = base64.b64decode(chunk)
                                audio += data
                                sent = True
                                await queue.put(data)
                        _, words, duration = _parse_sse(bytes(raw))
                        if not audio:
                            raise FishError(200, "Fish returned no audio.", retry=True)
                        return Synth(audio=bytes(audio), words=words, model=model, duration=duration)
                except httpx.TransportError as exc:
                    last = FishError(None, f"Network error talking to Fish ({type(exc).__name__}).", retry=True)
                    if sent:
                        raise last from exc
        raise last or FishError(None, "Fish Audio could not synthesize this text.")
    finally:
        await queue.put(None)


# ---------------------------------------------------------------- voices

_voice_cache: dict[str, tuple[float, dict]] = {}
COVER_CDN = "https://public-platform.r2.fish.audio/"


def _voice(m: dict) -> dict:
    sample = (m.get("samples") or [{}])[0]
    cover = m.get("cover_image")
    return {
        "id": m.get("_id"), "title": m.get("title"), "lang": m.get("languages") or [],
        "tags": (m.get("tags") or [])[:6], "description": (m.get("description") or "")[:160],
        "cover": (COVER_CDN + cover) if cover else None, "sample": sample.get("audio"),
        "uses": m.get("task_count"), "author": (m.get("author") or {}).get("nickname"),
        "mine": False,
    }


async def voices(query: str = "", language: str = "", mine: bool = False, page: int = 1, size: int = 24) -> dict:
    key = json.dumps([query, language, mine, page, size])
    hit = _voice_cache.get(key)
    if hit and time.time() - hit[0] < 1800:
        return hit[1]
    params: dict = {"page_size": size, "page_number": page, "sort_by": "task_count"}
    if mine:
        params["self"] = "true"
    if query:
        params["title"] = query
    if language:
        params["language"] = language
    if not query and not mine:
        params["author_id"] = "d8b0991f96b44e489422ca2ddf0bd31d"  # Fish's own curated narrators first
    r = await _http().get("/model", params=params)
    if r.status_code != 200:
        raise FishError(r.status_code, r.text[:200])
    data = r.json()
    out = {"total": data.get("total", 0), "items": [dict(_voice(m), mine=mine) for m in data.get("items", [])]}
    _voice_cache[key] = (time.time(), out)
    return out


async def voice(voice_id: str) -> dict:
    hit = _voice_cache.get("v:" + voice_id)
    if hit and time.time() - hit[0] < 86400:
        return hit[1]
    r = await _http().get(f"/model/{voice_id}")
    if r.status_code != 200:
        raise FishError(r.status_code, r.text[:200])
    v = _voice(r.json())
    _voice_cache["v:" + voice_id] = (time.time(), v)
    return v


async def clone(title: str, files: list[tuple[str, bytes, str]], texts: list[str] | None = None) -> dict:
    """Create a private voice from 10-30 s of the owner's own audio (free for the first 20 voices)."""
    data = {"title": title, "type": "tts", "train_mode": "fast", "visibility": "private", "enhance_audio_quality": "true"}
    form = [("voices", (name, blob, mime)) for name, blob, mime in files]
    if texts:
        data["texts"] = texts
    r = await _http().post("/model", data=data, files=form, timeout=180)
    if r.status_code not in (200, 201):
        raise FishError(r.status_code, r.text[:300])
    return _voice(r.json())


async def credit() -> dict:
    r = await _http().get("/wallet/self/api-credit")
    return r.json() if r.status_code == 200 else {}


async def close() -> None:
    global _client
    if _client is not None:
        await _client.aclose()
        _client = None
