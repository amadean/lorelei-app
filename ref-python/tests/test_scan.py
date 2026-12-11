"""Scan pages: geometry -> paragraphs, running-head removal, page order, and the upload route.

Tesseract is not run here: the paragraph rebuild is checked on synthetic TSV rows (the exact
shape tesseract emits), and the route test replaces the two slow steps (preprocess, OCR) with
stubs so the wiring - upload, job, document, per-page confidence - is what is under test.
"""
from __future__ import annotations

import base64
import importlib
import time
from pathlib import Path

import pytest
from fastapi.testclient import TestClient
from hypothesis import given, settings
from hypothesis import strategies as st

from lorelei.features import scan

TINY_PNG = base64.b64decode(
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg=="
)

HEADER = "level\tpage_num\tblock_num\tpar_num\tline_num\tword_num\tleft\ttop\twidth\theight\tconf\ttext"


def tsv(*rows: tuple) -> str:
    """rows of (block, par, line, left, top, w, h, conf, text) -> tesseract TSV text."""
    out = [HEADER]
    for block, par, line, left, top, w, h, conf, text in rows:
        out.append(f"5\t1\t{block}\t{par}\t{line}\t1\t{left}\t{top}\t{w}\t{h}\t{conf}\t{text}")
    return "\n".join(out)


def line(text: str, y0: float, height: float = 20.0, x0: float = 10.0, x1: float = 500.0,
         conf: float = 92.0, block: int = 0) -> scan.Line:
    return scan.Line(text, x0, y0, x1, y0 + height, conf, block)


# ---------------------------------------------------------------- TSV -> lines

def test_parse_tsv_groups_words_into_lines():
    rows = tsv(
        (1, 1, 1, 10, 20, 40, 16, 96.5, "The"),
        (1, 1, 1, 55, 20, 60, 16, 92.0, "lighthouse"),
        (1, 1, 2, 10, 40, 80, 16, 88.0, "keeper"),
    )
    lines = scan.parse_tsv(rows)
    assert [l.text for l in lines] == ["The lighthouse", "keeper"]
    first = lines[0]
    assert (first.x0, first.y0, first.x1) == (10.0, 20.0, 115.0)
    assert first.conf == pytest.approx((96.5 + 92.0) / 2)
    assert lines[1].y0 > first.y0  # reading order down the page


def test_parse_tsv_ignores_header_and_empty_words():
    rows = tsv((1, 1, 1, 10, 20, 40, 16, 90.0, "Hello")) + "\n5\t1\t1\t1\t2\t1\t10\t40\t0\t0\t-1\t"
    assert [l.text for l in scan.parse_tsv(rows)] == ["Hello"]


# ---------------------------------------------------------------- lines -> paragraphs

def test_hyphenated_break_is_healed():
    rows = [line("the quick brown fox jumps over the lazy dog and contin-", 100),
            line("ues into the next line of the paragraph here", 122)]
    blocks = scan.paragraphs_from_rows(rows, scan.body_height(rows))
    assert len(blocks) == 1
    assert blocks[0][0] == "p"
    assert "continues into the next line" in blocks[0][1]
    assert "- " not in blocks[0][1]


def test_a_gap_starts_a_new_paragraph():
    rows = [line("the quick brown fox jumps over the lazy dog", 100),
            line("and carries on for a while on the same page", 122),
            line("a new thought begins after a wider gap of paper", 220)]
    blocks = scan.paragraphs_from_rows(rows, 20.0)
    assert [k for k, _ in blocks] == ["p", "p"]
    assert blocks[1][1].startswith("a new thought")


def test_a_taller_line_becomes_a_heading():
    rows = [line("Chapter Two", 100, height=30), line("the body text starts here and goes on", 140)]
    blocks = scan.paragraphs_from_rows(rows, 20.0)
    assert blocks[0] == ("h", "Chapter Two")
    assert blocks[1][0] == "p"


def test_paragraph_text_is_tidied():
    rows = [line("  spaced   out\u00a0words |", 100)]
    blocks = scan.paragraphs_from_rows(rows, 20.0)
    assert blocks[0][1] == "spaced out words"


# ---------------------------------------------------------------- running heads

def test_running_head_and_page_numbers_are_dropped_across_pages():
    pages = []
    for n in (1, 2, 3):
        pages.append([
            line("The Keeper's Log", 5, height=18),
            line(f"body text of page {n} that should survive intact", 400),
            line(str(n), 980, height=14),
        ])
    out = scan.drop_running(pages, [1000.0, 1000.0, 1000.0])
    for page, n in zip(out, (1, 2, 3)):
        texts = [l.text for l in page]
        assert "The Keeper's Log" not in texts
        assert str(n) not in texts
        assert any("should survive" in t for t in texts)


def test_an_edge_line_seen_once_is_kept():
    pages = [[line("The Keeper's Log", 5, height=18), line("body of one here now", 400)],
             [line("The Keeper's Log", 5, height=18), line("body of two here now", 400),
              line("a one-off note", 30, height=14)],
             [line("The Keeper's Log", 5, height=18), line("body of three here now", 400)]]
    out = scan.drop_running(pages, [1000.0] * 3)
    assert "a one-off note" in [l.text for l in out[1]]


# ---------------------------------------------------------------- document assembly

def _page(lines, h=1000.0, thumb=b"thumb"):
    return {"lines": lines, "height": h, "thumb": thumb, "conf": 90.0, "words": 5, "chars": 20,
            "rotate": 0, "skew": 0.0}


def test_pages_keep_their_order_and_the_first_page_is_the_cover():
    p1 = _page([line("First Chapter", 100, height=30), line("alpha beta gamma delta epsilon", 150)], thumb=b"one")
    p2 = _page([line("zulu yankee xray whiskey victor", 150)], thumb=b"two")
    doc = scan.build_document([p1, p2], "")
    text = " ".join(b.text for c in doc.chapters for b in c.blocks)
    assert text.index("alpha") < text.index("zulu")
    assert doc.title == "First Chapter"
    assert doc.cover == b"one" and doc.cover_ext == "png"
    assert doc.kind == "image"


def test_a_page_without_text_raises():
    with pytest.raises(scan.extract.ImportError_):
        scan.build_document([_page([])], "")


def test_title_hint_prefers_a_real_name_over_a_camera_file():
    assert scan._title_hint([{"name": "keeper-scans p1"}]).startswith("keeper scans")
    assert scan._title_hint([{"name": "The Keeper's Log 2.png"}]) == "The Keeper's Log"
    for camera in ("IMG_2043.png", "PXL_20231210_101500.jpg", "scan 0042.png", "live1.png"):
        assert scan._title_hint([{"name": camera}]).startswith("Scanned pages")


# ---------------------------------------------------------------- imaging

def _text_page(h=800, w=600):
    import numpy as np
    img = np.full((h, w), 255, dtype=np.float32)
    for y in range(60, h - 60, 34):
        img[y:y + 10, 60:w - 60] = 20
    return img


def test_estimate_skew_finds_the_tilt_and_undoes_it():
    import numpy as np
    page = _text_page()
    tilted = scan.rotate(page, 2.4)
    found = scan.estimate_skew(tilted)
    assert abs(abs(found) - 2.4) < 0.8, found
    fixed = scan.rotate(tilted, found)
    assert abs(scan.estimate_skew(fixed)) < 0.4
    assert np.isfinite(fixed).all()


def test_an_upright_page_is_left_alone():
    assert scan.estimate_skew(_text_page()) == 0.0


def test_flatten_lighting_whitens_paper_under_a_shadow():
    import numpy as np
    page = _text_page()
    shadow = np.linspace(0.55, 1.0, page.shape[1], dtype=np.float32)
    photo = np.clip(page * shadow, 0, 255)
    flat = scan.flatten_lighting(photo)
    assert flat[:, 20:55].mean() > 230   # dark corner paper comes back white
    assert flat[:, 545:595].mean() > 230  # and the bright margin does not blow out
    assert flat[60:69, 200:300].mean() < 90  # ink stays ink


def test_resize_keeps_the_whole_page_not_half_of_it():
    import numpy as np
    page = np.arange(2339 * 1653, dtype=np.float32).reshape(2339, 1653) % 251
    out = scan.resize_width(page, 1650)
    assert out.shape[1] == 1650 and out.shape[0] in (2333, 2334, 2335)
    assert out.dtype == np.uint8


@given(st.lists(st.floats(min_value=0, max_value=1000, allow_nan=False), min_size=0, max_size=6))
@settings(max_examples=25, deadline=None)
def test_join_lines_never_loses_a_word(y0s):
    rows = [line(f"words on line number {i} of this paragraph", y, height=20) for i, y in enumerate(sorted(y0s))]
    blocks = scan.paragraphs_from_rows(rows, 20.0)
    joined = " ".join(t for _, t in blocks)
    for i in range(len(rows)):
        assert f"number {i}" in joined


# ---------------------------------------------------------------- the route

@pytest.fixture()
def client(tmp_path, monkeypatch):
    monkeypatch.setenv("LORELEI_DATA", str(tmp_path / "data"))
    web = tmp_path / "web"
    web.mkdir()
    (web / "index.html").write_text("<!doctype html><title>shell</title>")
    monkeypatch.setenv("LORELEI_WEB", str(web))
    monkeypatch.setenv("FISH_API_KEY", "test-key")
    monkeypatch.setenv("LORELEI_FEATURES", "scan")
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


def fake_pipeline(monkeypatch):
    """Stand in for the two slow steps; keep the real paragraph and document code."""
    seen = []

    def prepare(src, out):
        seen.append(Path(src).name)
        Path(out).write_bytes(TINY_PNG)
        return {"rotate": 0, "skew": 0.0, "width": 100, "height": 140, "thumb": TINY_PNG}

    def ocr(path, lang=None):
        n = Path(path).stem
        return ([scan.Line(f"page {n} has words in a row for reading", 10, 10, 380, 30, 91.0, 0),
                 scan.Line(f"and a second line on page {n} of the scan", 40, 40, 380, 60, 89.0, 0)], 90.0)

    monkeypatch.setattr(scan, "prepare_page", prepare)
    monkeypatch.setattr(scan, "ocr_lines", ocr)
    return seen


def wait(c, job, secs=20.0):
    end = time.time() + secs
    while time.time() < end:
        j = c.get(f"/api/jobs/{job}").json()
        if j["status"] in ("done", "error"):
            return j
        time.sleep(0.05)
    raise AssertionError("the scan job never finished")


def test_scan_upload_builds_one_document_in_page_order(client, monkeypatch):
    fake_pipeline(monkeypatch)
    r = client.post("/api/scan", files=[
        ("files", ("first.png", TINY_PNG, "image/png")),
        ("files", ("second.png", TINY_PNG, "image/png")),
    ])
    assert r.status_code == 200, r.text
    body = r.json()
    assert body["pages"] == 2
    job = wait(client, body["job"])
    assert job["status"] == "done", job
    doc_id = job["result"]
    doc = client.get(f"/api/docs/{doc_id}").json()
    text = " ".join(p["text"] for p in doc["paras"])
    assert text.index("page 001") < text.index("page 002")
    meta = client.get("/api/library").json()["items"][0]
    assert meta["kind"] == "image"
    pages = meta["extra"]["scan"]["pages"]
    assert [p["n"] for p in pages] == [1, 2]
    assert all(p["conf"] == 90.0 for p in pages)


def test_scan_refuses_a_file_that_is_not_a_page(client):
    r = client.post("/api/scan", files=[("files", ("notes.txt", b"hello there", "text/plain"))])
    assert r.status_code == 422
    assert "not a page image" in r.json()["detail"]


def test_scan_needs_at_least_one_page(client):
    assert client.post("/api/scan").status_code == 400


def test_langs_reports_what_tesseract_has(client):
    d = client.get("/api/scan/langs").json()
    assert "eng" in d["langs"]
    assert d["only_eng"] is (d["langs"] == ["eng"])
