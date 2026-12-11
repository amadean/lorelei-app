"""Notes: highlight ranges, notes, notebook listing and Markdown export.

The server owns every offset: it validates a highlight against the paragraph it claims to sit in
and stores the quoted text itself, so these tests pin that contract rather than the client's word.
"""
from __future__ import annotations

import importlib

import pytest
from fastapi.testclient import TestClient

BODY = (
    "The Time Traveller was expounding a recondite matter to us. His grey eyes shone and twinkled. "
    "The fire burnt brightly, and the soft radiance of the incandescent lights caught the bubbles in his glass.\n\n"
    "You must follow me carefully. I shall have to controvert one or two ideas that are almost "
    "universally accepted.\n\n"
    "The geometry of four dimensions had interested him deeply."
)


@pytest.fixture()
def client(tmp_path, monkeypatch):
    monkeypatch.setenv("LORELEI_DATA", str(tmp_path / "data"))
    web = tmp_path / "web"
    web.mkdir()
    (web / "index.html").write_text("<!doctype html><title>shell</title>")
    monkeypatch.setenv("LORELEI_WEB", str(web))
    monkeypatch.setenv("FISH_API_KEY", "test-key")
    monkeypatch.setenv("LORELEI_FEATURES", "notes")  # this server runs only the feature under test
    monkeypatch.delenv("LORELEI_PASSWORD", raising=False)
    for name in ("lorelei.config", "lorelei.store", "lorelei.fish", "lorelei.engine", "lorelei.server"):
        importlib.reload(importlib.import_module(name))
    import lorelei.server as server

    with TestClient(server.app) as c:
        yield c


def _doc(c, text=BODY, title="The Time Machine"):
    r = c.post("/api/import", data={"text": text, "title": title})
    assert r.status_code == 200, r.text
    return r.json()


def _para(c, doc_id, i):
    return c.get(f"/api/docs/{doc_id}").json()["paras"][i]["text"]


def _first_para(c, doc_id):
    body = c.get(f"/api/docs/{doc_id}").json()
    for i, p in enumerate(body["paras"]):
        if p["kind"] == "p" and not p.get("skip"):
            return i, p["text"]
    raise AssertionError("no readable paragraph")


# ---------------------------------------------------------------- CRUD


def test_create_list_update_delete(client):
    doc = _doc(client)
    p, text = _first_para(client, doc["id"])
    start, end = 4, 4 + len("Time Traveller")
    r = client.post("/api/notes", json={"doc": doc["id"], "para": p, "start": start, "end": end,
                                        "color": "green", "note": "  the man himself  "})
    assert r.status_code == 200, r.text
    made = r.json()
    assert made["created"] is True
    item = made["item"]
    assert item["text"] == text[start:end] == "Time Traveller"
    assert item["note"] == "the man himself" and item["color"] == "green"
    assert item["chapter"] == "The Time Machine"
    assert made["count"] == 1

    one = client.get(f"/api/notes/{doc['id']}").json()
    assert one["count"] == 1 and one["items"][0]["id"] == item["id"] and one["title"] == "The Time Machine"

    all_ = client.get("/api/notes").json()
    assert all_["count"] == 1 and all_["docs"] == 1
    assert all_["items"][0]["doc_title"] == "The Time Machine"

    up = client.patch(f"/api/notes/{item['id']}", json={"note": "changed", "color": "pink"})
    assert up.status_code == 200, up.text
    assert up.json()["item"]["note"] == "changed" and up.json()["item"]["color"] == "pink"
    assert up.json()["item"]["text"] == "Time Traveller"  # the quote never moves

    gone = client.delete(f"/api/notes/{item['id']}")
    assert gone.status_code == 200 and gone.json()["count"] == 0
    assert client.get("/api/notes").json()["count"] == 0
    assert client.delete(f"/api/notes/{item['id']}").status_code == 404
    assert client.patch(f"/api/notes/{item['id']}", json={"note": "x"}).status_code == 404


def test_text_comes_from_the_document_not_the_client(client):
    doc = _doc(client)
    p, text = _first_para(client, doc["id"])
    r = client.post("/api/notes", json={"doc": doc["id"], "para": p, "start": 0, "end": 3,
                                        "text": "LIES", "note": ""})
    assert r.status_code == 200
    assert r.json()["item"]["text"] == text[0:3]


def test_same_range_twice_is_one_highlight(client):
    doc = _doc(client)
    p, text = _first_para(client, doc["id"])
    a = client.post("/api/notes", json={"doc": doc["id"], "para": p, "start": 0, "end": 10, "color": "yellow"}).json()
    b = client.post("/api/notes", json={"doc": doc["id"], "para": p, "start": 0, "end": 10, "color": "blue"}).json()
    assert a["item"]["id"] == b["item"]["id"] and b["created"] is False
    assert b["item"]["color"] == "blue" and b["count"] == 1


def test_highlight_a_whole_paragraph(client):
    doc = _doc(client)
    p, text = _first_para(client, doc["id"])
    r = client.post("/api/notes", json={"doc": doc["id"], "para": p, "start": 0, "end": len(text)})
    assert r.status_code == 200
    assert r.json()["item"]["text"] == text


# ---------------------------------------------------------------- validation


def test_offsets_outside_the_paragraph_are_rejected(client):
    doc = _doc(client)
    p, text = _first_para(client, doc["id"])
    base = {"doc": doc["id"], "para": p}
    bad = [
        {**base, "start": -1, "end": 5},
        {**base, "start": 0, "end": len(text) + 1},
        {**base, "start": 20, "end": 20},
        {**base, "start": 30, "end": 10},
        {**base, "start": len(text), "end": len(text) + 5},
        {**base, "start": "x", "end": 4},
        {"doc": doc["id"], "start": 0, "end": 4},
        {"doc": doc["id"], "para": 9999, "start": 0, "end": 4},
        {"doc": "nope", "para": 0, "start": 0, "end": 4},
        {**base, "start": 0, "end": 4, "color": "chartreuse"},
    ]
    for payload in bad:
        r = client.post("/api/notes", json=payload)
        assert r.status_code in (400, 404), (payload, r.status_code, r.text)
        assert r.status_code != 500
    assert client.get("/api/notes").json()["count"] == 0


def test_whitespace_only_selection_is_rejected(client):
    doc = _doc(client)
    p, text = _first_para(client, doc["id"])
    at = text.index(" ")
    assert client.post("/api/notes", json={"doc": doc["id"], "para": p, "start": at, "end": at + 1}).status_code == 400


def test_unknown_color_and_overlong_note_are_rejected(client):
    doc = _doc(client)
    p, _ = _first_para(client, doc["id"])
    assert client.post("/api/notes", json={"doc": doc["id"], "para": p, "start": 0, "end": 4,
                                           "color": "neon"}).status_code == 400
    made = client.post("/api/notes", json={"doc": doc["id"], "para": p, "start": 0, "end": 4}).json()["item"]
    assert client.patch(f"/api/notes/{made['id']}", json={"note": "x" * 4001}).status_code == 400
    assert client.patch(f"/api/notes/{made['id']}", json={"color": "neon"}).status_code == 400


# ---------------------------------------------------------------- notebook + export


def test_list_all_searches_text_note_and_document(client):
    doc = _doc(client)
    p, text = _first_para(client, doc["id"])
    client.post("/api/notes", json={"doc": doc["id"], "para": p, "start": 4, "end": 18, "note": "grey eyes"})
    assert client.get("/api/notes", params={"q": "traveller"}).json()["count"] == 1
    assert client.get("/api/notes", params={"q": "grey"}).json()["count"] == 1
    assert client.get("/api/notes", params={"q": "time machine"}).json()["count"] == 1
    assert client.get("/api/notes", params={"q": "zebra"}).json()["count"] == 0


def test_markdown_export_of_one_document(client):
    doc = _doc(client)
    p, text = _first_para(client, doc["id"])
    client.post("/api/notes", json={"doc": doc["id"], "para": p, "start": 4, "end": 18,
                                    "color": "green", "note": "Keep this one"})
    r = client.get(f"/api/notes/{doc['id']}/export.md")
    assert r.status_code == 200, r.text
    assert r.headers["content-type"].startswith("text/markdown")
    assert "attachment" in r.headers["content-disposition"]
    assert "the-time-machine-highlights.md" in r.headers["content-disposition"]
    md = r.text
    assert md.startswith("# Highlights — The Time Machine")
    assert "## The Time Machine" in md
    assert f"> {text[4:18]}" in md
    assert "Keep this one" in md and "*green ·" in md
    assert "1 highlight" in md


def test_markdown_export_groups_chapters_and_escapes_blockquotes(client):
    doc = _doc(client)
    body = client.get(f"/api/docs/{doc['id']}").json()
    readable = [(i, p["text"]) for i, p in enumerate(body["paras"]) if p["kind"] == "p" and not p.get("skip")]
    assert len(readable) >= 2
    for i, text in readable[:2]:
        client.post("/api/notes", json={"doc": doc["id"], "para": i, "start": 0, "end": min(12, len(text))})
    md = client.get(f"/api/notes/{doc['id']}/export.md").text
    assert md.count("> ") == 2
    assert "2 highlights" in md


def test_export_without_highlights_is_a_clear_404(client):
    doc = _doc(client)
    r = client.get(f"/api/notes/{doc['id']}/export.md")
    assert r.status_code == 404 and "no highlights" in r.json()["detail"].lower()
    assert client.get("/api/notes/export.md").status_code == 404
    assert client.get("/api/notes/nope").status_code == 404


def test_export_whole_notebook(client):
    a = _doc(client, BODY, "First Book")
    b = _doc(client, "A single short paragraph with a phrase worth keeping.", "Second Book")
    pa, ta = _first_para(client, a["id"])
    pb, tb = _first_para(client, b["id"])
    client.post("/api/notes", json={"doc": a["id"], "para": pa, "start": 0, "end": 10, "note": "alpha"})
    client.post("/api/notes", json={"doc": b["id"], "para": pb, "start": 0, "end": 10, "note": "beta"})
    r = client.get("/api/notes/export.md")
    assert r.status_code == 200
    md = r.text
    assert md.startswith("# Lorelei notebook")
    assert "First Book" in md and "Second Book" in md and "alpha" in md and "beta" in md
    assert "lorelei-notebook.md" in r.headers["content-disposition"]
