"""Shelves: the query is a pure function (property tested), the store and stats are checked end to end.

Fish is never called: these tests only import text documents and read the shelves tables.
"""
from __future__ import annotations

import importlib
from datetime import date, timedelta

import pytest
from fastapi.testclient import TestClient
from hypothesis import HealthCheck, given, settings
from hypothesis import strategies as st

from lorelei.features import shelves


@pytest.fixture()
def client(tmp_path, monkeypatch):
    monkeypatch.setenv("LORELEI_DATA", str(tmp_path / "data"))
    web = tmp_path / "web"
    web.mkdir()
    (web / "index.html").write_text("<!doctype html><title>shell</title>")
    monkeypatch.setenv("LORELEI_WEB", str(web))
    monkeypatch.setenv("FISH_API_KEY", "test-key")
    monkeypatch.setenv("LORELEI_FEATURES", "shelves")
    monkeypatch.delenv("LORELEI_PASSWORD", raising=False)
    import lorelei.config as config
    importlib.reload(config)
    import lorelei.store as store
    importlib.reload(store)
    import lorelei.fish as fish
    importlib.reload(fish)
    import lorelei.engine as engine
    importlib.reload(engine)
    import lorelei.server as server
    importlib.reload(server)
    with TestClient(server.app) as c:
        yield c


def _doc(c, text, title="T", author=""):
    r = c.post("/api/import", data={"text": text, "title": title})
    assert r.status_code == 200, r.text
    d = r.json()
    if author:
        c.patch(f"/api/docs/{d['id']}", json={"author": author})
    return d


# ---------------------------------------------------------------- the pure query


def item(i, **kw):
    base = {"id": f"d{i}", "title": f"Title {i}", "author": "Ann", "kind": "epub", "minutes": 10.0 * i,
            "progress": 0.0, "created": 1000.0 + i, "opened": None, "position": {"updated": None},
            "archived": False, "completed": False, "collections": [], "text": "", "listened": 0.0}
    base.update(kw)
    return base


def recent(it):
    pos = it.get("position") or {}
    return max(it.get("opened") or 0, pos.get("updated") or 0, it.get("created") or 0)


KEYS = {
    "title": lambda it: (it["title"].lower(), it["id"]),
    "author": lambda it: ((it["author"] or "").lower(), it["title"].lower(), it["id"]),
    "length": lambda it: (-(it["minutes"] or 0), it["title"].lower()),
    "progress": lambda it: (-(it["progress"] or 0), it["title"].lower()),
    "added": lambda it: (-(it["created"] or 0), it["title"].lower()),
    "recent": lambda it: (-recent(it), it["title"].lower()),
}


def test_each_sort_puts_the_right_document_first():
    rows = [item(1, title="Zebra", minutes=30, progress=0.2, created=10, author="Zoe"),
            item(2, title="apple", minutes=5, progress=0.9, created=30, author="Bob"),
            item(3, title="Mango", minutes=90, progress=0.5, created=20, author="al"),
            item(4, title="Fig", minutes=12, progress=0.0, created=40, author="Cal")]
    assert [r["id"] for r in shelves.select(rows, sort="title")] == ["d2", "d4", "d3", "d1"]
    assert [r["id"] for r in shelves.select(rows, sort="author")] == ["d3", "d2", "d4", "d1"]
    assert [r["id"] for r in shelves.select(rows, sort="length")] == ["d3", "d1", "d4", "d2"]
    assert [r["id"] for r in shelves.select(rows, sort="progress")] == ["d2", "d3", "d1", "d4"]
    assert [r["id"] for r in shelves.select(rows, sort="added")] == ["d4", "d2", "d3", "d1"]
    rows[2]["position"] = {"updated": 99.0}
    assert [r["id"] for r in shelves.select(rows, sort="recent")][0] == "d3"
    with pytest.raises(ValueError):
        shelves.select(rows, sort="sideways")


def test_archived_documents_are_out_of_every_view_but_their_own():
    rows = [item(1), item(2, archived=True), item(3, completed=True)]
    assert [r["id"] for r in shelves.select(rows, filter="all")] == ["d3", "d1"]
    assert [r["id"] for r in shelves.select(rows, filter="archived")] == ["d2"]
    assert [r["id"] for r in shelves.select(rows, filter="finished")] == ["d3"]


items_st = st.builds(
    item,
    st.integers(min_value=0, max_value=40),
    title=st.text(alphabet="abcXYZ 09", max_size=8),
    author=st.one_of(st.none(), st.text(alphabet="abz Q", max_size=6)),
    kind=st.sampled_from(["epub", "pdf", "paste", "podcast", "url"]),
    minutes=st.floats(min_value=0, max_value=900, allow_nan=False, allow_infinity=False),
    progress=st.floats(min_value=0, max_value=1, allow_nan=False, allow_infinity=False),
    created=st.floats(min_value=0, max_value=10_000, allow_nan=False, allow_infinity=False),
    opened=st.one_of(st.none(), st.floats(min_value=0, max_value=10_000, allow_nan=False, allow_infinity=False)),
    position=st.builds(lambda u: {"updated": u},
                       st.one_of(st.none(), st.floats(min_value=0, max_value=10_000, allow_nan=False, allow_infinity=False))),
    archived=st.booleans(),
    completed=st.booleans(),
    collections=st.lists(st.sampled_from(["c1", "c2"]), max_size=2),
    text=st.text(alphabet="abz 01", max_size=30),
)


@given(rows=st.lists(items_st, max_size=14, unique_by=lambda it: it["id"]),
       sort=st.sampled_from(shelves.SORTS),
       filter=st.sampled_from(shelves.FILTERS), kind=st.sampled_from(["", "epub", "pdf", "paste"]),
       collection=st.sampled_from(["", "c1", "c2"]), q=st.text(alphabet="abz01 ", max_size=6))
@settings(max_examples=220, deadline=None, suppress_health_check=[HealthCheck.too_slow])
def test_every_result_respects_every_filter_and_the_sort(rows, sort, filter, kind, collection, q):
    out = shelves.select(rows, sort=sort, filter=filter, kind=kind, collection=collection, q=q)
    ids = {r["id"] for r in rows}
    terms = [t for t in q.lower().split() if t]
    assert len(out) <= len(rows)
    assert len({r["id"] for r in out}) == len(out)  # no duplicates
    for r in out:
        assert r["id"] in ids
        assert r["archived"] is (filter == "archived")
        if filter == "progress":
            assert not r["completed"] and 0 < (r["progress"] or 0) < 0.995
        if filter == "finished":
            assert r["completed"]
        if kind:
            assert r["kind"] == kind
        if collection:
            assert collection in r["collections"]
        hay = f"{r['title']}\n{r['author']}\n{r['text']}".lower()
        assert all(t in hay for t in terms)
    # Nothing that satisfies the filters may be dropped, and the order is monotonic.
    out_ids = {r["id"] for r in out}
    survivors = [r["id"] for r in rows if r["id"] in out_ids]
    assert len(survivors) == len(out)
    key = KEYS[sort]
    for a, b in zip(out, out[1:]):
        assert key(a) <= key(b), (sort, key(a), key(b))


# ---------------------------------------------------------------- streaks


def test_streak_walks_back_over_month_and_year_boundaries():
    assert shelves.streak(set(), date(2026, 12, 10)) == 0
    assert shelves.streak({"2026-12-10"}, date(2026, 12, 10)) == 1
    assert shelves.streak({"2026-12-10", "2026-12-09", "2026-12-08"}, date(2026, 12, 10)) == 3
    # a gap stops the count
    assert shelves.streak({"2026-12-10", "2026-12-08"}, date(2026, 12, 10)) == 1
    # yesterday counts while today is still open
    assert shelves.streak({"2026-12-09", "2026-12-08"}, date(2026, 12, 10)) == 2
    # two days missed: the streak is gone
    assert shelves.streak({"2026-12-08"}, date(2026, 12, 10)) == 0
    # month end and year end
    assert shelves.streak({"2026-11-30", "2026-12-01"}, date(2026, 12, 1)) == 2
    assert shelves.streak({"2025-12-31", "2026-01-01"}, date(2026, 1, 1)) == 2
    # leap day
    assert shelves.streak({"2024-02-28", "2024-02-29", "2024-03-01"}, date(2024, 3, 1)) == 3


# ---------------------------------------------------------------- collections


def test_collections_crud(client):
    a, b = _doc(client, "One two three.", "First"), _doc(client, "Four five six.", "Second")
    r = client.post("/api/shelves/collections", json={"name": "Winter"})
    assert r.status_code == 200, r.text
    cid = r.json()["id"]
    assert client.post("/api/shelves/collections", json={"name": "winter"}).status_code == 409
    assert client.post("/api/shelves/collections", json={"name": "  "}).status_code == 400

    assert client.post(f"/api/shelves/collections/{cid}/docs", json={"docs": [a["id"], b["id"]]}).json()["count"] == 2
    listed = client.get("/api/shelves/collections").json()["collections"]
    assert listed[0]["count"] == 2 and listed[0]["name"] == "Winter"

    got = client.get(f"/api/shelves/library?collection={cid}").json()
    assert {i["id"] for i in got["items"]} == {a["id"], b["id"]}
    assert got["items"][0]["collections"] == [cid]

    assert client.delete(f"/api/shelves/collections/{cid}/docs/{a['id']}").json()["count"] == 1
    assert client.patch(f"/api/shelves/collections/{cid}", json={"name": "Winter reads"}).json()["name"] == "Winter reads"
    assert client.delete(f"/api/shelves/collections/{cid}").status_code == 200
    assert client.get("/api/shelves/collections").json()["collections"] == []
    assert client.post(f"/api/shelves/collections/{cid}/docs", json={"docs": [a["id"]]}).status_code == 404


# ---------------------------------------------------------------- flags and views


def test_archive_leaves_the_default_view_and_finished_records_when(client):
    a, b = _doc(client, "Alpha text here.", "Alpha"), _doc(client, "Beta text here.", "Beta")
    assert client.post("/api/shelves/flags", json={"doc": a["id"], "archived": True}).json()["archived"] is True
    assert [i["id"] for i in client.get("/api/shelves/library").json()["items"]] == [b["id"]]
    assert [i["id"] for i in client.get("/api/shelves/library?filter=archived").json()["items"]] == [a["id"]]

    assert client.post("/api/shelves/flags", json={"doc": b["id"], "archived": False}).json()["archived"] is False
    done = client.post("/api/shelves/flags", json={"doc": b["id"], "completed": True}).json()
    assert done["completed"] is True and done["completed_at"]
    assert [i["id"] for i in client.get("/api/shelves/library?filter=finished").json()["items"]] == [b["id"]]
    assert [i["id"] for i in client.get("/api/shelves/library?filter=progress").json()["items"]] == []
    undone = client.post("/api/shelves/flags", json={"doc": b["id"], "completed": False}).json()
    assert undone["completed"] is False and undone["completed_at"] is None
    assert client.get("/api/shelves/library?filter=finished").json()["items"] == []
    # flags survive the archive round trip
    client.post("/api/shelves/flags", json={"doc": a["id"], "archived": False})
    assert client.get("/api/shelves/flags").json()["flags"][a["id"]]["archived"] is False


def test_search_reads_titles_authors_and_only_the_first_2000_characters_of_the_body(client):
    _doc(client, "A short note about a zanzibarian harbour.", "Harbours")
    long_text = "\n\n".join(f"paragraph {i} " + "filler words here " * 12 for i in range(12)) + "\n\nzanzibarian"
    _doc(client, long_text, "Long", author="Nobody")
    titles = [i["title"] for i in client.get("/api/shelves/library?q=zanzibarian").json()["items"]]
    assert titles == ["Harbours"]  # the word sits past the 2000 character head of the long document
    assert [i["title"] for i in client.get("/api/shelves/library?q=nobody").json()["items"]] == ["Long"]
    assert client.get("/api/shelves/library?q=zanzibarian").json()["items"][0].get("text") is None


def test_sorting_and_kind_filter_over_the_real_library(client):
    _doc(client, "A.", "Beta")
    _doc(client, "B.", "alpha")
    _doc(client, "C.", "Gamma")
    titles = [i["title"] for i in client.get("/api/shelves/library?sort=title").json()["items"]]
    assert titles == ["alpha", "Beta", "Gamma"]
    assert len(client.get("/api/shelves/library?sort=length").json()["items"]) == 3
    assert client.get("/api/shelves/library?kind=pdf").json()["items"] == []
    assert len(client.get("/api/shelves/library?kind=paste").json()["items"]) == 3
    assert client.get("/api/shelves/library?filter=completed").json()["filter"] == "finished"
    assert client.get("/api/shelves/library?filter=in_progress").json()["filter"] == "progress"
    assert client.get("/api/shelves/library?filter=nonsense").status_code == 400


# ---------------------------------------------------------------- listening and stats


def test_listen_accumulates_and_stats_move(client, monkeypatch):
    a = _doc(client, "Listen to me.", "Listened")
    assert client.post("/api/shelves/listen", json={"doc": a["id"], "seconds": 30}).json()["seconds"] == 30
    assert client.post("/api/shelves/listen", json={"doc": a["id"], "seconds": 5}).json()["seconds"] == 35
    monkeypatch.setattr(shelves, "today", lambda: date(2026, 12, 10))
    s = client.get("/api/shelves/stats").json()
    assert s["total_seconds"] == 35 and s["total_hours"] == 0.01
    assert s["today_seconds"] == 35 and s["streak"] == 1
    assert s["week"][-1] == {"day": "2026-12-10", "label": "Thu", "seconds": 35.0}
    assert s["top"][0]["id"] == a["id"] and s["top"][0]["seconds"] == 35.0
    assert client.get("/api/shelves/library").json()["items"][0]["listened"] == 35.0

    for bad in (0, -4, 4000, "soon"):
        assert client.post("/api/shelves/listen", json={"doc": a["id"], "seconds": bad}).status_code == 400
    assert client.post("/api/shelves/listen", json={"doc": "nope", "seconds": 10}).status_code == 404
    assert client.post("/api/shelves/listen", json={"doc": a["id"], "seconds": 10, "day": "2026-13-40"}).status_code == 400


def test_stats_week_by_day_and_streak_across_midnight(client, monkeypatch):
    a = _doc(client, "Midnight reading.", "Night")
    monkeypatch.setattr(shelves, "today", lambda: date(2026, 12, 10))
    client.post("/api/shelves/listen", json={"doc": a["id"], "seconds": 60, "day": "2026-12-09"})
    client.post("/api/shelves/listen", json={"doc": a["id"], "seconds": 120, "day": "2026-12-10"})
    s = client.get("/api/shelves/stats").json()
    assert s["streak"] == 2 and s["week_seconds"] == 180
    by_day = {d["day"]: d["seconds"] for d in s["week"]}
    assert by_day == {"2026-12-04": 0, "2026-12-05": 0, "2026-12-06": 0, "2026-12-07": 0,
                      "2026-12-08": 0, "2026-12-09": 60.0, "2026-12-10": 120.0}
    assert [d["label"] for d in s["week"]][-2:] == ["Wed", "Thu"]

    client.post("/api/shelves/flags", json={"doc": a["id"], "completed": True})
    s = client.get("/api/shelves/stats").json()
    assert s["finished"] == 1 and s["finished_docs"][0]["title"] == "Night"
    # the window follows the server date, not the client
    monkeypatch.setattr(shelves, "today", lambda: date(2026, 12, 12))
    s = client.get("/api/shelves/stats").json()
    assert s["streak"] == 0 and s["today_seconds"] == 0
    assert len(s["week"]) == 7 and s["week"][-1]["day"] == "2026-12-12"
    assert s["total_seconds"] == 180
