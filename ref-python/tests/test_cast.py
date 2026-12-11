"""Character voices: quote spans, the body rewrite that keeps offsets exact, voice picking,
and the whole analyze/play/update round trip with the LLM and Fish mocked at the network edge."""
from __future__ import annotations

import importlib
import re
import time

import pytest
from fastapi.testclient import TestClient
from hypothesis import given, settings as hsettings, strategies as st

from lorelei.features import cast as C

QUOTES = ("\u201c", "\u201d", '"')

# ---------------------------------------------------------------- quote spans


@st.composite
def quoted_paragraph(draw):
    """Well-formed prose: plain runs and quoted runs joined by single spaces."""
    n = draw(st.integers(min_value=1, max_value=5))
    parts = []
    for _ in range(n):
        kind = draw(st.sampled_from(["plain", "curly", "straight"]))
        words = " ".join(draw(st.lists(st.from_regex(r"[A-Za-z]{1,9}", fullmatch=True), min_size=1, max_size=6)))
        parts.append(words if kind == "plain" else f"\u201c{words}\u201d" if kind == "curly" else f'"{words}"')
    return " ".join(parts)


@hsettings(max_examples=250, deadline=None)
@given(quoted_paragraph())
def test_quote_spans_are_inside_sorted_disjoint_and_cover_every_quote(text):
    spans, carry = C.quote_spans(text)
    assert carry is False
    last = 0
    for s, e in spans:
        assert 0 <= s < e <= len(text)
        assert s >= last
        last = e
    quoted = [i for i, ch in enumerate(text) if ch in QUOTES]
    inside = {i for s, e in spans for i in range(s, e)}
    assert set(quoted) <= inside, text
    for s, e in spans:
        assert text[s] in "\u201c\u2018" or text[s] == '"'
        assert text[e - 1] in "\u201d\u2019" or text[e - 1] == '"'


def test_speech_that_runs_over_paragraphs_stays_one_quote():
    text = "He went on, \u201cI have never seen such a thing, and"
    first, carry = C.quote_spans(text)
    assert carry is True and first == [(text.index("\u201c"), len(text))]
    tail = "I do not expect to again.\u201d Then he left."
    second, carry2 = C.quote_spans(tail, carry)
    assert carry2 is False
    assert second == [(0, tail.index("\u201d") + 1)]


def test_a_paragraph_that_starts_inside_a_quote_ends_it():
    text = "still speaking, and then stopped.\u201d"
    spans, carry = C.quote_spans(text, True)
    assert carry is False and spans == [(0, len(text))]


def test_straight_quotes_pair_up_and_narration_between_them_is_left_alone():
    text = 'She said, "I will go." He said, "You will not."'
    spans, _ = C.quote_spans(text)
    assert [text[s:e] for s, e in spans] == ['"I will go."', '"You will not."']


def test_an_apostrophe_is_not_a_quote():
    spans, carry = C.quote_spans("Elizabeth\u2019s nerves were a favourite subject.")
    assert spans == [] and carry is False


def test_find_dialogue_walks_paragraphs_and_skips_headings():
    paras = [{"kind": "h", "text": "Chapter I.", "skip": False},
             {"kind": "p", "text": "Nothing here.", "skip": False},
             {"kind": "p", "text": "\u201cOne,\u201d he said.", "skip": False},
             {"kind": "p", "text": "Skipped \u201cquote\u201d here.", "skip": True}]
    lines = C.find_dialogue(paras, 0, len(paras))
    assert [(d["p"], d["o"]) for d in lines] == [(2, 0)]
    assert lines[0]["text"] == "\u201cOne,\u201d"

# ---------------------------------------------------------------- the rewrite


@hsettings(max_examples=200, deadline=None)
@given(quoted_paragraph(), st.integers(min_value=40, max_value=200))
def test_segments_tile_the_paragraph_exactly(text, limit):
    spans, _ = C.quote_spans(text)
    pieces = C.plan_segments(text, spans, limit)
    assert pieces[0][0] == 0
    assert pieces[-1][0] + pieces[-1][1] == len(text)
    for (o, n, _k), (o2, _n2, _k2) in zip(pieces, pieces[1:]):
        assert o + n == o2                      # no gap, no overlap
    assert "".join(text[o:o + n] for o, n, _k in pieces) == text
    assert all(n > 0 for _o, n, _k in pieces)


def test_rewrite_puts_each_quote_in_its_own_segment_with_a_role():
    body = {"chapters": [{"title": "One", "para": 0, "seg": 0}, {"title": "Two", "para": 2, "seg": 2}],
            "paras": [{"kind": "p", "text": "\u201cGo,\u201d she said, \u201cnow.\u201d", "skip": False},
                      {"kind": "p", "text": "He went.", "skip": False},
                      {"kind": "p", "text": "Later, \u201cagain,\u201d she said.", "skip": False}],
            "segments": [{"i": 0, "para": 0, "o": 0, "n": 22, "text": "", "kind": "p", "role": None, "cue": ""},
                         {"i": 1, "para": 1, "o": 0, "n": 8, "text": "", "kind": "p", "role": None, "cue": ""},
                         {"i": 2, "para": 2, "o": 0, "n": 25, "text": "", "kind": "p", "role": None, "cue": ""}]}
    text = body["paras"][0]["text"]
    spans, _ = C.quote_spans(text)
    out = C.rewrite(body, 0, 1, {0: spans}, {(0, 0): 1, (0, 1): 2})
    segs = [s for s in out["segments"] if s["para"] == 0]
    assert "".join(s["text"] for s in segs) == text
    assert [s["role"] for s in segs] == [1, None, 2]
    assert all(s["text"] == text[s["o"]:s["o"] + s["n"]] for s in segs)
    # the paragraph outside the range keeps its old segmentation
    assert [s["para"] for s in out["segments"] if s["para"] == 2] == [2]
    # chapter jumps were renumbered after the new segments were inserted
    assert out["chapters"][1]["seg"] == next(i for i, s in enumerate(out["segments"]) if s["para"] >= 2)


def test_a_long_quoted_speech_is_split_without_losing_the_role():
    text = "\u201c" + " ".join(["word"] * 200) + "\u201d"
    pieces = C.plan_segments(text, [(0, len(text))], 200)
    assert len(pieces) > 1
    assert {k for _o, _n, k in pieces} == {0}
    assert "".join(text[o:o + n] for o, n, _k in pieces) == text

# ---------------------------------------------------------------- names and voices


def test_explicit_tags_name_the_speaker():
    text = "\u201cI shall go,\u201d said Elizabeth, and left."
    o = 0
    n = text.index("\u201d") + 1
    assert C.tag_name(text, o, n) == "Elizabeth"
    text2 = "\u201cNo,\u201d said Mrs. Bennet, \u201cnever.\u201d"
    assert C.tag_name(text2, 0, text2.index("\u201d") + 1) == "Mrs. Bennet"
    assert C.tag_name("\u201cNever,\u201d said his lady.", 0, 8) == ""
    assert C.tag_name("Mr. Bennet replied at once.", 0, 0) == ""


def test_short_names_fold_into_the_full_one():
    canon = C.canonical_map({"Elizabeth": 9, "Elizabeth Bennet": 4, "Mr. Bennet": 3, "Mrs. Bennet": 5})
    assert canon["Elizabeth"] == "Elizabeth Bennet"
    assert canon["Mr. Bennet"] == "Mr. Bennet"
    assert canon["Mrs. Bennet"] == "Mrs. Bennet"


POOL = [
    {"id": "a" * 32, "title": "Sarah", "lang": ["en"], "tags": ["female", "young", "narration"], "uses": 9000},
    {"id": "b" * 32, "title": "Adrian", "lang": ["en"], "tags": ["male", "middle-aged", "narration"], "uses": 8000},
    {"id": "c" * 32, "title": "Selene", "lang": ["en"], "tags": ["female", "middle-aged", "narration"], "uses": 7000},
    {"id": "d" * 32, "title": "Jordan", "lang": ["en"], "tags": ["male", "old", "narration"], "uses": 6000},
    {"id": "e" * 32, "title": "Chloe", "lang": ["en"], "tags": ["female", "young", "conversational"], "uses": 5000},
    {"id": "f" * 32, "title": "Satoru", "lang": ["ja"], "tags": ["male", "young", "narration"], "uses": 4000},
]


def test_every_character_gets_a_distinct_voice_that_is_not_the_narrator():
    chars = [{"name": "Mrs. Bennet", "gender": "female", "age": "middle-aged"},
             {"name": "Mr. Bennet", "gender": "male", "age": "middle-aged"},
             {"name": "Lydia", "gender": "female", "age": "young"}]
    voices = C.pick_voices(chars, POOL, narrator="a" * 32)
    assert len(set(voices)) == 3
    assert "a" * 32 not in voices
    assert voices[0] == "c" * 32      # female, middle aged
    assert voices[1] == "b" * 32      # male, middle aged
    assert voices[2] == "e" * 32      # female, young (the narrator is taken)
    assert all(v != "f" * 32 for v in voices)   # never a non-English voice


def test_a_voice_already_chosen_survives_a_second_analysis():
    chars = [{"name": "Mrs. Bennet", "gender": "female", "age": "middle-aged"}]
    assert C.pick_voices(chars, POOL, narrator="a" * 32, keep={"Mrs. Bennet": "e" * 32}) == ["e" * 32]

# ---------------------------------------------------------------- the whole round trip

TEXT = """Chapter I.

It is a truth universally acknowledged, that a single man must be in want of a wife.

\u201cMy dear Mr. Bennet,\u201d said his lady, \u201chave you heard the news?\u201d

Mr. Bennet replied that he had not.

\u201cBut it is,\u201d returned she.

Chapter II.

\u201cWhat is his name?\u201d

\u201cBingley.\u201d
"""


@pytest.fixture()
def client(tmp_path, monkeypatch):
    monkeypatch.setenv("LORELEI_DATA", str(tmp_path / "data"))
    web = tmp_path / "web"
    web.mkdir()
    (web / "index.html").write_text("<!doctype html><title>shell</title>")
    monkeypatch.setenv("LORELEI_WEB", str(web))
    monkeypatch.setenv("FISH_API_KEY", "test-key")
    monkeypatch.setenv("LORELEI_FEATURES", "cast")
    monkeypatch.delenv("LORELEI_PASSWORD", raising=False)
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
    import lorelei.features.cast as castmod
    importlib.reload(castmod)
    import lorelei.server as server
    importlib.reload(server)

    said = {"voices": []}

    async def fake_synth(text, voice, **kw):
        said["voices"].append(voice)
        words, t = [], 0.0
        for w in text.split():
            words.append({"text": w, "start": t, "end": t + 0.2})
            t += 0.25
        return fish.Synth(audio=b"ID3" + b"\x00" * 64, words=words, model="s2.1-pro-free", duration=t)

    async def fake_pool():
        return [dict(v) for v in POOL]

    async def fake_llm(messages, **kw):
        prompt = messages[0]["content"] if isinstance(messages, list) else str(messages)
        blocks = re.split(r"^PARAGRAPH ", prompt, flags=re.M)[1:]
        assert blocks, "the prompt should list paragraphs"
        lines = []
        for block in blocks:
            p = int(block.split(":", 1)[0])
            for q in range(len(re.findall(r"^  line \d+:", block, re.M))):
                lines.append({"p": p, "q": q, "name": "Mrs. Bennet" if p % 2 else "Mr. Bennet"})
        return {"characters": [{"name": "Mrs. Bennet", "gender": "female", "age": "middle-aged",
                                "description": "nervous and eager"},
                               {"name": "Mr. Bennet", "gender": "male", "age": "middle-aged",
                                "description": "dry and quiet"}],
                "lines": lines}

    monkeypatch.setattr(fish, "synthesize", fake_synth)
    monkeypatch.setattr(fish, "synthesize_stream", fake_synth)
    monkeypatch.setattr(castmod, "voice_pool", fake_pool)
    monkeypatch.setattr(kit, "llm_json", fake_llm)
    with TestClient(server.app) as c:
        c.said = said
        c.kit = kit
        yield c


def _run(client, doc_id, chapters=2):
    r = client.post(f"/api/cast/{doc_id}/analyze?chapters={chapters}")
    assert r.status_code == 200, r.text
    job = r.json()["job"]
    for _ in range(200):
        st = client.get(f"/api/jobs/{job}").json()
        if st["status"] in ("done", "error"):
            assert st["status"] == "done", st
            return
        time.sleep(0.05)
    raise AssertionError("the analysis job did not finish")


def test_analyze_play_and_update(client):
    doc = client.post("/api/import", data={"text": TEXT, "title": "Test Book"}).json()
    _run(client, doc["id"])

    view = client.get(f"/api/cast/{doc['id']}").json()
    chars = view["cast"]["characters"]
    assert view["enabled"] is True
    assert sorted(c["name"] for c in chars) == ["Mr. Bennet", "Mrs. Bennet"]
    assert all(c["count"] > 0 for c in chars)
    assert view["cast"]["voices"][0] == view["narrator"]
    assert len(set(view["cast"]["voices"][1:])) == 2
    assert view["narrator"] not in view["cast"]["voices"][1:]
    assert view["lines"] >= 4

    meta, body = client.kit.doc(doc["id"])
    segs = body["segments"]
    roles = {s["role"] for s in segs}
    assert {None, 1, 2} <= roles
    by_para: dict[int, list] = {}
    for s in segs:
        by_para.setdefault(s["para"], []).append(s)
    for p, para in enumerate(body["paras"]):
        assert "".join(s["text"] for s in by_para[p]) == para["text"]

    first = next(s for s in segs if s["role"] == 1)
    e = client.get(f"/api/docs/{doc['id']}/seg/{first['i']}?prefetch=0").json()
    assert e["status"] == "ready"
    assert client.said["voices"][-1] == view["cast"]["voices"][1]

    client.put(f"/api/cast/{doc['id']}", json={"enabled": False})
    assert client.get(f"/api/cast/{doc['id']}").json()["enabled"] is False
    client.get(f"/api/docs/{doc['id']}/seg/{first['i']}?prefetch=0")
    assert client.said["voices"][-1] == view["narrator"]

    r = client.post(f"/api/cast/{doc['id']}/toggle").json()
    assert r["enabled"] is True

    new_voice = "9" * 32
    r = client.put(f"/api/cast/{doc['id']}", json={"character": 1, "voice": new_voice}).json()
    assert r["cast"]["characters"][1]["voice"] == new_voice
    assert r["cast"]["voices"][2] == new_voice

    line = chars[0]["lines"][0]
    r = client.put(f"/api/cast/{doc['id']}", json={"line": line, "to": 1}).json()
    moved = next(s for s in client.kit.doc(doc["id"])[1]["segments"]
                 if s["para"] == line["p"] and s["o"] == line["o"])
    assert moved["role"] == 2
    assert r["cast"]["characters"][1]["count"] == chars[1]["count"] + 1


def test_analyze_says_so_when_there_is_no_speech(client):
    doc = client.post("/api/import", data={"text": "Chapter I.\n\nNo one speaks here at all.", "title": "Quiet"}).json()
    r = client.post(f"/api/cast/{doc['id']}/analyze")
    job = r.json()["job"]
    st = {}
    for _ in range(200):
        st = client.get(f"/api/jobs/{job}").json()
        if st["status"] in ("done", "error"):
            break
        time.sleep(0.05)
    assert st["status"] == "error" and "quoted speech" in st["detail"]


def test_preview_and_bad_input(client):
    doc = client.post("/api/import", data={"text": TEXT, "title": "Test Book"}).json()
    _run(client, doc["id"])
    p = client.get(f"/api/cast/{doc['id']}/preview/0").json()
    assert p["url"].startswith("/audio/") and p["voice"] == client.get(f"/api/cast/{doc['id']}").json()["cast"]["voices"][1]
    assert client.get("/api/cast/nope").status_code == 404
    assert client.get(f"/api/cast/{doc['id']}/preview/9").status_code == 404
    assert client.put(f"/api/cast/{doc['id']}", json={"character": 0, "voice": "bad"}).status_code == 400
    quiet = client.post("/api/import", data={"text": "Chapter I.\n\nQuiet.", "title": "Q"}).json()
    assert client.put(f"/api/cast/{quiet['id']}", json={"enabled": True}).status_code == 409
