"""Sources: URL detection, chapter splitting, HTML cleaning, feeds, threads and the import routes.

Every network call is mocked at ``sources.get`` / ``sources.get_json``; nothing here leaves the machine.
"""
from __future__ import annotations

import importlib
import json
import time

import pytest
from fastapi.testclient import TestClient

from lorelei.features import sources


class Resp:
    """The little bit of httpx.Response the adapters use."""

    def __init__(self, body=b"", status=200, ctype="text/html; charset=utf-8", url="https://example.com/"):
        self.content = body.encode() if isinstance(body, str) else body
        self.status_code = status
        self.headers = {"content-type": ctype}
        self.url = url

    @property
    def text(self):
        return self.content.decode("utf-8", "ignore")

    def json(self):
        return json.loads(self.content)


@pytest.fixture()
def client(tmp_path, monkeypatch):
    monkeypatch.setenv("LORELEI_DATA", str(tmp_path / "data"))
    web = tmp_path / "web"
    web.mkdir()
    (web / "index.html").write_text("<!doctype html><title>shell</title>")
    monkeypatch.setenv("LORELEI_WEB", str(web))
    monkeypatch.setenv("FISH_API_KEY", "test-key")
    monkeypatch.setenv("LORELEI_FEATURES", "sources")
    monkeypatch.setenv("LORELEI_SOURCES_NOREFRESH", "1")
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


def wait_job(c, job_id, tries=200):
    for _ in range(tries):
        j = c.get(f"/api/jobs/{job_id}").json()
        if j["status"] in ("done", "error"):
            return j
        time.sleep(0.02)
    raise AssertionError(f"job {job_id} never finished")


# ---------------------------------------------------------------- detection

DETECT = [
    ("https://en.wikipedia.org/wiki/Lorelei", "wikipedia"),
    ("https://de.wikipedia.org/wiki/Loreley", "wikipedia"),
    ("https://slowseeing.substack.com/p/what-is-an-essay", "substack"),
    ("https://www.slowseeing.in/p/what-is-an-essay", "substack"),
    ("https://docs.google.com/document/d/abc123/edit", "gdocs"),
    ("https://docs.google.com/document/d/e/2PACX-1vabc/pub", "gdocs"),
    ("https://archiveofourown.org/works/12345/chapters/1", "ao3"),
    ("https://www.royalroad.com/fiction/21220/mother-of-learning", "royalroad"),
    ("https://www.fanfiction.net/s/1/1/", "fanfiction"),
    ("https://www.wattpad.com/story/8351907-mr-romance", "wattpad"),
    ("https://x.com/jack/status/20", "x"),
    ("https://twitter.com/jack/status/20?s=20", "x"),
    ("https://news.ycombinator.com/item?id=1", "hn"),
    ("https://old.reddit.com/r/programming/comments/1/x/", "reddit"),
    ("https://simonwillison.net/atom/everything/", "feed"),
    ("https://example.com/feed.xml", "feed"),
    ("https://example.com/blog/rss/", "feed"),
    ("https://example.com/an-article", "web"),
    ("example.com/an-article", "web"),
]


@pytest.mark.parametrize("url,kind", DETECT)
def test_detection_by_url(url, kind):
    assert sources.detect(sources.normalize_url(url))["id"] == kind


def test_unsupported_links_are_refused_before_any_fetch():
    with pytest.raises(Exception):
        sources.normalize_url("not a link at all")


# ---------------------------------------------------------------- chapters and cleaning

def blk(kind, text, **kw):
    return sources.Block(kind, text, **kw)


def test_chapter_split_breaks_at_headings_with_body_and_keeps_a_titled_first_chapter():
    blocks = [blk("p", "Opening words."), blk("h", "Second part"), blk("p", "More words."),
              blk("h", "Third part"), blk("p", "Last words."), blk("h", "Empty tail")]
    chapters = sources.split_chapters(blocks, "The Whole")
    assert [c.title for c in chapters] == ["The Whole", "Second part", "Third part"]
    assert chapters[0].blocks[0].text == "Opening words."
    assert all(any(b.kind != "h" for b in c.blocks) for c in chapters)


def test_html_cleaning_drops_scripts_navigation_figures_and_note_markers():
    raw = """<html><body>
      <nav>menu</nav><script>alert(1)</script>
      <h2>First part</h2>
      <p>The Lorelei ( / ˈ l ɒr ə l aɪ / LORR -ə-ly ; German : Loreley , pronounced [ ˈloːʁəlaɪ ] ) is a rock.<sup>[1]</sup></p>
      <figure><img src="x.jpg"><figcaption>a picture</figcaption></figure>
      <blockquote>Quoted words.</blockquote>
      <ul><li>One item</li><li>Two item</li></ul>
      <p>Last line.</p>
    </body></html>"""
    blocks = sources.blocks_from(sources._soup(raw))
    texts = [b.text for b in blocks]
    assert "menu" not in texts and not any("alert" in t for t in texts)
    assert "a picture" not in texts and not any("[1]" in t for t in texts)
    assert not any("ˈ" in t or "pronounced" in t for t in texts), texts
    assert [b.kind for b in blocks] == ["h", "p", "q", "p", "p", "p"]
    assert blocks[3].text == "One item" and blocks[5].text == "Last line."


def test_plain_text_fragments_still_become_paragraphs():
    blocks = sources._html_blocks("A first thought.\n\nA second thought.")
    assert [b.text for b in blocks] == ["A first thought.", "A second thought."]


WIKI_HTML = """<html><body>
  <section><table class="infobox"><tr><td>Infobox noise</td></tr></table>
    <p>The <b>Lorelei</b> is a rock on the Rhine.</p></section>
  <section><h2>Etymology</h2><p>The name comes from <i>lureln</i>.</p>
    <ul><li>First claim</li><li>Second claim</li></ul></section>
  <section><h2>References</h2><p>Reference text that must not be read.</p></section>
  <section><h2>External links</h2><p>Link farm.</p></section>
</body></html>"""


def test_wikipedia_uses_sections_as_chapters_and_drops_references_and_infobox(monkeypatch):
    monkeypatch.setattr(sources, "get", lambda url, **kw: Resp(WIKI_HTML))
    imp = sources.fetch_wikipedia("https://en.wikipedia.org/wiki/Lorelei", {})
    doc = imp.doc
    assert doc.title == "Lorelei" and doc.author == "Wikipedia"
    assert [c.title for c in doc.chapters] == ["Lorelei", "Etymology"]
    joined = " ".join(b.text for c in doc.chapters for b in c.blocks)
    assert "Infobox noise" not in joined and "Reference text" not in joined and "Link farm" not in joined
    assert "First claim" in joined


# ---------------------------------------------------------------- feeds

ATOM = """<?xml version="1.0" encoding="utf-8"?>
<feed xmlns="http://www.w3.org/2005/Atom"><title>Test Feed</title>
  <entry><title>Older</title><link rel="alternate" href="https://example.com/1"/>
    <published>2025-12-01T10:00:00+00:00</published><content type="html">&lt;p&gt;Old body&lt;/p&gt;</content></entry>
  <entry><title>Newer</title><link href="https://example.com/2"/>
    <published>2025-12-02T10:00:00+00:00</published><content type="html">&lt;p&gt;New body&lt;/p&gt;</content></entry>
</feed>"""

RSS = """<?xml version="1.0"?><rss version="2.0"><channel><title>RSS Feed</title>
  <item><title>One</title><link>https://example.com/a</link>
    <pubDate>Mon, 01 Dec 2025 10:00:00 GMT</pubDate><description>Body one</description></item>
  <item><title>Two</title><link>https://example.com/b</link>
    <pubDate>Tue, 02 Dec 2025 10:00:00 GMT</pubDate>
    <description><![CDATA[<p>Body <b>two</b></p>]]></description></item>
</channel></rss>"""


def test_atom_and_rss_feeds_parse_with_newest_first():
    atom = sources.parse_feed(ATOM.encode())
    assert atom["title"] == "Test Feed"
    assert [i["title"] for i in atom["items"]] == ["Newer", "Older"]
    assert atom["items"][0]["link"] == "https://example.com/2"
    assert atom["items"][0]["ts"] > atom["items"][1]["ts"] > 0

    rss = sources.parse_feed(RSS.encode())
    assert rss["title"] == "RSS Feed"
    assert [i["title"] for i in rss["items"]] == ["Two", "One"]
    assert "<b>two</b>" in rss["items"][0]["html"]


def test_feed_import_limits_items_and_keeps_each_item_a_chapter(monkeypatch):
    monkeypatch.setattr(sources, "get", lambda url, **kw: Resp(ATOM, ctype="application/atom+xml"))
    imp = sources.fetch_feed("https://example.com/atom", {"chapters": 1})
    assert imp.doc.title == "Test Feed"
    assert [c.title for c in imp.doc.chapters] == ["Newer"]
    assert imp.extra["sources"]["items"] == 1


def test_feed_items_mode_makes_one_document_per_item(monkeypatch):
    monkeypatch.setattr(sources, "get", lambda url, **kw: Resp(ATOM, ctype="application/atom+xml"))
    imp = sources.fetch_feed("https://example.com/atom", {"chapters": 2, "mode": "items"})
    assert imp.doc.title == "Newer"
    assert [d.title for d in imp.more_docs] == ["Older"]


def test_a_feed_with_no_items_says_so(monkeypatch):
    monkeypatch.setattr(sources, "get", lambda url, **kw: Resp("<rss version='2.0'><channel><title>Empty</title></channel></rss>"))
    with pytest.raises(sources.ImportError_, match="no items"):
        sources.fetch_feed("https://example.com/feed.xml", {})


# ---------------------------------------------------------------- X threads

def test_x_thread_keeps_only_the_author_and_orders_by_time(monkeypatch):
    status = {"id": "2", "text": "Second post", "created_timestamp": 200, "author": {"screen_name": "ann", "name": "Ann"}}
    thread = [
        {"id": "2", "text": "Second post", "created_timestamp": 200, "author": {"screen_name": "ann"}},
        {"id": "1", "text": "First post", "created_timestamp": 100, "author": {"screen_name": "ann"}},
        {"id": "3", "text": "A reply by someone else", "created_timestamp": 300, "author": {"screen_name": "bob"}},
    ]
    monkeypatch.setattr(sources, "get_json", lambda url, **kw: {"status": status, "thread": thread})
    imp = sources.fetch_x("https://x.com/ann/status/2", {})
    assert len(imp.doc.chapters) == 2
    assert [c.blocks[0].text for c in imp.doc.chapters] == ["First post", "Second post"]
    assert imp.doc.author == "Ann"


def test_x_post_walks_up_its_own_reply_chain_when_there_is_no_thread(monkeypatch):
    first = {"id": "1", "text": "First post", "created_timestamp": 100, "author": {"screen_name": "ann", "name": "Ann"}}
    second = {"id": "2", "text": "Second post", "created_timestamp": 200, "replying_to_status": "1",
              "author": {"screen_name": "ann", "name": "Ann"}}

    def fake(url, **kw):
        return {"status": first if url.endswith("/1") else second}

    monkeypatch.setattr(sources, "get_json", fake)
    imp = sources.fetch_x("https://x.com/ann/status/2", {})
    assert [c.blocks[0].text for c in imp.doc.chapters] == ["First post", "Second post"]


# ---------------------------------------------------------------- routes

def test_supported_marks_the_sites_that_refuse_this_server(client):
    d = client.get("/api/sources/supported").json()
    by_id = {s["id"]: s for s in d["sources"]}
    assert by_id["wikipedia"]["blocked"] is False
    for key in ("reddit", "ao3", "royalroad", "fanfiction"):
        assert by_id[key]["blocked"] is True
        assert "blocks this server" in by_id[key]["message"]
    assert by_id["substack"]["blocked"] is False  # custom domains answer; substack.com is refused per URL
    assert set(d["blocked"]) >= {"reddit", "ao3", "royalroad", "fanfiction"}


def test_detect_reports_substack_dot_com_as_blocked_but_its_custom_domain_as_usable(client):
    blocked = client.get("/api/sources/detect", params={"url": "https://x.substack.com/p/a-post"}).json()
    assert blocked["source"]["id"] == "substack" and blocked["blocked"] is True
    usable = client.get("/api/sources/detect", params={"url": "https://www.example.com/p/a-post"}).json()
    assert usable["source"]["id"] == "substack" and usable["blocked"] is False


def test_import_of_a_blocked_site_is_refused_with_a_clear_message(client):
    r = client.post("/api/sources/import", json={"url": "https://old.reddit.com/r/x/comments/1/"})
    assert r.status_code == 422
    assert "blocks this server" in r.json()["detail"] and "Reddit" in r.json()["detail"]


def test_import_route_stores_the_document_and_the_job_finishes(client, monkeypatch):
    def fake_wikipedia(url, opts):
        return sources.Import(sources.Doc(title="A Wiki Page", author="Wikipedia", kind="url", source=url,
                                          chapters=[sources.Chapter("A Wiki Page", [sources.Block("p", "Some words.")])]),
                              {"sources": {"kind": "wikipedia", "url": url, "chapters": 1}})

    monkeypatch.setitem(sources.FETCH, "wikipedia", fake_wikipedia)
    r = client.post("/api/sources/import", json={"url": "https://en.wikipedia.org/wiki/Thing"})
    assert r.status_code == 200, r.text
    job = wait_job(client, r.json()["job"])
    assert job["status"] == "done", job
    doc_id = job["result"]
    doc = client.get(f"/api/docs/{doc_id}").json()
    assert doc["doc"]["title"] == "A Wiki Page"
    assert doc["doc"]["extra"]["sources"]["kind"] == "wikipedia"
    assert len(doc["chapters"]) == 1


def test_import_more_appends_chapters_and_advances_the_cursor(client, monkeypatch):
    first = sources.Doc(title="Novel", kind="url", chapters=[sources.Chapter("One", [sources.Block("p", "Chapter one.")])])
    row = sources.kit.save_new_doc(first, {"sources": {"kind": "webnovel", "adapter": "royalroad",
                                                       "url": "https://example.com/f/1", "toc": [
                                                           {"title": "One", "url": "u1"}, {"title": "Two", "url": "u2"},
                                                           {"title": "Three", "url": "u3"}],
                                                       "next": 1, "total": 3}})
    monkeypatch.setattr(sources, "fetch_more", lambda url, toc, start, count, kind: (
        [sources.Chapter("Two", [sources.Block("p", "Chapter two.")])], 1))
    r = client.post("/api/sources/more", json={"doc": row["id"]})
    assert r.status_code == 200, r.text
    job = wait_job(client, r.json()["job"])
    assert job["status"] == "done", job
    doc = client.get(f"/api/docs/{row['id']}").json()
    assert [c["title"] for c in doc["chapters"]] == ["One", "Two"]
    assert doc["doc"]["extra"]["sources"]["next"] == 2
    # segments still point at the right paragraphs after the append
    for seg in doc["segments"]:
        para = doc["paras"][seg["para"]]
        assert para["text"][seg["o"]:seg["o"] + seg["n"]] == seg["text"] if "text" in seg else True
    assert doc["segments"][-1]["para"] >= 1


def test_follow_refresh_and_unfollow_a_feed(client, monkeypatch):
    monkeypatch.setattr(sources, "get", lambda url, **kw: Resp(ATOM, ctype="application/atom+xml"))
    r = client.post("/api/sources/feeds", json={"url": "https://example.com/atom"})
    assert r.status_code == 200, r.text
    assert r.json()["title"] == "Test Feed"
    assert client.post("/api/sources/feeds", json={"url": "https://example.com/atom"}).status_code == 409

    feeds = client.get("/api/sources/feeds").json()["feeds"]
    assert len(feeds) == 1 and feeds[0]["mode"] == "digest"

    job = wait_job(client, client.post("/api/sources/feeds/refresh", json={}).json()["job"])
    assert job["status"] == "done" and job["result"] == "1 document imported"
    feeds = client.get("/api/sources/feeds").json()["feeds"]
    assert feeds[0]["last_seen"] > 0

    again = wait_job(client, client.post("/api/sources/feeds/refresh", json={}).json()["job"])
    assert again["result"] == "0 documents imported"

    docs = client.get("/api/library").json()["items"]
    assert [d["title"] for d in docs] == ["Test Feed"]

    assert client.delete("/api/sources/feeds", params={"url": "https://example.com/atom"}).status_code == 200
    assert client.get("/api/sources/feeds").json()["feeds"] == []
    assert client.delete("/api/sources/feeds", params={"url": "https://example.com/atom"}).status_code == 404


def test_following_a_blocked_site_is_refused(client, monkeypatch):
    def boom(url, **kw):
        raise sources.Blocked("Reddit", "HTTP 403")

    monkeypatch.setattr(sources, "get", boom)
    r = client.post("/api/sources/feeds", json={"url": "https://old.reddit.com/r/x/.rss"})
    assert r.status_code == 422
