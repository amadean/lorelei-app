"""Synthesis engine: cache, single-flight, prefetch.

``segment_audio(doc, i, voice)`` returns the audio entry for one segment,
synthesizing it once and caching it on disk forever (keyed by voice + spoken
text, so the same sentence in another document is free). The player asks for a
segment and the engine quietly prepares the next few, which is how playback
stays gapless without ever generating a whole book up front.
"""
from __future__ import annotations

import asyncio
import logging
import time

from . import fish, speech, store

log = logging.getLogger("lorelei.engine")

_inflight: dict[str, asyncio.Future] = {}
_failures: dict[str, tuple[float, str]] = {}
PREFETCH = 3


def voice_for_seg(seg: dict, voice: str, speakers: list[str] | None) -> str:
    """The voice a segment is spoken in: its cast member when it has a role, else the narrator."""
    role = seg.get("role")
    if speakers and role is not None and 0 <= int(role) < len(speakers) and speakers[int(role)]:
        return speakers[int(role)]
    return voice


def _spoken_for(seg: dict, lexicon: dict[str, str]) -> speech.Spoken:
    return speech.prepare(seg["text"], lexicon, cue=seg.get("cue") or "")


def _entry(seg: dict, cached: dict, sp: speech.Spoken) -> dict:
    words = speech.map_words(seg["text"], sp, cached["words"])
    return {"i": seg["i"], "status": "ready", "url": f"/audio/{cached['file']}", "duration": round(cached["duration"], 3),
            "model": cached["model"], "voice": cached["voice"], "words": words}


def _preset(voice: str) -> dict:
    """The voice's delivery (temperature/top_p) from the voice lab, or nothing for the default."""
    return store.presets().get(voice) or {}


async def segment_audio(body: dict, i: int, voice: str, *, speakers: list[str] | None = None) -> dict:
    segs = body["segments"]
    if not 0 <= i < len(segs):
        raise IndexError(i)
    seg = segs[i]
    lex = store.doc_lexicon(body.get("_doc"))
    sp = _spoken_for(seg, lex)
    seg_voice = voice_for_seg(seg, voice, speakers)
    preset = _preset(seg_voice)
    key = store.audio_key(seg_voice, sp.text, preset or None)
    hit = store.get_audio(key)
    if hit:
        return _entry(seg, hit, sp)
    fail = _failures.get(key)
    if fail and time.time() - fail[0] < 20:
        return {"i": i, "status": "error", "error": fail[1]}
    fut = _inflight.get(key)
    if fut is None:
        fut = asyncio.get_running_loop().create_future()
        _inflight[key] = fut
        asyncio.create_task(_run(key, sp.text, seg_voice, fut, preset))
    try:
        cached = await asyncio.shield(fut)
    except fish.FishError as exc:
        return {"i": i, "status": "error", "error": str(exc)[:240], "http": exc.status}
    return _entry(seg, cached, sp)


async def _run(key: str, text: str, voice: str, fut: asyncio.Future, preset: dict | None = None) -> None:
    try:
        t0 = time.time()
        res = await fish.synthesize(text, voice, **(preset or {}))
        cached = store.put_audio(key, res.audio, res.words, res.duration or 0.0, res.model, voice, len(text))
        log.info("synth %s chars in %.1fs via %s", len(text), time.time() - t0, res.model)
        _failures.pop(key, None)
        fut.set_result(cached)
    except fish.FishError as exc:
        _failures[key] = (time.time(), str(exc)[:240])
        fut.set_exception(exc)
    except Exception as exc:  # never leave a waiter hanging
        log.exception("synthesis crashed")
        err = fish.FishError(None, f"Synthesis failed ({type(exc).__name__}).")
        _failures[key] = (time.time(), str(err))
        fut.set_exception(err)
    finally:
        _inflight.pop(key, None)
        if not fut.done():
            fut.set_exception(fish.FishError(None, "Synthesis was interrupted."))
        # Retrieve the exception so asyncio does not warn when nobody awaited it.
        if fut.done() and not fut.cancelled():
            fut.exception()


def _resolve(body: dict, i: int, voice: str, speakers: list[str] | None) -> tuple[dict, speech.Spoken, str, str, dict]:
    seg = body["segments"][i]
    sp = _spoken_for(seg, store.doc_lexicon(body.get("_doc")))
    v = voice_for_seg(seg, voice, speakers)
    preset = _preset(v)
    return seg, sp, v, store.audio_key(v, sp.text, preset or None), preset


async def stream_segment(body: dict, i: int, voice: str, speakers: list[str] | None = None):
    """Audio bytes for segment ``i`` as they are synthesized.

    Returns ``("file", name)`` when the passage is already cached, ``("wait", None)`` when another
    request is synthesizing it (the caller should fall back to the JSON endpoint), or
    ``("stream", async_iterator)``. The synthesis runs in its own task, so a listener who skips
    ahead never wastes it: the passage is still cached for next time.
    """
    seg, sp, v, key, preset = _resolve(body, i, voice, speakers)
    hit = store.get_audio(key)
    if hit:
        return "file", hit["file"]
    if key in _inflight:
        return "wait", None
    fut = asyncio.get_running_loop().create_future()
    _inflight[key] = fut
    queue: asyncio.Queue = asyncio.Queue()

    async def work():
        try:
            res = await fish.synthesize_stream(sp.text, v, queue, **preset)
            cached = store.put_audio(key, res.audio, res.words, res.duration or 0.0, res.model, v, len(sp.text))
            _failures.pop(key, None)
            fut.set_result(cached)
        except fish.FishError as exc:
            _failures[key] = (time.time(), str(exc)[:240])
            fut.set_exception(exc)
        except Exception as exc:
            log.exception("streamed synthesis crashed")
            fut.set_exception(fish.FishError(None, f"Synthesis failed ({type(exc).__name__})."))
        finally:
            _inflight.pop(key, None)
            if fut.done() and not fut.cancelled():
                fut.exception()

    asyncio.create_task(work())

    async def chunks():
        while True:
            data = await queue.get()
            if data is None:
                return
            yield data

    return "stream", chunks()


def prefetch(body: dict, start: int, voice: str, n: int = PREFETCH, speakers: list[str] | None = None) -> None:
    """Fire-and-forget synthesis of the next ``n`` segments."""
    segs = body["segments"]
    for j in range(start, min(len(segs), start + n)):
        asyncio.create_task(_quiet(segment_audio(body, j, voice, speakers=speakers)))


async def _quiet(coro):
    try:
        await coro
    except Exception:
        log.debug("prefetch failed", exc_info=True)


def peek(body: dict, i: int, voice: str, speakers: list[str] | None = None) -> str:
    """'ready' | 'pending' | 'missing' without starting work."""
    seg = body["segments"][i]
    sp = _spoken_for(seg, store.doc_lexicon(body.get("_doc")))
    v = voice_for_seg(seg, voice, speakers)
    key = store.audio_key(v, sp.text, _preset(v) or None)
    if store.get_audio(key):
        return "ready"
    return "pending" if key in _inflight else "missing"
