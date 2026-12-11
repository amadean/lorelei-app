"""Spec-first tests for translate: one translation per paragraph, retry, split, structure kept.

Fish and the language model are mocked at the network edge (kit.llm_json / kit.fish.voices);
everything below them (job rows, document storage, the bilingual file) is the real code.
"""
from __future__ import annotations

import importlib
import json
import time

import pytest
from fastapi import FastAPI
from fastapi.testclient import TestClient

from lorelei import extract


def small_book(title: str = "A Small Book") -> extract.Doc:
    return extract.Doc(title=title, author="A. Writer", kind="text", source="test", chapters=[
        extract.Chapter("I. The Start", [
            extract.Block("h", "I. The Start"),
            extract.Block("p", "The machine stood in the corner of the room."),
            extract.Block("p", "Nobody knew what it would do next."),
            extract.Block("p", "Appendix note one.", skip=True),
        ]),
        extract.Chapter("II. The Middle", [
            extract.Block("h", "II. The Middle"),
            extract.Block("p", "Weeks passed without a single sound."),
        ]),
        extract.Chapter("III. The End", [
            extract.Block("h", "III. The End"),
            extract.Block("p", "Then it spoke, quietly, in another tongue."),
        ]),
    ])


@pytest.fixture()
def client(tmp_path, monkeypatch):
    monkeypatch.setenv("LORELEI_DATA", str(tmp_path / "data"))
    monkeypatch.setenv("FISH_API_KEY", "test-key")
    monkeypatch.delenv("LORELEI_PASSWORD", raising=False)
    import lorelei.config as config
    import lorelei.store as store
    import lorelei.fish as fish
    import lorelei.engine as engine
    import lorelei.kit as kit
    import lorelei.features.translate as tr
    for m in (config, store, fish, engine, kit, tr):
        importlib.reload(m)
    kit.store.conn()                 # creates data/docs, data/audio and the library schema
    tr._LANG_CACHE.update(at=0.0, items=[])
    app = FastAPI()
    app.include_router(tr.router)
    with TestClient(app) as c:
        c.tr, c.kit = tr, kit
        yield c


def paragraphs_of(messages) -> list[str]:
    """The paragraphs a prompt asks about (the JSON array on the second line)."""
    return json.loads(messages[-1]["content"].splitlines()[1])


def echo_llm(monkeypatch, kit, prefix: str = "ES: "):
    async def fake(messages, **kw):
        return {"translations": [prefix + t for t in paragraphs_of(messages)]}
    monkeypatch.setattr(kit, "llm_json", fake)


def voices(monkeypatch, kit, vid: str = "f" * 32, title: str = "Carmen"):
    async def fake(language: str = "", **kw):
        return {"total": 50, "items": [{"id": vid, "title": title, "lang": [language or "es"],
                                        "sample": None, "cover": None}]}
    monkeypatch.setattr(kit.fish, "voices", fake)


def wait_job(client, job: str, timeout: float = 30) -> dict:
    """Poll the job row directly (the /api/jobs route belongs to the core server, not this app)."""
    end = time.time() + timeout
    while time.time() < end:
        row = client.kit.store.one("select * from jobs where id = ?", job)
        if row and row["status"] in ("done", "error"):
            return dict(row)
        time.sleep(0.05)
    raise AssertionError("the job never finished")


# ---------------------------------------------------------------- one batch


async def test_wrong_count_is_retried_once_with_a_stricter_prompt(client, monkeypatch):
    calls = []

    async def fake(messages, **kw):
        calls.append(messages)
        if len(calls) == 1:
            return {"translations": ["only one"]}       # one for three paragraphs
        return {"translations": ["ES uno", "ES dos", "ES tres"]}

    monkeypatch.setattr(client.kit, "llm_json", fake)
    out = await client.tr.translate_batch(["one", "two", "three"], "Spanish")
    assert out == ["ES uno", "ES dos", "ES tres"]
    assert len(calls) == 2
    assert "exactly 3" in calls[0][-1]["content"]
    assert "did not have exactly" in calls[1][-1]["content"]


async def test_a_batch_that_stays_wrong_is_split_in_half(client, monkeypatch):
    sizes = []

    async def fake(messages, **kw):
        paras = paragraphs_of(messages)
        sizes.append(len(paras))
        if len(paras) > 1:
            return {"translations": ["bad"]}
        return {"translations": [f"T({paras[0]})"]}

    monkeypatch.setattr(client.kit, "llm_json", fake)
    out = await client.tr.translate_batch(["a", "b", "c", "d"], "Spanish")
    assert out == ["T(a)", "T(b)", "T(c)", "T(d)"]      # order kept through the split
    assert sizes == [4, 4, 2, 2, 1, 1, 2, 2, 1, 1]      # each half retried, then split to single paragraphs


async def test_a_single_paragraph_that_stays_wrong_raises(client, monkeypatch):
    calls = []

    async def fake(messages, **kw):
        calls.append(messages)
        return {"translations": []}

    monkeypatch.setattr(client.kit, "llm_json", fake)
    with pytest.raises(client.tr.TranslateError):
        await client.tr.translate_batch(["a"], "Spanish")
    assert len(calls) == 2


async def test_a_dead_gateway_is_not_mistaken_for_a_bad_translation(client, monkeypatch):
    calls = []

    async def fake(messages, **kw):
        calls.append(messages)
        raise client.kit.LLMError("network: ConnectError")

    monkeypatch.setattr(client.kit, "llm_json", fake)
    with pytest.raises(client.tr.TranslateError):
        await client.tr.translate_batch(["a", "b", "c", "d"], "Spanish")
    assert len(calls) == 1                              # no split storm while the gateway is down


# ---------------------------------------------------------------- the new document


def test_new_document_keeps_structure_and_gets_a_native_voice(client, monkeypatch):
    echo_llm(monkeypatch, client.kit, "ES: ")
    voices(monkeypatch, client.kit, vid="e" * 32, title="Carmen")
    src = client.kit.save_new_doc(small_book())
    r = client.post(f"/api/translate/{src['id']}", json={"lang": "es", "mode": "new", "chapters": 2})
    assert r.status_code == 200, r.text
    assert r.json()["chapters"] == 2 and r.json()["of"] == 3
    job = wait_job(client, r.json()["job"])
    assert job["status"] == "done", job
    new_meta, new = client.kit.doc(job["result"])
    _, old = client.kit.doc(src["id"])

    assert new_meta["title"] == "A Small Book (Spanish)"
    assert new_meta["voice"] == "e" * 32
    assert new_meta["extra"]["lang"] == "es" and new_meta["extra"]["source_doc"] == src["id"]
    assert len(new["segments"]) > 0
    # same chapters, translated titles for the chapters that were translated
    assert [c["title"] for c in new["chapters"]] == ["ES: I. The Start", "ES: II. The Middle", "III. The End"]
    # same paragraph kinds and skip flags
    assert len(new["paras"]) == len(old["paras"])
    assert [p["kind"] for p in new["paras"]] == [p["kind"] for p in old["paras"]]
    assert [bool(p.get("skip")) for p in new["paras"]] == [bool(p.get("skip")) for p in old["paras"]]
    # translated where asked, untouched elsewhere; the skip paragraph is never sent to the model
    assert new["paras"][1]["text"] == "ES: The machine stood in the corner of the room."
    assert new["paras"][3]["text"] == "Appendix note one."
    assert new["paras"][-1]["text"] == "Then it spoke, quietly, in another tongue."


def test_new_document_gets_the_most_used_voice_fish_returns(client, monkeypatch):
    echo_llm(monkeypatch, client.kit)
    voices(monkeypatch, client.kit, vid="1" * 32, title="Carmen")
    src = client.kit.save_new_doc(small_book())
    job = wait_job(client, client.post(f"/api/translate/{src['id']}",
                                       json={"lang": "Spanish", "mode": "new", "chapters": 1}).json()["job"])
    assert job["status"] == "done", job
    meta, _ = client.kit.doc(job["result"])
    assert meta["voice"] == "1" * 32


# ---------------------------------------------------------------- bilingual


def test_bilingual_file_roundtrip_and_delete(client, monkeypatch):
    echo_llm(monkeypatch, client.kit, "HI: ")

    async def no_voices(language: str = "", **kw):
        raise AssertionError("bilingual must not need a voice")

    monkeypatch.setattr(client.kit.fish, "voices", no_voices)
    src = client.kit.save_new_doc(small_book())
    r = client.post(f"/api/translate/{src['id']}", json={"lang": "hi", "mode": "bilingual", "chapters": 1})
    job = wait_job(client, r.json()["job"])
    assert job["status"] == "done", job
    assert job["result"] == src["id"]

    d = client.get(f"/api/translate/{src['id']}/bilingual?lang=hi").json()
    assert d["language"] == "Hindi" and d["chapters"] == 1
    assert d["paras"]["1"] == "HI: The machine stood in the corner of the room."
    assert d["titles"]["0"] == "HI: I. The Start"
    assert "4" not in d["paras"]                        # only chapter one was translated
    assert (client.kit.feature_dir("translate") / f"{src['id']}-hi.json").exists()
    assert [a["lang"] for a in client.get(f"/api/translate/{src['id']}/bilingual").json()["available"]] == ["hi"]

    assert client.delete(f"/api/translate/{src['id']}/bilingual?lang=hi").json()["removed"] is True
    assert client.get(f"/api/translate/{src['id']}/bilingual?lang=hi").status_code == 404


# ---------------------------------------------------------------- languages and refusals


def test_languages_lists_only_what_fish_can_voice(client, monkeypatch):
    async def fake(language: str = "", **kw):
        if language == "es":
            return {"total": 50, "items": [{"id": "a" * 32, "title": "Carmen", "lang": ["es"],
                                            "sample": "https://x/s.mp3", "cover": None}]}
        return {"total": 0, "items": []}

    monkeypatch.setattr(client.kit.fish, "voices", fake)
    d = client.get("/api/translate/languages").json()
    assert [l["code"] for l in d["languages"]] == ["es"]
    assert d["languages"][0]["voice"]["title"] == "Carmen"
    assert d["languages"][0]["voices"] == 50


def test_bad_requests_are_clear(client):
    src = client.kit.save_new_doc(small_book())
    assert client.post(f"/api/translate/{src['id']}", json={"lang": "klingon"}).status_code == 400
    assert client.post(f"/api/translate/{src['id']}", json={"lang": "es", "mode": "maybe"}).status_code == 400
    assert client.post(f"/api/translate/{src['id']}", json={"mode": "new"}).status_code == 400
    assert client.post("/api/translate/no-such-doc", json={"lang": "es"}).status_code == 404
    assert client.get("/api/translate/no-such-doc/bilingual?lang=es").status_code == 404
