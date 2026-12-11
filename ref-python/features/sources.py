"""Sources: smart importers for the places ElevenReader reads.

One import route that recognises the site, uses a small adapter for it and falls back to
``kit.extract.from_url`` for everything else. Adapters are polite: they identify themselves as
``extract.BOT_UA``, wait between chapter requests, and stop at the first bot wall instead of
trying to get around it. A site that refuses this server is reported as blocked, never evaded.

Followed feeds live in ``sources_feeds`` and are refreshed every six hours by a background task.
"""
from __future__ import annotations

import asyncio
import contextlib
import html as html_lib
import logging
import os
import re
import time
import xml.etree.ElementTree as ET
from dataclasses import dataclass, field
from datetime import datetime, timezone
from email.utils import parsedate_to_datetime
from urllib.parse import quote, unquote, urlparse

import httpx
from bs4 import BeautifulSoup
from fastapi import APIRouter, HTTPException

from .. import kit

TITLE = "Sources"
WEB = True
WEB_CSS = True

SCHEMA = """
create table if not exists sources_feeds (
  url text primary key, title text not null default '', mode text not null default 'digest',
  last_seen real not null default 0, added real not null
);
"""

router = APIRouter(prefix="/api/sources")
log = logging.getLogger("lorelei.sources")

UA = kit.extract.BOT_UA
MAX_CHAPTERS = 60
DEFAULT_FEED_ITEMS = 10
REFRESH_SECONDS = 6 * 3600
FIRST_REFRESH_DELAY = 120
CHAPTER_PAUSE = 0.6  # seconds between chapter requests; a novel import must not hammer a site

Block = kit.extract.Block
Chapter = kit.extract.Chapter
Doc = kit.extract.Doc
ImportError_ = kit.extract.ImportError_
clean = kit.extract.clean


def _text(el) -> str:
    """Clean text of a tag, or "" when the tag is missing."""
    return _polish(el.get_text("")) if el is not None else ""


_IPA = re.compile(r"\[[^\]]{0,120}[ːəɪʊʁɐɛɔæʃʒθðŋ][^\]]{0,120}\]")
_SLASH_IPA = re.compile(r"/[^/()]{0,80}[ːəɪʊʁɐɛɔæʃʒθðŋˈˌ][^/()]{0,80}/")
_PAREN_IPA = re.compile(r"\([^()]{0,240}(?:pronounced|[ːəɪʊʁɐɛɔæʃʒθðŋ])[^()]{0,240}\)")


def _polish(text: str) -> str:
    """Strip pronunciation clutter and the stray spaces that inline tags leave before punctuation."""
    t = clean(text)
    t = _PAREN_IPA.sub("", t)
    t = _SLASH_IPA.sub("", t)
    t = _IPA.sub("", t)
    t = re.sub(r"\(\s*[;,]?\s*\)", "", t)
    t = re.sub(r"\s+([,.;:!?)\]])", r"\1", t)
    t = t.replace("( ", "(").replace(" )", ")")
    return re.sub(r"\s{2,}", " ", t).strip()


class Blocked(ImportError_):
    """The site refused this server (bot wall, 403/429). Shown to the user, never worked around."""

    def __init__(self, site: str, detail: str):
        self.site = site
        self.detail = detail
        super().__init__(f"{site} blocks this server ({detail}). Lorelei does not try to get around that.")


# ---------------------------------------------------------------- HTTP

def _client(**kw) -> httpx.Client:
    headers = {"User-Agent": UA, "Accept-Language": "en", "Accept": "*/*"}
    return httpx.Client(follow_redirects=True, timeout=30, headers=headers, **kw)


def _bot_wall(r: httpx.Response) -> bool:
    if r.status_code in (403, 429):
        return True
    if r.status_code == 503:
        head = (r.text or "")[:3000].lower()
        return "just a moment" in head or "challenge-platform" in head or "cf-chl" in head
    return False


def get(url: str, *, raise_for=(403, 429, 503), timeout: float = 30) -> httpx.Response:
    """One polite GET. Raises Blocked on a bot wall, ImportError_ on any other error status."""
    try:
        with _client() as c:
            r = c.get(url, timeout=timeout)
    except httpx.TransportError as exc:
        raise ImportError_(f"That site did not answer ({type(exc).__name__}).") from exc
    if raise_for and (r.status_code in raise_for or _bot_wall(r)):
        raise Blocked(_site_name(url), f"HTTP {r.status_code}")
    if r.status_code >= 400:
        raise ImportError_(f"That link answered HTTP {r.status_code}.")
    if _bot_wall(r):
        raise Blocked(_site_name(url), "bot check")
    return r


def get_json(url: str, **kw) -> dict:
    r = get(url, **kw)
    try:
        return r.json()
    except ValueError as exc:
        raise ImportError_("That service answered with something other than JSON.") from exc


# ---------------------------------------------------------------- detection

FEED_HINT = re.compile(r"(\.(rss|atom|xml)$|/(feed|rss|atom)(/|$)|/feeds?/|format=rss|feed=)", re.I)

ADAPTERS: dict[str, dict] = {
    "wikipedia": {"name": "Wikipedia", "example": "https://en.wikipedia.org/wiki/Lorelei",
                  "note": "Each section becomes a chapter; infoboxes, tables and references are dropped."},
    "substack": {"name": "Substack", "example": "https://www.slowseeing.in/p/what-is-an-essay",
                 "note": "The post's own text, with its headings as chapter breaks."},
    "gdocs": {"name": "Google Docs", "example": "https://docs.google.com/document/d/e/2PACX-1vSn1zSNNO5is_6Wc-0V7XTCxOBuhPAu63pJ-NCUrTlqDu8KCtL5k3D3xm3JLa1kmE6-b4X9eCJahTgb/pub",
              "note": "Docs published to the web, or shared with anyone who has the link."},
    "ao3": {"name": "Archive of Our Own", "example": "https://archiveofourown.org/works/12345",
            "note": "Whole works, every chapter, from the EPUB or the work page."},
    "royalroad": {"name": "Royal Road", "example": "https://www.royalroad.com/fiction/21220/mother-of-learning",
                  "note": "Table of contents into chapters, 60 at a time."},
    "fanfiction": {"name": "FanFiction", "example": "https://www.fanfiction.net/s/1/1/",
                   "note": "Every chapter from the story's chapter list."},
    "wattpad": {"name": "Wattpad", "example": "https://www.wattpad.com/story/8351907",
                "note": "Every part of a story, in order."},
    "feed": {"name": "RSS or Atom feed", "example": "https://simonwillison.net/atom/everything/",
             "note": "Items become chapters, or one document each. Follow a feed to keep importing."},
    "x": {"name": "X thread", "example": "https://x.com/jack/status/20",
          "note": "A post, or the whole thread by its author, in order."},
    "hn": {"name": "Hacker News", "example": "https://news.ycombinator.com/item?id=1",
           "note": "The story and its top comments."},
    "reddit": {"name": "Reddit", "example": "https://old.reddit.com/r/programming/comments/1/",
               "note": "A post and its comments."},
    "web": {"name": "Web page", "example": "https://example.com/article",
            "note": "Anything else: read like a normal link."},
}

# Verified against this server on 2026-12-10. Runtime refusals override these for the session.
BLOCKED_DEFAULT: dict[str, str] = {
    "reddit": "HTTP 403",
    "ao3": "HTTP 429",
    "royalroad": "HTTP 403 (Cloudflare)",
    "fanfiction": "HTTP 403 (Cloudflare)",
}


def _site_name(url: str) -> str:
    host = (urlparse(url).hostname or "").lower()
    for key, meta in ADAPTERS.items():
        if key != "web" and _host_matches(key, host, urlparse(url).path):
            return meta["name"]
    return host.removeprefix("www.") or "That site"


def _host_matches(key: str, host: str, path: str) -> bool:
    if key == "wikipedia":
        return host.endswith("wikipedia.org") and "/wiki/" in path
    if key == "substack":
        return host.endswith("substack.com") and "/p/" in path
    if key == "gdocs":
        return host == "docs.google.com" and path.startswith("/document/")
    if key == "ao3":
        return host.endswith("archiveofourown.org") and "/works/" in path
    if key == "royalroad":
        return host.endswith("royalroad.com") and "/fiction/" in path
    if key == "fanfiction":
        return host.endswith("fanfiction.net") and "/s/" in path
    if key == "wattpad":
        return host.endswith("wattpad.com") and "/story/" in path
    if key == "x":
        return host.endswith(("x.com", "twitter.com")) and "/status/" in path
    if key == "hn":
        return host == "news.ycombinator.com" and path == "/item"
    if key == "reddit":
        return host.endswith("reddit.com") and "/comments/" in path
    if key == "feed":
        return bool(FEED_HINT.search(path or "")) or bool(FEED_HINT.search(host or ""))
    return False


def normalize_url(url: str) -> str:
    url = (url or "").strip()
    if not url:
        raise HTTPException(400, "Paste a link first.")
    if not re.match(r"^https?://", url, re.I):
        if re.match(r"^[\w.-]+\.[a-z]{2,}(/|$)", url, re.I):
            url = "https://" + url
        else:
            raise HTTPException(400, "That does not look like a link.")
    return url


def detect(url: str) -> dict:
    """Which adapter handles this URL. Pure: no network."""
    p = urlparse(url)
    host = (p.hostname or "").lower()
    path = p.path or ""
    order = ("x", "hn", "wikipedia", "substack", "gdocs", "ao3", "royalroad", "fanfiction", "wattpad", "reddit", "feed")
    for key in order:
        if _host_matches(key, host, path):
            return {"id": key, **ADAPTERS[key]}
    # A publication on its own domain keeps Substack's /p/<slug> shape; the adapter asks its API.
    if re.match(r"^/p/[\w-]+", path):
        return {"id": "substack", **ADAPTERS["substack"]}
    return {"id": "web", **ADAPTERS["web"]}


def _runtime_blocks() -> dict[str, dict]:
    return kit.kv_get("sources", "blocked", {}) or {}


def _blocked(key: str, detail: str) -> dict:
    return {"blocked": True, "detail": detail,
            "message": f"{ADAPTERS.get(key, {}).get('name', key)} blocks this server ({detail}). "
                       "Lorelei does not try to get around that."}


def status_for(key: str, url: str = "") -> dict:
    """{blocked, detail, message} for one adapter, with this server's live refusals folded in."""
    host = (urlparse(url).hostname or "").lower() if url else ""
    if key == "substack":
        # Cloudflare refuses httpx on *.substack.com; a publication's own domain answers normally.
        if host.endswith("substack.com"):
            return _blocked(key, "HTTP 403 (Cloudflare)")
        return {"blocked": False, "detail": "substack.com addresses are blocked from this server; "
                                            "a publication's own domain works",
                "message": ""}
    runtime = _runtime_blocks().get(key)
    if runtime:
        return _blocked(key, runtime.get("detail", "refused"))
    if key in BLOCKED_DEFAULT:
        return _blocked(key, BLOCKED_DEFAULT[key])
    return {"blocked": False, "detail": "", "message": ""}


def record_blocked(key: str, detail: str) -> None:
    if key not in ADAPTERS or key in ("web", "substack"):
        return
    data = _runtime_blocks()
    data[key] = {"detail": detail[:120], "at": time.time()}
    kit.kv_set("sources", "blocked", data)


# ---------------------------------------------------------------- HTML helpers

_DROP = ("script", "style", "nav", "footer", "header", "aside", "form", "noscript", "svg", "iframe",
         "figure", "button", "input", "select", "sup")
_HEAD = ("h1", "h2", "h3", "h4")


def _soup(raw: bytes | str) -> BeautifulSoup:
    return BeautifulSoup(raw, "lxml")


def _tidy(soup, extra_drop: str = "") -> None:
    for tag in _DROP:
        for el in soup.find_all(tag):
            el.decompose()
    if extra_drop:
        for el in soup.select(extra_drop):
            el.decompose()


def blocks_from(root, *, drop: str = "") -> list[Block]:
    """Headings, paragraphs, quotes and list items from an element, in reading order."""
    if drop:
        for el in root.select(drop):
            el.decompose()
    for tag in _DROP:
        for el in root.find_all(tag):
            el.decompose()
    out: list[Block] = []
    for el in root.find_all([*_HEAD, "p", "blockquote", "li", "pre"]):
        if el.name == "p" and el.find_parent(["blockquote", "li"]):
            continue
        if el.name == "li" and el.find_parent("li"):
            continue
        text = _text(el)
        if not text or len(text) < 2:
            continue
        if el.name in _HEAD:
            out.append(Block("h", text))
        elif el.name == "blockquote":
            out.append(Block("q", text))
        elif el.name == "pre":
            out.append(Block("p", text, skip=True))
        else:
            out.append(Block("p", text))
    return out


def split_chapters(blocks: list[Block], title: str) -> list[Chapter]:
    """Split at headings that already have body text under them (h1/h2/h3)."""
    chapters: list[Chapter] = []
    cur = Chapter(title, [])
    for b in blocks:
        if b.kind == "h" and any(x.kind != "h" for x in cur.blocks):
            chapters.append(cur)
            cur = Chapter(b.text[:90], [b])
        elif b.kind == "h" and not cur.blocks:
            cur = Chapter(b.text[:90], [b])
        else:
            cur.blocks.append(b)
    if cur.blocks:
        chapters.append(cur)
    return [c for c in chapters if any(b.kind != "h" for b in c.blocks)] or chapters


def _paragraphs(text: str) -> list[Block]:
    return [Block("p", p) for p in (clean(x) for x in re.split(r"\n\s*\n", text or "")) if p]


def _html_blocks(raw: str) -> list[Block]:
    """Blocks from an HTML fragment; plain text (no tags) becomes one paragraph per blank line."""
    if not raw:
        return []
    soup = _soup(raw)
    blocks = blocks_from(soup)
    if any(b.kind != "h" for b in blocks):
        return blocks
    return _paragraphs(soup.get_text("\n"))


@dataclass
class Import:
    doc: Doc
    extra: dict = field(default_factory=dict)
    more_docs: list[Doc] = field(default_factory=list)


# ---------------------------------------------------------------- Wikipedia

WIKI_JUNK = re.compile(r"^(references|external links|see also|further reading|notes|footnotes|sources|"
                       r"bibliography|citations|works cited|gallery|explanatory notes)\b", re.I)


def fetch_wikipedia(url: str, opts: dict) -> Import:
    p = urlparse(url)
    m = re.search(r"/wiki/(.+)$", p.path)
    if not m:
        raise ImportError_("That Wikipedia link has no article name.")
    page_title = unquote(m.group(1)).replace("_", " ")
    api = f"https://{p.hostname}/api/rest_v1/page/html/{quote(page_title.replace(' ', '_'), safe='')}"
    r = get(api)
    soup = _soup(r.content)
    _tidy(soup, ".mw-editsection, .navbox, .vertical-navbox, .sidebar, .metadata, .ambox, .hatnote, "
                ".thumb, .gallery, .reflist, .mw-references-wrap, .printfooter, .mw-jump-link, table")
    chapters: list[Chapter] = []
    cur = Chapter(page_title, [])
    skipping = False
    for el in soup.find_all([*_HEAD, "p", "ul", "ol", "dl", "blockquote"]):
        if el.name in _HEAD:
            head = _text(el)
            if not head:
                continue
            if WIKI_JUNK.match(head):
                skipping = True
                continue
            skipping = False
            if cur.blocks:
                chapters.append(cur)
            cur = Chapter(head[:90], [Block("h", head)])
            continue
        if skipping:
            continue
        if el.name in ("ul", "ol"):
            for li in el.find_all("li", recursive=False):
                txt = _text(li)
                if len(txt) > 1:
                    cur.blocks.append(Block("p", txt))
            continue
        if el.name == "dl":
            for d in el.find_all(["dt", "dd"], recursive=False):
                txt = _text(d)
                if len(txt) > 1:
                    cur.blocks.append(Block("h" if d.name == "dt" else "p", txt))
            continue
        txt = _text(el)
        if len(txt) > 1:
            cur.blocks.append(Block("q" if el.name == "blockquote" else "p", txt))
    if cur.blocks:
        chapters.append(cur)
    chapters = [c for c in chapters if any(b.kind != "h" for b in c.blocks)]
    if not chapters:
        raise ImportError_("That article has no readable sections.")
    if not chapters[0].title:
        chapters[0].title = page_title
    return Import(Doc(title=page_title, author="Wikipedia", kind="url", source=url, chapters=chapters),
                  {"sources": {"kind": "wikipedia", "url": url, "chapters": len(chapters)}})


# ---------------------------------------------------------------- Substack

def fetch_substack(url: str, opts: dict) -> Import:
    p = urlparse(url)
    m = re.search(r"/p/([^/?#]+)", p.path)
    if not m:
        raise ImportError_("That Substack link is not a post.")
    slug = m.group(1)
    host = p.hostname or ""
    if not host:
        raise ImportError_("That Substack link has no host.")
    data: dict = {}
    # The publication's own API answers on the address you pasted; the /p/ page often redirects
    # to a custom domain whose edge refuses this server, so ask the API first.
    for candidate in (host,):
        try:
            data = get_json(f"https://{candidate}/api/v1/posts/{quote(slug, safe='')}",
                            raise_for=(403, 429, 503, 404))
            break
        except ImportError_:
            data = {}
    if not data.get("body_html"):
        page = get(url)
        final = urlparse(str(page.url)).hostname or host
        if final != host:
            try:
                data = get_json(f"https://{final}/api/v1/posts/{quote(slug, safe='')}",
                                raise_for=(403, 429, 503, 404))
            except ImportError_:
                data = {}
    if data.get("body_html"):
        soup = _soup(data["body_html"])
        title = clean(data.get("title") or slug.replace("-", " "))
        author = ""
        bylines = data.get("publishedBylines") or []
        if bylines and isinstance(bylines[0], dict):
            author = clean(bylines[0].get("name") or "")
        author = author or (host or "").removeprefix("www.")
        blocks: list[Block] = []
        sub = clean(data.get("subtitle") or "")
        if sub:
            blocks.append(Block("q", sub))
        date = _iso_date(data.get("post_date"))
        if date:
            blocks.append(Block("p", f"Published {date}", skip=True))
        blocks.extend(blocks_from(soup, drop=".subscription-widget-wrap, .captioned-image-container, "
                                               ".button, .poll-embed, .digest-post-embed, .share-dialog"))
    else:
        soup = _soup(page.content)
        article = soup.select_one("article") or soup.body
        if article is None:
            raise ImportError_("That post has no readable text.")
        title = clean((soup.find("meta", property="og:title") or {}).get("content", "") or
                      (soup.title.get_text() if soup.title else "") or slug)
        author = clean((soup.find("meta", attrs={"name": "author"}) or {}).get("content", "")) or host
        blocks = blocks_from(article, drop=".subscription-widget-wrap, .captioned-image-container, .button, "
                                          ".poll-embed, .digest-post-embed, .share-dialog")
    if not any(b.kind != "h" for b in blocks):
        raise ImportError_("That post has no readable text.")
    chapters = split_chapters(blocks, title)
    return Import(Doc(title=title, author=author, kind="url", source=url, chapters=chapters),
                  {"sources": {"kind": "substack", "url": url, "chapters": len(chapters)}})


def _iso_date(value) -> str:
    if not value:
        return ""
    try:
        return datetime.fromisoformat(str(value).replace("Z", "+00:00")).strftime("%d %B %Y")
    except ValueError:
        return ""


# ---------------------------------------------------------------- Google Docs

def fetch_gdocs(url: str, opts: dict) -> Import:
    p = urlparse(url)
    published = re.search(r"/document/d/e/([\w-]+)", p.path)
    shared = re.search(r"/document/d/([\w-]+)", p.path)
    if not published and not shared:
        raise ImportError_("That Google Docs link has no document id.")
    title = "Google Doc"
    if published:
        r = get(f"https://docs.google.com/document/d/e/{published.group(1)}/pub", raise_for=(429, 503))
        soup = _soup(r.content)
        box = soup.select_one("#contents") or soup.body
        if box is None:
            raise ImportError_("That published Doc has no readable text.")
        head = box.select_one(".title, p.title")
        if head:
            title = clean(head.get_text(" ")) or title
            head.decompose()
        blocks = blocks_from(box)
    else:
        r = get(f"https://docs.google.com/document/d/{shared.group(1)}/export?format=html", raise_for=(429, 503))
        if r.status_code in (401, 403, 404) or "accounts.google.com" in str(r.url):
            raise ImportError_("That Google Doc is not shared publicly. Set it to anyone with the link, "
                               "or publish it to the web, and try again.")
        soup = _soup(r.content)
        if soup.title and clean(soup.title.get_text()):
            title = clean(soup.title.get_text())
        head = soup.select_one("h1.title")
        if head:
            head.decompose()
        blocks = blocks_from(soup.body or soup)
    if not any(b.kind != "h" for b in blocks):
        raise ImportError_("That Google Doc has no readable text.")
    chapters = split_chapters(blocks, title)
    return Import(Doc(title=title, author="Google Docs", kind="url", source=url, chapters=chapters),
                  {"sources": {"kind": "gdocs", "url": url, "chapters": len(chapters)}})


# ---------------------------------------------------------------- Archive of Our Own

def fetch_ao3(url: str, opts: dict) -> Import:
    m = re.search(r"/works/(\d+)", urlparse(url).path)
    if not m:
        raise ImportError_("That Archive of Our Own link has no work id.")
    work_id = m.group(1)
    page = get(url)
    soup = _soup(page.content)
    epub = soup.select_one('a[href$=".epub"]')
    if epub and epub.get("href"):
        href = str(epub["href"])
        href = href if href.startswith("http") else "https://archiveofourown.org" + href
        data = get(href)
        doc = kit.extract.from_epub(data.content, f"{work_id}.epub")
        doc.source = url
        doc.kind = "url"
        return Import(doc, {"sources": {"kind": "ao3", "url": url, "chapters": len(doc.chapters)}})
    full = get(f"https://archiveofourown.org/works/{work_id}?view_full_work=true")
    soup = _soup(full.content)
    title_el = soup.select_one("h2.title")
    title = clean(title_el.get_text(" ")) if title_el else f"Work {work_id}"
    author = _text(soup.select_one('a[rel="author"]'))
    chapters: list[Chapter] = []
    for i, ch in enumerate(soup.select("div.chapter"), 1):
        head = ch.select_one("h3.title")
        ch_title = clean(head.get_text(" ")) if head else f"Chapter {i}"
        body = ch.select_one("div.userstuff") or ch
        blocks = blocks_from(body)
        if any(b.kind != "h" for b in blocks):
            chapters.append(Chapter(ch_title, [Block("h", ch_title), *blocks]))
    if not chapters:
        raise ImportError_("That work has no readable chapters.")
    return Import(Doc(title=title, author=author, kind="url", source=url, chapters=chapters),
                  {"sources": {"kind": "ao3", "url": url, "chapters": len(chapters)}})


# ---------------------------------------------------------------- web novels

def fetch_royalroad(url: str, opts: dict) -> Import:
    return _novel_import(url, opts, "royalroad")


def fetch_fanfiction(url: str, opts: dict) -> Import:
    return _novel_import(url, opts, "fanfiction")


def fetch_wattpad(url: str, opts: dict) -> Import:
    return _novel_import(url, opts, "wattpad")


def _novel_import(url: str, opts: dict, kind: str) -> Import:
    toc, title, author = _toc(kind, url)
    if not toc:
        raise ImportError_("No chapter list was found on that page.")
    limit = _chapter_limit(opts)
    take = toc[:limit]
    chapters = _read_chapters(kind, take)
    if not chapters:
        raise ImportError_("Those chapters had no readable text.")
    extra = {"sources": {"kind": "webnovel", "adapter": kind, "url": url, "title": title,
                         "toc": toc[:400], "next": len(take), "total": len(toc)}}
    return Import(Doc(title=title, author=author, kind="url", source=url, chapters=chapters), extra)


def _chapter_limit(opts: dict) -> int:
    try:
        n = int(opts.get("chapters") or 0)
    except (TypeError, ValueError):
        n = 0
    return max(1, min(MAX_CHAPTERS, n or MAX_CHAPTERS))


def _toc(kind: str, url: str) -> tuple[list[dict], str, str]:
    """[(title, url)] for a story, plus its title and author. Capped at 400 chapters."""
    if kind == "wattpad":
        m = re.search(r"/story/(\d+)", urlparse(url).path)
        if not m:
            raise ImportError_("That Wattpad link has no story id.")
        data = get_json(f"https://www.wattpad.com/api/v3/stories/{m.group(1)}")
        title = clean(data.get("title") or "Wattpad story")
        author = clean(((data.get("user") or {}).get("name")) or "")
        parts = data.get("parts") or []
        return ([{"title": clean(p.get("title") or f"Part {i}"), "url": p.get("url") or "",
                  "id": str(p.get("id") or "")} for i, p in enumerate(parts, 1)][:400], title, author)
    r = get(url)
    soup = _soup(r.content)
    out: list[dict] = []
    if kind == "royalroad":
        title = _text(soup.select_one("h1")) or "Royal Road story"
        author = _text(soup.select_one("h4 a"))
        for a in soup.select("table#chapters a[href*='/fiction/']"):
            href = a.get("href") or ""
            if href and clean(a.get_text(" ")):
                out.append({"title": clean(a.get_text(" ")), "url": href if href.startswith("http") else
                            "https://www.royalroad.com" + href})
    elif kind == "fanfiction":
        title = _text(soup.select_one("#profile_top b")) or "FanFiction story"
        author = _text(soup.select_one("#profile_top a"))
        m = re.search(r"/s/(\d+)", urlparse(url).path)
        sid = m.group(1) if m else ""
        for opt in soup.select("#chap_select option"):
            n = (opt.get("value") or "").strip()
            if sid and n.isdigit():
                out.append({"title": clean(opt.get_text(" ")) or f"Chapter {n}",
                            "url": f"https://www.fanfiction.net/s/{sid}/{n}/"})
    return out[:400], title, author


def _read_chapters(kind: str, toc: list[dict]) -> list[Chapter]:
    chapters: list[Chapter] = []
    for i, item in enumerate(toc):
        if i:
            time.sleep(CHAPTER_PAUSE)
        try:
            blocks = _chapter_blocks(kind, item)
        except Blocked:
            raise
        except ImportError_:
            continue
        if any(b.kind != "h" for b in blocks):
            chapters.append(Chapter(item["title"], [Block("h", item["title"]), *blocks]))
    return chapters


def _chapter_blocks(kind: str, item: dict) -> list[Block]:
    if kind == "wattpad":
        part_id = item.get("id") or ""
        if not part_id:
            return []
        r = get(f"https://www.wattpad.com/apiv2/storytext?id={quote(part_id, safe='')}")
        soup = _soup(r.content)
        return blocks_from(soup)
    r = get(item["url"])
    soup = _soup(r.content)
    if kind == "royalroad":
        box = soup.select_one(".chapter-content")
    elif kind == "fanfiction":
        box = soup.select_one("#storytext")
    else:
        box = soup.select_one("article, main, .chapter-content, #content")
    if box is None:
        return []
    return blocks_from(box)


def fetch_more(url: str, toc: list[dict], start: int, count: int, kind: str) -> tuple[list[Chapter], int]:
    part = toc[start:start + count]
    return _read_chapters(kind, part), len(part)


# ---------------------------------------------------------------- feeds

ATOM = "{http://www.w3.org/2005/Atom}"
CONTENT = "{http://purl.org/rss/1.0/modules/content/}"


def _ts(value) -> float:
    if not value:
        return 0.0
    text = str(value).strip()
    try:
        dt = parsedate_to_datetime(text)
    except (TypeError, ValueError):
        try:
            dt = datetime.fromisoformat(text.replace("Z", "+00:00"))
        except ValueError:
            return 0.0
    if dt.tzinfo is None:
        dt = dt.replace(tzinfo=timezone.utc)
    return dt.timestamp()


def _text_of(el) -> str:
    if el is None:
        return ""
    return "".join(el.itertext()).strip()


def parse_feed(raw: bytes) -> dict:
    """{'title': str, 'items': [{title, link, ts, html, summary, author}]} for RSS 2.0 and Atom."""
    try:
        root = ET.fromstring(raw)
    except ET.ParseError as exc:
        raise ImportError_("That feed is not valid XML.") from exc
    if root.tag == f"{ATOM}feed":
        title = _text_of(root.find(f"{ATOM}title")) or "Feed"
        items = []
        for e in root.findall(f"{ATOM}entry"):
            link = ""
            for l in e.findall(f"{ATOM}link"):
                if (l.get("rel") or "alternate") == "alternate":
                    link = l.get("href") or ""
                    break
            if not link:
                link = _text_of(e.find(f"{ATOM}id"))
            body = _text_of(e.find(f"{ATOM}content")) or _text_of(e.find(f"{ATOM}summary"))
            items.append({"title": clean(_text_of(e.find(f"{ATOM}title"))) or "Untitled",
                          "link": link,
                          "ts": _ts(_text_of(e.find(f"{ATOM}published")) or _text_of(e.find(f"{ATOM}updated"))),
                          "html": body, "summary": clean(_text_of(e.find(f"{ATOM}summary"))),
                          "author": clean(_text_of(e.find(f"{ATOM}author/{ATOM}name")))})
    elif root.tag == "rss" or root.find("channel") is not None:
        ch = root.find("channel") if root.tag != "channel" else root
        if ch is None:
            raise ImportError_("That feed has no channel.")
        title = _text_of(ch.find("title")) or "Feed"
        items = []
        for it in ch.findall("item"):
            body = _text_of(it.find(f"{CONTENT}encoded")) or _text_of(it.find("description"))
            items.append({"title": clean(_text_of(it.find("title"))) or "Untitled",
                          "link": _text_of(it.find("link")),
                          "ts": _ts(_text_of(it.find("pubDate")) or _text_of(it.find("date"))),
                          "html": body, "summary": clean(_text_of(it.find("description"))),
                          "author": clean(_text_of(it.find("author")))})
    else:
        raise ImportError_("That page is not an RSS or Atom feed.")
    items.sort(key=lambda it: it["ts"], reverse=True)
    return {"title": clean(title), "items": items}


def _feed_blocks(item: dict) -> list[Block]:
    if item.get("html"):
        soup = _soup(item["html"])
        blocks = blocks_from(soup)
        if any(b.kind != "h" for b in blocks):
            return blocks
    if item.get("summary"):
        return _paragraphs(item["summary"])
    return [Block("p", item.get("title") or "Untitled")]


def _feed_item_doc(item: dict, feed_title: str, feed_url: str) -> Doc:
    blocks = _feed_blocks(item)
    if item.get("link"):
        blocks.insert(0, Block("p", item["link"], skip=True))
    return Doc(title=item.get("title") or "Untitled", author=item.get("author") or feed_title,
               kind="url", source=item.get("link") or feed_url,
               chapters=[Chapter(item.get("title") or "Untitled", blocks)])


def fetch_feed(url: str, opts: dict) -> Import:
    r = get(url)
    feed = parse_feed(r.content)
    items = feed["items"]
    if not items:
        raise ImportError_("That feed has no items yet.")
    try:
        n = int(opts.get("chapters") or 0)
    except (TypeError, ValueError):
        n = 0
    items = items[:max(1, min(MAX_CHAPTERS, n or DEFAULT_FEED_ITEMS))]
    mode = "items" if opts.get("mode") == "items" else "digest"
    extra = {"sources": {"kind": "feed", "url": url, "mode": mode, "items": len(items)}}
    if mode == "items":
        docs = [_feed_item_doc(it, feed["title"], url) for it in items]
        return Import(docs[0], extra, docs[1:])
    chapters = [Chapter(it["title"], _feed_blocks(it)) for it in items]
    doc = Doc(title=feed["title"], author=feed["title"], kind="url", source=url, chapters=chapters)
    return Import(doc, extra)


# ---------------------------------------------------------------- X

def _parent_id(t: dict) -> str:
    pid = t.get("replying_to_status")
    if pid:
        return str(pid)
    parent = t.get("replying_to")
    if isinstance(parent, dict):
        return str(parent.get("status") or parent.get("id") or "")
    return ""


def _post_blocks(t: dict) -> list[Block]:
    out: list[Block] = []
    text = t.get("text") or ""
    out.extend(_paragraphs(text))
    art = t.get("article")
    if isinstance(art, dict) and art.get("content"):
        content = art["content"]
        for blk in content.get("blocks", []) if isinstance(content, dict) else []:
            if blk.get("text"):
                out.append(Block("p", clean(blk["text"])))
    return out


def fetch_x(url: str, opts: dict) -> Import:
    m = re.search(r"/status/(\d+)", urlparse(url).path)
    if not m:
        raise ImportError_("That X link has no post id.")
    data = get_json(f"https://api.fxtwitter.com/2/status/{m.group(1)}")
    status = data.get("status") or {}
    if not status:
        raise ImportError_("That post is not available.")
    author = (status.get("author") or {}).get("screen_name") or ""
    name = (status.get("author") or {}).get("name") or author
    posts = [p for p in (data.get("thread") or []) if isinstance(p, dict)]
    if posts:
        posts = [p for p in posts if (p.get("author") or {}).get("screen_name") == author]
    else:
        posts = [status]
        seen = {str(status.get("id"))}
        cur = status
        while len(posts) < 50:
            pid = _parent_id(cur)
            if not pid or pid in seen:
                break
            try:
                parent = (get_json(f"https://api.fxtwitter.com/2/status/{pid}").get("status") or {})
            except ImportError_:
                break
            if (parent.get("author") or {}).get("screen_name") != author:
                break
            seen.add(pid)
            posts.append(parent)
            cur = parent
        posts.reverse()
    uniq: dict[str, dict] = {}
    for p in posts:
        uniq[str(p.get("id") or len(uniq))] = p
    posts = sorted(uniq.values(), key=lambda p: p.get("created_timestamp") or 0)
    chapters: list[Chapter] = []
    for i, p in enumerate(posts, 1):
        blocks = _post_blocks(p)
        if not blocks:
            continue
        title = f"Post {i}" if len(posts) > 1 else f"Post by {name}"
        chapters.append(Chapter(title, blocks))
    if not chapters:
        raise ImportError_("That post has no text to read.")
    first = (posts[0].get("text") or "").strip().split("\n")[0]
    title = f"Thread by {name}" if len(posts) > 1 else (first[:90] or f"Post by {name}")
    if len(posts) > 1 and first:
        title = f"{first[:80]} · thread by {name}"
    return Import(Doc(title=title, author=name, kind="url", source=url, chapters=chapters),
                  {"sources": {"kind": "x", "url": url, "posts": len(posts)}})


# ---------------------------------------------------------------- Hacker News

HN = "https://hacker-news.firebaseio.com/v0/item/{}.json"


def _hn_comment(cid: str, depth: int, budget: list[int]) -> Chapter | None:
    if budget[0] <= 0:
        return None
    budget[0] -= 1
    try:
        item = get_json(HN.format(cid))
    except ImportError_:
        return None
    if not item or item.get("deleted") or item.get("dead"):
        return None
    by = item.get("by") or "someone"
    blocks: list[Block] = []
    text = item.get("text") or ""
    if text:
        blocks.extend(_html_blocks(text))
    for kid in (item.get("kids") or [])[:3] if depth < 2 else []:
        sub = _hn_comment(str(kid), depth + 1, budget)
        if sub and sub.blocks:
            blocks.append(Block("p", f"{sub.title}", skip=True))
            blocks.extend(Block("q", b.text, skip=b.skip) for b in sub.blocks if b.kind != "h")
    if not any(b.kind != "h" for b in blocks):
        return None
    return Chapter(f"Comment by {by}", blocks)


def fetch_hn(url: str, opts: dict) -> Import:
    m = re.search(r"(?:^|&)id=(\d+)", urlparse(url).query)
    if not m:
        raise ImportError_("That Hacker News link has no item id.")
    item = get_json(HN.format(m.group(1)))
    if not item:
        raise ImportError_("That Hacker News item is gone.")
    title = clean(item.get("title") or f"Hacker News item by {item.get('by') or 'someone'}")
    story: list[Block] = [Block("h", title)]
    if item.get("url"):
        story.append(Block("p", item["url"], skip=True))
    meta = f"{item.get('score', 0)} points by {item.get('by') or 'someone'}, {item.get('descendants', 0)} comments"
    story.append(Block("p", meta, skip=True))
    if item.get("text"):
        story.extend(_html_blocks(item["text"]))
    chapters = [Chapter(title, story)]
    budget = [12]
    for kid in (item.get("kids") or [])[:15]:
        ch = _hn_comment(str(kid), 1, budget)
        if ch:
            chapters.append(ch)
    return Import(Doc(title=title, author=item.get("by") or "Hacker News", kind="url", source=url, chapters=chapters),
                  {"sources": {"kind": "hn", "url": url, "comments": len(chapters) - 1}})


# ---------------------------------------------------------------- Reddit (adapter kept for when it opens)

def fetch_reddit(url: str, opts: dict) -> Import:
    base = re.sub(r"//(www\.|old\.)?reddit\.com", "//old.reddit.com", url).split("?")[0].rstrip("/")
    data = get_json(base + "/.json")
    post = data[0]["data"]["children"][0]["data"]
    title = clean(post.get("title") or "Reddit post")
    body = _html_blocks(html_lib.unescape(post.get("selftext_html"))) if post.get("selftext_html") else []
    chapters = [Chapter(title, [Block("h", title), Block("p", f"r/{post.get('subreddit')} by {post.get('author')}", skip=True), *body])]
    for child in (data[1]["data"]["children"] if len(data) > 1 else [])[:20]:
        c = child.get("data") or {}
        if not c.get("body") or c.get("author") == "AutoModerator":
            continue
        chapters.append(Chapter(f"Comment by {c.get('author')}", _html_blocks(html_lib.unescape(c.get("body_html") or ""))))
    return Import(Doc(title=title, author=post.get("author") or "Reddit", kind="url", source=url, chapters=chapters),
                  {"sources": {"kind": "reddit", "url": url}})


# ---------------------------------------------------------------- generic page

def fetch_web(url: str, opts: dict) -> Import:
    doc = kit.extract.from_url(url)
    return Import(doc, {"sources": {"kind": "web", "url": url}})


FETCH = {
    "wikipedia": fetch_wikipedia, "substack": fetch_substack, "gdocs": fetch_gdocs, "ao3": fetch_ao3,
    "royalroad": fetch_royalroad, "fanfiction": fetch_fanfiction, "wattpad": fetch_wattpad,
    "feed": fetch_feed, "x": fetch_x, "hn": fetch_hn, "reddit": fetch_reddit, "web": fetch_web,
}


# ---------------------------------------------------------------- routes

@router.get("/supported")
def supported():
    out = []
    for key, meta in ADAPTERS.items():
        st = status_for(key)
        out.append({"id": key, "name": meta["name"], "example": meta["example"], "note": meta["note"],
                    "blocked": st["blocked"], "detail": st["detail"], "message": st["message"]})
    return {"sources": out, "blocked": [s["id"] for s in out if s["blocked"]], "max_chapters": MAX_CHAPTERS}


@router.post("/retry")
def retry(payload: dict):
    """Forget a recorded refusal so the next import tries the site again."""
    key = str(payload.get("id") or "")
    if key not in ADAPTERS or key == "web":
        raise HTTPException(404, "No such source.")
    data = _runtime_blocks()
    data.pop(key, None)
    kit.kv_set("sources", "blocked", data)
    return {"id": key, **status_for(key)}


@router.get("/detect")
def detect_url(url: str = ""):
    u = normalize_url(url)
    src = detect(u)
    st = status_for(src["id"], u)
    return {"url": u, "source": src, "blocked": st["blocked"], "message": st["message"],
            "followable": src["id"] == "feed", "max_chapters": MAX_CHAPTERS}


def _clamp_chapters(value) -> int:
    try:
        n = int(value or 0)
    except (TypeError, ValueError):
        n = 0
    return max(0, min(MAX_CHAPTERS, n))


@router.post("/import")
async def import_source(payload: dict):
    url = normalize_url(str(payload.get("url") or ""))
    src = detect(url)
    st = status_for(src["id"], url)
    if st["blocked"]:
        raise HTTPException(422, st["message"])
    opts = {"chapters": _clamp_chapters(payload.get("chapters")), "mode": str(payload.get("mode") or "digest")}

    async def work(progress):
        progress(f"Reading {src['name']}", 0.1)
        try:
            imp = await asyncio.to_thread(FETCH[src["id"]], url, opts)
        except Blocked as exc:
            record_blocked(src["id"], exc.detail)
            raise
        progress("Splitting chapters", 0.55)
        row = await asyncio.to_thread(kit.save_new_doc, imp.doc, imp.extra)
        for extra_doc in imp.more_docs:
            await asyncio.to_thread(kit.save_new_doc, extra_doc, imp.extra)
        progress("Ready", 0.99)
        return row["id"]

    job = kit.start_job("sources", None, work)
    return {"job": job, "source": src, "url": url}


@router.post("/more")
async def import_more(payload: dict):
    doc_id = str(payload.get("doc") or "")
    try:
        meta, _body = kit.doc(doc_id)
    except KeyError:
        raise HTTPException(404, "That document is not in the library.")
    src = (meta.get("extra") or {}).get("sources") or {}
    if src.get("kind") != "webnovel":
        raise HTTPException(400, "That document has no more chapters to import.")
    toc = src.get("toc") or []
    start = int(src.get("next") or 0)
    if start >= len(toc):
        raise HTTPException(422, "Every chapter is already imported.")

    async def work(progress):
        progress("Reading the next chapters", 0.15)
        chapters, taken = await asyncio.to_thread(fetch_more, src.get("url") or "", toc, start,
                                                 MAX_CHAPTERS, src.get("adapter") or "royalroad")
        if not chapters:
            raise ImportError_("Those chapters had no readable text.")
        body = kit.doc(doc_id)[1]
        await asyncio.to_thread(_append_body, doc_id, body, Doc(title=meta["title"], chapters=chapters))
        kit.set_doc_extra(doc_id, sources={**src, "next": start + taken})
        progress("Ready", 0.99)
        return doc_id

    job = kit.start_job("sources", doc_id, work)
    return {"job": job, "doc": doc_id, "next": start, "total": len(toc)}


def _append_body(doc_id: str, body: dict, d: Doc) -> None:
    add = kit.segment.build(d, kit.settings.segment_chars)
    base_p, base_s = len(body["paras"]), len(body["segments"])
    for ch in add["chapters"]:
        body["chapters"].append({"title": ch["title"], "para": ch["para"] + base_p, "seg": ch["seg"] + base_s})
    body["paras"].extend(add["paras"])
    for s in add["segments"]:
        s["i"] = len(body["segments"])
        s["para"] += base_p
        body["segments"].append(s)
    kit.update_doc_body(doc_id, body)


# ---------------------------------------------------------------- followed feeds

def _feed_rows() -> list[dict]:
    rows = kit.store.q("select url, title, mode, last_seen, added from sources_feeds order by added desc")
    return [dict(r) for r in rows]


@router.get("/feeds")
def list_feeds():
    return {"feeds": _feed_rows()}


@router.post("/feeds")
def follow_feed(payload: dict):
    url = normalize_url(str(payload.get("url") or ""))
    mode = "items" if payload.get("mode") == "items" else "digest"
    if kit.store.one("select url from sources_feeds where url = ?", url):
        raise HTTPException(409, "You already follow that feed.")
    st = status_for("feed")
    if st["blocked"]:
        raise HTTPException(422, st["message"])
    try:
        feed = parse_feed(get(url).content)
    except Blocked as exc:
        raise HTTPException(422, str(exc)) from exc
    with kit.store.tx() as c:
        c.execute("insert into sources_feeds (url, title, mode, last_seen, added) values (?,?,?,?,?)",
                  (url, feed["title"], mode, 0.0, time.time()))
    row = kit.store.one("select url, title, mode, last_seen, added from sources_feeds where url = ?", url)
    return dict(row)


@router.delete("/feeds")
def unfollow_feed(url: str = ""):
    url = (url or "").strip()
    if not url or not kit.store.one("select url from sources_feeds where url = ?", url):
        raise HTTPException(404, "You do not follow that feed.")
    with kit.store.tx() as c:
        c.execute("delete from sources_feeds where url = ?", (url,))
    return {"ok": True, "url": url}


def refresh_feed(row: dict, limit: int = DEFAULT_FEED_ITEMS) -> dict:
    """Import items newer than ``last_seen`` for one followed feed; advance its watermark."""
    feed = parse_feed(get(row["url"]).content)
    items = [it for it in feed["items"] if it["ts"] > float(row.get("last_seen") or 0)]
    items.sort(key=lambda it: it["ts"])
    items = items[-limit:]
    docs: list[str] = []
    if items:
        if row.get("mode") == "items":
            for it in items:
                d = _feed_item_doc(it, feed["title"], row["url"])
                docs.append(kit.save_new_doc(d, {"sources": {"kind": "feed", "url": row["url"],
                                                             "mode": "items", "item": it["link"]}})["id"])
        else:
            chapters = [Chapter(it["title"], _feed_blocks(it)) for it in items]
            d = Doc(title=feed["title"], author=feed["title"], kind="url", source=row["url"], chapters=chapters)
            docs.append(kit.save_new_doc(d, {"sources": {"kind": "feed", "url": row["url"],
                                                         "mode": "digest", "items": len(items)}})["id"])
    newest = max([it["ts"] for it in feed["items"]] + [float(row.get("last_seen") or 0)])
    with kit.store.tx() as c:
        c.execute("update sources_feeds set title = ?, last_seen = ? where url = ?",
                  (feed["title"], newest, row["url"]))
    return {"url": row["url"], "imported": len(docs), "docs": docs, "items": len(items)}


@router.post("/feeds/refresh")
async def refresh_feeds(payload: dict | None = None):
    only = str((payload or {}).get("url") or "")
    rows = [r for r in _feed_rows() if not only or r["url"] == only]
    if only and not rows:
        raise HTTPException(404, "You do not follow that feed.")
    if not rows:
        return {"job": "", "feeds": 0, "imported": 0}

    async def work(progress):
        total = 0
        for i, row in enumerate(rows):
            progress(f"Checking {row['title'] or row['url']}", 0.1 + 0.8 * i / max(1, len(rows)))
            try:
                res = await asyncio.to_thread(refresh_feed, row)
                total += res["imported"]
            except Blocked as exc:
                record_blocked("feed", exc.detail)
                raise
        progress("Ready", 0.99)
        return f"{total} document{'s' if total != 1 else ''} imported"

    job = kit.start_job("sources", None, work)
    return {"job": job, "feeds": len(rows)}


def refresh_all(limit: int = 5) -> int:
    """Used by the six-hour background task: refresh every followed feed."""
    total = 0
    for row in _feed_rows():
        try:
            total += refresh_feed(row, limit)["imported"]
        except Exception:  # one broken feed must not stop the others
            log.exception("feed refresh failed: %s", row.get("url"))
    return total


def setup(app):
    """Refresh followed feeds every six hours; the first pass runs two minutes after startup."""
    if os.environ.get("LORELEI_SOURCES_NOREFRESH"):
        return

    async def loop():
        await asyncio.sleep(FIRST_REFRESH_DELAY)
        while True:
            try:
                n = await asyncio.to_thread(refresh_all, 5)
                if n:
                    log.info("sources: %s new feed documents", n)
            except Exception:
                log.exception("sources: scheduled feed refresh failed")
            await asyncio.sleep(REFRESH_SECONDS)

    # The app ships its own lifespan, so on_startup handlers never run; wrap the lifespan instead.
    original = app.router.lifespan_context

    @contextlib.asynccontextmanager
    async def lifespan(app_):
        async with original(app_) as state:
            task = asyncio.create_task(loop())
            app.state.sources_refresh = task
            try:
                yield state
            finally:
                task.cancel()

    app.router.lifespan_context = lifespan
