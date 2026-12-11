"""Soundscape: one scene per chapter, validated, stored on the document.

The language model is mocked at the network edge (kit.llm_json); everything below it is real:
the job row, the chapter walk, the answer validation and the document's extra state.
"""
from __future__ import annotations

import importlib
import json
import time

import pytest
from fastapi import FastAPI
from fastapi.testclient import TestClient

from lorelei import extract


def book(title: str = "A Small Book") -> extract.Doc:
    return extract.Doc(title=title, author="A. Writer", kind="text", source="test", chapters=[
        extract.Chapter("I. The Start", [
            extract.Block("h", "I. The Start"),
            extract.Block("p", "The machine stood in the corner of the room, humming."),
            extract.Block("p", "Nobody knew what it would do next."),
            extract.Block("p", "A footnote nobody reads.", skip=True),
        ]),
        extract.Chapter("II. The Rain", [
            extract.Block("h", "II. The Rain"),
            extract.Block("p", "It rained for three days without stopping."),
        ]),
        extract.Chapter("III. The Sea", [
            extract.Block("h", "III. The Sea"),
            extract.Block("p", "At last the water came into view, grey and endless."),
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
    import lorelei.features.soundscape as ss
    for m in (config, store, fish, engine, kit, ss):
        importlib.reload(m)
    kit.store.conn()
    app = FastAPI()
    app.include_router(ss.router)
    with TestClient(app) as c:
        c.ss, c.kit = ss, kit
        yield c


def wait_job(client, job: str, timeout: float = 30) -> dict:
    end = time.time() + timeout
    while time.time() < end:
        row = client.kit.store.one("select * from jobs where id = ?", job)
        if row and row["status"] in ("done", "error"):
            return dict(row)
        time.sleep(0.02)
    raise AssertionError("the job never finished")


def fake_llm(monkeypatch, client, answers):
    """Answers by chapter order; a callable answer may raise. Records every prompt."""
    calls = []

    async def llm_json(messages, **kw):
        calls.append(messages)
        idx = len(calls) - 1
        answer = answers[idx] if idx < len(answers) else answers[-1]
        if isinstance(answer, Exception):
            raise answer
        return answer(messages) if callable(answer) else answer

    monkeypatch.setattr(client.kit, "llm_json", llm_json)
    return calls


# ---------------------------------------------------------------- validation


def test_scene_ids_are_the_ones_the_browser_can_build(client):
    ids = [s["id"] for s in client.ss.SCENES]
    assert ids == ["rain", "fireplace", "ocean", "forest", "cafe", "night", "library", "pad-d", "pad-a", "pad-f"]
    assert all(s["hint"] and s["use"] for s in client.ss.SCENES)


@pytest.mark.parametrize("value,want", [
    ("rain", "rain"), (" RAIN ", "rain"), ("Rain", "rain"), ("fire", "fireplace"),
    ("sea", "ocean"), ("crickets", "night"), ("room tone", "library"), ("drone", "pad-d"),
    ("pad-f-major", "pad-f"), ("rain (light)", "rain"), ("ocean waves", "ocean"),
])
def test_coerce_scene_accepts_ours(client, value, want):
    assert client.ss.coerce_scene(value) == want


@pytest.mark.parametrize("value", ["thunderstorm", "", "  ", None, 7, ["rain"], "purple noise"])
def test_coerce_scene_rejects_everything_else(client, value):
    assert client.ss.coerce_scene(value) is None


@pytest.mark.parametrize("value,want", [
    (0.5, 0.5), ("0.25", 0.25), (3, 1.0), (-2, 0.0), (None, 0.4), ("loud", 0.4),
    (float("nan"), 0.4), (0.876, 0.88),
])
def test_intensity_is_clamped(client, value, want):
    assert client.ss.clamp_intensity(value) == want


# ---------------------------------------------------------------- the job


def test_moods_job_scores_every_chapter(client, monkeypatch):
    src = client.kit.save_new_doc(book())
    answers = [
        {"scene": "library", "intensity": 0.3, "why": "quiet start"},
        {"scene": "Rain", "intensity": 1.7, "why": "it rains"},
        {"scene": "sea", "intensity": 0.6, "why": "the sea"},
    ]
    calls = fake_llm(monkeypatch, client, answers)
    r = client.post(f"/api/soundscape/{src['id']}/moods", json={})
    assert r.status_code == 200, r.text
    job = wait_job(client, r.json()["job"])
    assert job["status"] == "done", job
    assert job["result"] == src["id"]
    assert len(calls) == 3

    meta, _ = client.kit.doc(src["id"])
    sc = meta["extra"]["soundscape"]
    assert [m["chapter"] for m in sc["scenes"]] == [0, 1, 2]
    assert [m["scene"] for m in sc["scenes"]] == ["library", "rain", "ocean"]
    assert [m["intensity"] for m in sc["scenes"]] == [0.3, 1.0, 0.6]
    assert [m["title"] for m in sc["scenes"]] == ["I. The Start", "II. The Rain", "III. The Sea"]
    assert sc["skipped"] == 0 and sc["chapters"] == 3 and sc["of"] == 3

    got = client.get(f"/api/soundscape/{src['id']}/moods").json()
    assert [m["scene"] for m in got["scenes"]] == ["library", "rain", "ocean"]
    assert len(got["catalog"]) == len(client.ss.SCENES)


def test_prompt_offers_the_scenes_and_grounds_the_chapter(client, monkeypatch):
    src = client.kit.save_new_doc(book())
    calls = fake_llm(monkeypatch, client, [{"scene": "library", "intensity": 0.2}])
    wait_job(client, client.post(f"/api/soundscape/{src['id']}/moods", json={"chapters": 1}).json()["job"])
    user = calls[0][-1]["content"]
    for scene in client.ss.SCENES:
        assert scene["id"] in user
    assert "The machine stood in the corner of the room" in user
    assert "A footnote nobody reads" not in user      # skipped paragraphs are never sent
    assert "II. The Rain" not in user                 # only this chapter
    assert calls[0][0]["role"] == "system"


def test_chapter_text_is_capped_at_3000_characters(client, monkeypatch):
    long_para = ("The desert went on and on. " * 400)[:9000]
    d = extract.Doc(title="Long", author="", kind="text", source="test",
                    chapters=[extract.Chapter("One", [extract.Block("p", long_para)])])
    src = client.kit.save_new_doc(d)
    calls = fake_llm(monkeypatch, client, [{"scene": "pad-d", "intensity": 0.5}])
    wait_job(client, client.post(f"/api/soundscape/{src['id']}/moods").json()["job"])
    user = calls[0][-1]["content"]
    body = user.split("Chapter text (first 3000 characters):", 1)[1]
    assert len(body) < 3400
    assert "The desert went on and on." in body
    assert long_para[3000:] not in user


def test_a_junk_answer_is_skipped_and_the_rest_are_kept(client, monkeypatch):
    src = client.kit.save_new_doc(book())
    fake_llm(monkeypatch, client, [
        {"scene": "library", "intensity": 0.3},
        {"scene": "a thunderstorm at midnight", "intensity": 0.4},
        {"scene": "ocean", "intensity": 0.5},
    ])
    job = wait_job(client, client.post(f"/api/soundscape/{src['id']}/moods", json={}).json()["job"])
    assert job["status"] == "done", job
    sc = client.kit.doc(src["id"])[0]["extra"]["soundscape"]
    assert [m["chapter"] for m in sc["scenes"]] == [0, 2]
    assert sc["skipped"] == 1


def test_a_gateway_failure_skips_that_chapter(client, monkeypatch):
    src = client.kit.save_new_doc(book())
    fake_llm(monkeypatch, client, [
        client.kit.LLMError("HTTP 503: busy"),
        {"scene": "rain", "intensity": 0.4},
        {"scene": "forest", "intensity": 0.4},
    ])
    job = wait_job(client, client.post(f"/api/soundscape/{src['id']}/moods", json={}).json()["job"])
    assert job["status"] == "done", job
    sc = client.kit.doc(src["id"])[0]["extra"]["soundscape"]
    assert [m["chapter"] for m in sc["scenes"]] == [1, 2] and sc["skipped"] == 1


def test_nothing_usable_fails_the_job_and_stores_nothing(client, monkeypatch):
    src = client.kit.save_new_doc(book())
    fake_llm(monkeypatch, client, [{"scene": "???", "intensity": 0.2}, "not json", {"nope": 1}])
    job = wait_job(client, client.post(f"/api/soundscape/{src['id']}/moods", json={}).json()["job"])
    assert job["status"] == "error"
    meta, _ = client.kit.doc(src["id"])
    assert (meta.get("extra") or {}).get("soundscape") in (None, {})


def test_chapters_parameter_limits_the_job(client, monkeypatch):
    src = client.kit.save_new_doc(book())
    calls = fake_llm(monkeypatch, client, [{"scene": "library", "intensity": 0.2}])
    r = client.post(f"/api/soundscape/{src['id']}/moods", json={"chapters": 2})
    job = wait_job(client, r.json()["job"])
    assert job["status"] == "done"
    assert len(calls) == 2
    sc = client.kit.doc(src["id"])[0]["extra"]["soundscape"]
    assert len(sc["scenes"]) == 2 and sc["chapters"] == 2 and sc["of"] == 3


def test_rerun_replaces_the_previous_scenes(client, monkeypatch):
    src = client.kit.save_new_doc(book())
    fake_llm(monkeypatch, client, [{"scene": "library", "intensity": 0.2}])
    wait_job(client, client.post(f"/api/soundscape/{src['id']}/moods", json={}).json()["job"])
    fake_llm(monkeypatch, client, [{"scene": "night", "intensity": 0.8}])
    wait_job(client, client.post(f"/api/soundscape/{src['id']}/moods", json={}).json()["job"])
    sc = client.kit.doc(src["id"])[0]["extra"]["soundscape"]
    assert {m["scene"] for m in sc["scenes"]} == {"night"}


# ---------------------------------------------------------------- reading and clearing


def test_moods_are_empty_before_the_job_and_clear_after(client):
    src = client.kit.save_new_doc(book())
    d = client.get(f"/api/soundscape/{src['id']}/moods").json()
    assert d["scenes"] == [] and d["doc"] == src["id"]
    assert client.delete(f"/api/soundscape/{src['id']}/moods").json()["ok"] is True


def test_unknown_document_is_404(client):
    assert client.get("/api/soundscape/nope/moods").status_code == 404
    assert client.post("/api/soundscape/nope/moods", json={}).status_code == 404


def test_scene_catalog_route(client):
    d = client.get("/api/soundscape/scenes").json()
    assert len(d["scenes"]) == 10
    assert json.dumps(d["scenes"]).count('"id"') == 10
