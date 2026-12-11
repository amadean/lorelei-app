# Import fixtures

Real files, not hand-written XML, so the Rust port is compared against the Python
reference on the same bytes.

| File | What it is | Source |
| --- | --- | --- |
| `story.txt` | Project Gutenberg plain text of *The Works of Edgar Allan Poe — Volume 2* (eBook #2148), 27 chapters, 1013 blocks | https://www.gutenberg.org/cache/epub/2148/pg2148.txt |
| `story.epub` | EPUB 3 built here with `zipfile`: `mimetype`, `container.xml`, OPF (title `Tales`, creator `Edgar Allan Poe`), NCX + nav, cover JPEG, title page, copyright page, three Poe stories | `make_fixtures.py` |
| `notes.docx` | `python-docx` document: `Title` style, `Heading 1` sections, a `Quote` paragraph, core properties title/author | `make_fixtures.py` |
| `report.pdf` | PyMuPDF, 3 A4 pages: running header `QUARTERLY NOTES 2024` on every page, page numbers `1`/`2`/`3` at the foot, a word hyphenated across a line (`extra-` / `ordinary`), a sentence that runs across the page break, numbered section headings | `make_fixtures.py` |
| `scanned.pdf` | PyMuPDF, one page, a filled rectangle and no text layer (the OCR case v1 refuses) | `make_fixtures.py` |
| `article.html` | A hand-written article page: `<nav>`, site header, `<main><article>` with `h1`/`h2`, paragraphs, a `blockquote`, a list, a `References` section, `<aside>`, `<footer>`, `<script>` | `make_fixtures.py` |
| `gutenberg_search.opds` | Project Gutenberg OPDS search for `austen`, page 1 (25 entries, `rel="next"` present) | https://www.gutenberg.org/ebooks/search.opds/?query=austen&start_index=1 |

`golden/*.json` is the Python reference output for each fixture, produced by
`dump_golden.py` (`lorelei.extract` from `~/lab/projects/lorelei/app`). The Rust
golden tests compare block by block, whitespace-normalised.

## Regenerate

```sh
cd ~/lab/projects/lorelei/app
env -u PYTHONPATH .venv/bin/python \
  ~/lab/projects/lorelei-app-import/src-tauri/tests/fixtures/import/make_fixtures.py
env -u PYTHONPATH .venv/bin/python \
  ~/lab/projects/lorelei-app-import/src-tauri/tests/fixtures/import/dump_golden.py
```

`story.txt` and `gutenberg_search.opds` are downloaded once; the rest is generated
from the reference venv (python-docx, PyMuPDF).
