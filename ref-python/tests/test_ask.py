"""Ask the book: BM25 retrieval, citation verification, grounded answers and spoiler-free summaries.

The model is mocked at the network edge (``kit.llm`` / ``kit.llm_json``); retrieval, quote checking,
caching and the HTTP contract are the real code.
"""
from __future__ import annotations

import importlib
import time

import pytest
from fastapi.testclient import TestClient
from hypothesis import given, settings as hyp_settings
from hypothesis import strategies as st

import lorelei.kit as kit
from lorelei import extract

CHAPTER_ONE = [
    ("h", "I. The Harbour"),
    ("p", "Mara Vell arrived at the harbour before dawn, carrying a brass lantern that her father had mended "
          "the winter before."),
    ("p", "The harbour master, a thin man named Ostry, counted the boats twice and wrote nothing down."),
    ("p", "By noon the tide had turned and the fishing fleet came in under a low grey sky."),
]
CHAPTER_TWO = [
    ("h", "II. The Cellar"),
    ("p", "Under the house, Mara found the ledger of salt debts that Ostry had hidden behind a loose brick."),
    ("p", "The ledger named every boat that had ever paid the harbour in silver, and the last entry was her father's."),
    ("p", "She burned the ledger at midnight and told no one."),
]


def make_doc() -> extract.Doc:
    d = extract.Doc(title="The Lantern Test", author="A. Writer", kind="txt")
    d.chapters = [
        extract.Chapter("I. The Harbour", [extract.Block(k, t) for k, t in CHAPTER_ONE]),
        extract.Chapter("II. The Cellar", [extract.Block(k, t) for k, t in CHAPTER_TWO]),
    ]
    return d


@pytest.fixture()
def client(tmp_path, monkeypatch):
    monkeypatch.setenv("LORELEI_DATA", str(tmp_path / "data"))
    web = tmp_path / "web"
    web.mkdir()
    (web / "index.html").write_text("<!doctype html><title>shell</title>")
    monkeypatch.setenv("LORELEI_WEB", str(web))
    monkeypatch.setenv("FISH_API_KEY", "test-key")
    monkeypatch.setenv("LORELEI_FEATURES", "ask")
    monkeypatch.delenv("LORELEI_PASSWORD", raising=False)
    monkeypatch.setenv("LORELEI_LLM_KEY", "test-llm")

    import lorelei.config as config
    importlib.reload(config)
    import lorelei.store as store
    importlib.reload(store)
    import lorelei.fish as fish
    importlib.reload(fish)
    import lorelei.engine as engine
    importlib.reload(engine)
    importlib.reload(kit)
    import lorelei.features.ask as ask
    importlib.reload(ask)
    import lorelei.server as server
    importlib.reload(server)

    row = None
    with TestClient(server.app) as c:
        row = kit.save_new_doc(make_doc())
        c.doc_id = row["id"]
        c.ask = ask
        yield c


def body_of(client) -> dict:
    return kit.doc(client.doc_id)[1]


def para_with(body: dict, needle: str) -> int:
    for i, p in enumerate(body["paras"]):
        if needle in p["text"]:
            return i
    raise AssertionError(f"no paragraph contains {needle!r}")


def fake_llm_json(payload):
    async def call(messages, **kw):
        call.calls.append(messages)
        return payload if not callable(payload) else payload(messages)
    call.calls = []
    return call


def wait_job(client, job: str, timeout: float = 10.0) -> dict:
    end = time.time() + timeout
    while time.time() < end:
        j = client.get(f"/api/jobs/{job}").json()
        if j["status"] in ("done", "error"):
            return j
        time.sleep(0.05)
    raise AssertionError("the job never finished")


# ---------------------------------------------------------------- retrieval

def test_bm25_puts_the_unique_phrase_first(client):
    body = body_of(client)
    index = client.ask.get_index(client.doc_id, body)
    ranked = client.ask.score(index, "who carried the brass lantern")
    assert ranked, "the question should match something"
    best = index["map"][ranked[0][0]]
    assert best == para_with(body, "brass lantern")
    assert len(ranked) == 1, "the phrase belongs to exactly one paragraph"
    assert "brass lantern" in body["paras"][best]["text"]

    spread = client.ask.score(index, "harbour")
    assert len(spread) > 1, "a common word should match several paragraphs"
    assert all(spread[i][1] >= spread[i + 1][1] for i in range(len(spread) - 1))
    assert {index["map"][i] for i, _ in spread} == {para_with(body, "I. The Harbour"),
                                                    para_with(body, "arrived at the harbour"),
                                                    para_with(body, "harbour master"),
                                                    para_with(body, "paid the harbour")}


def test_index_is_built_once_and_reused(client):
    body = body_of(client)
    first = client.ask.get_index(client.doc_id, body)
    path = client.ask.index_path(client.doc_id)
    assert path.exists(), "the index should be cached on disk under the feature folder"
    client.ask._memory.clear()
    again = client.ask.get_index(client.doc_id, body)
    assert again["n"] == first["n"] and again["map"] == first["map"]


# ---------------------------------------------------------------- citations

@given(st.text(max_size=200), st.text(max_size=60))
@hyp_settings(max_examples=150, deadline=None)
def test_verify_quote_only_ever_returns_real_substrings(text, quote):
    got = kit_verify(quote, text)
    if got is not None:
        assert got in text, "a verified quote must be an exact substring of its paragraph"
        assert 8 <= len(got) <= 400


def kit_verify(quote, text):
    import lorelei.features.ask as ask_mod
    return ask_mod.verify_quote(quote, text)


def test_verify_quote_rejects_invented_words(client):
    body = body_of(client)
    text = body["paras"][para_with(body, "brass lantern")]["text"]
    assert client.ask.verify_quote("Ostry sold the lantern for silver", text) is None
    assert client.ask.verify_quote("Mara", text) is None, "too short to be a citation"
    assert client.ask.verify_quote("brass lantern that her father had mended", text)


def test_verify_quote_snaps_line_breaks_back_to_the_page(client):
    body = body_of(client)
    text = body["paras"][para_with(body, "brass lantern")]["text"]
    loose = text.replace(" ", "  ", 3)
    got = client.ask.verify_quote(loose, text)
    assert got and got in text


def test_fabricated_citations_are_dropped(client, monkeypatch):
    body = body_of(client)
    para = para_with(body, "brass lantern")
    real = "carrying a brass lantern that her father had mended"
    monkeypatch.setattr(kit, "llm_json", fake_llm_json({
        "found": True,
        "answer": "Mara Vell carries a brass lantern her father mended.",
        "quotes": [{"passage": 1, "quote": real},
                   {"passage": 1, "quote": "a lantern made of silver and whalebone"},
                   {"passage": 99, "quote": real}],
    }))
    monkeypatch.setattr(client.ask, "passages_for", lambda *a, **k: [
        {"idx": 0, "para": para, "text": body["paras"][para]["text"]}])

    r = client.post(f"/api/ask/{client.doc_id}", json={"question": "What is Mara carrying?", "position_seg": 0})
    assert r.status_code == 200, r.text
    data = r.json()
    assert data["not_in_text"] is False
    assert len(data["citations"]) == 1, "invented quotes and bad passage numbers must be dropped"
    cite = data["citations"][0]
    assert cite["para"] == para
    assert cite["quote"] in body["paras"][para]["text"]
    assert 0 <= cite["seg"] < len(body["segments"])


def test_answer_not_in_the_text_says_so(client, monkeypatch):
    monkeypatch.setattr(kit, "llm_json", fake_llm_json({"found": False, "answer": "", "quotes": []}))
    r = client.post(f"/api/ask/{client.doc_id}", json={"question": "What does Ostry eat for breakfast?"})
    assert r.status_code == 200, r.text
    data = r.json()
    assert data["not_in_text"] is True
    assert data["citations"] == []
    assert data["answer"] == client.ask.NOT_IN_TEXT


def test_answer_with_no_valid_quote_is_not_trusted(client, monkeypatch):
    monkeypatch.setattr(kit, "llm_json", fake_llm_json({
        "found": True, "answer": "He eats porridge.", "quotes": [{"passage": 1, "quote": "porridge and honey"}]}))
    r = client.post(f"/api/ask/{client.doc_id}", json={"question": "What does Ostry eat?"})
    data = r.json()
    assert data["not_in_text"] is True and data["citations"] == []


def test_take_me_to_returns_a_segment(client, monkeypatch):
    body = body_of(client)
    para = para_with(body, "ledger of salt debts")
    monkeypatch.setattr(kit, "llm_json", fake_llm_json({
        "found": True, "answer": "The cellar scene.", "quotes": [{"passage": 1, "quote": "the ledger of salt debts"}]}))
    monkeypatch.setattr(client.ask, "passages_for", lambda *a, **k: [
        {"idx": 0, "para": para, "text": body["paras"][para]["text"]}])

    r = client.post(f"/api/ask/{client.doc_id}", json={"question": "Take me to the cellar ledger"})
    data = r.json()
    assert data["goto"] and isinstance(data["goto"]["seg"], int)
    assert body["segments"][data["goto"]["seg"]]["para"] == para
    assert data["citations"][0]["seg"] == data["goto"]["seg"]


def test_plain_question_has_no_goto(client, monkeypatch):
    monkeypatch.setattr(kit, "llm_json", fake_llm_json({
        "found": True, "answer": "A lantern.", "quotes": [{"passage": 1, "quote": "brass lantern"}]}))
    r = client.post(f"/api/ask/{client.doc_id}", json={"question": "What is Mara carrying?"})
    assert r.json()["goto"] is None


def test_retrieved_passages_follow_the_listener(client):
    body = body_of(client)
    index = client.ask.get_index(client.doc_id, body)
    cellar_seg = client.ask.seg_for_para(body, para_with(body, "burned the ledger"))
    psg = client.ask.passages_for(index, body, "what happens next", cellar_seg)
    paras = [p["para"] for p in psg]
    assert para_with(body, "burned the ledger") in paras, "the listener's own place must be in the passages"


# ---------------------------------------------------------------- summaries

def test_chapter_summary_runs_as_a_job_and_is_cached(client, monkeypatch):
    seen = []

    async def fake_llm(messages, **kw):
        seen.append(messages if isinstance(messages, str) else str(messages))
        return "Mara waits at the harbour while the fleet comes in."

    monkeypatch.setattr(kit, "llm", fake_llm)
    r = client.post(f"/api/ask/{client.doc_id}/summary", json={"scope": "chapter", "chapter": 0})
    assert r.status_code == 200, r.text
    job = r.json()["job"]
    assert r.json()["cached"] is False
    done = wait_job(client, job)
    assert done["status"] == "done", done
    assert "harbour" in done["result"]

    again = client.post(f"/api/ask/{client.doc_id}/summary", json={"scope": "chapter", "chapter": 0})
    assert again.json()["cached"] is True
    assert again.json()["summary"] == done["result"]


def test_sofar_never_touches_later_text(client, monkeypatch):
    body = body_of(client)
    seen = []

    async def fake_llm(messages, **kw):
        seen.append(messages if isinstance(messages, str) else str(messages))
        return "Mara is at the harbour before the fleet arrives."

    monkeypatch.setattr(kit, "llm", fake_llm)
    seg = client.ask.seg_for_para(body, para_with(body, "harbour master"))
    r = client.post(f"/api/ask/{client.doc_id}/summary", json={"scope": "sofar", "position_seg": seg})
    assert r.status_code == 200, r.text
    done = wait_job(client, r.json()["job"])
    assert done["status"] == "done", done
    joined = "\n".join(seen)
    assert "harbour master" in joined, "it should summarise what has been read"
    assert "ledger" not in joined.lower(), "a so-far summary must not see the cellar"


def test_book_summary_folds_chunks(client, monkeypatch):
    calls = []

    async def fake_llm(messages, **kw):
        calls.append(messages)
        return "One thing follows another."

    monkeypatch.setattr(kit, "llm", fake_llm)
    r = client.post(f"/api/ask/{client.doc_id}/summary", json={"scope": "book"})
    done = wait_job(client, r.json()["job"])
    assert done["status"] == "done", done
    assert calls, "the model should have been asked for a summary"


# ---------------------------------------------------------------- spoken answers

def test_spoken_answer_is_saved_and_served(client, monkeypatch):
    audio = b"ID3" + b"\x00" * 64

    async def fake_synth(text, voice, **kw):
        return kit.fish.Synth(audio=audio, words=[], model="s2.1-pro-free", duration=1.5)

    monkeypatch.setattr(kit.fish, "synthesize", fake_synth)
    r = client.post(f"/api/ask/{client.doc_id}/speak", json={"text": "Mara carries a brass lantern."})
    assert r.status_code == 200, r.text
    url = r.json()["url"]
    assert url.startswith("/api/ask/audio/")
    got = client.get(url)
    assert got.status_code == 200 and got.content == audio
    again = client.post(f"/api/ask/{client.doc_id}/speak", json={"text": "Mara carries a brass lantern."})
    assert again.json()["url"] == url and again.json()["cached"] is True


def test_audio_route_refuses_odd_names(client):
    assert client.get("/api/ask/audio/../../lorelei.db").status_code in (400, 404)
    assert client.get("/api/ask/audio/not-a-name.mp3").status_code == 400


def test_unknown_document_is_404(client):
    assert client.post("/api/ask/nope-000000", json={"question": "who?"}).status_code == 404
