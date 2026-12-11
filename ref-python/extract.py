"""Turn files, links and pasted text into clean, speakable chapters.

Every importer returns a ``Doc``: title, author, optional cover bytes and a list
of chapters, each a list of blocks ``(kind, text)`` where kind is ``h`` (heading),
``p`` (paragraph) or ``q`` (quote). Clutter that should be shown but not read
(page numbers, running headers, reference lists) is removed or flagged here so
the player never has to guess.
"""
from __future__ import annotations

import io
import json
import re
import subprocess
import tempfile
import unicodedata
from collections import Counter
from dataclasses import dataclass, field
from pathlib import Path
from urllib.parse import urlparse

import warnings

import httpx

try:  # EPUB chapters are XHTML; the lxml HTML parser reads them fine.
    from bs4 import XMLParsedAsHTMLWarning
    warnings.filterwarnings("ignore", category=XMLParsedAsHTMLWarning)
except ImportError:  # pragma: no cover
    pass

UA = ("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) "
      "Chrome/141.0 Safari/537.36")


@dataclass
class Block:
    kind: str  # h | p | q
    text: str
    skip: bool = False  # shown dimmed, not read (reference lists, captions)
    role: int | None = None  # podcast speaker index; None for a normal narrator
    cue: str = ""  # Fish performance direction spoken before the text, never shown ("[curious]")


@dataclass
class Chapter:
    title: str
    blocks: list[Block] = field(default_factory=list)


@dataclass
class Doc:
    title: str
    author: str = ""
    kind: str = "text"  # epub | pdf | docx | txt | md | html | url | image | paste | podcast
    source: str = ""
    cover: bytes | None = None
    cover_ext: str = "jpg"
    chapters: list[Chapter] = field(default_factory=list)


class ImportError_(ValueError):
    """Shown to the user as-is."""


# ---------------------------------------------------------------- text helpers

_WS = re.compile(r"[ \t\u00a0\u2000-\u200b]+")


def clean(text: str) -> str:
    text = unicodedata.normalize("NFC", text or "")
    text = text.replace("\u00ad", "").replace("\ufeff", "")
    text = re.sub(r"(\w)-\n(\w)", r"\1\2", text)  # hyphenated line breaks
    text = re.sub(r"\s*\n\s*", " ", text)
    return _WS.sub(" ", text).strip()


def _is_heading_line(line: str) -> bool:
    s = line.strip()
    if not s or len(s) > 80:
        return False
    return bool(re.match(r"^(chapter|book|part|section|act|prologue|epilogue|preface|introduction)\b[\s.:\-]*([ivxlcdm\d]+|[a-z]+)?\b",
                         s, re.I)) or (s.isupper() and 3 <= len(s) <= 60 and len(s.split()) <= 8)


_CHAPTER_WORD = re.compile(r"^(chapter|book|part|section|act|prologue|epilogue|preface|introduction|letter)\b"
                           r"[\s.:\-]*([ivxlcdm]+|\d+|[a-z]+)?\b", re.I)


def _chapters_from_paragraphs(paras: list[str], title: str) -> list[Chapter]:
    """Split plain text into chapters at chapter-word headings ("Chapter IV").

    Upper-case lines ("GEORGE ALLEN PUBLISHER") only split chapters when the text
    has no chapter words at all; otherwise they stay inline as headings.
    """
    by_word = sum(1 for p in paras if len(p) < 80 and _CHAPTER_WORD.match(p.strip())) >= 2
    chapters: list[Chapter] = []
    cur = Chapter(title)
    for p in paras:
        s = p.strip()
        word_head = len(s) < 80 and bool(_CHAPTER_WORD.match(s))
        if (word_head if by_word else _is_heading_line(s)):
            if cur.blocks:
                chapters.append(cur)
            cur = Chapter(s.rstrip(".:]").strip(), [Block("h", s.rstrip("]").strip())])
            continue
        cur.blocks.append(Block("h" if _is_heading_line(s) else "p", s))
    if cur.blocks:
        chapters.append(cur)
    return chapters or [Chapter(title, [])]


# ---------------------------------------------------------------- plain text / markdown

def _gutenberg_trim(text: str) -> str:
    """Keep only the work itself from a Project Gutenberg plain-text file."""
    start = re.search(r"\*\*\* ?START OF (THE|THIS) PROJECT GUTENBERG[^\n]*\n", text, re.I)
    if start:
        text = text[start.end():]
    end = re.search(r"\*\*\* ?END OF (THE|THIS) PROJECT GUTENBERG", text, re.I)
    if end:
        text = text[: end.start()]
    return text


def from_text(raw: str, title: str = "", kind: str = "txt") -> Doc:
    text = raw.replace("\r\n", "\n").replace("\r", "\n")
    text = _gutenberg_trim(text)
    text = re.sub(r"\[(Illustration|Picture|Image)[^\]]*\]", "", text, flags=re.I | re.S)
    if kind == "md":
        return _from_markdown(text, title)
    paras = [clean(p) for p in re.split(r"\n\s*\n", text)]
    paras = [p for p in paras if p and not re.fullmatch(r"[\W\d_]+", p)]
    if not paras:
        raise ImportError_("That text is empty.")
    guess = title or paras[0][:80]
    return Doc(title=guess, kind=kind, chapters=_chapters_from_paragraphs(paras, guess))


def _from_markdown(text: str, title: str) -> Doc:
    chapters: list[Chapter] = []
    cur: Chapter | None = None
    buf: list[str] = []
    doc_title = title

    def flush():
        nonlocal buf
        if buf:
            para = clean("\n".join(buf))
            para = re.sub(r"!\[[^\]]*\]\([^)]*\)", "", para)
            para = re.sub(r"\[([^\]]+)\]\([^)]*\)", r"\1", para)
            para = re.sub(r"[*_`]{1,3}([^*_`]+)[*_`]{1,3}", r"\1", para)
            kind = "q" if para.startswith(">") else "p"
            para = para.lstrip("> ").strip()
            if para:
                nonlocal cur
                if cur is None:
                    cur = Chapter(doc_title or "Start")
                cur.blocks.append(Block(kind, para))
        buf = []

    for line in text.split("\n"):
        m = re.match(r"^(#{1,3})\s+(.*)", line)
        if m:
            flush()
            head = clean(m.group(2))
            if not doc_title:
                doc_title = head
            if len(m.group(1)) <= 2 or cur is None:
                if cur is not None and cur.blocks:
                    chapters.append(cur)
                cur = Chapter(head, [Block("h", head)])
            else:
                cur.blocks.append(Block("h", head))
        elif not line.strip():
            flush()
        elif re.match(r"^\s*([-*+]|\d+\.)\s+", line):
            flush()
            buf.append(re.sub(r"^\s*([-*+]|\d+\.)\s+", "", line))
            flush()
        else:
            buf.append(line)
    flush()
    if cur is not None and cur.blocks:
        chapters.append(cur)
    if not chapters:
        raise ImportError_("That document is empty.")
    return Doc(title=doc_title or chapters[0].title, kind="md", chapters=chapters)


# ---------------------------------------------------------------- HTML (files, articles)

def _strip_html_clutter(soup, keep_tables: bool = False) -> None:
    """Remove what a narrator should never read: page-number anchors, captions, note markers."""
    tags = ["script", "style", "nav", "footer", "header", "aside", "form", "noscript", "svg", "figure", "img", "sup"]
    if not keep_tables:
        tags.append("table")
    for bad in soup(tags):
        bad.decompose()
    for el in soup.select(".x-ebookmaker-pageno, .pagenum, .pageno, .page-number, .caption, .figcaption, "
                          ".footnote, .footnotes, .noteref, .fnanchor, .pginternal-noteref"):
        el.decompose()
    for a in soup.find_all("a"):
        typ = (a.get("epub:type") or a.get("role") or "")
        if "noteref" in typ or "doc-noteref" in typ:
            a.decompose()


def _br_paragraphs(soup) -> list[Block]:
    """Old-school pages (tables, <font>, paragraphs split by <br><br>): find the densest
    text container and split it on blank lines."""
    best, best_len = None, 0
    for el in soup.find_all(["td", "div", "article", "main", "body", "font"]):
        n = len(el.get_text(" ", strip=True))
        if n > best_len and len(el.find_all(["td", "div"])) < 6:
            best, best_len = el, n
    if best is None:
        return []
    for br in best.find_all("br"):
        br.replace_with("\n")
    raw = best.get_text("")
    paras = [clean(p) for p in re.split(r"\n\s*\n", raw)]
    out: list[Block] = []
    for p in paras:
        if len(p) <= 1:
            continue
        if re.fullmatch(r"(notes?|footnotes?)", p, re.I):
            out.append(Block("h", p))
            continue
        if out and out[-1].kind == "h" and re.fullmatch(r"(notes?|footnotes?)", out[-1].text, re.I):
            out[-1].skip = True
        if re.match(r"^\[\d+\]", p) or (out and out[-1].skip and out[-1].kind == "p" and re.match(r"^\[\d+\]", p)):
            out.append(Block("p", p, skip=True))  # endnote bodies: shown dimmed, not read
            continue
        if re.fullmatch(r"(thanks to .*|related:?)", p, re.I | re.S) and len(p) < 400:
            out.append(Block("p", p, skip=True))
            continue
        out.append(Block("p", p))
    return out


def _html_blocks(soup) -> list[Block]:
    if not soup.find_all(["p", "h1", "h2", "h3", "li", "blockquote"]):
        _strip_html_clutter(soup, keep_tables=True)  # layout tables hold the text on such pages
        return _br_paragraphs(soup)
    _strip_html_clutter(soup)
    blocks: list[Block] = []
    for el in soup.find_all(["h1", "h2", "h3", "h4", "p", "blockquote", "li", "pre"]):
        if el.find_parent(["blockquote", "li"]) and el.name in ("p",):
            continue
        txt = clean(el.get_text(" "))
        if not txt or len(txt) < 2:
            continue
        if el.name in ("h1", "h2", "h3", "h4"):
            blocks.append(Block("h", txt))
        elif el.name == "blockquote":
            blocks.append(Block("q", txt))
        elif el.name == "pre":
            blocks.append(Block("p", txt, skip=True))
        else:
            blocks.append(Block("p", txt))
    return blocks


def _blocks_to_chapters(blocks: list[Block], title: str, split_levels=("h",)) -> list[Chapter]:
    chapters: list[Chapter] = []
    cur = Chapter(title)
    for b in blocks:
        if b.kind == "h" and (cur.blocks and any(x.kind != "h" for x in cur.blocks)):
            chapters.append(cur)
            cur = Chapter(b.text[:90], [b])
        elif b.kind == "h" and not cur.blocks:
            cur = Chapter(b.text[:90], [b])
        else:
            cur.blocks.append(b)
    if cur.blocks:
        chapters.append(cur)
    return chapters


def from_html(raw: bytes | str, title: str = "") -> Doc:
    from bs4 import BeautifulSoup
    soup = BeautifulSoup(raw, "lxml")
    t = title or (soup.title.get_text(strip=True) if soup.title else "") or "Untitled page"
    blocks = _html_blocks(soup)
    if not blocks:
        raise ImportError_("No readable text found in that page.")
    return Doc(title=t, kind="html", chapters=_blocks_to_chapters(blocks, t))


# ---------------------------------------------------------------- EPUB

def from_epub(data: bytes, filename: str = "") -> Doc:
    import ebooklib
    from bs4 import BeautifulSoup
    from ebooklib import epub

    with tempfile.NamedTemporaryFile(suffix=".epub") as tmp:
        tmp.write(data)
        tmp.flush()
        try:
            book = epub.read_epub(tmp.name, options={"ignore_ncx": True})
        except Exception as exc:  # malformed archives
            raise ImportError_(f"Could not open that EPUB ({type(exc).__name__}).") from exc

    def meta(name):
        vals = book.get_metadata("DC", name)
        return clean(vals[0][0]) if vals else ""

    title = meta("title") or Path(filename).stem or "Untitled book"
    author = meta("creator")

    cover, cover_ext = None, "jpg"
    for item in book.get_items():
        if item.get_type() == ebooklib.ITEM_COVER or (
                item.get_type() == ebooklib.ITEM_IMAGE and "cover" in (item.get_name() + (item.get_id() or "")).lower()):
            cover = item.get_content()
            cover_ext = (item.get_name().rsplit(".", 1)[-1] or "jpg").lower()
            break

    blocks: list[Block] = []
    for idref, _linear in book.spine:
        item = book.get_item_with_id(idref)
        if item is None or item.get_type() != ebooklib.ITEM_DOCUMENT:
            continue
        name = (item.get_name() or "").lower()
        if any(k in name for k in ("toc", "nav", "copyright", "titlepage", "wrap0000")):
            continue
        soup = BeautifulSoup(item.get_content(), "lxml")
        for junk in soup.select("#pg-header, #pg-footer, section.pg-boilerplate, .pg-boilerplate, nav, .toc"):
            junk.decompose()
        doc_blocks = _html_blocks(soup)
        if doc_blocks and doc_blocks[0].kind != "h":
            head = soup.find(["h1", "h2", "h3"])
            if head is None and blocks:
                blocks.append(Block("h", f"Section {sum(1 for b in blocks if b.kind == 'h') + 1}"))
        blocks.extend(doc_blocks)
    blocks = [b for b in blocks if not re.fullmatch(r"(contents|table of contents)", b.text, re.I)]
    if not any(b.kind != "h" for b in blocks):
        raise ImportError_("That EPUB has no readable text (it may be DRM-protected).")
    chapters = _blocks_to_chapters(blocks, title)
    # Drop front-matter chapters that are only a heading, and Gutenberg's license tail.
    chapters = [c for c in chapters if any(b.kind != "h" for b in c.blocks)]
    chapters = [c for c in chapters if not re.search(r"project gutenberg (license|ebook)", c.title, re.I)]
    return Doc(title=title, author=author, kind="epub", cover=cover, cover_ext=cover_ext, chapters=chapters)


# ---------------------------------------------------------------- PDF

_PAGE_NUM = re.compile(r"^(page\s*)?[\divxlcdm]{1,6}(\s*(of|/)\s*\d+)?$", re.I)
_REF_HEAD = re.compile(r"^(references|bibliography|works cited|literature cited)$", re.I)


def _norm_line(s: str) -> str:
    return re.sub(r"\d+", "#", s.strip().lower())


def _order_blocks(blocks, width):
    """Reading order for one or two columns: full-width blocks split the page into bands."""
    mid = width / 2
    bands, band = [], []
    for b in sorted(blocks, key=lambda b: (round(b[1]), b[0])):
        x0, _, x1 = b[0], b[1], b[2]
        if x1 - x0 > width * 0.62:
            if band:
                bands.append(band)
                band = []
            bands.append([b])
        else:
            band.append(b)
    if band:
        bands.append(band)
    out = []
    for band in bands:
        left = [b for b in band if (b[0] + b[2]) / 2 < mid]
        right = [b for b in band if (b[0] + b[2]) / 2 >= mid]
        two_col = left and right and max(b[2] for b in left) < mid + width * 0.08
        if two_col:
            out += sorted(left, key=lambda b: b[1]) + sorted(right, key=lambda b: b[1])
        else:
            out += sorted(band, key=lambda b: (b[1], b[0]))
    return out


def _ocr_png(png: bytes) -> str:
    with tempfile.NamedTemporaryFile(suffix=".png") as f:
        f.write(png)
        f.flush()
        r = subprocess.run(["tesseract", f.name, "stdout", "-l", "eng", "--psm", "3"],
                           capture_output=True, text=True, timeout=120)
    return r.stdout


def from_pdf(data: bytes, filename: str = "") -> Doc:
    import pymupdf

    try:
        pdf = pymupdf.open(stream=data, filetype="pdf")
    except Exception as exc:
        raise ImportError_(f"Could not open that PDF ({type(exc).__name__}).") from exc
    if pdf.needs_pass:
        raise ImportError_("That PDF is password-protected.")
    meta = pdf.metadata or {}
    title = clean(meta.get("title") or "") or Path(filename).stem.replace("_", " ") or "Untitled PDF"
    author = clean(meta.get("author") or "")

    pages = []  # list of (page_height, [(x0,y0,x1,y1,text,size)])
    edge_counts: Counter = Counter()
    ocr_pages = 0
    for page in pdf:
        w, h = page.rect.width, page.rect.height
        raw_blocks = [b for b in page.get_text("blocks", sort=False) if b[6] == 0 and b[4].strip()]
        if sum(len(b[4]) for b in raw_blocks) < 25 and ocr_pages < 200:
            png = page.get_pixmap(dpi=220).tobytes("png")
            txt = _ocr_png(png)
            ocr_pages += 1
            raw_blocks = [(0, i * 10.0, w * 0.5, i * 10.0 + 9, para, 0, 0)
                          for i, para in enumerate(re.split(r"\n\s*\n", txt)) if para.strip()]
        ordered = _order_blocks(raw_blocks, w)
        pages.append((h, ordered))
        for b in ordered:
            if b[1] < h * 0.09 or b[3] > h * 0.91:
                edge_counts[_norm_line(b[4])] += 1

    n = max(1, len(pages))
    repeated = {k for k, c in edge_counts.items() if c >= max(3, n * 0.3)}

    if not title or title.lower() in ("untitled", "microsoft word") or len(title) < 3:
        title = Path(filename).stem or "Untitled PDF"
    # Prefer the first page's largest horizontal text as the title when metadata is junk.
    if pdf.page_count and (not meta.get("title") or len(meta.get("title", "")) < 4):
        try:
            spans = [(s["size"], s["text"]) for b in pdf[0].get_text("dict")["blocks"] for l in b.get("lines", [])
                     if abs(l.get("dir", (1, 0))[1]) < 0.1  # skip rotated margin stamps (arXiv ids)
                     for s in l["spans"] if s["text"].strip() and not re.search(r"arXiv:\d", s["text"])]
            if spans:
                top = max(s[0] for s in spans)
                cand = clean(" ".join(t for sz, t in spans if sz >= top - 0.5))
                if 4 <= len(cand) <= 160:
                    title = cand
        except Exception:
            pass

    blocks: list[Block] = []
    in_refs = False
    # Front matter of papers: everything on page 1 above "Abstract" that is not the title
    # (author names, affiliations, emails, license notes) is shown dimmed, not read.
    has_abstract = any(re.fullmatch(r"abstract", clean(b[4]), re.I) for _, ordered in pages[:2] for b in ordered)
    front = has_abstract
    for page_no, (h, ordered) in enumerate(pages):
        for b in ordered:
            raw = b[4]
            if (b[1] < h * 0.09 or b[3] > h * 0.91) and _norm_line(raw) in repeated:
                continue
            text = clean(raw)
            if not text or _PAGE_NUM.match(text):
                continue
            if re.fullmatch(r"abstract", text, re.I):
                front = False
            elif front and page_no <= 1:
                if text == title:
                    blocks.append(Block("h", text))
                else:
                    blocks.append(Block("p", text, skip=True))
                continue
            if re.search(r"\barXiv:\d{4}\.\d{4,5}", text) and len(text) < 80:
                continue
            if re.search(r"@[\w-]+\.\w+", text) and len(text) < 160:  # author / contact lines
                blocks.append(Block("p", text, skip=True))
                continue
            if re.match(r"^[∗*†‡§¶]", text) or re.match(r"^\d{1,2}(st|nd|rd|th) (Conference|Annual|International)", text):
                blocks.append(Block("p", text, skip=True))  # footnotes and venue lines
                continue
            if re.match(r"^(figure|fig\.|table)\s*\d+[.:]", text, re.I):
                blocks.append(Block("p", text, skip=True))
                continue
            short = len(text) < 70 and not text.endswith((".", ",", ";", ":")) and len(text.split()) <= 9
            numbered_head = re.match(r"^(\d+(\.\d+)*\.?|[IVX]+\.)\s+[A-Z][^.]{2,60}$", text)
            if _REF_HEAD.match(text):
                in_refs = True
                blocks.append(Block("h", text))
                continue
            if numbered_head or (short and text[:1].isupper() and not in_refs and len(text) > 3
                                 and not re.search(r"[=+<>∑∏√∈≤≥]|\d{2,}", text)):
                blocks.append(Block("h", text, skip=in_refs))
                continue
            if re.fullmatch(r"[\W\d\sA-Za-z]{0,40}", text) and re.search(r"[=+<>∑∏√∈≤≥()]", text) and len(text) < 60:
                blocks.append(Block("p", text, skip=True))  # display equations
                continue
            # A block that continues mid-sentence from the previous one (page or column break).
            if blocks and blocks[-1].kind == "p" and not blocks[-1].skip and blocks[-1].text[-1:] not in ".!?\"”’:)" \
                    and text[:1].islower():
                blocks[-1].text += " " + text
                continue
            blocks.append(Block("p", text, skip=in_refs))
    if not any(b.kind == "p" and not b.skip for b in blocks):
        raise ImportError_("No readable text found in that PDF.")
    # Headings found by the size heuristic are often noisy in PDFs; split chapters only at
    # numbered headings or obvious section words, keep the others inline.
    chapters: list[Chapter] = []
    cur = Chapter(title)
    for b in blocks:
        if b.kind == "h" and (re.match(r"^(\d+\.?\s|[IVX]+\.\s|abstract$|introduction$|conclusions?$|references$|appendix)", b.text, re.I)) \
                and any(x.kind == "p" or x.text == title for x in cur.blocks):
            chapters.append(cur)
            cur = Chapter(b.text[:90], [b])
        else:
            cur.blocks.append(b)
    if cur.blocks:
        chapters.append(cur)
    cover = None
    try:
        cover = pdf[0].get_pixmap(dpi=72).tobytes("png")
    except Exception:
        pass
    return Doc(title=title, author=author, kind="pdf", cover=cover, cover_ext="png", chapters=chapters)


# ---------------------------------------------------------------- DOCX

def from_docx(data: bytes, filename: str = "") -> Doc:
    import docx

    try:
        d = docx.Document(io.BytesIO(data))
    except Exception as exc:
        raise ImportError_(f"Could not open that Word file ({type(exc).__name__}).") from exc
    title = clean(d.core_properties.title or "") or Path(filename).stem or "Untitled document"
    author = clean(d.core_properties.author or "")
    blocks: list[Block] = []
    for p in d.paragraphs:
        text = clean(p.text)
        if not text:
            continue
        style = (p.style.name or "").lower() if p.style is not None else ""
        if style.startswith("heading") or style == "title":
            blocks.append(Block("h", text))
        elif "quote" in style:
            blocks.append(Block("q", text))
        else:
            blocks.append(Block("p", text))
    if not blocks:
        raise ImportError_("That Word file is empty.")
    return Doc(title=title, author=author, kind="docx", chapters=_blocks_to_chapters(blocks, title))


# ---------------------------------------------------------------- images (OCR)

def from_image(data: bytes, filename: str = "") -> Doc:
    with tempfile.NamedTemporaryFile(suffix=Path(filename).suffix or ".png") as f:
        f.write(data)
        f.flush()
        r = subprocess.run(["tesseract", f.name, "stdout", "-l", "eng"], capture_output=True, text=True, timeout=120)
    if not r.stdout.strip():
        raise ImportError_("No text found in that image.")
    doc = from_text(r.stdout, title=Path(filename).stem or "Scanned page", kind="image")
    return doc


# ---------------------------------------------------------------- links

BOT_UA = "Lorelei/1.0 (self-hosted read-aloud app; https://github.com/amadean/lorelei)"
_POLITE_HOSTS = ("wikipedia.org", "wikimedia.org", "wiktionary.org", "wikisource.org", "gutenberg.org", "arxiv.org")


def _fetch(url: str) -> httpx.Response:
    host = (urlparse(url).hostname or "").lower()
    # Wikimedia and similar sites ask for a descriptive agent and rate-limit browser-looking scrapers.
    ua = BOT_UA if host.endswith(_POLITE_HOSTS) else UA
    with httpx.Client(follow_redirects=True, timeout=30, headers={"User-Agent": ua, "Accept-Language": "en"}) as c:
        r = c.get(url)
    if r.status_code >= 400:
        raise ImportError_(f"That link answered HTTP {r.status_code}.")
    return r


def _from_x(url: str) -> Doc:
    m = re.search(r"/([^/]+)/status/(\d+)", urlparse(url).path)
    if not m:
        raise ImportError_("That X link has no post id.")
    user, sid = m.groups()
    r = _fetch(f"https://api.fxtwitter.com/{user}/status/{sid}")
    t = (r.json() or {}).get("tweet") or {}
    author = (t.get("author") or {}).get("name") or user
    paras: list[str] = []
    art = t.get("article")
    if isinstance(art, dict) and art.get("content"):
        content = art["content"]
        for blk in content.get("blocks", []) if isinstance(content, dict) else []:
            if blk.get("text"):
                paras.append(clean(blk["text"]))
    text = t.get("text") or ""
    paras = [p for p in (clean(x) for x in re.split(r"\n\s*\n", text)) if p] + paras
    q = t.get("quote")
    if q and q.get("text"):
        paras.append(clean(f"Quoting {(q.get('author') or {}).get('name', '')}: {q['text']}"))
    if not paras:
        raise ImportError_("That post has no text to read.")
    title = (art.get("title") if isinstance(art, dict) else None) or f"Post by {author}"
    return Doc(title=title, author=author, kind="url", source=url,
               chapters=[Chapter(title, [Block("p", p) for p in paras])])


_JUNK_SECTION = re.compile(
    r"^(references|external links|see also|further reading|notes|footnotes|sources|bibliography|citations|"
    r"more recent articles|related( (posts|articles|stories))?|recommended|comments?|share( this)?|"
    r"read more|popular|trending|subscribe|newsletter|about the author|tags|categories|archives?)\s*:?$", re.I)


def _tidy_web(d: Doc) -> Doc:
    """Clean what article extractors leave behind and dim trailing site furniture."""
    for ch in d.chapters:
        for b in ch.blocks:
            t = b.text
            t = re.sub(r"<sup>.*?</sup>", "", t)
            t = re.sub(r"</?\w+[^>]*>", "", t)                       # stray inline tags
            t = t.replace("\\[", "[").replace("\\]", "]").replace("\\*", "*").replace("\\_", "_")
            t = re.sub(r"\[[^\]]*[ːəɪʊʁɐɛɔæʃʒθðŋ][^\]]*\]", "", t)   # bracketed IPA
            t = re.sub(r"/[^/\s()]*[ːəɪʊʁɐɛɔæʃʒθðŋˈˌ][^/()]*/", "", t)  # slashed IPA
            t = re.sub(r"\(\s*//\s*", "(", t)                          # empty IPA slashes left behind
            t = re.sub(r"\(\s*[A-Z]{2,}(-[a-zəɪ]+)+;\s*", "(", t)       # respelling "LORR-ə-ly;"
            t = re.sub(r"\bpronounced\s+(or\s+)?[;,)]", "", t)
            t = re.sub(r"ⓘ", "", t)
            t = re.sub(r"\(\s*[;,]?\s*\)", "", t)
            t = re.sub(r"\s{2,}", " ", t).replace(" ,", ",").replace("( ", "(").strip()
            b.text = t
        ch.blocks = [b for b in ch.blocks if b.text]
    # Everything from the first junk section heading onward is shown dimmed, not read.
    junk = False
    for ch in d.chapters:
        if _JUNK_SECTION.match(ch.title.strip()):
            junk = True
        for b in ch.blocks:
            if b.kind == "h" and _JUNK_SECTION.match(b.text.strip()):
                junk = True
            if junk:
                b.skip = True
    if d.author and (len(d.author) > 60 or re.search(r"authority control|viaf|wikipedia", d.author, re.I)):
        d.author = ""
    return d


def from_url(url: str) -> Doc:
    url = url.strip()
    if not re.match(r"^https?://", url):
        url = "https://" + url
    host = (urlparse(url).hostname or "").lower()
    if host.endswith(("x.com", "twitter.com")):
        return _from_x(url)
    r = _fetch(url)
    ctype = r.headers.get("content-type", "").lower()
    name = Path(urlparse(url).path).name
    if "pdf" in ctype or name.lower().endswith(".pdf"):
        d = from_pdf(r.content, name)
    elif "epub" in ctype or name.lower().endswith(".epub"):
        d = from_epub(r.content, name)
    elif ctype.startswith("text/plain"):
        d = from_text(r.text, title=name)
    else:
        import trafilatura
        html = r.text
        md = trafilatura.extract(html, url=url, output_format="markdown", include_comments=False,
                                 include_tables=False, include_images=False, favor_precision=True, with_metadata=False,
                                 include_formatting=True)  # keeps headings, so articles get chapters
        meta = trafilatura.extract_metadata(html, default_url=url)
        title = (meta.title if meta and meta.title else "") or host
        if not md or len(md) < 200:
            # Layout-table pages (<br><br> paragraphs): trafilatura's recall mode flattens them into one
            # block, so read the densest container ourselves and split on blank lines.
            from bs4 import BeautifulSoup
            blocks = _br_paragraphs(BeautifulSoup(html, "lxml"))
            if sum(len(b.text) for b in blocks) > 200 and len(blocks) > 1:
                d = Doc(title=title, author=(meta.author if meta and meta.author else "") or host.removeprefix("www."),
                        kind="url", chapters=[Chapter(title, [b for b in blocks if b.text != title])])
                d.source = url
                return _tidy_web(d)
        if md and len(md) > 200:
            d = _from_markdown(md, title)
            d.title = title
            d.author = (meta.author if meta and meta.author else "") or (meta.sitename if meta and meta.sitename else host)
        else:
            d = from_html(html, title)
        d.kind = "url"
        _tidy_web(d)
        if not d.author:
            d.author = (meta.sitename if meta and meta.sitename else "") or host.removeprefix("www.")
    d.source = url
    return d


# ---------------------------------------------------------------- dispatcher

def from_file(data: bytes, filename: str) -> Doc:
    ext = Path(filename).suffix.lower().lstrip(".")
    head = data[:8]
    if ext == "pdf" or head.startswith(b"%PDF"):
        return from_pdf(data, filename)
    if ext == "epub" or (head.startswith(b"PK") and b"mimetypeapplication/epub" in data[:100]):
        return from_epub(data, filename)
    if ext == "docx":
        return from_docx(data, filename)
    if ext in ("png", "jpg", "jpeg", "webp", "tif", "tiff", "bmp", "gif"):
        return from_image(data, filename)
    if ext in ("html", "htm", "xhtml"):
        d = from_html(data, Path(filename).stem)
        return d
    try:
        text = data.decode("utf-8")
    except UnicodeDecodeError:
        text = data.decode("latin-1")
    kind = "md" if ext in ("md", "markdown") else "txt"
    d = from_text(text, title=Path(filename).stem.replace("_", " ") if kind == "txt" else "", kind=kind)
    if kind == "txt" and (not d.title or d.title == Path(filename).stem):
        d.title = Path(filename).stem.replace("_", " ").replace("-", " ").strip() or d.title
    return d


def guess_gutenberg_meta(doc: Doc, raw_text: str) -> None:
    t = re.search(r"^Title:\s*(.+)$", raw_text, re.M)
    a = re.search(r"^Author:\s*(.+)$", raw_text, re.M)
    if t:
        old = doc.title
        doc.title = clean(t.group(1))
        if doc.chapters and doc.chapters[0].title == old:
            doc.chapters[0].title = doc.title
    if a:
        doc.author = clean(a.group(1))
