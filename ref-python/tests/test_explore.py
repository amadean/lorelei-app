"""Explore: the four catalogue parsers on saved samples, de-duplication, and the audiobook routes.

No network: every parser runs on a fixture saved from the real feed, and the routes are driven
through TestClient with the fetchers monkeypatched. Fish is never called.
"""
from __future__ import annotations

import importlib
import json
from pathlib import Path

import pytest
from fastapi.testclient import TestClient

from lorelei.features import explore

FIX = Path(__file__).parent / "fixtures"


def sample(name: str) -> bytes:
    return (FIX / name).read_bytes()


# ---------------------------------------------------------------- parsers


def test_gutenberg_bookshelf_parses_books_and_skips_navigation():
    items = explore.parse_gutenberg_opds(sample("explore_bookshelf.opds"))
    assert len(items) == 25
    first = items[0]
    assert first["source"] == "gutenberg"
    assert first["gid"] == int(first["id"])
    assert first["title"] and first["author"]
    assert first["cover"].endswith(f"pg{first['gid']}.cover.medium.jpg")
    assert all("/ebooks/" not in it["title"] for it in items)


def test_gutenberg_search_feed_skips_sort_and_subject_entries():
    items = explore.parse_gutenberg_opds(sample("explore_opds_subject.xml"))
    assert len(items) == 4
    assert all(it["gid"] > 0 for it in items)


def test_standard_ebooks_atom_has_epub_and_cover():
    items = explore.parse_standard_atom(sample("explore_se_new.xml"))
    assert len(items) == 15
    first = items[0]
    assert first["id"].startswith("/ebooks/")
    assert first["author"]
    assert first["epub"].startswith("https://standardebooks.org/ebooks/") and ".epub?" in first["epub"]
    assert first["cover"].startswith("https://standardebooks.org/")
    assert first["subjects"]


def test_standard_ebooks_search_page_parses_title_author_cover_and_epub():
    items = explore.parse_standard_search(sample("explore_se_search.html").decode())
    assert len(items) == 9
    titles = [it["title"] for it in items]
    assert "The Casebook of Sherlock Holmes" in titles
    hit = next(it for it in items if it["title"] == "The Casebook of Sherlock Holmes")
    assert hit["author"] == "Arthur Conan Doyle"
    assert hit["cover"].startswith("https://standardebooks.org/images/covers/")
    assert hit["epub"] == ("https://standardebooks.org/ebooks/arthur-conan-doyle/the-casebook-of-sherlock-holmes"
                           "/downloads/arthur-conan-doyle_the-casebook-of-sherlock-holmes.epub?source=explore")


def test_standard_epub_url_is_built_from_the_book_path():
    assert explore.se_epub("/ebooks/a-a-milne/when-we-were-very-young") == (
        "https://standardebooks.org/ebooks/a-a-milne/when-we-were-very-young/downloads/"
        "a-a-milne_when-we-were-very-young.epub?source=explore")


def test_librivox_sections_keep_title_url_and_seconds():
    book = json.loads(sample("explore_librivox.json"))["books"][0]
    sections = explore.parse_librivox_sections(book)
    assert len(sections) == 37
    assert sections[0]["url"].startswith("https://www.archive.org/download/")
    assert sections[0]["duration"] == pytest.approx(1132.0)
    assert sum(s["duration"] for s in sections) == pytest.approx(47204, abs=5)
    assert sections[0]["readers"] == ["Chris Goringe"]


def test_archive_item_sections_skip_duplicate_low_bitrate_files():
    meta = json.loads(sample("explore_archive_item.json"))
    sections = explore.parse_archive_sections(meta, "art_of_war_librivox")
    assert len(sections) == 7
    assert sections[0]["title"].startswith("1 Laying Plans")
    assert sections[0]["url"].endswith(".mp3") and "art_of_war_librivox" in sections[0]["url"]
    assert sections[0]["duration"] > 300


def test_archive_search_rows_become_audiobooks():
    data = {"response": {"docs": [
        {"identifier": "art_of_war_librivox", "title": "The Art of War", "creator": "Sun Tzu", "downloads": 5},
        {"identifier": "x", "title": "Two", "creator": ["A", "B"]},
        {"title": "no identifier"},
    ]}}
    items = explore.parse_archive_search(data)
    assert [it["id"] for it in items] == ["art_of_war_librivox", "x"]
    assert items[1]["author"] == "A"
    assert items[0]["cover"].endswith("/services/img/art_of_war_librivox")


def test_gutenberg_record_gives_subjects_and_related_indexes():
    raw = sample("explore_gutenberg_record.opds")
    subjects = explore.parse_gutenberg_subjects(raw)
    assert "Love stories" in subjects
    related = explore.parse_gutenberg_related(raw)
    assert related and related[0].startswith("/ebooks/author/")
    assert any("/ebooks/subject/" in r for r in related)
    assert len(related) <= 4


def test_seconds_accepts_numbers_and_clock_strings():
    assert explore._seconds(1132) == 1132.0
    assert explore._seconds("1132") == 1132.0
    assert explore._seconds("08:26") == 506.0
    assert explore._seconds("1:02:03") == 3723.0
    assert explore._seconds("") == 0.0


def test_author_key_strips_honorifics_and_life_dates():
    assert explore._author_key("Sir Arthur Conan Doyle") == "Arthur Conan Doyle"
    assert explore._author_key("Jane Austen (1775-1817)") == "Jane Austen"
    assert explore._author_key("") == ""


# ---------------------------------------------------------------- de-duplication


def test_dedupe_items_keeps_one_row_per_catalogue_id():
    items = [{"source": "gutenberg", "id": "1", "title": "A"},
             {"source": "gutenberg", "id": "1", "title": "A again"},
             {"source": "gutenberg", "id": "2", "title": "B"},
             {"source": "standard", "id": "1", "title": "C"}]
    out = explore.dedupe_items(items)
    assert [(it["source"], it["id"]) for it in out] == [("gutenberg", "1"), ("gutenberg", "2"), ("standard", "1")]
    assert out[0]["title"] == "A"


def test_mix_lists_round_robins_and_drops_the_source_book():
    author = [{"gid": 1, "title": "Emma", "author": "Jane Austen"},
              {"gid": 2, "title": "Pride and Prejudice", "author": "Jane Austen"},
              {"gid": 3, "title": "Emma", "author": "Jane Austen"}]
    subject = [{"gid": 4, "title": "Middlemarch", "author": "George Eliot"},
               {"gid": 5, "title": "Jane Eyre", "author": "Charlotte Bronte"}]
    out = explore.mix_lists([author, subject], limit=4, drop_gid=2, drop_title="Pride and Prejudice")
    assert [it["gid"] for it in out] == [1, 4, 5]
    assert len({it["title"] for it in out}) == 3


# ---------------------------------------------------------------- routes


@pytest.fixture()
def client(tmp_path, monkeypatch):
    monkeypatch.setenv("LORELEI_DATA", str(tmp_path / "data"))
    web = tmp_path / "web"
    web.mkdir()
    (web / "index.html").write_text("<!doctype html><title>shell</title>")
    monkeypatch.setenv("LORELEI_WEB", str(web))
    monkeypatch.setenv("FISH_API_KEY", "test-key")
    monkeypatch.setenv("LORELEI_FEATURES", "explore")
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
    from lorelei.features import explore as fresh
    importlib.reload(fresh)
    with TestClient(server.app) as c:
        yield c


def audiobook_doc(client, sections, title="A Book"):
    from lorelei import kit
    blocks = [kit.extract.Block("h", "Chapters")] + [kit.extract.Block("h", s["title"]) for s in sections]
    d = kit.extract.Doc(title=title, author="An Author", kind="audiobook", source="https://example.org/ab",
                        chapters=[kit.extract.Chapter("Chapters", blocks)])
    return kit.save_new_doc(d, {"explore_source": "librivox", "sections": sections, "librivox_id": "",
                                "total_seconds": sum(s["duration"] for s in sections), "subjects": ["War"]})


SECTIONS = [{"title": "One", "url": "https://archive.org/download/x/one.mp3", "duration": 300.0, "readers": ["R"]},
            {"title": "Two", "url": "https://archive.org/download/x/two.mp3", "duration": 240.0, "readers": []}]


def test_home_is_cached_for_an_hour(client, monkeypatch):
    calls = {"n": 0}

    async def fake_home():
        calls["n"] += 1
        return {"shelves": [{"id": "popular", "title": "Popular", "items": []}], "genres": [], "at": 0.0}

    monkeypatch.setattr(explore, "build_home", fake_home)
    monkeypatch.setattr(explore, "_cache", {})
    first = client.get("/api/explore/home").json()
    second = client.get("/api/explore/home").json()
    assert first == second and calls["n"] == 1
    assert first["shelves"][0]["id"] == "popular"


def test_home_survives_one_dead_source(client, monkeypatch):
    async def boom(*a, **k):
        raise explore.HTTPException(502, "down")

    async def ok(*a, **k):
        return [{"source": "standard", "id": "/ebooks/a/b", "title": "T", "author": "A", "cover": ""}]

    monkeypatch.setattr(explore, "_cache", {})
    monkeypatch.setattr(explore, "_gb_shelf", boom)
    monkeypatch.setattr(explore, "_gb_genre", boom)
    monkeypatch.setattr(explore, "_standard_new", ok)
    monkeypatch.setattr(explore, "_audiobooks", boom)
    shelves = client.get("/api/explore/home").json()["shelves"]
    assert len(shelves) >= 10
    quiet = [s for s in shelves if s["id"] != "standard"]
    assert all(s["items"] == [] and s["note"] for s in quiet)
    assert next(s for s in shelves if s["id"] == "standard")["items"]


def test_adding_a_book_that_is_already_in_the_library_does_not_download_again(client, monkeypatch):
    from lorelei import kit
    d = kit.extract.Doc(title="Existing", kind="epub", chapters=[kit.extract.Chapter("T", [kit.extract.Block("p", "Hello there.")])])
    d.source = "https://www.gutenberg.org/ebooks/4242"
    row = kit.save_new_doc(d, {})

    async def no_network(*a, **k):
        raise AssertionError("the server fetched the book again")

    monkeypatch.setattr(explore, "_get", no_network)
    got = client.post("/api/explore/add", json={"source": "gutenberg", "id": "4242"}).json()
    assert got["existing"] is True and got["doc"]["id"] == row["id"]


def test_audiobook_sections_and_resume_position(client):
    row = audiobook_doc(client, SECTIONS)
    got = client.get(f"/api/explore/audiobook/{row['id']}").json()
    assert got["total"] == 540.0
    assert [s["title"] for s in got["sections"]] == ["One", "Two"]
    assert got["position"] == {"section": 0, "seconds": 0.0, "updated": None}

    saved = client.post(f"/api/explore/audiobook/{row['id']}/position", json={"section": 1, "seconds": 12.5}).json()
    assert saved["section"] == 1 and saved["seconds"] == 12.5
    again = client.get(f"/api/explore/audiobook/{row['id']}").json()["position"]
    assert again["section"] == 1 and again["seconds"] == 12.5

    # out of range values are clamped, never stored as garbage
    clamp = client.post(f"/api/explore/audiobook/{row['id']}/position", json={"section": 99, "seconds": -4}).json()
    assert clamp["section"] == 1 and clamp["seconds"] == 0.0


def test_audiobook_audio_redirects_and_rejects_a_bad_chapter(client):
    row = audiobook_doc(client, SECTIONS)
    r = client.get(f"/api/explore/audiobook/{row['id']}/0/audio", follow_redirects=False)
    assert r.status_code == 307
    assert r.headers["location"] == SECTIONS[0]["url"]
    assert client.get(f"/api/explore/audiobook/{row['id']}/9/audio").status_code == 404


def test_audiobook_route_refuses_a_text_document(client):
    from lorelei import kit
    d = kit.extract.Doc(title="Text", kind="epub", chapters=[kit.extract.Chapter("T", [kit.extract.Block("p", "Some words here.")])])
    row = kit.save_new_doc(d, {})
    assert client.get(f"/api/explore/audiobook/{row['id']}").status_code == 400


def test_search_validates_source_and_query(client):
    assert client.get("/api/explore/search", params={"q": ""}).status_code == 400
    assert client.get("/api/explore/search", params={"q": "x", "source": "napster"}).status_code == 400


def test_similar_uses_the_stored_author_and_subjects(client, monkeypatch):
    from lorelei import kit
    d = kit.extract.Doc(title="A Study", kind="epub", chapters=[kit.extract.Chapter("T", [kit.extract.Block("p", "Words.")])])
    d.author = "Sir Arthur Conan Doyle"
    row = kit.save_new_doc(d, {"explore_source": "standard", "subjects": ["Detective"]})
    seen = []

    async def fake_shelf(c, *, query=None, **kw):
        seen.append(query)
        return [{"source": "gutenberg", "id": "1", "gid": 1, "title": "Other", "author": "X", "cover": ""}]

    monkeypatch.setattr(explore, "_gb_shelf", fake_shelf)
    monkeypatch.setattr(explore, "_cache", {})
    got = client.get(f"/api/explore/similar/{row['id']}").json()
    assert got["by"]["author"] == "Arthur Conan Doyle"
    assert seen and any('subject:"Detective"' == q for q in seen)
    assert [it["gid"] for it in got["items"]] == [1]
