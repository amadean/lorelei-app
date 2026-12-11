"""Up next: queue storage/routes, reorder properties and next-part detection."""
from __future__ import annotations

import importlib

import pytest
from fastapi import FastAPI
from fastapi.testclient import TestClient
from hypothesis import given, settings, strategies as st


@pytest.fixture()
def client(tmp_path, monkeypatch):
    monkeypatch.setenv("LORELEI_DATA", str(tmp_path / "data"))
    monkeypatch.setenv("LORELEI_FEATURES", "queue")
    monkeypatch.delenv("LORELEI_PASSWORD", raising=False)
    import lorelei.config as config
    importlib.reload(config)
    import lorelei.store as store
    importlib.reload(store)
    import lorelei.kit as kit
    importlib.reload(kit)
    import lorelei.features.queue as queue
    importlib.reload(queue)
    import lorelei.server as server
    importlib.reload(server)
    with TestClient(server.app) as c:
        yield c


def _doc(c, title, text="A short test document for the queue."):
    r = c.post("/api/import", data={"text": text, "title": title})
    assert r.status_code == 200, r.text
    return r.json()["id"]


# ---------------------------------------------------------------- queue operations


def test_add_next_and_end(client):
    a, b = _doc(client, "Alpha"), _doc(client, "Beta")
    assert client.get("/api/queue").json()["count"] == 0
    r = client.post("/api/queue", json={"doc": a, "position": "end"}).json()
    assert [it["doc"] for it in r["items"]] == [a]
    r = client.post("/api/queue", json={"doc": b, "position": "next"}).json()
    assert [it["doc"] for it in r["items"]] == [b, a]
    assert r["items"][0]["title"] == "Beta" and r["items"][0]["position"]["seg"] == 0


def test_add_twice_moves_instead_of_duplicating(client):
    a, b = _doc(client, "Alpha"), _doc(client, "Beta")
    client.post("/api/queue", json={"doc": a})
    client.post("/api/queue", json={"doc": b})
    r = client.post("/api/queue", json={"doc": a, "position": "next"}).json()
    assert [it["doc"] for it in r["items"]] == [a, b]


def test_unknown_document_and_bad_position(client):
    assert client.post("/api/queue", json={"doc": "nope"}).status_code == 404
    a = _doc(client, "Alpha")
    assert client.post("/api/queue", json={"doc": a, "position": "middle"}).status_code == 400
    assert client.delete("/api/queue/nope").status_code == 404


def test_remove_clear_and_advance(client):
    a, b, c = _doc(client, "Alpha"), _doc(client, "Beta"), _doc(client, "Gamma")
    for d in (a, b, c):
        client.post("/api/queue", json={"doc": d})
    r = client.delete(f"/api/queue/{b}").json()
    assert [it["doc"] for it in r["items"]] == [a, c]
    r = client.post("/api/queue/advance").json()
    assert r["item"]["doc"] == a and [it["doc"] for it in r["items"]] == [c]
    r = client.delete("/api/queue").json()
    assert r["count"] == 0 and r["items"] == []
    assert client.post("/api/queue/advance").json()["item"] is None


def test_autoplay_setting_persists(client):
    assert client.get("/api/queue").json()["autoplay"] is True
    assert client.put("/api/queue", json={"autoplay": False}).json()["autoplay"] is False
    assert client.get("/api/queue").json()["autoplay"] is False


def test_deleted_document_drops_out(client):
    a = _doc(client, "Alpha")
    client.post("/api/queue", json={"doc": a})
    assert client.delete(f"/api/docs/{a}").status_code == 200
    r = client.get("/api/queue").json()
    assert r["items"] == [] and r["count"] == 0


@settings(max_examples=60, deadline=None)
@given(order=st.lists(st.integers(0, 7), min_size=1, max_size=8, unique=True),
       seed=st.integers(0, 10_000))
def test_reorder_keeps_the_same_multiset(order, seed):
    """Any permutation of the queue is accepted and changes only the order."""
    from lorelei.features.queue import apply_order
    docs = [f"doc-{i}" for i in order]
    items = [{"doc": d, "added": float(i)} for i, d in enumerate(docs)]
    perm = docs[:]
    rnd = __import__("random").Random(seed)
    rnd.shuffle(perm)
    out = apply_order(items, perm)
    assert [it["doc"] for it in out] == perm
    assert sorted(it["doc"] for it in out) == sorted(docs)
    assert {it["doc"]: it["added"] for it in out} == {it["doc"]: it["added"] for it in items}
    with pytest.raises(ValueError):
        apply_order(items, perm[:-1])
    with pytest.raises(ValueError):
        apply_order(items, perm + ["doc-extra"])
    if len(perm) > 1:
        with pytest.raises(ValueError):
            apply_order(items, perm[:-1] + [perm[0]])


def test_reorder_route_rejects_a_different_set(client):
    a, b = _doc(client, "Alpha"), _doc(client, "Beta")
    client.post("/api/queue", json={"doc": a})
    client.post("/api/queue", json={"doc": b})
    assert client.put("/api/queue", json={"docs": [b]}).status_code == 400
    assert client.put("/api/queue", json={"docs": [b, b]}).status_code == 400
    r = client.put("/api/queue", json={"docs": [b, a]}).json()
    assert [it["doc"] for it in r["items"]] == [b, a]


# ---------------------------------------------------------------- next part


def _row(i, title, source="paste", kind="paste", extra=None):
    return {"id": i, "title": title, "source": source, "kind": kind, "extra": extra or {},
            "author": "", "minutes": 1.0, "cover": None, "progress": 0, "position": {}, "created": 0}


def _next(rows, doc_id):
    from lorelei.features.queue import next_part
    hit = next_part(rows, doc_id)
    return hit["id"] if hit else None


@pytest.mark.parametrize("rows,cur,want", [
    # plain numbered titles, pasted text (source "paste")
    ([_row("p1", "Part 1"), _row("p2", "Part 2")], "p1", "p2"),
    ([_row("p1", "Part 1"), _row("p2", "Part 2")], "p2", None),
    ([_row("c11", "Chapter 11"), _row("c12", "Chapter 12")], "c11", "c12"),
    ([_row("c9", "Chapter 9"), _row("c10", "Chapter 10")], "c9", "c10"),
    ([_row("b1", "Book I"), _row("b2", "Book II")], "b1", "b2"),
    # subtitles belong to the part, not the series
    ([_row("a1", "Dune: Part 1"), _row("a2", "Dune: Part 2")], "a1", "a2"),
    ([_row("s1", "Part 1: The Land"), _row("s2", "Part 2: The Sea")], "s1", "s2"),
    # different series never continue each other
    ([_row("d1", "Dune: Part 1"), _row("e2", "Emma: Part 2")], "d1", None),
    # no skipping: Part 1 does not jump to Part 3
    ([_row("p1", "Part 1"), _row("p3", "Part 3")], "p1", None),
    # a gap is fine when the exact next part is there
    ([_row("p1", "Part 1"), _row("p2", "Part 2"), _row("p3", "Part 3")], "p1", "p2"),
    # no skipping: a missing Part 3 is not filled by Part 4
    ([_row("p1", "Part 1"), _row("p2", "Part 2"), _row("p4", "Part 4")], "p2", None),
    # markers must agree
    ([_row("p1", "Part 1"), _row("c2", "Chapter 2")], "p1", None),
    # translation and conversation siblings are not continuations
    ([_row("p1", "Part 1"), _row("p2", "Part 2 (German translation)")], "p1", None),
    ([_row("p1", "Part 1"), _row("p2", "Part 2: a conversation")], "p1", None),
    ([_row("p1", "Part 1"), _row("p2", "Part 2", kind="podcast")], "p1", None),
    ([_row("p1", "Part 1"), _row("p2", "Part 2", extra={"translation": "de"})], "p1", None),
    # same source URL with a later chapter number, titles unrelated
    ([_row("u1", "One", source="https://example.com/book/chapter-1"),
      _row("u2", "Two", source="https://example.com/book/chapter-2")], "u1", "u2"),
    ([_row("u1", "One", source="https://example.com/book/chapter-1"),
      _row("u2", "Two", source="https://example.com/other/chapter-2")], "u1", None),
    # same source URL and same number is not a continuation
    ([_row("u1", "One", source="https://example.com/book/1"),
      _row("u2", "One again", source="https://example.com/book/1")], "u1", None),
    # no numbering anywhere
    ([_row("t1", "Walden"), _row("t2", "Walden")], "t1", None),
])
def test_next_part_table(rows, cur, want):
    assert _next(rows, cur) == want


def test_next_part_route(client):
    p1 = _doc(client, "Part 1")
    p2 = _doc(client, "Part 2")
    assert client.get(f"/api/queue/next-part/{p1}").json()["next"]["id"] == p2
    assert client.get(f"/api/queue/next-part/{p2}").json()["next"] is None
    assert client.get("/api/queue/next-part/nope").status_code == 404
