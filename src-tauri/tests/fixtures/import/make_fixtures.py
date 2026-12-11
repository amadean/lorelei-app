#!/usr/bin/env python3
"""Build the import fixtures for the Rust port.

Run with the reference venv:
  cd <python reference app> && .venv/bin/python \
      ./src-tauri/tests/fixtures/import/make_fixtures.py

story.txt and gutenberg_search.opds are downloaded from Project Gutenberg
(public domain); everything else is generated here so the fixtures are real
files, not hand-written XML.
"""
from __future__ import annotations

import io
import pathlib
import re
import zipfile

HERE = pathlib.Path(__file__).resolve().parent
RAW = (HERE / "story.txt").read_text(encoding="utf-8", errors="replace")

# ---------------------------------------------------------------- helpers


def story_section(heading: str) -> str:
    """Pull one story body out of the Poe volume plain text."""
    m = re.search(rf"^{re.escape(heading)}\.?\s*$", RAW, re.M)
    if not m:
        raise SystemExit(f"section {heading!r} not found")
    rest = RAW[m.end():]
    nxt = re.search(r"^(THE |A |VON |MS\. )?[A-Z][A-Z'’\- ]{6,}$", rest, re.M)
    body = rest[: nxt.start()] if nxt else rest[:6000]
    paras = [re.sub(r"\s+", " ", p).strip() for p in re.split(r"\n\s*\n", body)]
    return "\n\n".join(p for p in paras if p)[:9000]


def esc(s: str) -> str:
    return (s.replace("&", "&amp;").replace("<", "&lt;").replace(">", "&gt;"))


# ---------------------------------------------------------------- EPUB

def build_epub() -> None:
    import pymupdf

    chapters = [
        ("The Tell-Tale Heart", story_section("THE TELL-TALE HEART")),
        ("The Black Cat", story_section("THE BLACK CAT")),
        ("The Masque of the Red Death", story_section("THE MASQUE OF THE RED DEATH")),
    ]
    # a cover, made with the same engine that writes the PDF fixture
    cdoc = pymupdf.open()
    page = cdoc.new_page(width=600, height=900)
    page.draw_rect(pymupdf.Rect(0, 0, 600, 900), color=None, fill=(0.09, 0.12, 0.2))
    page.insert_text((60, 300), "TALES", fontsize=64, color=(0.95, 0.9, 0.8))
    page.insert_text((60, 360), "Edgar Allan Poe", fontsize=22, color=(0.8, 0.75, 0.7))
    cover = page.get_pixmap(dpi=72).tobytes("jpeg")

    def chapter_xhtml(title: str, body: str) -> str:
        paras = "".join(f"<p>{esc(p)}</p>\n" for p in body.split("\n\n") if p.strip())
        return (
            '<?xml version="1.0" encoding="utf-8"?>\n'
            '<html xmlns="http://www.w3.org/1999/xhtml"><head><title>'
            f"{esc(title)}</title></head><body>\n<h1>{esc(title)}</h1>\n{paras}</body></html>\n"
        )

    nav_items = "".join(
        f'<li><a href="ch{i + 1}.xhtml">{esc(t)}</a></li>\n' for i, (t, _) in enumerate(chapters)
    )
    nav = (
        '<?xml version="1.0" encoding="utf-8"?>\n'
        '<html xmlns="http://www.w3.org/1999/xhtml" xmlns:epub="http://www.idpf.org/2007/ops">'
        "<head><title>Contents</title></head><body><nav epub:type=\"toc\" id=\"toc\">"
        f"<h1>Contents</h1><ol>{nav_items}</ol></nav></body></html>\n"
    )
    ncx_points = "".join(
        f'<navPoint id="np{i + 1}" playOrder="{i + 1}"><navLabel><text>{esc(t)}</text></navLabel>'
        f'<content src="ch{i + 1}.xhtml"/></navPoint>\n'
        for i, (t, _) in enumerate(chapters)
    )
    ncx = (
        '<?xml version="1.0" encoding="utf-8"?>\n'
        '<ncx xmlns="http://www.daisy.org/z3986/2005/ncx/" version="2005-1">'
        '<head><meta name="dtb:uid" content="urn:uuid:lorelei-fixture"/></head>'
        f"<docTitle><text>Tales</text></docTitle><navMap>{ncx_points}</navMap></ncx>\n"
    )
    manifest = "".join(
        f'<item id="ch{i + 1}" href="ch{i + 1}.xhtml" media-type="application/xhtml+xml"/>\n'
        for i in range(len(chapters))
    )
    spine = "".join(f'<itemref idref="ch{i + 1}"/>\n' for i in range(len(chapters)))
    opf = (
        '<?xml version="1.0" encoding="utf-8"?>\n'
        '<package xmlns="http://www.idpf.org/2007/opf" version="3.0" unique-identifier="uid">'
        '<metadata xmlns:dc="http://purl.org/dc/elements/1.1/">'
        '<dc:identifier id="uid">urn:uuid:lorelei-fixture</dc:identifier>'
        "<dc:title>Tales</dc:title><dc:creator>Edgar Allan Poe</dc:creator>"
        "<dc:language>en</dc:language>"
        '<meta property="dcterms:modified">2026-01-01T00:00:00Z</meta></metadata>'
        "<manifest>"
        '<item id="nav" href="nav.xhtml" media-type="application/xhtml+xml" properties="nav"/>'
        '<item id="ncx" href="toc.ncx" media-type="application/x-dtbncx+xml"/>'
        '<item id="cover-image" href="cover.jpg" media-type="image/jpeg" properties="cover-image"/>'
        '<item id="titlepage" href="titlepage.xhtml" media-type="application/xhtml+xml"/>'
        '<item id="copyright" href="copyright.xhtml" media-type="application/xhtml+xml"/>'
        f"{manifest}</manifest>"
        f'<spine toc="ncx"><itemref idref="titlepage"/><itemref idref="copyright"/>{spine}</spine>'
        '<guide><reference type="cover" href="titlepage.xhtml"/></guide></package>\n'
    )
    titlepage = (
        '<?xml version="1.0" encoding="utf-8"?>\n'
        '<html xmlns="http://www.w3.org/1999/xhtml"><head><title>Title</title></head><body>'
        "<h1>Tales</h1><p>Edgar Allan Poe</p></body></html>\n"
    )
    copyright_page = (
        '<?xml version="1.0" encoding="utf-8"?>\n'
        '<html xmlns="http://www.w3.org/1999/xhtml"><head><title>Copyright</title></head><body>'
        "<p>This ebook is for the use of anyone anywhere at no cost.</p></body></html>\n"
    )

    out = HERE / "story.epub"
    with zipfile.ZipFile(out, "w") as z:
        z.writestr(zipfile.ZipInfo("mimetype"), "application/epub+zip", compress_type=zipfile.ZIP_STORED)
        z.writestr(
            "META-INF/container.xml",
            '<?xml version="1.0"?>\n<container version="1.0" '
            'xmlns="urn:oasis:names:tc:opendocument:xmlns:container">'
            '<rootfiles><rootfile full-path="OEBPS/content.opf" '
            'media-type="application/oebps-package+xml"/></rootfiles></container>\n',
            compress_type=zipfile.ZIP_DEFLATED,
        )
        z.writestr("OEBPS/content.opf", opf, compress_type=zipfile.ZIP_DEFLATED)
        z.writestr("OEBPS/nav.xhtml", nav, compress_type=zipfile.ZIP_DEFLATED)
        z.writestr("OEBPS/toc.ncx", ncx, compress_type=zipfile.ZIP_DEFLATED)
        z.writestr("OEBPS/titlepage.xhtml", titlepage, compress_type=zipfile.ZIP_DEFLATED)
        z.writestr("OEBPS/copyright.xhtml", copyright_page, compress_type=zipfile.ZIP_DEFLATED)
        z.writestr("OEBPS/cover.jpg", cover, compress_type=zipfile.ZIP_DEFLATED)
        for i, (t, body) in enumerate(chapters):
            z.writestr(f"OEBPS/ch{i + 1}.xhtml", chapter_xhtml(t, body), compress_type=zipfile.ZIP_DEFLATED)
    print("wrote", out, out.stat().st_size)


# ---------------------------------------------------------------- DOCX

def build_docx() -> None:
    import docx

    d = docx.Document()
    d.core_properties.title = "Reading Notes"
    d.core_properties.author = "Makise Kurisu"
    d.add_heading("Reading Notes", level=0)  # Title style
    d.add_paragraph(
        "These notes cover three books I read this winter. They are short on purpose: "
        "one idea per section, written the way I would say it out loud."
    )
    d.add_heading("The Tell-Tale Heart", level=1)
    d.add_paragraph(
        "The narrator insists he is sane, then spends the whole story proving the opposite. "
        "Poe never lets him name the thing he hears, which is why the ending still works."
    )
    d.add_paragraph("The heart is not guilt. It is the sound of being watched.", style="Quote")
    d.add_heading("The Black Cat", level=1)
    d.add_paragraph(
        "A gentler horror until it is not. The second cat has no name, and that absence does "
        "more work than any description could."
    )
    d.add_heading("The Masque of the Red Death", level=1)
    d.add_paragraph(
        "Seven rooms, one direction, no exit. The abbey is a clock and the guests are the hands."
    )
    d.add_paragraph("Read it aloud. The sentences are built for breath.")
    out = HERE / "notes.docx"
    d.save(out)
    print("wrote", out, out.stat().st_size)


# ---------------------------------------------------------------- PDF

def build_pdf() -> None:
    import pymupdf

    doc = pymupdf.open()
    doc.set_metadata({"title": "Quarterly Notes", "author": "Makise Kurisu", "subject": "fixture"})
    HEADER = "QUARTERLY NOTES 2024"

    def para(page, y: float, text: str, size: float = 11, font: str = "helv") -> float:
        """Write one text box (one PDF block) and return the next y."""
        lines: list[str] = []
        for part in text.split("\n"):
            cur = ""
            for word in part.split():
                trial = f"{cur} {word}".strip()
                if cur and pymupdf.get_text_length(trial, fontname=font, fontsize=size) > 451:
                    lines.append(cur)
                    cur = word
                else:
                    cur = trial
            lines.append(cur)
        page.insert_text((72, y), "\n".join(lines), fontsize=size, fontname=font, lineheight=1.35)
        return y + len(lines) * size * 1.35 + 4

    page = doc.new_page(width=595, height=842)
    page.insert_text((72, 40), HEADER, fontsize=9, fontname="helv")
    page.insert_text((290, 800), "1", fontsize=10, fontname="helv")
    y = 110.0
    y = para(page, y, "1. Opening", 15, "hebo")
    y = para(page, y, "The first page carries the argument, and the argument is simple: a reader that "
                      "cannot tell a running header from a sentence will read the header aloud on every page.")
    # one block, two lines, word broken by a hyphen at the line end
    y = para(page, y, "It was an extra-\nordinary morning, the kind that starts with rain and ends with a decision.")
    y = para(page, y, "Page numbers are the second problem. A numeral at the foot of the page is not prose, "
                      "and no listener wants to hear it forty times in a row.")
    # ends without punctuation: the next page's first block continues this sentence
    y = para(page, y, "The sentence that runs off the bottom of this page is the last thing the page says, and it does not stop")

    page = doc.new_page(width=595, height=842)
    page.insert_text((72, 40), HEADER, fontsize=9, fontname="helv")
    page.insert_text((290, 800), "2", fontsize=10, fontname="helv")
    y = 110.0
    y = para(page, y, "here but keeps going into the next page, which is exactly how a page break should behave.")
    y = para(page, y, "Repetition across pages is the only signal available without fonts: a line that "
                      "sits in the top margin of every page is furniture, not text.")
    y = para(page, y, "Hyphen joins matter for the same reason. A word broken at the end of a line must "
                      "come back together, or the narrator reads a stumble.")
    y = para(page, y + 14, "2. Closing", 15, "hebo")
    y = para(page, y, "The last page exists to give the heuristics a normal amount of body text to keep, "
                      "and to show that a numbered section heading starts a new chapter.")

    page = doc.new_page(width=595, height=842)
    page.insert_text((72, 40), HEADER, fontsize=9, fontname="helv")
    page.insert_text((290, 800), "3", fontsize=10, fontname="helv")
    y = 110.0
    y = para(page, y, "A final page with one ordinary paragraph, so the fixture has three pages of text "
                      "and the repeated-header rule has the three sightings it needs.")
    out = HERE / "report.pdf"
    doc.save(out, garbage=3, deflate=True)
    print("wrote", out, out.stat().st_size, "pages", doc.page_count)


def _wrap(text: str, width: int) -> list[str]:
    words, lines, cur = text.split(), [], ""
    for w in words:
        if len(cur) + len(w) + 1 > width and cur:
            lines.append(cur)
            cur = w
        else:
            cur = f"{cur} {w}".strip()
    if cur:
        lines.append(cur)
    return lines


# ---------------------------------------------------------------- HTML

ARTICLE = """<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <title>Why a Reader Should Not Read the Navigation — The Margin</title>
  <style>body{font:16px/1.6 serif}</style>
</head>
<body>
<header class="site-header">
  <a href="/">The Margin</a>
  <nav><a href="/essays">Essays</a> <a href="/notes">Notes</a> <a href="/about">About</a></nav>
</header>
<main>
  <article>
    <h1>Why a Reader Should Not Read the Navigation</h1>
    <p class="byline">By Makise Kurisu · 12 March 2024</p>
    <p>Every page on the web is three documents stacked on top of each other: the article,
    the furniture around it, and the machinery that makes it move. A narrator should only
    ever see the first one.</p>
    <p>The furniture is easy to spot once you look for it. Menus repeat. Footers repeat.
    A cookie banner is a paragraph that exists to be dismissed.</p>
    <h2>The test</h2>
    <p>Read the page aloud yourself, out loud, from the top. The moment you say something
    you would never say to another person, you have found furniture.</p>
    <blockquote>A page that begins with "Skip to content" has already told you what it
    thinks of its own content.</blockquote>
    <h2>What survives</h2>
    <p>Headings, paragraphs, quotes. That is the whole vocabulary. Anything else — tables of
    figures, captions, footnotes — is shown but not spoken.</p>
    <ul>
      <li>Keep the byline out of the reading flow.</li>
      <li>Keep reference lists for the eyes.</li>
    </ul>
    <h2>References</h2>
    <p>[1] Nielsen, J. "How Users Read on the Web." 1997.</p>
    <p>[2] Poe, E. A. "The Tell-Tale Heart." 1843.</p>
  </article>
</main>
<aside class="related"><h3>Related</h3><p>Other essays you may like.</p></aside>
<footer><p>© 2024 The Margin. All rights reserved.</p></footer>
<script>window.dataLayer=[];</script>
</body>
</html>
"""


def build_scan_pdf() -> None:
    """A page with no text layer at all: the image-only case v1 refuses."""
    import pymupdf

    doc = pymupdf.open()
    page = doc.new_page(width=595, height=842)
    page.draw_rect(pymupdf.Rect(60, 60, 535, 780), color=(0, 0, 0), fill=(0.9, 0.9, 0.9))
    out = HERE / "scanned.pdf"
    doc.save(out, garbage=3, deflate=True)
    print("wrote", out, out.stat().st_size)


def build_html() -> None:
    out = HERE / "article.html"
    out.write_text(ARTICLE, encoding="utf-8")
    print("wrote", out, out.stat().st_size)


if __name__ == "__main__":
    build_epub()
    build_docx()
    build_pdf()
    build_scan_pdf()
    build_html()
