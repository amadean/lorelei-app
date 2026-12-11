"""Explore: a wide free catalogue, genre shelves, "More like this" and human-narrated audiobooks.

Three keyless public-domain sources feed one page:

* Project Gutenberg (OPDS): the popular shelf, eight genre shelves, search and "More like this".
* Standard Ebooks (Atom feed + search page): new releases with direct EPUB downloads.
* LibriVox / archive.org: human-narrated audiobooks. The shelf is the most-downloaded
  LibriVox recordings on archive.org; a book is stored as a library document of kind
  ``audiobook`` with its chapters in ``extra.sections`` and played straight from
  archive.org (the browser handles Range requests itself; a proxying route is kept for
  clients that cannot follow the redirect).

Responses are cached for an hour in memory and mirrored to disk so a restart still paints
the page instantly. The only persistent state is a resume position per audiobook in the
settings table (``kit.kv``).
"""
from __future__ import annotations

import asyncio
import hashlib
import html as _html
import itertools
import json
import re
import time
import urllib.parse
import xml.etree.ElementTree as ET

import httpx
from fastapi import APIRouter, HTTPException, Request
from fastapi.responses import RedirectResponse, Response, StreamingResponse

from .. import kit

TITLE = "Explore"
WEB = True
WEB_CSS = True

router = APIRouter(prefix="/api/explore")

UA = kit.extract.BOT_UA
GB = "https://www.gutenberg.org"
SE = "https://standardebooks.org"
LV = "https://librivox.org/api/feed/audiobooks/"
IA = "https://archive.org"
TTL = 3600

# Genre shelves. Gutenberg's bookshelves are the reliable genre index (subject search is
# fuzzy); Romance is a downloads-sorted search because its shelves are nearly empty.
GENRES: list[dict] = [
    {"id": "science-fiction", "title": "Science fiction", "shelves": [68]},
    {"id": "detective", "title": "Detective", "shelves": [30, 51]},
    {"id": "romance", "title": "Romance", "queries": ["romance"]},
    {"id": "philosophy", "title": "Philosophy", "shelves": [57]},
    {"id": "children", "title": "Children", "shelves": [20]},
    {"id": "poetry", "title": "Poetry", "shelves": [60]},
    {"id": "history", "title": "History", "shelves": [141, 142]},
    {"id": "adventure", "title": "Adventure", "shelves": [82]},
]
SHELF_ITEMS = 24

clean = kit.extract.clean

# ---------------------------------------------------------------- http


def _client(timeout: float = 15) -> httpx.AsyncClient:
    return httpx.AsyncClient(timeout=httpx.Timeout(timeout, connect=8), follow_redirects=True,
                             headers={"User-Agent": UA})


async def _get(c: httpx.AsyncClient, url: str, **kw) -> httpx.Response:
    r = await c.get(url, **kw)
    if r.status_code != 200:
        raise HTTPException(502, f"{urllib.parse.urlparse(url).netloc} answered HTTP {r.status_code}.")
    return r


async def _get_json(c: httpx.AsyncClient, url: str, **kw) -> dict:
    r = await _get(c, url, **kw)
    try:
        return r.json()
    except ValueError as exc:
        raise HTTPException(502, "A catalogue sent something that was not JSON.") from exc


# ---------------------------------------------------------------- parsers (pure, tested)


def parse_gutenberg_opds(data: bytes | str) -> list[dict]:
    """Books from a Gutenberg OPDS feed. Navigation entries (sort by, subjects) are skipped."""
    root = ET.fromstring(data if isinstance(data, bytes) else data.encode())
    ns = {"a": "http://www.w3.org/2005/Atom"}
    out: list[dict] = []
    for e in root.findall("a:entry", ns):
        ident = (e.findtext("a:id", default="", namespaces=ns) or "").strip()
        m = re.search(r"/ebooks/(\d+)(?:\.opds)?$", ident)
        if not m:
            continue
        gid = int(m.group(1))
        author = clean(e.findtext("a:content", default="", namespaces=ns) or "")
        if re.fullmatch(r"[\d,]+ downloads", author):
            author = ""
        out.append({"source": "gutenberg", "id": str(gid), "gid": gid,
                    "title": clean(e.findtext("a:title", default="", namespaces=ns) or ""),
                    "author": author,
                    "cover": f"{GB}/cache/epub/{gid}/pg{gid}.cover.medium.jpg"})
    return out


def parse_standard_atom(data: bytes | str) -> list[dict]:
    """Standard Ebooks new releases: title, author, cover and the EPUB enclosure link."""
    root = ET.fromstring(data if isinstance(data, bytes) else data.encode())
    ns = {"a": "http://www.w3.org/2005/Atom", "media": "http://search.yahoo.com/mrss/"}
    out: list[dict] = []
    for e in root.findall("a:entry", ns):
        path = urllib.parse.urlparse((e.findtext("a:id", default="", namespaces=ns) or "").strip()).path.rstrip("/")
        if not path.startswith("/ebooks/"):
            continue
        epub = ""
        for link in e.findall("a:link", ns):
            if link.get("rel") == "enclosure" and "epub" in (link.get("type") or ""):
                epub = link.get("href") or ""
                break
        thumb = e.find("media:thumbnail", ns)
        out.append({"source": "standard", "id": path,
                    "title": clean(e.findtext("a:title", default="", namespaces=ns) or ""),
                    "author": clean(e.findtext("a:author/a:name", default="", namespaces=ns) or ""),
                    "cover": (thumb.get("url") if thumb is not None else "") or "",
                    "epub": epub or se_epub(path),
                    "subjects": [c.get("term") for c in e.findall("a:category", ns) if c.get("term")],
                    "note": clean(e.findtext("a:summary", default="", namespaces=ns) or "")[:220]})
    return out


_SE_BOOK = re.compile(r'<li[^>]*typeof="schema:Book"[^>]*about="(/ebooks/[^"]+)"(.*?)</li>', re.S)


def parse_standard_search(text: str) -> list[dict]:
    """Standard Ebooks' search page is schema.org markup; pull book, author, cover, epub."""
    out: list[dict] = []
    for m in _SE_BOOK.finditer(text):
        path, block = m.group(1).rstrip("/"), m.group(2)
        title = re.search(r'<span property="schema:name">(.*?)</span>', block, re.S)
        author = re.search(r'class="author".*?<span property="schema:name">(.*?)</span>', block, re.S)
        cover = re.search(r'<img src="([^"]*cover@2x\.jpg)"', block)
        out.append({"source": "standard", "id": path,
                    "title": clean(_untag(title.group(1) if title else "")) or path.rsplit("/", 1)[-1],
                    "author": clean(_untag(author.group(1) if author else "")),
                    "cover": (SE + cover.group(1)) if cover and cover.group(1).startswith("/") else (cover.group(1) if cover else ""),
                    "epub": se_epub(path), "subjects": []})
    return out


def parse_librivox_sections(book: dict) -> list[dict]:
    """Chapters of a LibriVox book: title, mp3 url, seconds, readers."""
    out: list[dict] = []
    for i, s in enumerate(book.get("sections") or [], 1):
        url = (s.get("listen_url") or "").strip()
        if not url:
            continue
        out.append({"title": clean(s.get("title") or f"Section {i}"), "url": url,
                    "duration": _seconds(s.get("playtime")),
                    "readers": [r.get("display_name") for r in (s.get("readers") or []) if r.get("display_name")]})
    return out


def parse_archive_sections(meta: dict, identifier: str) -> list[dict]:
    """Chapters from an archive.org item. Track-numbered mp3s only (the 64 kb copies carry no track)."""
    rows: list[tuple[int, dict]] = []
    for f in meta.get("files") or []:
        name = f.get("name") or ""
        if not name.lower().endswith(".mp3") or not f.get("track"):
            continue
        try:
            track = int(str(f.get("track")).split("/")[0])
        except ValueError:
            continue
        rows.append((track, {"title": clean(f.get("title") or name.rsplit("/", 1)[-1]),
                             "url": f"{IA}/download/{identifier}/{urllib.parse.quote(name)}",
                             "duration": _seconds(f.get("length")), "readers": []}))
    rows.sort(key=lambda r: r[0])
    return [r[1] for r in rows]


def parse_archive_search(data: dict) -> list[dict]:
    """The popular LibriVox shelf: archive.org's most-downloaded librivoxaudio items."""
    out: list[dict] = []
    for d in ((data or {}).get("response") or {}).get("docs") or []:
        ident = str(d.get("identifier") or "").strip()
        if not ident:
            continue
        creator = d.get("creator")
        if isinstance(creator, list):
            creator = creator[0] if creator else ""
        out.append({"source": "librivox", "id": ident, "title": clean(d.get("title") or ident),
                    "author": clean(str(creator or "")), "cover": f"{IA}/services/img/{ident}",
                    "downloads": d.get("downloads")})
    return out


def se_epub(path: str) -> str:
    """Standard Ebooks download url from a book path (/ebooks/author/book)."""
    slug = path.strip("/").removeprefix("ebooks/").replace("/", "_")
    return f"{SE}/ebooks/{path.strip('/').removeprefix('ebooks/')}/downloads/{slug}.epub?source=explore"


def dedupe_items(items: list[dict]) -> list[dict]:
    """One row per catalogue id, keeping the first (best) occurrence."""
    seen: set[tuple[str, str]] = set()
    out: list[dict] = []
    for it in items:
        key = (str(it.get("source")), str(it.get("id")))
        if key in seen:
            continue
        seen.add(key)
        out.append(it)
    return out


def _seconds(value) -> float:
    """Seconds from a number or an ``h:mm:ss`` / ``mm:ss`` string."""
    if isinstance(value, (int, float)):
        return round(float(value), 1)
    text = str(value or "").strip()
    if not text:
        return 0.0
    if re.fullmatch(r"\d+(\.\d+)?", text):
        return round(float(text), 1)
    parts = text.split(":")
    try:
        nums = [float(p) for p in parts]
    except ValueError:
        return 0.0
    total = 0.0
    for n in nums:
        total = total * 60 + n
    return round(total, 1)


def _untag(text: str) -> str:
    return clean(re.sub(r"<[^>]+>", " ", text or ""))


def _lv_authors(book: dict) -> str:
    names = []
    for a in book.get("authors") or []:
        name = f"{a.get('first_name') or ''} {a.get('last_name') or ''}".strip()
        if name:
            names.append(name)
    return ", ".join(names)[:200]


def _archive_id(url: str) -> str:
    m = re.search(r"archive\.org/(?:details|download|compress)/([^/?#]+)", url or "")
    return m.group(1) if m else ""


# ---------------------------------------------------------------- cache


_cache: dict[str, tuple[float, object]] = {}
_lock = asyncio.Lock()


def _cache_file():
    return kit.feature_dir("explore") / "home.json"


def _cached(key: str, ttl: float = TTL):
    hit = _cache.get(key)
    if hit and time.time() - hit[0] < ttl:
        return hit[1]
    return None


def _store(key: str, value) -> None:
    _cache[key] = (time.time(), value)
    if key == "home":
        try:
            _cache_file().write_text(json.dumps({"at": time.time(), "data": value}))
        except OSError:
            pass


def _disk_home():
    try:
        raw = json.loads(_cache_file().read_text())
        return raw.get("data")
    except (OSError, ValueError):
        return None


# ---------------------------------------------------------------- shelves


async def _gb_shelf(c: httpx.AsyncClient, *, shelf: int | None = None, query: str | None = None,
                    sort: bool = False, limit: int = SHELF_ITEMS) -> list[dict]:
    if shelf is not None:
        r = await _get(c, f"{GB}/ebooks/bookshelf/{shelf}.opds")
    else:
        params: dict = {}
        if query:
            params["query"] = query
        if sort:
            params["sort_order"] = "downloads"
        r = await _get(c, f"{GB}/ebooks/search.opds/", params=params)
    return dedupe_items(parse_gutenberg_opds(r.content))[:limit]


async def _gb_genre(c: httpx.AsyncClient, genre: dict) -> list[dict]:
    items: list[dict] = []
    for sid in genre.get("shelves") or []:
        items.extend(await _gb_shelf(c, shelf=sid))
        if len(dedupe_items(items)) >= SHELF_ITEMS:
            break
    for q in genre.get("queries") or []:
        items.extend(await _gb_shelf(c, query=q, sort=True))
    return dedupe_items(items)[:SHELF_ITEMS]


async def _standard_new(c: httpx.AsyncClient) -> list[dict]:
    r = await _get(c, f"{SE}/feeds/atom/new-releases")
    return dedupe_items(parse_standard_atom(r.content))[:SHELF_ITEMS]


async def _audiobooks(c: httpx.AsyncClient) -> list[dict]:
    params = [("q", "collection:librivoxaudio"), ("fl[]", "identifier"), ("fl[]", "title"),
              ("fl[]", "creator"), ("fl[]", "downloads"), ("sort[]", "downloads desc"),
              ("rows", str(SHELF_ITEMS)), ("page", "1"), ("output", "json")]
    r = await _get(c, f"{IA}/advancedsearch.php", params=params)
    try:
        data = r.json()
    except ValueError as exc:
        raise HTTPException(502, "archive.org sent something that was not JSON.") from exc
    return dedupe_items(parse_archive_search(data))


async def _shelf(label: str, sid: str, coro) -> dict:
    try:
        items = await coro
    except (HTTPException, httpx.HTTPError, ET.ParseError, ValueError):
        items = []
    return {"id": sid, "title": label, "items": items,
            **({"note": "This shelf is quiet right now."} if not items else {})}


async def build_home() -> dict:
    """Every shelf, fetched concurrently. One slow source never blanks the page."""
    async with _client() as c:
        jobs = [("popular", "Popular", _gb_shelf(c, sort=True))]
        jobs += [(g["id"], g["title"], _gb_genre(c, g)) for g in GENRES]
        jobs += [("standard", "New from Standard Ebooks", _standard_new(c)),
                 ("audiobooks", "Audiobooks", _audiobooks(c))]
        shelves = await asyncio.gather(*[_shelf(label, sid, coro) for sid, label, coro in jobs])
    return {"shelves": list(shelves), "genres": [{"id": g["id"], "title": g["title"]} for g in GENRES],
            "at": time.time()}


@router.get("/home")
async def home():
    hit = _cached("home")
    if hit:
        return hit
    async with _lock:
        hit = _cached("home")
        if hit:
            return hit
        try:
            data = await build_home()
        except Exception as exc:  # network down: the last good page beats an error page
            stale = _disk_home()
            if stale:
                return {**stale, "stale": True}
            raise HTTPException(502, f"The catalogue is not answering ({type(exc).__name__}).") from exc
        _store("home", data)
        return data


# ---------------------------------------------------------------- search


@router.get("/search")
async def search(q: str = "", source: str = "gutenberg", limit: int = SHELF_ITEMS):
    q = (q or "").strip()[:100]
    source = (source or "gutenberg").strip().lower()
    limit = max(1, min(48, int(limit)))
    if not q:
        raise HTTPException(400, "Type something to search for.")
    async with _client(20) as c:
        if source == "gutenberg":
            items = await _gb_shelf(c, query=q, limit=limit)
        elif source == "standard":
            r = await _get(c, f"{SE}/ebooks", params={"query": q})
            items = dedupe_items(parse_standard_search(r.text))[:limit]
        elif source == "librivox":
            items = await _lv_search(c, q, limit)
        else:
            raise HTTPException(400, "Search in gutenberg, standard or librivox.")
    return {"q": q, "source": source, "items": items}


async def _lv_search(c: httpx.AsyncClient, q: str, limit: int) -> list[dict]:
    """LibriVox recordings on archive.org, most downloaded first (the API's title filter is gone)."""
    safe = re.sub(r'["\\()\[\]:]', " ", q).strip()
    if not safe:
        return []
    params = [("q", f"collection:librivoxaudio AND title:({safe})"),
              ("fl[]", "identifier"), ("fl[]", "title"), ("fl[]", "creator"), ("fl[]", "downloads"),
              ("sort[]", "downloads desc"), ("rows", str(limit)), ("page", "1"), ("output", "json")]
    data = await _get_json(c, f"{IA}/advancedsearch.php", params=params)
    return dedupe_items(parse_archive_search(data))[:limit]


# ---------------------------------------------------------------- adding books


def _existing_doc(source: str) -> dict | None:
    want = (source or "").rstrip("/")
    for d in kit.store.list_docs():
        if (d.get("source") or "").rstrip("/") == want:
            return d
    return None


@router.post("/add")
async def add(payload: dict):
    source = str(payload.get("source") or "").strip().lower()
    ident = str(payload.get("id") or "").strip()
    if not ident:
        raise HTTPException(400, "Which book?")
    subjects = [str(s)[:80] for s in (payload.get("subjects") or []) if s][:6]
    if source == "gutenberg":
        return await _add_gutenberg(ident, subjects)
    if source == "standard":
        return await _add_standard(ident, str(payload.get("epub") or ""), subjects)
    if source == "librivox":
        return await _add_librivox(ident, subjects)
    raise HTTPException(400, "Books come from gutenberg, standard or librivox.")


async def _add_gutenberg(ident: str, subjects: list[str]) -> dict:
    m = re.search(r"(\d+)", ident)
    if not m:
        raise HTTPException(400, "That is not a Gutenberg book number.")
    gid = int(m.group(1))
    src = f"{GB}/ebooks/{gid}"
    have = _existing_doc(src)
    if have:
        return {"doc": have, "existing": True}
    async with _client(90) as c:
        r = await _get(c, f"{GB}/ebooks/{gid}.epub3.images")
    try:
        d = await asyncio.to_thread(kit.extract.from_epub, r.content, f"pg{gid}.epub")
    except kit.extract.ImportError_ as exc:
        raise HTTPException(422, str(exc)) from exc
    d.source = src
    doc = await asyncio.to_thread(kit.save_new_doc, d,
                                  {"explore_source": "gutenberg", "gid": gid, "subjects": subjects})
    return {"doc": doc, "existing": False}


async def _se_epub_bytes(c: httpx.AsyncClient, url: str) -> bytes | None:
    """Follow Standard Ebooks' one-step token handshake (the epub link answers with a refresh page)."""
    r = await _get(c, url)
    if r.content[:2] == b"PK":
        return r.content
    m = (re.search(r'url=([^"\'\s]+download-token=[^"\'\s]+)', r.text)
         or re.search(r'href="([^"]+download-token=[^"]+)"', r.text))
    if not m:
        return None
    token_url = urllib.parse.urljoin(url, _html.unescape(m.group(1)))
    r2 = await _get(c, token_url)
    return r2.content if r2.content[:2] == b"PK" else None


async def _add_standard(ident: str, epub: str, subjects: list[str]) -> dict:
    path = urllib.parse.urlparse(ident).path.rstrip("/")
    if not path.startswith("/ebooks/"):
        raise HTTPException(400, "That is not a Standard Ebooks book.")
    src = f"{SE}{path}"
    have = _existing_doc(src)
    if have:
        return {"doc": have, "existing": True}
    url = epub if epub.startswith("http") else se_epub(path)
    data = None
    async with _client(90) as c:
        for attempt in range(2):  # their download token is short lived; a second try is cheap
            try:
                data = await _se_epub_bytes(c, url)
            except HTTPException:
                data = None
            if data:
                break
            await asyncio.sleep(1.5 * (attempt + 1))
    if not data:
        raise HTTPException(502, "Standard Ebooks did not hand over the file.")
    try:
        d = await asyncio.to_thread(kit.extract.from_epub, data, f"{path.rsplit('/', 1)[-1]}.epub")
    except kit.extract.ImportError_ as exc:
        raise HTTPException(422, str(exc)) from exc
    d.source = src
    doc = await asyncio.to_thread(kit.save_new_doc, d,
                                  {"explore_source": "standard", "subjects": subjects,
                                   "standard_path": path})
    return {"doc": doc, "existing": False}


async def _add_librivox(ident: str, subjects: list[str]) -> dict:
    async with _client(60) as c:
        if ident.isdigit():
            data = await _get_json(c, LV, params={"format": "json", "extended": "1", "id": ident})
            book = (data.get("books") or [None])[0]
            if not book:
                raise HTTPException(404, "LibriVox does not know that recording.")
            sections = parse_librivox_sections(book)
            title = clean(book.get("title") or f"LibriVox {ident}")
            author = _lv_authors(book)
            archive = _archive_id(book.get("url_iarchive") or "")
            cover = f"{IA}/services/img/{archive}" if archive else ""
            src = (book.get("url_librivox") or f"https://librivox.org/{ident}").rstrip("/")
            librivox_id, librivox_url = ident, src
            subjects = subjects or [g.get("name") for g in book.get("genres") or [] if g.get("name")]
        else:
            ident = ident.strip()
            data = await _get_json(c, f"{IA}/metadata/{urllib.parse.quote(ident)}")
            sections = parse_archive_sections(data, ident)
            md = data.get("metadata") or {}
            title = clean(md.get("title") or ident)
            creator = md.get("creator")
            if isinstance(creator, list):
                creator = creator[0] if creator else ""
            author = clean(str(creator or ""))
            cover = f"{IA}/services/img/{ident}"
            src = f"{IA}/details/{ident}"
            found = re.search(r"https?://librivox\.org/[^\s\"'<>]+", md.get("description") or "")
            librivox_url = found.group(0).rstrip("/") if found else ""
            librivox_id = ""
        if not sections:
            raise HTTPException(422, "That recording has no playable chapters.")
        have = _existing_doc(src)
        if have:
            return {"doc": have, "existing": True}
        cover_bytes = None
        if cover:
            try:
                cover_bytes = (await _get(c, cover, timeout=20)).content
            except (HTTPException, httpx.HTTPError):
                cover_bytes = None
    blocks = [kit.extract.Block("h", "Chapters")] + [kit.extract.Block("h", s["title"]) for s in sections]
    d = kit.extract.Doc(title=title, author=author, kind="audiobook", source=src,
                        chapters=[kit.extract.Chapter("Chapters", blocks)])
    if cover_bytes:
        d.cover, d.cover_ext = cover_bytes, "jpg"
    extra = {"explore_source": "librivox", "sections": sections, "librivox_id": librivox_id,
             "librivox_url": librivox_url, "total_seconds": round(sum(s["duration"] for s in sections), 1),
             "subjects": subjects[:6],
             "narrators": sorted({r for s in sections for r in s.get("readers") or []})[:8]}
    doc = await asyncio.to_thread(kit.save_new_doc, d, extra)
    total = round(sum(s["duration"] for s in sections), 1)
    # An audiobook's "length" is its listening time, not the few minutes its chapter list would take.
    with kit.store.tx() as c:
        c.execute("update docs set minutes = ? where id = ?", (round(total / 60, 1), doc["id"]))
    return {"doc": kit.store.doc_row(doc["id"]) or doc, "existing": False}


# ---------------------------------------------------------------- audiobooks


def _audiobook(doc: str) -> tuple[dict, list[dict]]:
    try:
        meta, _body = kit.doc(doc)
    except KeyError as exc:
        raise HTTPException(404, "That audiobook is not in the library.") from exc
    if meta.get("kind") != "audiobook":
        raise HTTPException(400, "That document is not an audiobook.")
    sections = (meta.get("extra") or {}).get("sections") or []
    if not sections:
        raise HTTPException(404, "That audiobook has no chapters.")
    return meta, sections


@router.get("/audiobook/{doc}")
def audiobook(doc: str):
    meta, sections = _audiobook(doc)
    pos = kit.kv_get("explore", f"pos:{doc}") or {}
    return {"doc": {"id": meta["id"], "title": meta["title"], "author": meta["author"],
                    "cover": meta.get("cover") or "", "kind": meta["kind"]},
            "sections": [{"n": i, "title": s["title"], "url": s["url"], "duration": s.get("duration") or 0,
                          "readers": s.get("readers") or []} for i, s in enumerate(sections)],
            "total": round(sum(float(s.get("duration") or 0) for s in sections), 1),
            "narrators": (meta.get("extra") or {}).get("narrators") or [],
            "position": {"section": int(pos.get("section") or 0), "seconds": float(pos.get("seconds") or 0),
                         "updated": pos.get("updated")}}


@router.post("/audiobook/{doc}/position")
def save_position(doc: str, payload: dict):
    _meta, sections = _audiobook(doc)
    try:
        n = int(payload.get("section") or 0)
        seconds = float(payload.get("seconds") or 0)
    except (TypeError, ValueError) as exc:
        raise HTTPException(400, "Position needs a chapter and a time.") from exc
    n = max(0, min(len(sections) - 1, n))
    seconds = max(0.0, min(float(sections[n].get("duration") or 86400), seconds))
    value = {"section": n, "seconds": round(seconds, 1), "updated": time.time()}
    kit.kv_set("explore", f"pos:{doc}", value)
    return {"doc": doc, **value}


@router.get("/audiobook/{doc}/{n}/audio")
async def audiobook_audio(doc: str, n: int, request: Request, proxy: int = 0):
    """The chapter mp3. Direct by default (archive.org serves Range itself); ``?proxy=1`` streams it."""
    _meta, sections = _audiobook(doc)
    if not 0 <= n < len(sections):
        raise HTTPException(404, "That chapter does not exist.")
    url = sections[n]["url"]
    if not proxy:
        return RedirectResponse(url, status_code=307, headers={"Cache-Control": "public, max-age=600"})
    headers = {"User-Agent": UA}
    rng = request.headers.get("range")
    if rng:
        headers["Range"] = rng
    client = httpx.AsyncClient(timeout=httpx.Timeout(30, connect=10, read=120), follow_redirects=True)
    try:
        r = await client.send(client.build_request("GET", url, headers=headers), stream=True)
    except httpx.HTTPError as exc:
        await client.aclose()
        raise HTTPException(502, "archive.org is not answering.") from exc
    if r.status_code not in (200, 206):
        await r.aclose()
        await client.aclose()
        raise HTTPException(502, f"archive.org answered HTTP {r.status_code}.")
    out = {"Accept-Ranges": "bytes", "Content-Type": r.headers.get("content-type", "audio/mpeg")}
    for key in ("content-range", "content-length", "etag", "last-modified"):
        if key in r.headers:
            out[key.title()] = r.headers[key]

    async def body():
        try:
            async for chunk in r.aiter_bytes(65536):
                yield chunk
        finally:
            await r.aclose()
            await client.aclose()

    return StreamingResponse(body(), status_code=r.status_code, headers=out)


def parse_gutenberg_related(data: bytes | str) -> list[str]:
    """A Gutenberg book record links its author, subject and bookshelf indexes: the real "like this".

    The record's links live inside its single ``entry``, not at feed level.
    """
    root = ET.fromstring(data if isinstance(data, bytes) else data.encode())
    ns = {"a": "http://www.w3.org/2005/Atom"}
    links: list[str] = []
    for scope in (root, *root.findall("a:entry", ns)):
        links += [l.get("href") or "" for l in scope.findall("a:link", ns) if l.get("rel") == "related"]
    author = [h for h in links if "/ebooks/author/" in h]
    subjects = [h for h in links if "/ebooks/subject/" in h]
    shelves = [h for h in links if "/ebooks/bookshelf/" in h]
    return (author[:1] + subjects[:2] + shelves[:1])[:4]


def parse_gutenberg_subjects(data: bytes | str) -> list[str]:
    root = ET.fromstring(data if isinstance(data, bytes) else data.encode())
    ns = {"a": "http://www.w3.org/2005/Atom"}
    terms: list[str] = []
    for scope in (root, *root.findall("a:entry", ns)):
        terms += [c.get("term") for c in scope.findall("a:category", ns)
                  if c.get("scheme", "").endswith("LCSH") and c.get("term")]
    return [t for t in dict.fromkeys(terms) if t][:6]


def _norm_title(text: str) -> str:
    return re.sub(r"[^a-z0-9]+", " ", (text or "").lower()).strip()


def mix_lists(lists: list[list[dict]], *, limit: int = 12, drop_gid: int = 0, drop_title: str = "") -> list[dict]:
    """Round-robin across feeds so one author index cannot swamp the shelf; one row per work."""
    own = _norm_title(drop_title)
    seen_work: set[str] = set()
    seen_title: set[str] = set()
    out: list[dict] = []
    for row in itertools.zip_longest(*lists):
        for it in row:
            if not it or it.get("gid") == drop_gid:
                continue
            title = _norm_title(it.get("title") or "")
            work = f"{title}|{(it.get('author') or '').lower()}"
            if not title or work in seen_work or title in seen_title or (own and title == own):
                continue
            seen_work.add(work)
            seen_title.add(title)
            out.append(it)
            if len(out) >= limit:
                return out
    return out


# ---------------------------------------------------------------- covers


def _img_type(data: bytes) -> str:
    if data[:3] == b"\xff\xd8\xff":
        return "image/jpeg"
    if data[:8] == b"\x89PNG\r\n\x1a\n":
        return "image/png"
    if data[:6] in (b"GIF87a", b"GIF89a"):
        return "image/gif"
    if data[:4] == b"RIFF" and data[8:12] == b"WEBP":
        return "image/webp"
    return ""


_COVER_HOSTS = ("gutenberg.org", "standardebooks.org", "archive.org")


@router.get("/cover")
async def cover(u: str):
    """Catalogue covers through this server: the page's CSP allows same-origin images only."""
    url = (u or "").strip()
    parts = urllib.parse.urlparse(url)
    host = (parts.hostname or "").lower()
    if parts.scheme != "https" or not any(host == h or host.endswith("." + h) for h in _COVER_HOSTS):
        raise HTTPException(400, "That is not a catalogue cover.")
    folder = kit.feature_dir("explore") / "covers"
    folder.mkdir(parents=True, exist_ok=True)
    path = folder / hashlib.sha1(url.encode()).hexdigest()
    if path.exists():
        data = path.read_bytes()
        return Response(data, media_type=_img_type(data) or "image/jpeg",
                        headers={"Cache-Control": "public, max-age=86400"})
    async with _client(25) as c:
        r = await _get(c, url)
    data = r.content
    kind = _img_type(data)
    if not kind or len(data) > 6_000_000:
        raise HTTPException(502, "That cover did not come back as an image.")
    path.write_bytes(data)
    return Response(data, media_type=kind, headers={"Cache-Control": "public, max-age=86400"})


# ---------------------------------------------------------------- more like this


@router.get("/similar/{doc}")
async def similar(doc: str, limit: int = 12):
    try:
        meta, _body = kit.doc(doc)
    except KeyError as exc:
        raise HTTPException(404, "That document is not in the library.") from exc
    limit = max(1, min(24, int(limit)))
    key = f"similar:{doc}"
    hit = _cached(key)
    if hit:
        return hit
    extra = meta.get("extra") or {}
    author = _author_key(meta.get("author") or "")
    subjects = [str(s) for s in (extra.get("subjects") or []) if s][:2]
    own = re.search(r"/ebooks/(\d+)", meta.get("source") or "")
    own_gid = int(own.group(1)) if own else 0
    lists: list[list[dict]] = []
    async with _client(15) as c:
        if own_gid:
            # Gutenberg's own record knows the author, subject and bookshelf indexes for this book.
            try:
                record = await _get(c, f"{GB}/ebooks/{own_gid}.opds")
                subjects = parse_gutenberg_subjects(record.content) or subjects
                feeds = await asyncio.gather(*[_get(c, GB + h) for h in parse_gutenberg_related(record.content)],
                                             return_exceptions=True)
                lists += [parse_gutenberg_opds(f.content) for f in feeds if isinstance(f, httpx.Response)]
            except (HTTPException, httpx.HTTPError, ET.ParseError):
                pass
        if sum(len(x) for x in lists) < limit:
            queries = [f'subject:"{s}"' for s in subjects]
            title_q = re.sub(r'["\\()\[\]:]', " ", meta.get("title") or "")[:80].strip()
            if title_q:
                queries.append(title_q)
            if author:
                queries.append(f'author:"{author}"')
            results = await asyncio.gather(*[_gb_shelf(c, query=q, limit=limit) for q in queries if q.strip()],
                                           return_exceptions=True)
            lists += [r for r in results if isinstance(r, list)]
    items = mix_lists(lists, limit=limit, drop_gid=own_gid, drop_title=meta.get("title") or "")
    out = {"doc": doc, "by": {"author": author, "subjects": subjects}, "items": items}
    _store(key, out)
    return out


def _author_key(author: str) -> str:
    """An author name as a search phrase: honorifics and life dates removed."""
    text = re.sub(r"\((?:ca\.?\s*)?\d{4}[^)]*\)", "", author or "")
    text = re.sub(r"^(?:sir|dame|dr|mr|mrs|ms|miss|rev|prof)\.?\s+", "", text.strip(), flags=re.I)
    return re.sub(r"\s+", " ", text).strip(" ,;")[:80]

