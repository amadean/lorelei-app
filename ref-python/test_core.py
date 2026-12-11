"""Spec-first tests for the parts that decide whether reading feels right:
highlight mapping, segmentation, speech preparation and import cleanup."""
from __future__ import annotations

import io
import re

from hypothesis import given, settings as hsettings, strategies as st

from lorelei import align, extract, segment, speech

# ---------------------------------------------------------------- alignment

REAL = [  # Fish s3-pro-free output captured on 2026-12-10 for this exact sentence
    ("In", 0.0, 0.16), ("1984", 0.16, 1.6), ("Dr", 1.6, 1.84), ("Smith", 1.84, 2.32), ("paid", 2.32, 2.64),
    ("3", 2.72, 2.88), ("50", 2.88, 3.36), ("for", 3.52, 4.64), ("2", 4.64, 4.96), ("books", 4.96, 5.36),
    ("at", 5.44, 5.6), ("10", 5.6, 5.92), ("30", 5.92, 6.4), ("a", 6.4, 6.4), ("m", 6.4, 6.64),
    ("It's", 7.12, 7.28), ("fine", 7.28, 7.6)]
REAL_TEXT = "In 1984, Dr. Smith paid $3.50 for 2 books at 10:30 a.m. It's fine."


def _words(triples):
    return [{"text": t, "start": a, "end": b} for t, a, b in triples]


def test_real_fish_tokens_map_onto_display_text():
    m = align.map_words(REAL_TEXT, _words(REAL))
    assert align.coverage(m) == 1.0
    shown = [REAL_TEXT[x["s"]:x["e"]] for x in m]
    assert shown[:5] == ["In", "1984,", "Dr.", "Smith", "paid"]
    assert shown[5:7] == ["$3.", "50"]          # "$3.50" arrives as two tokens; the currency sign joins the number
    assert shown[-2:] == ["It's", "fine."]
    assert all(x["b"] > x["a"] for x in m)       # zero-length "a" got a visible duration


def test_curly_quotes_and_trailing_punctuation_are_kept_with_the_word():
    text = "\u201cMy dear Mr. Bennet,\u201d said his lady."
    m = align.map_words(text, _words([("My", 0, .2), ("dear", .2, .4), ("Mr", .4, .6), ("Bennet", .6, 1), ("said", 1, 1.2)]))
    assert text[m[3]["s"]:m[3]["e"]] == "Bennet,\u201d"


def test_possessive_s_is_not_glued_to_the_next_word():
    # Found by hypothesis: folding "A’s SS" to "asss" let token "SS" start inside "A’s".
    text = "A A A A’s SS"
    m = align.map_words(text, _words([("A", 0, .1), ("A", .1, .2), ("A", .2, .3), ("A", .3, .4), ("SS", .4, .5)]))
    assert [text[x["s"]:x["e"]] for x in m] == ["A", "A", "A", "A’s", "SS"]
    t2 = "Darcy’s pride. Darcys came."
    m2 = align.map_words(t2, _words([("Darcys", 0, .3), ("pride", .3, .6), ("Darcys", .6, .9), ("came", .9, 1)]))
    assert [t2[x["s"]:x["e"]] for x in m2] == ["Darcy’s", "pride.", "Darcys", "came."]


def test_unmatched_token_does_not_derail_later_words():
    text = "The quick brown fox jumps over the lazy dog."
    words = _words([("The", 0, .1), ("zzzz", .1, .2), ("quick", .2, .3), ("brown", .3, .4), ("fox", .4, .5)])
    m = align.map_words(text, words)
    assert m[1]["s"] is None
    assert text[m[2]["s"]:m[2]["e"]] == "quick"
    assert text[m[4]["s"]:m[4]["e"]] == "fox"


@hsettings(max_examples=200, deadline=None)
@given(st.lists(st.from_regex(r"[A-Za-z]{1,9}", fullmatch=True), min_size=1, max_size=40),
       st.lists(st.sampled_from([" ", ", ", ". ", "; ", " \u2014 ", "\u2019s "]), min_size=40, max_size=40))
def test_property_offsets_are_monotonic_in_bounds_and_match_tokens(tokens, seps):
    text = "".join(t + seps[i] for i, t in enumerate(tokens)).strip()
    t = 0.0
    words = []
    for tok in tokens:
        words.append({"text": tok, "start": t, "end": t + 0.2})
        t += 0.25
    m = align.map_words(text, words)
    last_end = 0
    for tok, x in zip(tokens, m):
        assert x["s"] is not None, (tok, text)
        assert 0 <= x["s"] < x["e"] <= len(text)
        assert x["s"] >= last_end
        assert text[x["s"]:x["e"]].lower().startswith(tok.lower())
        last_end = x["e"]


# ---------------------------------------------------------------- segmentation

def test_abbreviations_and_initials_do_not_end_sentences():
    text = "Mr. Bennet met Dr. Watson and H. G. Wells at 5 p.m. on Main St. Then they left. Done!"
    spans = segment.sentences(text)
    got = [text[s:e] for s, e in spans]
    assert got[0].startswith("Mr. Bennet") and got[0].endswith("they left.") or got[-1] == "Done!"
    assert all(not g.endswith(("Mr.", "Dr.", "H.", "G.")) for g in got)


@hsettings(max_examples=150, deadline=None)
@given(st.lists(st.from_regex(r"[A-Z][a-z]{2,12}( [a-z]{2,10}){2,30}[.!?]", fullmatch=True), min_size=1, max_size=25),
       st.integers(min_value=80, max_value=600))
def test_property_segments_cover_paragraph_in_order_within_limit(sents, limit):
    para = " ".join(sents)
    spans = segment.split_paragraph(para, limit)
    assert spans
    covered = "".join(para[s:e] for s, e in spans)
    assert re.sub(r"\s+", "", covered) == re.sub(r"\s+", "", para)
    prev = 0
    for s, e in spans:
        assert prev <= s < e <= len(para)
        assert e - s <= limit or " " not in para[s:e]  # only an unbreakable token may exceed
        prev = e


def test_build_skips_flagged_blocks_and_tracks_chapters():
    doc = extract.Doc(title="T", chapters=[
        extract.Chapter("One", [extract.Block("h", "One"), extract.Block("p", "Hello there. General Kenobi.")]),
        extract.Chapter("Refs", [extract.Block("h", "References"), extract.Block("p", "[1] Someone 2020.", skip=True)]),
    ])
    body = segment.build(doc, 420)
    assert [c["title"] for c in body["chapters"]] == ["One", "Refs"]
    assert all(not body["paras"][s["para"]]["skip"] for s in body["segments"])
    assert body["segments"][-1]["text"] == "References"


# ---------------------------------------------------------------- speech preparation

def test_citations_urls_and_brackets_are_rewritten_and_map_back():
    shown = "Attention works well [12] as shown at https://arxiv.org/abs/1706.03762 [sic] today."
    sp = speech.prepare(shown)
    assert "[" not in sp.text and "]" not in sp.text
    assert "a link to arxiv.org" in sp.text and "(sic)" in sp.text and "12" not in sp.text
    words = [{"text": w, "start": i * .2, "end": i * .2 + .15} for i, w in enumerate(
        ["Attention", "works", "well", "as", "shown", "at", "a", "link", "to", "arxiv", "org", "sic", "today"])]
    m = speech.map_words(shown, sp, words)
    by = {x["t"]: shown[x["s"]:x["e"]] for x in m if x["s"] is not None}
    assert by["Attention"] == "Attention" and by["today"] == "today."
    assert by["link"].startswith("https://arxiv.org")   # spoken replacement highlights the URL it replaced


def test_book_only_pronunciations_reach_the_engine(tmp_path, monkeypatch):
    """A word fixed for one book is spoken that way in that book only (pronounce_book table)."""
    import importlib
    monkeypatch.setenv("LORELEI_DATA", str(tmp_path / "data"))
    import lorelei.config as config
    importlib.reload(config)
    import lorelei.store as store
    importlib.reload(store)
    import lorelei.engine as engine
    importlib.reload(engine)
    store.conn()  # creates the data folders and core tables
    body = {"segments": [{"i": 0, "para": 0, "o": 0, "n": 13, "text": "Filby smiled.", "kind": "p", "role": None}]}
    store.save_doc("book-a", {"title": "A", "kind": "txt"}, {**body, "chars": 13, "minutes": 0.1, "chapters": [], "paras": []})
    store.save_doc("book-b", {"title": "B", "kind": "txt"}, {**body, "chars": 13, "minutes": 0.1, "chapters": [], "paras": []})
    # without the feature table the global lexicon is used and nothing breaks
    assert store.doc_lexicon("book-a") == {}
    store.conn().executescript("create table pronounce_book (doc text, word text, say text, created real, primary key (doc, word));")
    with store.tx() as c:
        c.execute("insert into pronounce_book values ('book-a', 'Filby', 'Fill-bee', 0)")
    store.put_lexicon({"smiled": "smiled"})
    body_a, body_b = store.load_body("book-a"), store.load_body("book-b")
    assert body_a is not None and body_b is not None
    spoken_a = engine._resolve(body_a, 0, "v" * 32, None)[1].text
    spoken_b = engine._resolve(body_b, 0, "v" * 32, None)[1].text
    assert "Fill-bee" in spoken_a and "Filby" not in spoken_a
    assert "Filby" in spoken_b and "Fill-bee" not in spoken_b
    assert engine.peek(body_a, 0, "v" * 32) == "missing"  # different text -> different cache key
    # the runtime tag never lands on disk
    store.save_doc("book-a", {"title": "A", "kind": "txt"}, body_a)
    assert '"_doc"' not in (tmp_path / "data" / "docs" / "book-a.json").read_text()
    importlib.reload(config)
    importlib.reload(store)
    importlib.reload(engine)


def test_lexicon_respelling_maps_to_original_word():
    shown = "Ask Kurisu about it."
    sp = speech.prepare(shown, {"Kurisu": "Koo-ree-soo"})
    assert "Koo-ree-soo" in sp.text
    m = speech.map_words(shown, sp, _words([("Ask", 0, .2), ("Koo", .2, .3), ("ree", .3, .4), ("soo", .4, .5), ("about", .5, .7)]))
    assert shown[m[1]["s"]:m[1]["e"]].startswith("Kurisu")
    assert shown[m[4]["s"]:m[4]["e"]] == "about"


def test_cue_is_spoken_only():
    shown = "That surprised me."
    sp = speech.prepare(shown, cue="surprised")
    assert sp.text.startswith("[surprised] ")
    m = speech.map_words(shown, sp, _words([("surprised", 0, .3), ("That", .3, .5), ("surprised", .5, .9), ("me", .9, 1)]))
    assert m[0]["s"] is None
    assert shown[m[1]["s"]:m[1]["e"]] == "That"
    assert shown[m[2]["s"]:m[2]["e"]] == "surprised"


def test_speaker_markers_in_source_text_are_neutralised():
    assert "<|" not in speech.prepare("weird <|speaker:1|> text").text


# ---------------------------------------------------------------- import cleanup

def test_gutenberg_boilerplate_is_trimmed():
    raw = ("The Project Gutenberg eBook\nTitle: X\n\n*** START OF THE PROJECT GUTENBERG EBOOK X ***\n\n"
           "CHAPTER I.\n\nIt began.\n\n*** END OF THE PROJECT GUTENBERG EBOOK X ***\nLicense text here.")
    d = extract.from_text(raw, "X")
    allt = " ".join(b.text for c in d.chapters for b in c.blocks)
    assert "License" not in allt and "START OF" not in allt
    assert d.chapters[0].title.upper().startswith("CHAPTER I")


def test_markdown_headings_become_chapters_and_links_are_flattened():
    d = extract.from_text("# Title\n\nIntro [link](http://x.y) text.\n\n## Part two\n\nMore **bold**.", kind="md")
    assert [c.title for c in d.chapters] == ["Title", "Part two"]
    assert d.chapters[0].blocks[1].text == "Intro link text."
    assert d.chapters[1].blocks[1].text == "More bold."


def test_pdf_repeated_headers_and_page_numbers_are_removed():
    import pymupdf
    pdf = pymupdf.open()
    for n in range(1, 6):
        page = pdf.new_page(width=595, height=842)
        page.insert_text((60, 40), "JOURNAL OF TESTS  VOL 3", fontsize=9)
        page.insert_textbox(pymupdf.Rect(60, 120, 535, 700),
                            f"This is the body text of page {n}. It continues with a full sentence that "
                            "should be read aloud without any interruption from running headers.", fontsize=11)
        page.insert_text((290, 815), str(n), fontsize=9)
    d = extract.from_pdf(pdf.tobytes(), "tests.pdf")
    allt = " ".join(b.text for c in d.chapters for b in c.blocks if not b.skip)
    assert "JOURNAL OF TESTS" not in allt
    assert "page 3." in allt
    assert not re.search(r"(^|\s)[1-5](\s|$)", allt.replace("page 1", "").replace("page 2", "").replace(
        "page 3", "").replace("page 4", "").replace("page 5", ""))


def test_docx_headings_paragraphs():
    import docx
    doc = docx.Document()
    doc.add_heading("Report", 0)
    doc.add_paragraph("First paragraph.")
    doc.add_heading("Findings", 1)
    doc.add_paragraph("It works.")
    buf = io.BytesIO()
    doc.save(buf)
    d = extract.from_docx(buf.getvalue(), "r.docx")
    assert [c.title for c in d.chapters] == ["Report", "Findings"]


# ---------------------------------------------------------------- languages

def _sent_texts(text):
    return [text[s:e] for s, e in segment.sentences(text)]


def test_chinese_and_japanese_sentences_end_without_a_space():
    assert _sent_texts("你好。世界！这是第三句？") == ["你好。", "世界！", "这是第三句？"]
    assert _sent_texts("「こんにちは。」と言った。") == ["「こんにちは。」", "と言った。"]
    assert _sent_texts("これは日本語です。テストします！") == ["これは日本語です。", "テストします！"]


def test_hindi_danda_and_arabic_marks_end_sentences():
    hi = "यह पहला वाक्य है। यह दूसरा है॥ और यह तीसरा।"
    got = _sent_texts(hi)
    assert len(got) == 3 and got[0].endswith("।") and got[1].endswith("॥")
    ar = "ما هذا؟ هذا كتاب۔ ثم انتهى۔"
    assert len(_sent_texts(ar)) == 3


def test_latin_rules_are_unchanged_by_the_new_marks():
    text = "Mr. Bennet met Dr. Watson at five. Then he left."
    got = _sent_texts(text)
    assert got[0].startswith("Mr. Bennet") and got[-1] == "Then he left."
    assert _sent_texts("It cost 3.50 today.") == ["It cost 3.50 today."]


@hsettings(max_examples=150, deadline=None)
@given(st.lists(st.sampled_from(["你好", "世界", "这是一个句子", "今天"]), min_size=1, max_size=12),
       st.lists(st.sampled_from(["。", "！", "？", "」"]), min_size=12, max_size=12))
def test_property_cjk_spans_are_ordered_and_cover_every_character(parts, marks):
    text = "".join(p + marks[i] for i, p in enumerate(parts))
    spans = segment.sentences(text)
    assert spans
    prev = 0
    for s, e in spans:
        assert prev <= s < e <= len(text)
        prev = e
    covered = "".join(text[s:e] for s, e in spans)
    assert re.sub(r"\s+", "", covered) == re.sub(r"\s+", "", text)


@hsettings(max_examples=80, deadline=None)
@given(st.lists(st.sampled_from(["है।", "नहीं॥", "ठीक।", "क्यों?"]), min_size=2, max_size=20))
def test_property_hindi_danda_never_leaves_a_sentence_empty(pieces):
    text = " ".join(pieces)
    spans = segment.sentences(text)
    assert spans and all(text[s:e].strip() for s, e in spans)
    assert sum(e - s for s, e in spans) >= len(text.replace(" ", ""))


def test_detect_main_language_by_script():
    from lorelei import lang as langmod
    cases = {
        "这是一段中文文字，用来测试语言识别是否可靠。": "zh",
        "これは日本語の文章です。テストします。": "ja",
        "यह हिन्दी में लिखा गया एक वाक्य है। यह दूसरा है।": "hi",
        "هذا نص عربي للاختبار والقراءة۔": "ar",
        "Это русский текст для проверки языка.": "ru",
        "The quick brown fox jumps over the lazy dog and the cat.": "en",
        "El rápido zorro marrón salta sobre el perro perezoso de la casa.": "es",
        "Le renard brun rapide saute par dessus le chien paresseux de la maison.": "fr",
    }
    for text, want in cases.items():
        assert langmod.detect(text) == want, (text, langmod.detect(text), want)


@hsettings(max_examples=60, deadline=None)
@given(st.text(alphabet="abcdefghijklmnopqrstuvwxyz .,;!?", min_size=0, max_size=200))
def test_detect_always_returns_a_known_code(text):
    from lorelei import lang as langmod
    code = langmod.detect(text)
    assert code in langmod.NAMES and code == langmod.detect(text)
