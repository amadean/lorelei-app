"""Scan pages: photographs or scans of printed pages become one readable document.

Pages arrive in order (1 to 50 images, or a PDF of scans). Each page is
preprocessed the way a good scanning app does it: tesseract's orientation
detector decides the quarter turn, the lighting is flattened, contrast is
stretched and the page is deskewed by projection profile. OCR runs once with
tesseract's TSV output, so every word carries its box, its line and its
confidence. Paragraphs are then rebuilt from line geometry (hyphenated line
breaks joined, running heads and page numbers dropped by repetition across
pages, headings found by line height) and the whole stack is saved as one
document whose cover is the first page.

Imaging uses PyMuPDF (already a core dependency) plus numpy, both installed in
the app venv; Pillow is not installed and is not needed.
"""
from __future__ import annotations

import asyncio
import json
import math
import re
import secrets
import shutil
import struct
import subprocess
import time
import zlib
from collections import Counter
from dataclasses import dataclass
from pathlib import Path

import numpy as np
from fastapi import APIRouter, File, HTTPException, UploadFile

from .. import extract, kit

TITLE = "Scan pages"
WEB = True
WEB_CSS = True

router = APIRouter(prefix="/api/scan")

MAX_PAGES = 50
MAX_PAGE_BYTES = 25 * 1024 * 1024
MAX_TOTAL_BYTES = 90 * 1024 * 1024
IMAGE_EXT = {".png", ".jpg", ".jpeg", ".webp", ".tif", ".tiff", ".bmp", ".gif", ".heic"}

# A phone photo is far larger than tesseract needs. 1650 px across is about 200 dpi on A4:
# enough for 8 pt print, and it keeps recognition time per page sane on a small server.
WORK_MAX_SIDE = 2400
OCR_MAX_WIDE = 1650
OCR_WORKERS = 2
# Layout analysis that hunts for tables costs more than the whole rest of the pass on ARM,
# and a page of prose has no tables. Recognition of the text itself is unaffected.
OCR_FLAGS = ("-c", "textord_tabfind_find_tables=0", "-c", "tessedit_do_invert=0")
# Tesseract's orientation detector is right and confident (15-20) on a full-size page and
# confidently wrong (about 2) on a shrunken one, so it is only believed above this.
MIN_OSD_CONF = 4.0


# ---------------------------------------------------------------- tesseract

def tesseract_langs() -> list[str]:
    """Languages installed for tesseract (``osd`` is the orientation detector, not a language)."""
    try:
        r = subprocess.run(["tesseract", "--list-langs"], capture_output=True, text=True, timeout=20)
    except (OSError, subprocess.SubprocessError):
        return []
    langs = []
    for line in r.stdout.splitlines()[1:]:
        name = line.strip()
        if name and name != "osd" and re.fullmatch(r"[a-z_]{3,20}", name):
            langs.append(name)
    return langs


def _ocr_lang() -> str:
    langs = tesseract_langs()
    return "eng" if "eng" in langs else (langs[0] if langs else "eng")


def osd_rotation(path: Path) -> int:
    """Quarter turn (0/90/180/270, clockwise) that makes the page upright, per tesseract OSD.

    OSD reads the layout at close to full resolution; on a downscaled copy it guesses (and is
    wrong about 180) while reporting a confidence near 2. Below ``MIN_OSD_CONF`` the answer is
    noise, so the page is left as it is.
    """
    try:
        r = subprocess.run(["tesseract", str(path), "stdout", "-l", "osd", "--psm", "0"],
                           capture_output=True, text=True, timeout=120)
    except (OSError, subprocess.SubprocessError):
        return 0
    m = re.search(r"Rotate:\s*(\d+)", r.stdout)
    c = re.search(r"Orientation confidence:\s*([\d.]+)", r.stdout)
    if not m:
        return 0
    if c and float(c.group(1)) < MIN_OSD_CONF:
        return 0
    deg = int(m.group(1)) % 360
    return deg if deg in (0, 90, 180, 270) else 0


# ---------------------------------------------------------------- imaging (PyMuPDF + numpy)

def decode_image(path: Path) -> np.ndarray:
    """Any image PyMuPDF can read -> uint8 array (h, w, 1|3), alpha dropped, CMYK converted."""
    import pymupdf

    pix = pymupdf.Pixmap(str(path))
    if pix.alpha:
        pix = pymupdf.Pixmap(pix, 0)
    if pix.colorspace is None or pix.n not in (1, 3):
        pix = pymupdf.Pixmap(pymupdf.csRGB, pix)
    arr = np.frombuffer(pix.samples, dtype=np.uint8).reshape(pix.height, pix.width, pix.n)
    return arr.copy()


def to_gray(arr: np.ndarray) -> np.ndarray:
    if arr.ndim == 2 or arr.shape[2] == 1:
        return arr.reshape(arr.shape[0], arr.shape[1]).astype(np.float32)
    rgb = arr[:, :, :3].astype(np.float32)
    return rgb @ np.array([0.299, 0.587, 0.114], dtype=np.float32)


def _block_percentile(gray: np.ndarray, k: int, q: float = 90.0) -> np.ndarray:
    """The q-th percentile of every k x k block: on a text page that is the paper, not the ink."""
    h, w = gray.shape[:2]
    h2, w2 = h - h % k, w - w % k
    if h2 < k or w2 < k:
        return gray.copy()
    blocks = gray[:h2, :w2].reshape(h2 // k, k, w2 // k, k).transpose(0, 2, 1, 3).reshape(h2 // k, w2 // k, k * k)
    return np.percentile(blocks, q, axis=2)


def _repeat_to(small: np.ndarray, h: int, w: int) -> np.ndarray:
    k_h = max(1, round(h / max(1, small.shape[0])))
    k_w = max(1, round(w / max(1, small.shape[1])))
    big = np.repeat(np.repeat(small, k_h, axis=0), k_w, axis=1)
    if big.shape[0] < h or big.shape[1] < w:
        big = np.pad(big, ((0, max(0, h - big.shape[0])), (0, max(0, w - big.shape[1]))), mode="edge")
    return big[:h, :w]


def _box_axis(img: np.ndarray, m: int, axis: int) -> np.ndarray:
    """Area-average ``img`` down (or up) to ``m`` samples along ``axis``: every source pixel counts."""
    n = img.shape[axis]
    if m == n:
        return img.astype(np.float32)
    x = np.moveaxis(img, axis, 0).astype(np.float32)
    acc = np.concatenate([np.zeros((1,) + x.shape[1:], dtype=np.float32), np.cumsum(x, axis=0)], axis=0)
    edges = np.linspace(0.0, n, m + 1)

    def at(e: np.ndarray) -> np.ndarray:
        i = np.clip(np.floor(e).astype(int), 0, n - 1)
        f = (e - np.floor(e)).reshape((-1,) + (1,) * (x.ndim - 1)).astype(np.float32)
        j = np.clip(i + 1, 0, n)
        return acc[i] * (1 - f) + acc[j] * f

    out = (at(edges[1:]) - at(edges[:-1])) / (n / m)
    return np.moveaxis(out, 0, axis)


def resize_to(img: np.ndarray, width: int | None = None, height: int | None = None) -> np.ndarray:
    """Resample to an exact size with area averaging (no half-resolution steps, no aliasing)."""
    h, w = img.shape[:2]
    if width is None and height is None:
        return img
    if width is None:
        width = max(1, round(w * height / h))
    if height is None:
        height = max(1, round(h * width / w))
    out = _box_axis(_box_axis(img, height, 0), width, 1)
    return np.clip(out, 0, 255).astype(np.uint8)


def flatten_lighting(gray: np.ndarray) -> np.ndarray:
    """Divide out the local paper brightness so a shadowed photo reads like a flatbed scan.

    The local white point is the block's 90th percentile, so paper lands on 255 everywhere and
    ink keeps its density; a block mean would leave the page grey.
    """
    h, w = gray.shape
    k = max(8, w // 36)
    bg = _repeat_to(_block_percentile(gray, k, 90.0), h, w)
    return np.clip(gray / np.maximum(bg, 1.0) * 255.0, 0, 255)


def stretch_contrast(gray: np.ndarray) -> np.ndarray:
    """Stretch a faint page to full range; a page that already spans it is left alone."""
    lo, hi = np.percentile(gray, 3), np.percentile(gray, 97)
    if hi - lo < 8 or (hi >= 250 and lo <= 8):
        return gray
    return np.clip((gray - lo) * (255.0 / (hi - lo)), 0, 255)


def resize_max(img: np.ndarray, max_side: int) -> np.ndarray:
    h, w = img.shape[:2]
    if max(h, w) <= max_side:
        return img
    if h >= w:
        return resize_to(img, height=max_side)
    return resize_to(img, width=max_side)


def resize_width(img: np.ndarray, max_w: int) -> np.ndarray:
    h, w = img.shape[:2]
    if w <= max_w:
        return img
    return resize_to(img, width=max_w)


def _rotate_nn(mask: np.ndarray, deg: float) -> np.ndarray:
    """Rotate a mask clockwise by ``deg`` with nearest sampling (deskew search only)."""
    h, w = mask.shape
    th = math.radians(deg)
    c, s = math.cos(th), math.sin(th)
    cy, cx = (h - 1) / 2.0, (w - 1) / 2.0
    ys, xs = np.mgrid[0:h, 0:w].astype(np.float32)
    dy, dx = ys - cy, xs - cx
    sx = np.rint(cx + dx * c - dy * s).astype(np.int32)
    sy = np.rint(cy + dx * s + dy * c).astype(np.int32)
    ok = (sx >= 0) & (sx < w) & (sy >= 0) & (sy < h)
    out = np.zeros((h, w), dtype=np.float32)
    out[ok] = mask[sy[ok], sx[ok]]
    return out


def rotate(img: np.ndarray, deg: float, fill: float = 255.0) -> np.ndarray:
    """Rotate clockwise by ``deg`` with bilinear sampling; outside the page becomes paper."""
    h, w = img.shape
    th = math.radians(deg)
    c, s = math.cos(th), math.sin(th)
    cy, cx = (h - 1) / 2.0, (w - 1) / 2.0
    ys, xs = np.mgrid[0:h, 0:w].astype(np.float32)
    dy, dx = ys - cy, xs - cx
    sx = cx + dx * c - dy * s
    sy = cy + dx * s + dy * c
    x0 = np.floor(sx)
    y0 = np.floor(sy)
    wx = (sx - x0).astype(np.float32)
    wy = (sy - y0).astype(np.float32)
    x0i = x0.astype(np.int32)
    y0i = y0.astype(np.int32)
    x1i = np.clip(x0i + 1, 0, w - 1)
    y1i = np.clip(y0i + 1, 0, h - 1)
    x0i = np.clip(x0i, 0, w - 1)
    y0i = np.clip(y0i, 0, h - 1)
    out = (img[y0i, x0i] * (1 - wx) * (1 - wy) + img[y0i, x1i] * wx * (1 - wy)
           + img[y1i, x0i] * (1 - wx) * wy + img[y1i, x1i] * wx * wy)
    ok = (sx >= 0) & (sx <= w - 1) & (sy >= 0) & (sy <= h - 1)
    return np.where(ok, out, fill).astype(np.float32)


def estimate_skew(gray: np.ndarray, limit: float = 6.0) -> float:
    """The clockwise angle (degrees) that makes text rows sharpest, by projection profile."""
    small = resize_max(gray, 760)
    dark = (small < 150).astype(np.float32)
    if dark.mean() > 0.9 or dark.mean() < 0.0005:
        return 0.0

    def score(deg: float) -> float:
        prof = _rotate_nn(dark, deg).sum(axis=1)
        return float(prof.var())

    base = score(0.0)
    best = max(np.arange(-limit, limit + 1e-9, 1.0), key=score)
    fine = max(np.arange(best - 1.0, best + 1.0 + 1e-9, 0.2), key=score)
    if score(fine) < base * 1.02:
        return 0.0
    return round(float(fine), 2)


def png_bytes(arr: np.ndarray) -> bytes:
    """Encode uint8 grayscale (h,w) or RGB (h,w,3) as PNG, no external imaging library."""
    if arr.ndim == 2:
        h, w = arr.shape
        color, data = 0, arr
    else:
        h, w = arr.shape[:2]
        color, data = 2, arr[:, :, :3]
    raw = b"".join(b"\x00" + np.ascontiguousarray(data[i]).tobytes() for i in range(h))

    def chunk(tag: bytes, body: bytes) -> bytes:
        block = tag + body
        return struct.pack(">I", len(body)) + block + struct.pack(">I", zlib.crc32(block) & 0xFFFFFFFF)

    return (b"\x89PNG\r\n\x1a\n"
            + chunk(b"IHDR", struct.pack(">IIBBBBB", w, h, 8, color, 0, 0, 0))
            + chunk(b"IDAT", zlib.compress(raw, 6))
            + chunk(b"IEND", b""))


def cover_thumb(arr: np.ndarray, width: int = 520) -> bytes:
    """A colour thumbnail of page one, area-averaged down to ``width``."""
    if arr.ndim == 3 and arr.shape[2] == 1:
        arr = arr.reshape(arr.shape[0], arr.shape[1])
    if arr.shape[1] > width:
        arr = resize_to(arr, width=width)
    if arr.ndim == 2:
        arr = np.repeat(arr.reshape(arr.shape[0], arr.shape[1], 1), 3, axis=2)
    return png_bytes(np.clip(arr, 0, 255).astype(np.uint8))


def prepare_page(src: Path, out: Path) -> dict:
    """Orient, flatten, stretch, deskew and write the page tesseract should read."""
    arr = decode_image(src)
    if max(arr.shape[:2]) > WORK_MAX_SIDE:
        arr = resize_max(arr, WORK_MAX_SIDE)
    # Orientation is judged on the page at working size: the detector needs real glyph detail.
    probe = out.with_name(f"{out.stem}-osd.png")
    probe.write_bytes(png_bytes(np.clip(to_gray(arr), 0, 255).astype(np.uint8)))
    try:
        rotate_q = osd_rotation(probe)
    finally:
        probe.unlink(missing_ok=True)
    if rotate_q:
        arr = np.rot90(arr, k=-(rotate_q // 90))
    thumb = cover_thumb(arr)
    gray = to_gray(arr)
    del arr
    gray = stretch_contrast(flatten_lighting(gray))
    skew = estimate_skew(gray)
    if abs(skew) >= 0.15:
        gray = rotate(gray, skew)
    gray = resize_width(gray, OCR_MAX_WIDE)
    out.write_bytes(png_bytes(np.clip(gray, 0, 255).astype(np.uint8)))
    return {"rotate": rotate_q, "skew": skew, "width": int(gray.shape[1]), "height": int(gray.shape[0]),
            "thumb": thumb}


# ---------------------------------------------------------------- tesseract TSV -> lines

@dataclass
class Line:
    """One physical text line on a page, in image pixels."""
    text: str
    x0: float
    y0: float
    x1: float
    y1: float
    conf: float = 0.0
    block: int = 0

    @property
    def height(self) -> float:
        return max(1.0, self.y1 - self.y0)

    def copy(self) -> "Line":
        return Line(self.text, self.x0, self.y0, self.x1, self.y1, self.conf, self.block)


def parse_tsv(tsv: str) -> list[Line]:
    """Words from tesseract's TSV, grouped into lines (level 5 rows carry boxes and confidence)."""
    words: dict[tuple[int, int, int], list[tuple]] = {}
    for raw in tsv.splitlines()[1:]:
        parts = raw.split("\t")
        if len(parts) < 12 or parts[0].strip() != "5":
            continue
        try:
            block, par, line = int(parts[2]), int(parts[3]), int(parts[4])
            left, top, wid, hei = (float(x) for x in parts[6:10])
            conf = float(parts[10])
        except ValueError:
            continue
        text = parts[11].strip()
        if not text:
            continue
        words.setdefault((block, par, line), []).append((left, top, wid, hei, conf, text))

    lines: list[Line] = []
    for (block, _par, _line), ws in words.items():
        ws.sort(key=lambda w: w[0])
        text = " ".join(w[5] for w in ws)
        x0 = min(w[0] for w in ws)
        y0 = min(w[1] for w in ws)
        x1 = max(w[0] + w[2] for w in ws)
        y1 = max(w[1] + w[3] for w in ws)
        confs = [w[4] for w in ws if w[4] >= 0]
        lines.append(Line(text, x0, y0, x1, y1, sum(confs) / len(confs) if confs else 0.0, block))
    lines.sort(key=lambda l: (round(l.y0), l.x0))
    return lines


def ocr_lines(path: Path, lang: str | None = None) -> tuple[list[Line], float]:
    """OCR one prepared page; returns its lines and the mean word confidence (0-100)."""
    r = subprocess.run(["tesseract", str(path), "stdout", "-l", lang or _ocr_lang(), "--psm", "3", *OCR_FLAGS, "tsv"],
                       capture_output=True, text=True, timeout=240)
    if r.returncode != 0 and not r.stdout.strip():
        raise RuntimeError(f"Tesseract could not read that page ({r.stderr.strip()[:120]}).")
    lines = parse_tsv(r.stdout)
    confs = [w for w in (l.conf for l in lines) if w > 0]
    return lines, (sum(confs) / len(confs) if confs else 0.0)


# ---------------------------------------------------------------- geometry -> paragraphs

def split_columns(lines: list[Line]) -> list[list[Line]]:
    """Two columns only when the page clearly has a gutter; otherwise one column."""
    if len(lines) < 6:
        return [lines]
    width = max(l.x1 for l in lines)
    left = [l for l in lines if l.x1 <= width * 0.54]
    right = [l for l in lines if l.x0 >= width * 0.46]
    if len(left) >= 3 and len(right) >= 3 and len(left) + len(right) >= 0.75 * len(lines):
        return [left, right]
    return [lines]


def merge_rows(lines: list[Line]) -> list[Line]:
    """Words already merged into lines; this folds line fragments that share a baseline."""
    rows: list[Line] = []
    for line in sorted(lines, key=lambda l: (l.y0, l.x0)):
        if rows:
            last = rows[-1]
            overlap = min(last.y1, line.y1) - max(last.y0, line.y0)
            if overlap > 0.45 * min(last.height, line.height):
                last.text = f"{last.text} {line.text}".strip()
                last.x0, last.y0 = min(last.x0, line.x0), min(last.y0, line.y0)
                last.x1, last.y1 = max(last.x1, line.x1), max(last.y1, line.y1)
                last.conf = min(last.conf, line.conf) if last.conf else line.conf
                continue
        rows.append(line.copy())
    return rows


_SPACES = re.compile(r"[ \t\u00a0\u2000-\u200b]+")


def tidy(text: str) -> str:
    text = _SPACES.sub(" ", text).strip()
    return text.strip("|").strip()


def body_height(rows: list[Line]) -> float:
    heights = sorted(r.height for r in rows if len(r.text.split()) >= 4) or sorted(r.height for r in rows)
    if not heights:
        return 12.0
    mid = heights[len(heights) // 2]
    return max(6.0, mid)


def is_heading(row: Line, body: float) -> bool:
    text = row.text.strip()
    if not text or len(text) > 90:
        return False
    words = text.split()
    if row.height >= body * 1.28 and len(words) <= 14:
        return True
    if row.height >= body * 1.08 and text.isupper() and 3 <= len(text) <= 70 and len(words) <= 10:
        return True
    return False


def join_lines(left: str, right: str) -> str:
    """Join two lines of one paragraph, healing a hyphenated break."""
    if left.endswith("-") and len(left) > 1 and right[:1].islower():
        return left[:-1] + right
    if left.endswith("\u00ad"):
        return left[:-1] + right
    if left.endswith(("\u2014", "\u2013", "/")) and right[:1].islower():
        return left + right
    return f"{left} {right}"


def paragraphs_from_rows(rows: list[Line], body: float) -> list[tuple[str, str]]:
    """Rebuild (kind, text) blocks from the rows of one column."""
    blocks: list[tuple[str, str]] = []
    if not rows:
        return blocks
    col_left = min(r.x0 for r in rows)
    col_right = max(r.x1 for r in rows)
    cur: list | None = None
    prev: Line | None = None
    for row in rows:
        text = tidy(row.text)
        if not text or not re.search(r"[0-9A-Za-z]", text):
            continue
        if row.conf < 30 and len(text) < 8:  # lone specks and dust
            continue
        if is_heading(row, body):
            if cur:
                blocks.append((cur[0], cur[1]))
                cur = None
            blocks.append(("h", text))
            prev = row
            continue
        if cur is None:
            cur = ["p", text]
        else:
            gap = row.y0 - prev.y1
            indent = row.x0 - col_left > body * 0.9
            prev_short = prev.x1 < col_right - body * 1.4
            starts_new = gap > body * 0.85 or (indent and prev_short)
            if starts_new:
                blocks.append((cur[0], cur[1]))
                cur = ["p", text]
            else:
                cur[1] = join_lines(cur[1], text)
        prev = row
    if cur:
        blocks.append((cur[0], cur[1]))
    return blocks


def _norm_line(text: str) -> str:
    return re.sub(r"\d+", "#", text.strip().lower())


_PAGE_NUM = re.compile(r"^(page\s*)?[\divxlcdm]{1,6}(\s*(of|/)\s*\d+)?$", re.I)


def drop_running(pages: list[list[Line]], heights: list[float]) -> list[list[Line]]:
    """Drop running heads, feet and page numbers: edge lines repeated across pages."""
    edge: list[list[Line]] = []
    counts: Counter = Counter()
    for lines, h in zip(pages, heights):
        keep = []
        for line in lines:
            at_edge = line.y1 < h * 0.075 or line.y0 > h * 0.925
            if at_edge and _PAGE_NUM.match(tidy(line.text)):
                continue
            if at_edge:
                counts[_norm_line(line.text)] += 1
                keep.append(line)
            else:
                keep.append(line)
        edge.append(keep)
    need = max(2, int(round(len(pages) * 0.34)))
    repeated = {k for k, c in counts.items() if c >= need}
    if not repeated:
        return edge
    out = []
    for lines, h in zip(edge, heights):
        out.append([l for l in lines
                    if not ((l.y1 < h * 0.075 or l.y0 > h * 0.925) and _norm_line(l.text) in repeated)])
    return out


def page_blocks(lines: list[Line]) -> list[tuple[str, str]]:
    """One page -> blocks in reading order (columns left to right)."""
    blocks: list[tuple[str, str]] = []
    for column in split_columns(lines):
        rows = merge_rows(column)
        if not rows:
            continue
        blocks.extend(paragraphs_from_rows(rows, body_height(rows)))
    return blocks


# ---------------------------------------------------------------- document

def build_document(pages: list[dict], title_hint: str = "") -> extract.Doc:
    """Assemble one Doc from prepared pages: [{lines, height, thumb, conf, ...}]."""
    line_sets = drop_running([p["lines"] for p in pages], [p["height"] for p in pages])
    blocks: list[tuple[str, str]] = []
    for lines, page in zip(line_sets, pages):
        blocks.extend(page_blocks(lines))

    if not any(kind == "p" for kind, _ in blocks):
        raise extract.ImportError_("No readable text found in those pages.")

    title = ""
    for kind, text in blocks:
        if kind == "h" and 3 <= len(text) <= 120:
            title = text
            break
    title = title or (title_hint or "Scanned pages")

    chapters: list[extract.Chapter] = []
    cur = extract.Chapter(title)
    for kind, text in blocks:
        if kind == "h" and any(b.kind != "h" for b in cur.blocks):
            chapters.append(cur)
            cur = extract.Chapter(text[:90])
        cur.blocks.append(extract.Block(kind, text))
    if cur.blocks:
        chapters.append(cur)
    if not chapters:
        raise extract.ImportError_("No readable text found in those pages.")
    if not chapters[0].blocks or chapters[0].blocks[0].kind != "h":
        chapters[0].title = title
        chapters[0].blocks.insert(0, extract.Block("h", title))

    return extract.Doc(title=title, kind="image", source="Scan",
                       cover=pages[0].get("thumb"), cover_ext="png", chapters=chapters)


def _page_report(page: dict, n: int) -> dict:
    return {"n": n, "conf": round(page.get("conf", 0.0), 1), "rotate": page.get("rotate", 0),
            "skew": page.get("skew", 0.0), "words": page.get("words", 0),
            "chars": page.get("chars", 0)}


# ---------------------------------------------------------------- pdf of scans

def pdf_page_images(data: bytes) -> list[bytes]:
    """Rasterise every page of a PDF (scans have no text layer) at 220 dpi."""
    import pymupdf

    try:
        pdf = pymupdf.open(stream=data, filetype="pdf")
    except Exception as exc:
        raise extract.ImportError_(f"Could not open that PDF ({type(exc).__name__}).") from exc
    if pdf.needs_pass:
        raise extract.ImportError_("That PDF is password-protected.")
    if pdf.page_count > MAX_PAGES:
        raise extract.ImportError_(f"That PDF has {pdf.page_count} pages; scans are limited to {MAX_PAGES}.")
    out = []
    for page in pdf:
        out.append(page.get_pixmap(dpi=220).tobytes("png"))
    return out


# ---------------------------------------------------------------- uploads and job

def _batch_dir(batch: str) -> Path:
    p = kit.feature_dir("scan") / "batches" / batch
    p.mkdir(parents=True, exist_ok=True)
    return p


def _sweep_old_batches() -> None:
    """Batches are temporary; a finished or abandoned one should not hold disk."""
    root = kit.feature_dir("scan") / "batches"
    cutoff = time.time() - 6 * 3600
    for d in root.glob("*"):
        try:
            if d.is_dir() and d.stat().st_mtime < cutoff:
                shutil.rmtree(d, ignore_errors=True)
        except OSError:
            pass


def _looks_like_image(data: bytes) -> bool:
    """Magic-byte check so a text file or a document is refused before any work is done."""
    if data[:8] == b"\x89PNG\r\n\x1a\n" or data[:3] == b"\xff\xd8\xff":
        return True
    if data[:2] == b"BM" or data[:4] in (b"GIF8", b"II*\x00", b"MM\x00*"):
        return True
    if data[:4] == b"RIFF" and data[8:12] == b"WEBP":
        return True
    return data[4:8] == b"ftyp"  # HEIC / HEIF from an iPhone


@router.get("/langs")
async def langs():
    found = await asyncio.to_thread(tesseract_langs)
    return {"langs": found, "only_eng": found == ["eng"], "osd": True}


@router.post("")
async def scan(files: list[UploadFile] = File(default=[]), file: UploadFile | None = File(default=None)):
    uploads = [f for f in (files or []) if f and f.filename]
    if file is not None and file.filename:
        uploads.insert(0, file)
    if not uploads:
        raise HTTPException(400, "Send one or more page images, or a PDF of scans.")

    _sweep_old_batches()
    batch = f"{time.strftime('%Y%m%d-%H%M%S')}-{secrets.token_hex(3)}"
    folder = _batch_dir(batch)
    saved: list[dict] = []
    total = 0
    try:
        for i, up in enumerate(uploads):
            data = await up.read()
            total += len(data)
            if total > MAX_TOTAL_BYTES:
                raise HTTPException(413, "Those pages are larger than 90 MB together.")
            ext = Path(up.filename or "").suffix.lower()
            if data[:4] == b"%PDF" or ext == ".pdf":
                try:
                    pngs = await asyncio.to_thread(pdf_page_images, data)
                except extract.ImportError_ as exc:
                    raise HTTPException(422, str(exc)) from exc
                for j, png in enumerate(pngs):
                    path = folder / f"{len(saved) + 1:03d}.png"
                    path.write_bytes(png)
                    saved.append({"path": path, "name": f"{Path(up.filename or 'scan').stem} p{j + 1}"})
                    if len(saved) > MAX_PAGES:
                        raise HTTPException(422, f"Scans are limited to {MAX_PAGES} pages.")
                continue
            if len(data) > MAX_PAGE_BYTES:
                raise HTTPException(413, f"“{up.filename}” is larger than 25 MB.")
            if not _looks_like_image(data):
                raise HTTPException(422, f"“{up.filename}” is not a page image.")
            ext = ext if ext in IMAGE_EXT else ".png"
            path = folder / f"{len(saved) + 1:03d}{ext}"
            path.write_bytes(data)
            saved.append({"path": path, "name": up.filename or path.name})
            if len(saved) > MAX_PAGES:
                raise HTTPException(422, f"Scans are limited to {MAX_PAGES} pages.")
    except HTTPException:
        shutil.rmtree(folder, ignore_errors=True)
        raise
    if not saved:
        shutil.rmtree(folder, ignore_errors=True)
        raise HTTPException(422, "Those files held no pages.")

    manifest = folder / "pages.json"
    manifest.write_text(json.dumps([{"path": s["path"].name, "name": s["name"]} for s in saved]))
    job = kit.start_job("scan", None, _make_job(batch, len(saved)))
    return {"job": job, "pages": len(saved), "batch": batch}


def _make_job(batch: str, n: int):
    folder = _batch_dir(batch)

    async def work(progress) -> str:
        started = time.time()
        manifest = json.loads((folder / "pages.json").read_text())
        work_dir = folder / "ocr"
        work_dir.mkdir(exist_ok=True)
        pages: list[dict] = []
        for i, entry in enumerate(manifest):
            src = folder / entry["path"]
            progress(f"Straightening page {i + 1} of {n}", 0.03 + 0.4 * i / n)
            try:
                info = await asyncio.to_thread(prepare_page, src, work_dir / f"{i + 1:03d}.png")
            except Exception as exc:
                raise extract.ImportError_(
                    f"Could not read page {i + 1} ({entry['name']}). A JPEG or PNG photo works best.") from exc
            info["name"] = entry["name"]
            pages.append(info)
        progress(f"Reading {n} page{'s' if n > 1 else ''}", 0.45)
        done = 0
        sem = asyncio.Semaphore(OCR_WORKERS)
        errors: list[str] = []

        async def read(i: int) -> None:
            nonlocal done
            async with sem:  # tesseract is the slow half; two pages at a time on a small server
                try:
                    lines, conf = await asyncio.to_thread(ocr_lines, work_dir / f"{i + 1:03d}.png")
                except Exception as exc:
                    errors.append(f"Text recognition failed on page {i + 1} ({exc}).")
                    return
            pages[i]["lines"] = lines
            pages[i]["conf"] = conf
            pages[i]["words"] = sum(len(l.text.split()) for l in lines)
            pages[i]["chars"] = sum(len(l.text) for l in lines)
            done += 1
            progress(f"Read {done} of {n} pages", 0.45 + 0.4 * done / n)

        await asyncio.gather(*(read(i) for i in range(n)))
        if errors:
            raise extract.ImportError_(errors[0])
        progress("Building the document", 0.9)
        doc = await asyncio.to_thread(build_document, pages, _title_hint(manifest))
        confs = [p["conf"] for p in pages if p["conf"] > 0]
        extra = {"scan": {"pages": [_page_report(p, i + 1) for i, p in enumerate(pages)],
                          "conf": round(sum(confs) / len(confs), 1) if confs else 0.0,
                          "words": sum(p["words"] for p in pages), "langs": tesseract_langs(),
                          "ms": int((time.time() - started) * 1000), "batch": batch}}
        row = await asyncio.to_thread(kit.save_new_doc, doc, extra)
        shutil.rmtree(folder, ignore_errors=True)
        return row["id"]

    return work


def _title_hint(manifest: list[dict]) -> str:
    """A filename is a title only when it reads like one; camera names never do."""
    stem = Path(manifest[0]["name"]).stem if manifest else ""
    stem = re.sub(r"[_\-]+", " ", stem).strip()
    stem = re.sub(r"\s+p\d+$", "", stem, flags=re.I).strip()   # "keeper scans p1" from a PDF
    stem = re.sub(r"\s+\d+$", "", stem).strip()
    fallback = f"Scanned pages {time.strftime('%d %b %Y')}"
    if not stem or re.fullmatch(r"(img|dsc|dscn|pxl|mvimg|scan|photo|image|screenshot|doc)[\s\d]*", stem, re.I):
        return fallback
    if len(stem.split()) == 1 and (len(stem) < 6 or stem.isdigit()):
        return fallback
    return stem[:120]
