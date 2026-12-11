#!/usr/bin/env python3
"""Dump the Python reference output for every fixture into golden/*.json.

  cd <python reference app> && .venv/bin/python \
      ./src-tauri/tests/fixtures/import/dump_golden.py

The Rust golden tests read these files and compare block by block.
"""
from __future__ import annotations

import json
import pathlib

import lorelei.extract as ex

HERE = pathlib.Path(__file__).resolve().parent
GOLD = HERE / "golden"


def dump(doc: ex.Doc) -> dict:
    return {
        "title": doc.title,
        "author": doc.author,
        "kind": doc.kind,
        "source": doc.source,
        "cover_ext": doc.cover_ext,
        "has_cover": bool(doc.cover),
        "chapters": [
            {"title": c.title, "blocks": [
                {"kind": b.kind, "text": b.text, "skip": b.skip, "role": b.role, "cue": b.cue}
                for b in c.blocks
            ]}
            for c in doc.chapters
        ],
    }


def run(name: str, doc: ex.Doc) -> None:
    data = dump(doc)
    out = GOLD / f"{name}.json"
    out.write_text(json.dumps(data, ensure_ascii=False, indent=1), encoding="utf-8")
    blocks = [b for c in doc.chapters for b in c.blocks]
    print(f"{name:12s} title={doc.title!r} author={doc.author!r} chapters={len(doc.chapters)} "
          f"blocks={len(blocks)} cover={bool(doc.cover)}/{doc.cover_ext} chars={sum(len(b.text) for b in blocks)}")


if __name__ == "__main__":
    GOLD.mkdir(exist_ok=True)
    run("txt", ex.from_text((HERE / "story.txt").read_text(encoding="utf-8")))
    run("epub", ex.from_epub((HERE / "story.epub").read_bytes(), "story.epub"))
    run("docx", ex.from_docx((HERE / "notes.docx").read_bytes(), "notes.docx"))
    run("pdf", ex.from_pdf((HERE / "report.pdf").read_bytes(), "report.pdf"))
    run("html", ex.from_html((HERE / "article.html").read_bytes(), ""))
