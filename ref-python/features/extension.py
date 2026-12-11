"""Browser extension and bookmarklet: send a page or a selection to Lorelei.

The Chrome/Edge extension ships as source in ``extension_src/`` and is zipped on the fly, so the
download always matches the code. The bookmarklet is the zero-install path: it opens
``<server>/#/x/extension/add?url=...`` and the web view in ``extension.js`` does the import.
"""
from __future__ import annotations

import io
import struct
import zipfile
import zlib
from pathlib import Path
from typing import Any

from fastapi import APIRouter, Request
from fastapi.responses import Response

from .. import kit

TITLE = "Browser extension"
WEB = True
WEB_CSS = True

VERSION = "1.0.0"
# The address the extension talks to. The zip is built per server: the manifest's host permission
# and the scripts' default are filled in from the request origin (or LORELEI_PUBLIC_URL).
DEFAULT_SERVER = kit.settings.public_url or "http://localhost:8810"
SERVER_TOKEN = "__LORELEI_SERVER__"
SRC = Path(__file__).with_name("extension_src")
ZIP_NAME = "lorelei-extension.zip"
ZIP_PATH = "/download/" + ZIP_NAME
ADD_PATH = "/#/x/extension/add"
# A fixed timestamp keeps the archive byte-identical between builds of the same sources.
ZIP_DATE = (2020, 1, 1, 0, 0, 0)
ICON_SIZES = (16, 32, 48, 128)

router = APIRouter(prefix="/api/extension")
public = APIRouter()


# ---------------------------------------------------------------- bookmarklet


def bookmarklet(origin: str) -> str:
    """The ``javascript:`` bookmarklet that sends the current page to ``origin``.

    Page URL and title are encoded twice: the app router decodes the fragment once and
    ``URLSearchParams`` decodes the values once, so ``&`` and ``#`` inside a URL survive.
    """
    base = origin.rstrip("/") or DEFAULT_SERVER
    return (
        "javascript:(function(){var u=location.href,t=document.title||'';"
        f"window.open('{base}{ADD_PATH}?url='+encodeURIComponent(encodeURIComponent(u))"
        "+'&title='+encodeURIComponent(encodeURIComponent(t)),'_blank');})()"
    )


def add_link(origin: str, url: str, title: str = "") -> str:
    """The link the bookmarklet and the popup open for one page (same encoding as above)."""
    from urllib.parse import quote

    base = origin.rstrip("/") or DEFAULT_SERVER
    enc = lambda s: quote(quote(s, safe=""), safe="")  # noqa: E731  (encodeURIComponent twice)
    return f"{base}{ADD_PATH}?url={enc(url)}" + (f"&title={enc(title)}" if title else "")


# ---------------------------------------------------------------- icons


def _flat_png(size: int, rgb: tuple[int, int, int] = (29, 92, 75)) -> bytes:
    """A plain square PNG, used when the web app's icon is not on disk (tests, bare checkouts)."""

    def chunk(tag: bytes, body: bytes) -> bytes:
        return struct.pack(">I", len(body)) + tag + body + struct.pack(">I", zlib.crc32(tag + body) & 0xFFFFFFFF)

    row = b"\x00" + bytes(rgb) * size
    return (b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", size, size, 8, 2, 0, 1, 0))
            + chunk(b"IDAT", zlib.compress(row * size, 9)) + chunk(b"IEND", b""))


def _source_icon() -> Path:
    return kit.settings.web_dir / "icons" / "icon-192.png"


def _icon_set() -> dict[str, bytes]:
    """icons/icon{16,32,48,128}.png, rendered from the web icon so the mark matches the app."""
    src = _source_icon()
    if not src.is_file():
        return {f"icons/icon{n}.png": _flat_png(n) for n in ICON_SIZES}
    try:
        import pymupdf
    except Exception:  # pragma: no cover - the dependency is in the app env
        return {f"icons/icon{n}.png": _flat_png(n) for n in ICON_SIZES}
    try:
        data = src.read_bytes()
        out: dict[str, bytes] = {}
        for n in ICON_SIZES:
            doc = pymupdf.open(stream=data, filetype="png")
            page = doc[0]
            rect = page.rect
            scale = n / max(rect.width, rect.height)
            pix = page.get_pixmap(matrix=pymupdf.Matrix(scale, scale), alpha=True)
            out[f"icons/icon{n}.png"] = pix.tobytes("png")
            doc.close()
        return out
    except Exception:  # pragma: no cover - a broken icon must not break the download
        return {f"icons/icon{n}.png": _flat_png(n) for n in ICON_SIZES}


# ---------------------------------------------------------------- the archive


def _source_files() -> dict[str, bytes]:
    files: dict[str, bytes] = {}
    for p in sorted(SRC.rglob("*")):
        if not p.is_file() or p.name.startswith((".", "_")) or "__pycache__" in p.parts:
            continue
        files[p.relative_to(SRC).as_posix()] = p.read_bytes()
    files.update(_icon_set())
    return files


def _cache_key() -> tuple:
    stamps: list[tuple] = [("version", VERSION)]
    for p in sorted(SRC.rglob("*")):
        if not p.is_file() or p.name.startswith((".", "_")) or "__pycache__" in p.parts:
            continue
        st = p.stat()
        stamps.append((p.relative_to(SRC).as_posix(), st.st_mtime_ns, st.st_size))
    icon = _source_icon()
    if icon.is_file():
        st = icon.stat()
        stamps.append(("icons", st.st_mtime_ns, st.st_size))
    return tuple(stamps)


_cache: dict[str, Any] = {"key": None, "data": b""}


def _for_server(files: dict[str, bytes], server: str) -> dict[str, bytes]:
    """Fill the server address into the text sources (manifest host permission, script defaults)."""
    token = SERVER_TOKEN.encode()
    value = server.rstrip("/").encode()
    return {name: (data.replace(token, value) if name.endswith((".json", ".js", ".html", ".txt")) else data)
            for name, data in files.items()}


def zip_bytes(server: str | None = None) -> bytes:
    """The extension folder as a deterministic zip for ``server``, rebuilt only when sources change."""
    server = (server or DEFAULT_SERVER).rstrip("/")
    key = (_cache_key(), server)
    if _cache["key"] == key and _cache["data"]:
        return _cache["data"]
    files = _for_server(_source_files(), server)
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w", zipfile.ZIP_DEFLATED) as z:
        for name in sorted(files):
            info = zipfile.ZipInfo(name, date_time=ZIP_DATE)
            info.compress_type = zipfile.ZIP_DEFLATED
            info.create_system = 3
            info.external_attr = 0o644 << 16
            z.writestr(info, files[name])
    data = buf.getvalue()
    _cache.update(key=key, data=data)
    return data


# ---------------------------------------------------------------- routes


def _origin(request: Request) -> str:
    # The configured public address wins (behind a proxy the request host can be internal).
    return kit.settings.public_url or str(request.base_url).rstrip("/") or DEFAULT_SERVER


@router.get("/info")
async def info(request: Request):
    origin = _origin(request)
    data = zip_bytes(origin)
    return {"name": "Send to Lorelei", "version": VERSION, "server": origin, "default_server": DEFAULT_SERVER,
            "download": ZIP_PATH, "bookmarklet": bookmarklet(origin), "add_path": ADD_PATH,
            "permissions": ["activeTab", "contextMenus", "scripting", "storage"],
            "size": len(data), "files": sorted(_source_files())}


@public.get("/download/" + ZIP_NAME)
async def download(request: Request):
    data = zip_bytes(_origin(request))
    return Response(data, media_type="application/zip",
                    headers={"Content-Disposition": f'attachment; filename="{ZIP_NAME}"',
                             "Cache-Control": "no-cache",
                             "X-Extension-Version": VERSION})


def setup(app):
    app.include_router(public)
