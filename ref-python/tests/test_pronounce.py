"""Spec-first tests for Pronunciations: what counts as a tricky word, the preview clip,
per-book storage, and the lexicon merge that must never drop a word that was there."""
from __future__ import annotations

import importlib

import pytest
from fastapi.testclient import TestClient
from hypothesis import given
from hypothesis import settings as hsettings
from hypothesis import strategies as st

from lorelei.features.pronounce import clean_word, find_candidates, merge_lexicon, sentence_at

SAMPLE = ("Mr. Bennet replied that Netherfield was taken. NASA sent a probe to the café. "
          "The instrument weighed 3.5 kg. Filby laughed, and Filby left. They met Anna at 10:30.")


@pytest.fixture()
def client(tmp_path, monkeypatch):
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
    import lorelei.features.pronounce as pronounce
    importlib.reload(pronounce)
    import lorelei.server as server
    importlib.reload(server)

    calls = {"n": 0, "texts": []}

    async def fake_synth(text, voice, **kw):
        calls["n"] += 1
        calls["texts"].append(text)
        words, t = [], 0.0
        for w in text.split():
            tok = "".join(ch for ch in w if ch.isalnum())
            if tok:
                words.append({"text": tok, "start": t, "end": t + 0.2})
                t += 0.25
        return fish.Synth(audio=b"ID3" + b"\x00" * 64, words=words, model="s2.1-pro-free", duration=t)

    monkeypatch.setattr(fish, "synthesize", fake_synth)
    with TestClient(server.app) as c:
        c.calls = calls
        yield c


def _doc(c, text="Filby came back.", title="P"):
    r = c.post("/api/import", data={"text": text, "title": title})
    assert r.status_code == 200, r.text
    return r.json()["id"]


# ---------------------------------------------------------------- what counts as tricky

def test_candidates_find_the_words_a_voice_gets_wrong():
    items = find_candidates(SAMPLE)
    words = {i["word"] for i in items}
    assert {"Bennet", "Netherfield", "NASA", "café", "Filby", "Anna", "Mr"} <= words
    assert "replied" not in words          # plain lowercase word
    assert "probe" not in words
    assert "The" not in words and "They" not in words   # sentence starts are not names
    kinds = {i["word"]: i["kind"] for i in items}
    assert kinds["NASA"] == "acronym"
    assert kinds["café"] == "diacritic"
    assert kinds["Bennet"] == "name"
    assert kinds["3.5"] == "number"
    # "Mr." does not end a sentence, so the sample for Bennet is the whole sentence
    bennet = next(i for i in items if i["word"] == "Bennet")
    assert bennet["sample"].startswith("Mr. Bennet replied"), bennet["sample"]


def test_candidates_rank_by_how_often_the_word_appears():
    text = "Weena ran. Then Weena stopped, and Weena looked back at the Morlocks."
    items = find_candidates(text)
    words = [i["word"] for i in items]
    assert words.index("Weena") < words.index("Morlocks")
    weena = next(i for i in items if i["word"] == "Weena")
    assert weena["count"] == 2          # the sentence-opening one is not counted
    assert "Weena" in weena["sample"]


def test_clean_word_strips_only_the_edges():
    assert clean_word("\u201cFilby,\u201d") == "Filby"
    assert clean_word("café.") == "café"
    assert clean_word("10:30") == "10:30"
    assert clean_word("--") == ""


def test_sentence_at_keeps_a_title_inside_the_sentence():
    text = "Mr. Bennet replied. Then he left."
    off = text.index("Bennet")
    assert sentence_at(text, off).startswith("Mr. Bennet replied.")


# ---------------------------------------------------------------- the endpoint

def test_candidates_endpoint_caches_until_the_text_changes(client):
    doc = _doc(client, SAMPLE, "Names")
    a = client.get(f"/api/pronounce/{doc}/candidates").json()
    b = client.get(f"/api/pronounce/{doc}/candidates").json()
    assert a["cached"] is False and b["cached"] is True
    assert [i["word"] for i in a["items"]] == [i["word"] for i in b["items"]]
    assert "Netherfield" in {i["word"] for i in a["items"]}


def test_preview_speaks_the_sentence_with_the_replacement_and_caches_it(client):
    doc = _doc(client, "Said Filby, an argumentative person.")
    body = {"doc": doc, "text": "Said Filby, an argumentative person.", "word": "Filby", "say": "Fill-bee"}
    r = client.post("/api/pronounce/preview", json=body)
    assert r.status_code == 200, r.text
    d = r.json()
    assert d["changed"] is True
    assert "Fill-bee" in d["spoken"] and "Filby" not in d["spoken"]
    assert d["url"].startswith("/api/pronounce/clip/")
    audio = client.get(d["url"])
    assert audio.status_code == 200
    assert audio.headers["content-type"] == "audio/mpeg"
    assert audio.content.startswith(b"ID3")
    assert client.calls["n"] == 1
    again = client.post("/api/pronounce/preview", json=body).json()
    assert again["url"] == d["url"]
    assert client.calls["n"] == 1          # second preview came from the cache


def test_preview_without_a_match_says_the_sentence_unchanged(client):
    doc = _doc(client)
    d = client.post("/api/pronounce/preview",
                    json={"doc": doc, "text": "Nothing here.", "word": "Filby", "say": "Fill-bee"}).json()
    assert d["changed"] is False and d["spoken"] == "Nothing here."


def test_book_only_entry_is_stored_with_the_document(client):
    doc = _doc(client)
    r = client.put(f"/api/pronounce/{doc}/book", json={"word": "Filby", "say": "Fill-bee"})
    assert r.status_code == 200, r.text
    assert r.json()["book"] == {"Filby": "Fill-bee"}
    lex = client.get(f"/api/pronounce/{doc}/lexicon").json()
    assert lex["book"] == {"Filby": "Fill-bee"}
    assert lex["global"] == {}             # book-only never touches the shared lexicon
    gone = client.delete(f"/api/pronounce/{doc}/book/Filby").json()
    assert gone["book"] == {}


def test_everywhere_merges_into_the_shared_lexicon_without_losing_entries(client):
    assert client.put("/api/lexicon", json={"Filby": "Fill-bee", "NASA": "Nasa"}).status_code == 200
    d = client.put("/api/pronounce/global", json={"word": "Filby", "say": "Fil-bee"}).json()
    assert d["lexicon"] == {"Filby": "Fil-bee", "NASA": "Nasa"}
    d = client.put("/api/pronounce/global", json={"word": "Weena", "say": "Wee-na"}).json()
    assert d["lexicon"] == {"Filby": "Fil-bee", "NASA": "Nasa", "Weena": "Wee-na"}
    assert client.get("/api/settings").json()["lexicon"]["NASA"] == "Nasa"


def test_everywhere_rejects_an_empty_respelling(client):
    assert client.put("/api/pronounce/global", json={"word": "Filby", "say": "  "}).status_code == 400
    assert client.put("/api/pronounce/global", json={"word": "", "say": "x"}).status_code == 400


def test_unknown_document_is_a_404(client):
    assert client.get("/api/pronounce/nope/candidates").status_code == 404
    assert client.post("/api/pronounce/preview",
                       json={"doc": "nope", "word": "x", "say": "y"}).status_code == 404


# ---------------------------------------------------------------- merge property

TEXT = st.text(min_size=1, max_size=12).filter(lambda s: s.strip() != "")


@hsettings(max_examples=150, deadline=None)
@given(st.dictionaries(TEXT, TEXT, max_size=8), st.dictionaries(TEXT, TEXT, max_size=8))
def test_property_merge_never_drops_an_existing_entry(base, updates):
    base_s = {k.strip(): v.strip() for k, v in base.items()}
    up_s = {k.strip(): v.strip() for k, v in updates.items()}
    out = merge_lexicon(base, updates)
    for k, v in base_s.items():
        assert out[k] == up_s.get(k, v)     # kept, or overwritten by the new respelling
    for k, v in up_s.items():
        assert out[k] == v
    assert set(out) == set(base_s) | set(up_s)
