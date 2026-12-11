"""Android app: the signed Trusted Web Activity APK, its Digital Asset Links and build info.

The APK itself is built outside the app (``android/build.sh``) and published to ``dist/``.
This feature only serves it and the two things Chrome needs to trust it:

* ``/.well-known/assetlinks.json`` — the site-to-app statement Chrome fetches when the TWA
  launches. It must answer 200 with ``application/json`` and no redirect, unauthenticated.
* ``/download/lorelei.apk`` — the file the owner sideloads, with the Android package MIME type.

Both live outside the ``/api/android`` router prefix, so they are registered in ``setup``
before the SPA catch-all (features load before it).
"""
from __future__ import annotations

import hashlib
import json
import os
from pathlib import Path

from fastapi import APIRouter, HTTPException
from fastapi.responses import FileResponse, JSONResponse

TITLE = "Android app"
WEB = True
WEB_CSS = True

from .. import kit

# The package and signing certificate come from the build (dist/Lorelei.json, written by
# android/build.sh). Before any build exists the package falls back to LORELEI_ANDROID_PACKAGE and
# assetlinks lists no fingerprint, so Chrome trusts nothing until a real APK is published.
PACKAGE = kit.settings.android_package
APK_NAME = "Lorelei.apk"
MIME_APK = "application/vnd.android.package-archive"

router = APIRouter(prefix="/api/android")

_cache: dict[str, object] = {"key": None, "meta": None}


def _canon_fp(value: str) -> str:
    """Digital Asset Links fingerprints are uppercase hex pairs joined by colons."""
    hexonly = "".join(ch for ch in (value or "") if ch.isalnum()).upper()
    if len(hexonly) == 64:
        return ":".join(hexonly[i:i + 2] for i in range(0, 64, 2))
    return ""


def _dist() -> Path:
    root = Path(__file__).resolve().parents[3]
    return Path(os.environ.get("LORELEI_DIST") or (root / "dist"))


def _apk() -> Path:
    return _dist() / APK_NAME


def build_info() -> dict:
    """Version/size/sha256/built for the published APK, cached until the file changes."""
    apk = _apk()
    try:
        st = apk.stat()
    except OSError:
        st = None
    key = (str(apk), st.st_mtime_ns, st.st_size) if st else (str(apk), None, None)
    if _cache["key"] == key and _cache["meta"] is not None:
        return dict(_cache["meta"])  # type: ignore[arg-type]

    meta: dict = {}
    try:
        meta = json.loads((_dist() / "Lorelei.json").read_text(encoding="utf-8"))
    except (OSError, ValueError):
        meta = {}

    if st is not None:
        meta.setdefault("size", st.st_size)
        if not meta.get("sha256"):
            h = hashlib.sha256()
            with apk.open("rb") as fh:
                for chunk in iter(lambda: fh.read(1 << 20), b""):
                    h.update(chunk)
            meta["sha256"] = h.hexdigest()

    meta.setdefault("package", PACKAGE)
    meta["certSha256"] = _canon_fp(str(meta.get("certSha256") or ""))
    meta.setdefault("version", "unknown")
    meta.setdefault("built", "")
    meta["available"] = st is not None
    meta["download"] = "/download/lorelei.apk"
    meta["assetlinks"] = "/.well-known/assetlinks.json"
    _cache["key"], _cache["meta"] = key, meta
    return dict(meta)


@router.get("/info")
async def info() -> dict:
    return build_info()


def _assetlinks() -> JSONResponse:
    meta = build_info()
    fp = meta.get("certSha256") or ""
    # No published build: an empty statement list (valid JSON, trusts no app) rather than a guess.
    statements = [{
        "relation": ["delegate_permission/common.handle_all_urls"],
        "target": {
            "namespace": "android_app",
            "package_name": meta.get("package") or PACKAGE,
            "sha256_cert_fingerprints": [fp],
        },
    }] if fp else []
    return JSONResponse(
        statements,
        headers={"Cache-Control": "public, max-age=300", "Access-Control-Allow-Origin": "*"},
    )


def _download() -> FileResponse:
    apk = _apk()
    if not apk.is_file():
        raise HTTPException(404, "The Android app has not been built yet.")
    return FileResponse(
        apk,
        media_type=MIME_APK,
        filename=APK_NAME,
        headers={"Cache-Control": "no-cache"},
    )


def setup(app) -> None:
    app.add_api_route("/.well-known/assetlinks.json", _assetlinks, methods=["GET", "HEAD"],
                      include_in_schema=False)
    app.add_api_route("/download/lorelei.apk", _download, methods=["GET", "HEAD"],
                      include_in_schema=False)
