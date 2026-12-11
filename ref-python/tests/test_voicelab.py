"""Spec-first tests for Voicelab: filter mapping and matching, duration and consent rules,
the clone job, preview caching and the presets key the core reads."""
from __future__ import annotations

import importlib
import time

import pytest
from fastapi.testclient import TestClient
from hypothesis import given
from hypothesis import settings as hsettings
from hypothesis import strategies as st

SARAH = "933563129e564b19a115bedd57b7406a"
MALE = "1" * 32
JA = "2" * 32
MIXED = "3" * 32
NEW = "4" * 32


def item(_id, title, tags, langs, created="2026-01-01T00:00:00Z"):
    return {"_id": _id, "title": title, "tags": tags, "languages": langs, "task_count": 10,
            "description": "", "cover_image": None, "created_at": created,
            "author": {"nickname": "Tester"}}


ITEMS = [
    item(SARAH, "Sarah", ["female", "young", "narration", "calm"], ["en"]),
    item(MALE, "Old Man", ["male", "old", "narration"], ["en"]),
    item(JA, "元気な女性", ["female", "young", "conversational"], ["ja"]),
    item(MIXED, "Near miss", ["female", "middle-aged", "social-media"], ["en"]),
]

MINE = item("5" * 32, "My clone", [], ["en"])


@pytest.fixture()
def env(tmp_path, monkeypatch):
    monkeypatch.setenv("LORELEI_DATA", str(tmp_path / "data"))
    web = tmp_path / "web"
    web.mkdir()
    (web / "index.html").write_text("<!doctype html><title>shell</title>")
    monkeypatch.setenv("LORELEI_WEB", str(web))
    monkeypatch.setenv("FISH_API_KEY", "test-key")
    monkeypatch.delenv("LORELEI_PASSWORD", raising=False)
    monkeypatch.delenv("LORELEI_FEATURES", raising=False)
    import lorelei.config as config
    importlib.reload(config)
    import lorelei.store as store
    importlib.reload(store)
    import lorelei.fish as fish
    importlib.reload(fish)
    import lorelei.engine as engine
    importlib.reload(engine)
    import lorelei.kit as kit
    importlib.reload(kit)
    import lorelei.features.voicelab as vl
    importlib.reload(vl)
    import lorelei.server as server
    importlib.reload(server)

    calls = {"synth": [], "clone": [], "get": [], "delete": []}

    async def fake_get(path, params=None):
        calls["get"].append((path, list(params or [])))
        if path == "/model/languages":
            return ["en", "ja"]
        p = dict(params or [])
        if p.get("self") == "true":
            return {"total": 2, "items": [MINE], "has_more": False}
        return {"total": 90, "items": ITEMS, "has_more": True}

    async def fake_synth(text, voice, **kw):
        calls["synth"].append((text, voice))
        return fish.Synth(audio=b"ID3" + b"\x00" * 64, words=[], model="s2.1-pro-free", duration=2.4)

    async def fake_clone(title, files, texts=None):
        calls["clone"].append({"title": title, "files": [(n, len(b), m) for n, b, m in files], "texts": texts})
        return {"id": NEW, "title": title, "lang": ["en"], "tags": [], "cover": None, "mine": True}

    async def fake_voice(vid):
        return {"id": vid, "title": "Sarah", "lang": ["en"], "tags": ["female"], "cover": None}

    monkeypatch.setattr(vl, "fish_get", fake_get)
    monkeypatch.setattr(kit.fish, "synthesize", fake_synth)
    monkeypatch.setattr(kit.fish, "clone", fake_clone)
    monkeypatch.setattr(kit.fish, "voice", fake_voice)

    with TestClient(server.app) as c:
        c.calls = calls
        c.kit = kit
        c.vl = vl
        yield c


# ---------------------------------------------------------------- filters


def test_params_map_filters_to_fish_tags(env):
    p = dict(env.vl.params_for(lang="ja", gender="female", age="young", style="narration",
                               q="  Sarah  ", sort="new", page=2))
    assert p["language"] == "ja"
    assert p["sort_by"] == "created_at"
    assert p["page_number"] == "2"
    assert p["title"] == "Sarah"
    tags = [v for k, v in env.vl.params_for(gender="female", age="young", style="narration") if k == "tag"]
    assert tags == ["female", "young", "narration"]
    assert dict(env.vl.params_for(sort="popular"))["sort_by"] == "task_count"


def test_params_never_forward_unknown_filters(env):
    for junk in ("__proto__", "female' or 1=1", "", "MALE"):
        p = [v for k, v in env.vl.params_for(gender=junk, age=junk, style=junk) if k == "tag"]
        assert p == [], (junk, p)


@given(st.lists(st.sampled_from(["female", "male", "young", "old", "narration", "calm"]), max_size=6),
       st.sampled_from(["female", "male", "young", "old", "narration", "calm"]))
@hsettings(max_examples=60, deadline=None)
def test_matching_requires_the_exact_tag(item_tags, asked):
    """A voice passes a filter only when it really carries that tag."""
    from lorelei.features.voicelab import matches
    it = {"tags": item_tags, "languages": ["en"]}
    gender = asked if asked in ("female", "male") else ""
    age = asked if asked in ("young", "old") else ""
    style = asked if asked in ("narration", "calm") else ""
    assert matches(it, gender=gender, age=age, style=style) == (asked in item_tags)


def test_matches_rejects_near_misses():
    from lorelei.features.voicelab import matches
    assert matches(ITEMS[0], gender="female", age="young", style="narration", lang="en")
    assert not matches(ITEMS[1], gender="female")
    assert not matches(ITEMS[2], lang="en")
    assert not matches(ITEMS[3], age="young")
    assert not matches(ITEMS[0], style="conversational")


def test_browse_filters_and_flags_favorites(env):
    env.put(f"/api/voicelab/favs/{SARAH}", json={"voice": {"id": SARAH, "title": "Sarah"}})
    d = env.get("/api/voicelab/browse", params={"gender": "female", "style": "narration"}).json()
    ids = [i["id"] for i in d["items"]]
    assert ids == [SARAH], ids          # the male voice and the style near miss are gone
    assert d["items"][0]["fav"] is True
    assert d["more"] is True
    lang = env.get("/api/voicelab/browse", params={"lang": "ja"}).json()
    assert [i["id"] for i in lang["items"]] == [JA]


def test_browse_mine_lists_owned_voices(env):
    d = env.get("/api/voicelab/browse", params={"mine": 1}).json()
    assert d["mine"] is True and [i["id"] for i in d["items"]] == [MINE["_id"]]
    assert d["items"][0]["mine"] is True


def test_languages_and_facets(env):
    d = env.get("/api/voicelab/languages").json()
    assert [i["code"] for i in d["items"]] == ["en", "ja"]
    assert d["items"][0]["label"] == "English"
    assert {g["code"] for g in d["genders"]} == {"female", "male"}
    assert {"young", "middle-aged", "old"} == {a["code"] for a in d["ages"]}
    assert "narration" in {s["code"] for s in d["styles"]}


# ---------------------------------------------------------------- duration and consent


def test_duration_rules():
    from lorelei.features.voicelab import check_duration
    from fastapi import HTTPException
    assert check_duration(8.0) == 8.0
    assert check_duration(60.0) == 60.0
    for bad in (7.9, 0.0, 60.1, 300):
        with pytest.raises(HTTPException) as e:
            check_duration(bad)
        assert e.value.status_code == 422
        assert "recording" in e.value.detail.lower()


@given(st.floats(min_value=0, max_value=7.99), st.floats(min_value=60.01, max_value=400))
@hsettings(max_examples=40, deadline=None)
def test_duration_outside_the_window_always_fails(short, long):
    from lorelei.features.voicelab import check_duration
    from fastapi import HTTPException
    for s in (short, long):
        with pytest.raises(HTTPException):
            check_duration(s)


def test_clone_requires_consent(env):
    r = env.post("/api/voicelab/clone", data={"title": "Mine", "consent": "false"},
                 files={"sample": ("take.webm", b"\x00" * 8000, "audio/webm")})
    assert r.status_code == 400
    assert "permission" in r.json()["detail"].lower() or "own voice" in r.json()["detail"].lower()
    assert env.calls["clone"] == []


def test_clone_rejects_wrong_file_type(env):
    r = env.post("/api/voicelab/clone", data={"title": "Mine", "consent": "true"},
                 files={"sample": ("notes.txt", b"hello" * 2000, "text/plain")})
    assert r.status_code == 415


def test_clone_rejects_a_short_recording_before_touching_fish(env, monkeypatch):
    monkeypatch.setattr(env.vl, "convert", lambda src, dst: dst.write_bytes(b"ID3" + b"\x00" * 2048))
    monkeypatch.setattr(env.vl, "probe", lambda p: 6.4)
    r = env.post("/api/voicelab/clone", data={"title": "Mine", "consent": "true"},
                 files={"sample": ("take.webm", b"\x00" * 8000, "audio/webm")})
    assert r.status_code == 422
    assert "6.4" in r.json()["detail"]
    assert env.calls["clone"] == []
    assert env.kit.store.q("select * from jobs") == []


def test_clone_rejects_a_long_recording(env, monkeypatch):
    monkeypatch.setattr(env.vl, "convert", lambda src, dst: dst.write_bytes(b"ID3" + b"\x00" * 2048))
    monkeypatch.setattr(env.vl, "probe", lambda p: 91.0)
    r = env.post("/api/voicelab/clone", data={"title": "Mine", "consent": "true"},
                 files={"sample": ("take.wav", b"\x00" * 8000, "audio/wav")})
    assert r.status_code == 422
    assert env.calls["clone"] == []


def test_clone_refuses_when_the_free_voices_are_used(env, monkeypatch):
    async def full():
        return 20
    monkeypatch.setattr(env.vl, "self_count", full)
    r = env.post("/api/voicelab/clone", data={"title": "Mine", "consent": "true"},
                 files={"sample": ("take.webm", b"\x00" * 8000, "audio/webm")})
    assert r.status_code == 409
    assert env.calls["clone"] == []


def wait_job(client, job, timeout=20.0):
    end = time.time() + timeout
    while time.time() < end:
        row = client.kit.store.one("select * from jobs where id = ?", job)
        if row and row["status"] in ("done", "error"):
            return dict(row)
        time.sleep(0.03)
    raise AssertionError("the clone job never finished")


def test_sample_paths_never_reuse_the_upload(env):
    for ext in ("mp3", "webm", "ogg", "m4a", "wav"):
        raw, out = env.vl.sample_paths(env.vl.kit.feature_dir("voicelab"), "abc123", ext)
        assert raw != out, ext
        assert out.suffix == ".mp3" and raw.suffix == f".{ext}"


def test_convert_cleans_real_audio(env, tmp_path):
    """ffmpeg really runs: a 5 s wav becomes a mono mp3 of about the same length."""
    import shutil
    import subprocess
    if not shutil.which("ffmpeg"):
        pytest.skip("ffmpeg is not installed")
    src = tmp_path / "take.wav"
    r = subprocess.run(["ffmpeg", "-hide_banner", "-loglevel", "error", "-y",
                        "-f", "lavfi", "-i", "sine=frequency=220:duration=5", str(src)],
                       capture_output=True, text=True)
    assert r.returncode == 0, r.stderr[-300:]
    out = tmp_path / "take-clean.mp3"
    env.vl.convert(src, out)
    assert out.is_file() and out.stat().st_size > 4000
    assert 3.0 < env.vl.probe(out) < 7.0


def test_clone_passes_a_different_output_path_for_an_mp3_upload(env, monkeypatch):
    seen = {}

    def fake_convert(src, dst):
        seen["same"] = (str(src) == str(dst))
        seen["suffix"] = dst.suffix
        dst.write_bytes(b"ID3" + b"\x00" * 2048)

    monkeypatch.setattr(env.vl, "convert", fake_convert)
    monkeypatch.setattr(env.vl, "probe", lambda p: 12.0)
    r = env.post("/api/voicelab/clone", data={"title": "From an mp3", "consent": "true"},
                 files={"sample": ("take.mp3", b"\xff\xfb" + b"\x00" * 8000, "audio/mpeg")})
    assert r.status_code == 200, r.text
    assert seen == {"same": False, "suffix": ".mp3"}, seen
    wait_job(env, r.json()["job"])


def test_clone_job_creates_a_voice_with_the_transcript(env, monkeypatch):
    monkeypatch.setattr(env.vl, "convert", lambda src, dst: dst.write_bytes(b"ID3" + b"\x00" * 2048))
    monkeypatch.setattr(env.vl, "probe", lambda p: 15.2)
    r = env.post("/api/voicelab/clone",
                 data={"title": "Lorelei test voice", "consent": "true", "transcript": "Hello there, this is my voice."},
                 files={"sample": ("take.webm", b"\x00" * 8000, "audio/webm")})
    assert r.status_code == 200, r.text
    body = r.json()
    assert body["seconds"] == 15.2
    job = body["job"]
    row = wait_job(env, job)
    assert row["status"] == "done", row
    assert row["result"] == NEW
    assert len(env.calls["clone"]) == 1
    sent = env.calls["clone"][0]
    assert sent["title"] == "Lorelei test voice"
    assert sent["texts"] == ["Hello there, this is my voice."]
    assert sent["files"][0][0].endswith(".mp3") and sent["files"][0][2] == "audio/mpeg"
    state = env.get(f"/api/voicelab/clone/{job}").json()
    assert state["status"] == "done" and state["voice"]["id"] == NEW and state["voice"]["mine"] is True
    # the sample is not left behind
    assert list((env.kit.feature_dir("voicelab") / "samples").glob("*")) == []


# ---------------------------------------------------------------- preview


def test_preview_is_cached_by_voice_and_text(env):
    a = env.post("/api/voicelab/preview", json={"voice": SARAH}).json()
    b = env.post("/api/voicelab/preview", json={"voice": SARAH}).json()
    c = env.post("/api/voicelab/preview", json={"voice": MALE}).json()
    d = env.post("/api/voicelab/preview", json={"voice": SARAH, "text": "Another line entirely."}).json()
    assert a["cached"] is False and b["cached"] is True
    assert a["url"] == b["url"] and c["url"] != a["url"] and d["url"] != a["url"]
    assert len(env.calls["synth"]) == 3
    assert a["duration"] == 2.4
    clip = env.get(a["url"])
    assert clip.status_code == 200 and clip.headers["content-type"] == "audio/mpeg"
    assert clip.content.startswith(b"ID3")


def test_preview_rejects_bad_voice_and_missing_clip(env):
    assert env.post("/api/voicelab/preview", json={"voice": "nope"}).status_code == 400
    assert env.get("/api/voicelab/clip/" + "a" * 32 + ".mp3").status_code == 404
    assert env.get("/api/voicelab/clip/../../etc/passwd").status_code in (400, 404)


# ---------------------------------------------------------------- presets and favorites


def test_presets_are_stored_under_the_key_the_core_reads(env):
    r = env.put("/api/voicelab/presets", json={SARAH: {"temperature": 1.0, "top_p": 0.9}})
    assert r.status_code == 200, r.text
    got = env.get("/api/voicelab/presets").json()
    assert got["presets"][SARAH] == {"temperature": 1.0, "top_p": 0.9}
    assert got["levels"]["expressive"] == {"temperature": 1.0, "top_p": 0.9}
    row = env.kit.store.one("select v from settings where k = ?", "voicelab:presets")
    assert row is not None and SARAH in row["v"]
    # null clears one voice and leaves the rest
    env.put("/api/voicelab/presets", json={MALE: {"temperature": 0.45, "top_p": 0.55}})
    env.put("/api/voicelab/presets", json={SARAH: None})
    got = env.get("/api/voicelab/presets").json()
    assert SARAH not in got["presets"] and got["presets"][MALE]["top_p"] == 0.55


def test_presets_validate_values_and_ids(env):
    assert env.put("/api/voicelab/presets", json={SARAH: {"temperature": 3, "top_p": 0.9}}).status_code == 422
    assert env.put("/api/voicelab/presets", json={SARAH: {"temperature": 1, "top_p": 1.4}}).status_code == 422
    assert env.put("/api/voicelab/presets", json={SARAH: {"temperature": "hot"}}).status_code == 422
    assert env.put("/api/voicelab/presets", json={"not-a-voice": {"temperature": 1, "top_p": 0.5}}).status_code == 400


def test_favorites_round_trip_without_the_network(env):
    r = env.put(f"/api/voicelab/favs/{SARAH}", json={"voice": {"id": SARAH, "title": "Sarah", "lang": ["en"],
                                                              "tags": ["female"], "sample": "https://x/y.mp3"}})
    assert r.status_code == 200
    got = env.get("/api/voicelab/favs").json()
    assert [i["id"] for i in got["items"]] == [SARAH]
    assert got["items"][0]["title"] == "Sarah" and "sample" not in got["items"][0]
    assert env.get("/api/voicelab/browse").json()["items"][0]["fav"] is True
    env.delete(f"/api/voicelab/favs/{SARAH}")
    assert env.get("/api/voicelab/favs").json()["items"] == []
    assert env.put("/api/voicelab/favs/zzz", json={}).status_code == 400


def test_favorite_falls_back_to_fish_when_no_snapshot(env):
    r = env.put(f"/api/voicelab/favs/{MALE}")
    assert r.status_code == 200
    assert r.json()["items"][0]["title"] == "Sarah"     # kit.fish.voice filled the snapshot


def test_delete_mine_refuses_public_voices(env):
    r = env.delete(f"/api/voicelab/mine/{SARAH}")
    assert r.status_code == 403
    assert env.calls["delete"] == []
