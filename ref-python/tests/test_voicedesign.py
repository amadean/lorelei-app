"""Spec-first tests for Voicedesign: hint cleaning, the scoring property, de-duplication,
the query plans, the re-rank guard and the two routes (Fish and the LLM mocked at the edge)."""
from __future__ import annotations

import importlib
import json

import pytest
from fastapi.testclient import TestClient
from hypothesis import given
from hypothesis import settings as hsettings
from hypothesis import strategies as st

DEEP = "a" * 32
YOUNG = "b" * 32
JA = "c" * 32
BRIT = "d" * 32
KAI = "e" * 32
MINE = "f" * 32


def item(_id, title, tags, langs, uses=1000, description="", sample=True):
    return {"_id": _id, "title": title, "tags": tags, "languages": langs, "task_count": uses,
            "description": description, "cover_image": None, "created_at": "2026-01-01T00:00:00Z",
            "samples": ([{"audio": f"https://cdn.example/{_id}.mp3"}] if sample else []),
            "author": {"nickname": "Tester"}}


ITEMS = [
    item(DEEP, "Orson", ["male", "old", "narration", "deep", "calm", "serious"], ["en"], 900000,
         "A low, unhurried documentary narrator."),
    item(YOUNG, "Mia", ["female", "young", "cheerful", "storytelling"], ["en"], 120000,
         "Bright and friendly.", sample=False),
    item(JA, "ミナ", ["female", "young", "energetic", "anime"], ["ja"], 50000, "元気な女の子"),
    item(BRIT, "Alistair", ["male", "old", "british", "narration", "authoritative"], ["en"], 300000,
         "Measured, wry, unmistakably British."),
    item(KAI, "Kai", ["male", "young", "energetic", "conversational"], ["en"], 8000, "Fast and light."),
]

HINTS = {"gender": "male", "age": "old", "language": "en", "tags": ["narration", "deep", "calm"],
         "styles": ["serious"], "avoid": [], "search_terms": ["documentary"]}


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
    import lorelei.features.voicedesign as vd
    importlib.reload(vd)
    import lorelei.server as server
    importlib.reload(server)

    calls = {"search": [], "llm": [], "voice": [], "synth": []}

    async def fake_search(params):
        calls["search"].append(list(params))
        p = dict(params)
        if p.get("tag") == "narration" or p.get("language") == "en":
            return ITEMS
        if p.get("tag") == "deep":
            return [ITEMS[0], ITEMS[1]]          # duplicates on purpose
        if p.get("title") == "documentary":
            return [ITEMS[0]]
        if p.get("author_id"):
            return [ITEMS[3], ITEMS[0]]
        return []

    async def fake_llm(messages, **kw):
        prompt = messages if isinstance(messages, str) else messages[-1]["content"]
        calls["llm"].append(prompt)
        if "search hints" in prompt:
            return {"gender": "male", "age": "old", "language": "en",
                    "tags": ["narration", "deep", "calm", "MALE"], "styles": ["serious"],
                    "avoid": [], "search_terms": ["documentary"]}
        cands = prompt.split("Candidates:\n", 1)[-1].splitlines()
        picks = [{"i": 1, "why": "low steady voice", "score": 92},
                 {"i": 2, "why": "calm and measured", "score": 80}]
        return {"picks": picks[:max(1, min(2, len(cands)))], "seen": len(cands)}

    async def fake_voice(vid):
        calls["voice"].append(vid)
        table = {DEEP: ITEMS[0], KAI: ITEMS[4], BRIT: ITEMS[3]}
        m = table[vid]
        return {"id": vid, "title": m["title"], "tags": m["tags"], "lang": m["languages"], "cover": None}

    async def fake_synth(text, voice, **kw):
        calls["synth"].append((text, voice))
        return fish.Synth(audio=b"ID3" + b"\x00" * 64, words=[], model="s2.1-pro-free", duration=2.0)

    monkeypatch.setattr(vd, "fish_search", fake_search)
    monkeypatch.setattr(vd.kit, "llm_json", fake_llm)
    monkeypatch.setattr(vd.kit.fish, "voice", fake_voice)
    monkeypatch.setattr(vd.kit.fish, "synthesize", fake_synth)

    with TestClient(server.app) as c:
        c.calls = calls
        c.vd = vd
        yield c


# ---------------------------------------------------------------- hints


def test_clean_hints_keeps_only_known_short_words(env):
    h = env.vd.clean_hints({"gender": "Male", "age": "Older", "language": "EN",
                            "tags": ["Deep", "calm", "a whole sentence about him", "<script>", "calm"],
                            "styles": ["serious"], "avoid": ["bright"], "search_terms": ["Documentary"]})
    assert h["gender"] == "male"
    assert h["age"] == ""                     # "older" is not a library age
    assert h["language"] == "en"
    assert h["tags"] == ["deep", "calm"]      # deduped, junk and long phrases dropped
    assert h["search_terms"] == ["documentary"]


def test_clean_hints_never_wants_what_it_avoids(env):
    h = env.vd.clean_hints({"tags": ["whisper", "deep"], "styles": ["whisper"], "avoid": ["whisper"]})
    assert "whisper" not in h["tags"] and "whisper" not in h["styles"]
    assert h["avoid"] == ["whisper"]


def test_clean_hints_survives_junk(env):
    for junk in (None, 3, "male", {"gender": ["male"], "tags": "deep"}):
        h = env.vd.clean_hints(junk)
        assert h["gender"] == "" and h["tags"] == []


def test_normalize_is_the_cache_key_form(env):
    assert env.vd.normalize("  A Deep, Calm MALE narrator.  ") == "a deep, calm male narrator"
    assert env.vd.cache_key("Deep calm male", "") == env.vd.cache_key(" deep   calm male ", "")


# ---------------------------------------------------------------- scoring


@given(tags=st.lists(st.sampled_from(["male", "old", "deep", "calm", "narration", "british"]),
                     max_size=5, unique=True),
       wanted=st.sampled_from(["male", "old", "deep", "calm", "narration", "british"]),
       uses=st.integers(min_value=0, max_value=2_000_000))
@hsettings(max_examples=80, deadline=None)
def test_adding_a_matching_tag_never_lowers_the_score(tags, wanted, uses):
    """The property the ranking depends on: one more wanted tag is never a demotion."""
    from lorelei.features.voicedesign import score
    hints = {"gender": "", "age": "", "language": "", "tags": [wanted], "styles": [], "avoid": [],
             "search_terms": []}
    before = score(item("x" * 32, "V", tags, ["en"], uses), hints)
    after = score(item("x" * 32, "V", tags + [wanted], ["en"], uses), hints)
    assert after >= before


def test_scoring_prefers_the_fitting_voice(env):
    s = env.vd.score
    assert s(ITEMS[0], HINTS) > s(ITEMS[1], HINTS)      # the deep old male narrator wins
    assert s(ITEMS[3], HINTS) > s(ITEMS[4], HINTS)      # British authority beats a young chatty voice


def test_scoring_penalizes_avoided_words(env):
    hints = dict(HINTS, avoid=["british"])
    assert env.vd.score(ITEMS[3], hints) < env.vd.score(ITEMS[3], HINTS)


def test_scoring_prefers_the_asked_gender_and_age(env):
    """A voice that contradicts a stated gender or age is demoted, even with matching tags."""
    hints = {"gender": "female", "age": "young", "language": "en", "tags": ["storytelling"],
             "styles": [], "avoid": [], "search_terms": []}
    she = item("x" * 32, "F", ["female", "young", "storytelling"], ["en"])
    he = item("x" * 32, "M", ["male", "old", "storytelling"], ["en"])
    assert env.vd.score(she, hints) > env.vd.score(he, hints)


def test_scoring_is_monotone_in_popularity(env):
    a = env.vd.score(item("x" * 32, "V", ["male"], ["en"], 10), HINTS)
    b = env.vd.score(item("x" * 32, "V", ["male"], ["en"], 10_000_000), HINTS)
    assert b > a


def test_shortlist_is_ordered_and_capped(env):
    ranked = env.vd.shortlist(ITEMS, HINTS, n=3)
    assert len(ranked) == 3
    assert ranked[0]["_id"] == DEEP
    assert [env.vd.score(m, HINTS) for m in ranked] == sorted(
        [env.vd.score(m, HINTS) for m in ranked], reverse=True)


def test_settle_puts_the_asked_gender_above_a_waffling_pick(env):
    """The re-rank may order voices, but a voice of the other gender never leads."""
    ranked = [ITEMS[1], ITEMS[0]]      # a female voice first, then the deep male one
    out = env.vd.settle(ranked, HINTS)
    assert out[0]["_id"] == DEEP
    assert env.vd.tier(ITEMS[1], HINTS)[1] == 2


def test_settle_puts_the_named_accent_first(env):
    hints = dict(HINTS, gender="", tags=["british"])
    bare = item("x" * 32, "Plain", ["male", "narration"], ["en"], 500000)
    accent = item("y" * 32, "British narrator", ["male", "narration"], ["en"], 1000)
    assert env.vd.settle([bare, accent], hints)[0]["_id"] == "y" * 32
    assert env.vd.tier(bare, hints)[2] == 1 and env.vd.tier(accent, hints)[2] == 0


def test_settle_rejects_the_wrong_language(env):
    hints = dict(HINTS, language="ja")
    assert env.vd.tier(ITEMS[2], hints)[0] == 0
    assert env.vd.tier(ITEMS[0], hints)[0] == 2


def test_ensure_hard_lifts_a_named_accent(env):
    """Nobody in the answer sounds British, yet one candidate does: that one leads."""
    hints = dict(HINTS, gender="", tags=["british"])
    plain = item("x" * 32, "Plain", ["male", "narration"], ["en"], 500000)
    accent = item("y" * 32, "British narrator", ["male", "narration"], ["en"], 1000)
    out = env.vd.ensure_hard([plain], [plain, accent], hints)
    assert out[0]["_id"] == "y" * 32 and len(out) == 2


def test_ensure_hard_leaves_a_satisfied_answer_alone(env):
    plain = item("x" * 32, "Plain", ["male", "narration"], ["en"], 500000)
    accent = item("y" * 32, "British narrator", ["male", "narration"], ["en"], 1000)
    out = env.vd.ensure_hard([accent, plain], [plain, accent], dict(HINTS, gender="", tags=["british"]))
    assert [m["_id"] for m in out] == ["y" * 32, "x" * 32]


def test_tier_flags_a_neutral_voice_when_a_gender_is_asked(env):
    m = item("9" * 32, "POLO", ["neutral", "young", "bright"], ["en"])
    assert env.vd.tier(m, {"gender": "female", "language": "en", "tags": []})[1] == 2
    assert env.vd.tier(m, {"gender": "", "language": "en", "tags": []})[1] == 0


# ---------------------------------------------------------------- plans and merging


def test_query_plans_cover_tags_language_titles_and_official(env):
    plans = env.vd.query_plans(HINTS)
    tags = [v for p in plans for k, v in p if k == "tag"]
    assert "narration" in tags and "deep" in tags and "calm" in tags and "serious" in tags
    assert any(k == "language" and v == "en" for p in plans for k, v in p)
    assert any(k == "title" and v == "documentary" for p in plans for k, v in p)
    official = [p for p in plans if any(k == "author_id" for k, _ in p)]
    assert len(official) == 2                                   # two pages of Fish Official
    assert {dict(p).get("page_number") for p in official} == {"1", "2"}
    assert len(plans) <= 16


def test_query_plans_never_forward_unknown_hints(env):
    plans = env.vd.query_plans({"tags": ["__proto__"], "styles": [], "language": "", "search_terms": []})
    flat = [(k, v) for p in plans for k, v in p]
    assert "__proto__" not in [v for _, v in flat]
    assert {k for k, _ in flat} <= {"page_size", "page_number", "sort_by", "tag", "title", "author_id"}


async def test_gather_merges_by_voice_id(env):
    found = await env.vd.gather([[("tag", "deep")], [("tag", "narration")], [("tag", "boom")]])
    ids = [m["_id"] for m in found]
    assert sorted(ids) == sorted({m["_id"] for m in ITEMS})
    assert len(ids) == len(set(ids))                    # no voice twice, even from two queries


async def test_gather_ignores_a_query_that_raises(env, monkeypatch):
    async def boom(params):
        raise RuntimeError("network gone")
    monkeypatch.setattr(env.vd, "fish_search", boom)
    assert await env.vd.gather([[("tag", "deep")]]) == []


# ---------------------------------------------------------------- re-rank guard


def test_clean_picks_drops_bad_indices_and_duplicates(env):
    picks = env.vd.clean_picks({"picks": [
        {"i": 2, "why": "calm", "score": 70}, {"i": 2, "why": "again", "score": 99},
        {"i": 99, "why": "ghost", "score": 100}, {"i": "x", "why": "junk", "score": 10},
        {"i": 1, "why": "deep and steady", "score": 95}]}, 3)
    assert [p["i"] for p in picks] == [1, 2]
    assert picks[0]["why"] == "deep and steady"


async def test_rerank_falls_back_to_the_heuristic_order(env, monkeypatch):
    async def dead(messages, **kw):
        raise env.vd.kit.LLMError("no model")
    monkeypatch.setattr(env.vd.kit, "llm_json", dead)
    out = await env.vd.rerank("deep calm male narrator", env.vd.shortlist(ITEMS, HINTS))
    assert out and out[0]["_id"] == DEEP and out[0]["why"] == ""


# ---------------------------------------------------------------- routes


def test_match_returns_six_shaped_voices_with_reasons(env):
    d = env.post("/api/voicedesign/match", json={"prompt": "deep calm male documentary narrator"}).json()
    assert d["cached"] is False
    assert d["hints"]["gender"] == "male" and d["hints"]["language"] == "en"
    assert 1 <= len(d["items"]) <= 6
    first = d["items"][0]
    assert first["id"] == DEEP and first["why"] == "low steady voice"
    assert first["lang"] == ["en"] and first["sample"].endswith(".mp3")
    assert {"id", "title", "why", "match", "fit", "uses"} <= set(first)
    assert d["seen"] == len(ITEMS)


def test_match_caches_per_normalized_prompt(env):
    a = env.post("/api/voicedesign/match", json={"prompt": "Deep calm male narrator"}).json()
    b = env.post("/api/voicedesign/match", json={"prompt": "  deep   calm male NARRATOR "}).json()
    assert b["cached"] is True and b["items"][0]["id"] == a["items"][0]["id"]
    assert len([x for x in env.calls["llm"] if "search hints" in x]) == 1


def test_match_honours_an_explicit_language(env):
    d = env.post("/api/voicedesign/match", json={"prompt": "energetic young girl", "language": "ja"}).json()
    assert d["hints"]["language"] == "ja"
    assert any(k == "language" and v == "ja" for p in env.calls["search"] for k, v in p)


def test_match_rejects_a_too_short_prompt(env):
    assert env.post("/api/voicedesign/match", json={"prompt": "hi"}).status_code == 422


def test_refine_boosts_liked_tags_and_penalizes_disliked(env):
    env.post("/api/voicedesign/match", json={"prompt": "deep calm male documentary narrator"})
    d = env.post("/api/voicedesign/refine",
                 json={"prompt": "deep calm male documentary narrator", "liked": [KAI], "disliked": [BRIT]}).json()
    assert "energetic" in d["nudged"]["boost"]
    assert "british" in d["nudged"]["penalize"]
    assert "british" in d["hints"]["avoid"]
    assert "british" not in d["hints"]["tags"]
    assert d["items"]


def test_preview_synthesizes_once_and_serves_mp3(env):
    a = env.post("/api/voicedesign/preview", json={"voice": DEEP}).json()
    b = env.post("/api/voicedesign/preview", json={"voice": DEEP}).json()
    assert a["url"] == b["url"] and len(env.calls["synth"]) == 1
    r = env.get(a["url"])
    assert r.status_code == 200 and r.headers["content-type"] == "audio/mpeg"
    assert env.post("/api/voicedesign/preview", json={"voice": "../../etc"}).status_code == 400


def test_match_drops_a_neutral_voice_when_a_gender_is_asked(env, monkeypatch):
    """The model may like a neutral voice; the answer still starts with the asked gender."""
    neutral = item("7" * 32, "POLO", ["neutral", "young", "bright", "energetic"], ["en"], 150000)

    async def search(params):
        return [neutral, ITEMS[1], ITEMS[0]]

    async def llm(messages, **kw):
        prompt = messages if isinstance(messages, str) else messages[-1]["content"]
        if "search hints" in prompt:
            return {"gender": "female", "age": "young", "language": "en", "tags": ["bright", "young"],
                    "styles": [], "avoid": [], "search_terms": []}
        return {"picks": [{"i": 1, "why": "bright young", "score": 95},
                          {"i": 2, "why": "young female storyteller", "score": 90}]}

    monkeypatch.setattr(env.vd, "fish_search", search)
    monkeypatch.setattr(env.vd.kit, "llm_json", llm)
    d = env.post("/api/voicedesign/match", json={"prompt": "a bright young woman talking"}).json()
    ids = [i["id"] for i in d["items"]]
    assert neutral["_id"] not in ids, d["items"]
    assert ids and ids[0] == YOUNG


def test_feature_is_loaded_with_its_web_files(env):
    out = env.get("/api/features").json()
    me = [f for f in out["features"] if f["name"] == "voicedesign"]
    assert me and me[0]["ok"] is True and me[0]["web"] is True and me[0]["css"] is True
    assert {"name": "voicedesign", "css": True} in out["web"]
